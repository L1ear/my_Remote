mod monitors;

use crate::config::{local_hostname, NEED_PASSWORD_MARKER};
use crate::now_us;
use anyhow::{anyhow, ensure, Context, Result};
use my_remote_media::cursor_capture::CursorMonitor;
use my_remote_media::display_orchestrator::{EnableExclusiveOutcome, HostDisplayCoordinator};
use my_remote_media::tile_codec::{coalesce_tiles_to_rects, Tile444Encoder, DEFAULT_TILE_SIZE};
use my_remote_media::video_codec::{create_video_encoder, VideoEncoderConfig};
use my_remote_media::ScreenCapturer;
use my_remote_net::quic_transport::{QuicConnection, QuicHostServer, RecvStream, SendStream};
use my_remote_proto::*;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::time::{Duration, Instant};
use std::{net::SocketAddr, sync::Arc};
use tokio::{
    sync::{mpsc, watch, Semaphore},
    task::JoinSet,
    time::timeout,
};
use tokio_util::task::TaskTracker;

#[cfg(windows)]
use my_remote_input::{win32::WindowsInjector, InputInjector};
#[cfg(windows)]
use my_remote_media::dxgi::DxgiCapturer;
#[cfg(windows)]
use windows::Win32::UI::HiDpi::*;

#[cfg(target_os = "macos")]
use my_remote_input::{macos::MacOsInjector, InputInjector};
#[cfg(target_os = "linux")]
use my_remote_input::{linux::LinuxX11Injector, InputInjector};
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
use my_remote_input::{DryRunInjector, InputInjector};
#[cfg(target_os = "macos")]
use my_remote_media::macos_capture::MacOsCapturer;
#[cfg(target_os = "linux")]
use my_remote_media::linux_capture::LinuxX11Capturer;
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
use my_remote_media::SyntheticCodeCapturer;

pub const WRONG_PASSWORD_MARKER: &str = "WRONG_PASSWORD";

/// 局部小改动（打字、悬浮卡片、右键菜单、通知等 <= 240 块 32×32 精细瓦片，约 2K 屏 6.6%）直接秒发共享字典 4:4:4 无损，完全不唤醒 H.264
const DIRECT_LOSSLESS_TILE_THRESHOLD: usize = 240;
/// 静态页面局部持续微动（网页加载图标/闪烁角标/小广告 <= 96 块 32×32 瓦片，约 2K 屏 2.6%）触发低动静态降帧的阈值
const AMBIENT_IDLE_TILE_THRESHOLD: usize = 96;
/// 远端用户无键鼠操作超过该时长（600ms）后，才对持续微动小区域启用自适应降帧，确保操作期间 100% 满帧响应
const AMBIENT_IDLE_INPUT_QUIET_US: u64 = 600_000;
/// 连续小微动帧数超过该值后进入低动静态降帧态
const AMBIENT_IDLE_STREAK_TRIGGER: u32 = 6;
/// 低动静态微动节流间隔（~15 FPS，省去 75% 无意义高频小动画流量；任意大变化或用户输入立即秒回 60 FPS）
const AMBIENT_IDLE_FRAME_INTERVAL: Duration = Duration::from_millis(66);
/// 共享字典批量 Zstd 压缩等级：实时小改/切标签用 level 1（极速），停帧锐化用 level 3（极致压缩率）
const BATCH_ZSTD_LIVE_LEVEL: i32 = 1;
const BATCH_ZSTD_REFINE_LEVEL: i32 = 3;
/// 单瓦片停稳后自动锐化回 100% 无损 4:4:4 的独立老化时长（ms），彻底避免局部小动画饿死周围静态文字锐化
const REFINE_IDLE_DELAY_MS: u64 = 120;
/// 每次 4:4:4 锐化补帧的最大 32×32 瓦片分片数（防 4K/5K 单包过大，用户再次滚动时可瞬间打断切回 60fps 硬编）
const REFINE_CHUNK_MAX_TILES: usize = 1400;
/// H.264 局部脏矩形提示上限（精细无吞并合并，避免静态文字被误划入 4:2:0 蒙版）
const H264_DIRTY_HINTS_MAX: usize = 128;
/// 允许在 H.264 动态帧期间顺带补发静止区 4:4:4 锐化的最大当帧变化瓦片数（如角落小视频/加载动画）；
/// 一旦超过该阈值（滚屏、拖窗、Mission Control 等大范围运动），暂停中途锐化以避免运动中混出 32×32 方块拼图
const H264_LOCAL_MOTION_REFINE_MAX_TILES: usize = 480;

/// 被控端鉴权策略
#[derive(Debug, Clone)]
pub enum HostAuthPolicy {
    /// CLI 传统模式：一次性随机配对码 + TLS 证书指纹锁定
    PairingCode(String),
    /// Locally approved, single-connection assistance with screen and input only.
    Assistance(String),
    /// GUI 私人组网模式：同网络免密一键直连，或启用 6~8 位固定访问密码
    MeshTrusted {
        network_token: String,
        password_token: Option<String>,
    },
}

/// 被控端运行状态通知（供 GUI 显示当前是否被远端控制）
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum HostStatusEvent {
    Listening(SocketAddr),
    ClientConnected {
        peer_addr: SocketAddr,
        client_name: String,
        desktop_size: (u32, u32),
    },
    ClientDisconnected {
        peer_addr: SocketAddr,
        reason: Option<String>,
    },
    Stopped,
}

fn color_mode_to_u8(m: ColorMode) -> u8 {
    match m {
        ColorMode::BuildToLossless444 => 0,
        ColorMode::Yuv444 => 1,
        ColorMode::Yuv420 => 2,
    }
}

fn u8_to_color_mode(v: u8) -> ColorMode {
    match v {
        1 => ColorMode::Yuv444,
        2 => ColorMode::Yuv420,
        _ => ColorMode::BuildToLossless444,
    }
}

#[cfg(windows)]
pub fn physical_pixels() -> Result<()> {
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err() {
            ensure!(
                GetAwarenessFromDpiAwarenessContext(GetThreadDpiAwarenessContext())
                    == DPI_AWARENESS_PER_MONITOR_AWARE,
                "需要 Per-Monitor DPI 感知才能精确映射桌面坐标"
            );
        }
    }
    Ok(())
}

#[cfg(not(windows))]
pub fn physical_pixels() -> Result<()> {
    Ok(())
}

/// CLI 命令行模式启动桌面被控端（保留原有行为与配对码打印）
pub async fn host(bind: SocketAddr) -> Result<()> {
    let server = QuicHostServer::bind(bind)?;
    let token = format!("{:032x}", rand::random::<u128>());
    println!("桌面共享 {}，按 Ctrl+C 停止。", server.local_addr());
    println!("配对码 {}.{}", server.certificate_fingerprint(), token);

    let (tx, rx) = watch::channel(false);
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        let _ = tx.send(true);
    });

    serve_with_server(server, HostAuthPolicy::PairingCode(token), rx, None).await
}

fn mesh_host_identity_key_path() -> std::path::PathBuf {
    if crate::config::AppConfig::service_config_path().exists()
        && crate::engine::is_process_elevated()
    {
        crate::config::AppConfig::service_data_dir().join("mesh_identity.key")
    } else {
        crate::config::AppConfig::config_path().with_file_name("mesh_identity.key")
    }
}

/// GUI 集成模式启动桌面被控端（支持优雅停止与状态回调）
pub async fn run_host_server(
    bind: SocketAddr,
    auth: HostAuthPolicy,
    shutdown: watch::Receiver<bool>,
    on_event: Option<Arc<dyn Fn(HostStatusEvent) + Send + Sync>>,
) -> Result<()> {
    let server = match &auth {
        HostAuthPolicy::MeshTrusted { network_token, .. } => {
            let key_path = mesh_host_identity_key_path();
            QuicHostServer::bind_mesh(bind, network_token, Some(&key_path))
                .with_context(|| format!("监听私人网络桌面服务 {} 失败", bind))?
        }
        _ => QuicHostServer::bind(bind)
            .with_context(|| format!("监听桌面服务 {} 失败", bind))?,
    };
    serve_with_server(server, auth, shutdown, on_event).await
}

pub(crate) async fn serve_assistance(
    server: &QuicHostServer,
    token: String,
    invitation_lifetime: Duration,
    shutdown: watch::Receiver<bool>,
    on_event: Arc<dyn Fn(HostStatusEvent) + Send + Sync>,
) -> Result<()> {
    let auth = HostAuthPolicy::Assistance(token);
    let (conn, hello) = accept_assistance_client(server, &auth, invitation_lifetime).await?;
    let announced = AtomicBool::new(false);
    session_with_hello(
        &conn,
        hello,
        &auth,
        Arc::new(Semaphore::new(1)),
        shutdown,
        Some(on_event),
        &announced,
    )
    .await
}

async fn accept_assistance_client(
    server: &QuicHostServer,
    auth: &HostAuthPolicy,
    lifetime: Duration,
) -> Result<(QuicConnection, ClientHandshake)> {
    timeout(lifetime, async {
        loop {
            let incoming = server.accept().await.context("共享已结束")?;
            let attempt = timeout(Duration::from_secs(10), async {
                let conn = incoming.await?;
                let hello = read_client_hello(&conn).await?;
                if let Err(error) = verify_auth(auth, &hello.2) {
                    conn.close(1u32.into(), b"invalid pairing or protocol");
                    return Err(error);
                }
                Ok::<_, anyhow::Error>((conn, hello))
            })
            .await;
            if let Ok(Ok(client)) = attempt {
                return Ok::<_, anyhow::Error>(client);
            }
        }
    })
    .await
    .context("连接邀请已过期")?
}

async fn serve_with_server(
    server: QuicHostServer,
    auth: HostAuthPolicy,
    mut shutdown: watch::Receiver<bool>,
    on_event: Option<Arc<dyn Fn(HostStatusEvent) + Send + Sync>>,
) -> Result<()> {
    let local_addr = server.local_addr();
    if let Some(cb) = &on_event {
        cb(HostStatusEvent::Listening(local_addr));
    }

    let slot = Arc::new(Semaphore::new(1));
    let mut sessions = JoinSet::new();

    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            Some(result) = sessions.join_next(), if !sessions.is_empty() => {
                if let Err(e) = result {
                    tracing::warn!("桌面会话任务结束: {e}");
                }
            }
            incoming = server.accept() => {
                let Some(incoming) = incoming else { break };
                let auth = auth.clone();
                let slot = slot.clone();
                let session_shutdown = shutdown.clone();
                let on_event_session = on_event.clone();
                sessions.spawn(async move {
                    if let Ok(conn) = incoming.await {
                        let peer = conn.remote_address();
                        let announced_connected = AtomicBool::new(false);
                        let res = session(
                            &conn,
                            &auth,
                            slot,
                            session_shutdown,
                            on_event_session.clone(),
                            &announced_connected,
                        )
                        .await;
                        let was_connected = announced_connected.load(Ordering::Acquire);
                        match res {
                            Ok(()) => {
                                if was_connected {
                                    if let Some(cb) = &on_event_session {
                                        cb(HostStatusEvent::ClientDisconnected {
                                            peer_addr: peer,
                                            reason: None,
                                        });
                                    }
                                }
                            }
                            Err(e) => {
                                let msg = format!("{e:#}");
                                tracing::info!("桌面会话 {peer} 结束: {msg}");
                                conn.close(1u32.into(), msg.as_bytes());
                                // 仅对已实际接管会话的连接上报 ClientDisconnected，防止被拒的第二个连接误清当前正在受控提示！
                                if was_connected {
                                    if let Some(cb) = &on_event_session {
                                        cb(HostStatusEvent::ClientDisconnected {
                                            peer_addr: peer,
                                            reason: Some(msg),
                                        });
                                    }
                                }
                            }
                        }
                    }
                });
            }
        }
    }

    // 给正在收尾的已连接会话留出充足窗口完成原始分辨率还原与系统锁屏确认，超时后再强制清理
    let _ = timeout(Duration::from_millis(3500), async {
        while sessions.join_next().await.is_some() {}
    })
    .await;
    sessions.shutdown().await;
    if let Some(cb) = &on_event {
        cb(HostStatusEvent::Stopped);
    }
    Ok(())
}

fn verify_auth(policy: &HostAuthPolicy, hello: &ClientHello) -> Result<()> {
    ensure!(
        (LEGACY_DESKTOP_PROTOCOL_VERSION..=DESKTOP_PROTOCOL_VERSION)
            .contains(&hello.protocol_version),
        "桌面协议版本不匹配 (主控端=v{}, 被控端=v{}，请同步升级两端程序)",
        hello.protocol_version,
        DESKTOP_PROTOCOL_VERSION
    );
    match policy {
        HostAuthPolicy::PairingCode(token) => {
            ensure!(hello.auth_token == *token, "配对码不匹配");
            Ok(())
        }
        HostAuthPolicy::Assistance(token) => {
            ensure!(hello.auth_token == *token, "协助凭据无效");
            Ok(())
        }
        HostAuthPolicy::MeshTrusted {
            network_token,
            password_token,
        } => match password_token {
            None => {
                ensure!(
                    hello.auth_token == *network_token,
                    "私人网络凭证不匹配，请确认双方使用相同的网络名称与密钥"
                );
                Ok(())
            }
            Some(pw_tok) => {
                if hello.auth_token == *pw_tok {
                    Ok(())
                } else if hello.auth_token == *network_token {
                    Err(anyhow!("{NEED_PASSWORD_MARKER}"))
                } else {
                    Err(anyhow!("{WRONG_PASSWORD_MARKER}"))
                }
            }
        },
    }
}

fn create_platform_capturer(
    display_coord: &Arc<HostDisplayCoordinator>,
) -> Result<Box<dyn ScreenCapturer>> {
    #[cfg(windows)]
    {
        Ok(Box::new(DxgiCapturer::new_with_coordinator(
            display_coord.capture_bridge(),
        )?))
    }
    #[cfg(target_os = "macos")]
    {
        let _ = display_coord;
        Ok(Box::new(MacOsCapturer::new()?))
    }
    #[cfg(target_os = "linux")]
    {
        let _ = display_coord;
        Ok(Box::new(LinuxX11Capturer::new().context(
            "Linux X11 桌面采集不可用（请确认运行在 X11 图形会话且已配置 DISPLAY / XAUTHORITY）",
        )?))
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = display_coord;
        Ok(Box::new(SyntheticCodeCapturer::new(1920, 1080)))
    }
}

struct SessionStop(Arc<AtomicBool>);

impl Drop for SessionStop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

type ClientHandshake = (SendStream, RecvStream, ClientHello);

async fn read_client_hello(conn: &QuicConnection) -> Result<ClientHandshake> {
    timeout(Duration::from_secs(10), async {
        let (tx, mut rx) = conn.accept_bi().await?;
        let hello = read_framed_msg_limited(&mut rx, 4096).await?;
        Ok((tx, rx, hello))
    })
    .await?
}

async fn session(
    conn: &QuicConnection,
    auth: &HostAuthPolicy,
    slot: Arc<Semaphore>,
    session_shutdown: watch::Receiver<bool>,
    on_event: Option<Arc<dyn Fn(HostStatusEvent) + Send + Sync>>,
    announced_connected: &AtomicBool,
) -> Result<()> {
    let hello = read_client_hello(conn).await?;
    session_with_hello(conn, hello, auth, slot, session_shutdown, on_event, announced_connected).await
}

async fn session_with_hello(
    conn: &QuicConnection,
    (mut ctrl_tx, mut ctrl_rx, hello): ClientHandshake,
    auth: &HostAuthPolicy,
    slot: Arc<Semaphore>,
    mut session_shutdown: watch::Receiver<bool>,
    on_event: Option<Arc<dyn Fn(HostStatusEvent) + Send + Sync>>,
    announced_connected: &AtomicBool,
) -> Result<()> {
    let keymap = match (
        hello.preferred_keymap,
        hello.client_os,
        PlatformOs::current(),
    ) {
        (KeymapProfile::Native, PlatformOs::MacOs, PlatformOs::Windows | PlatformOs::Linux) => {
            KeymapProfile::MacToWinLinuxCoder
        }
        (KeymapProfile::Native, PlatformOs::Windows | PlatformOs::Linux, PlatformOs::MacOs) => {
            KeymapProfile::WinLinuxToMacCoder
        }
        (explicit, _, _) => explicit,
    };

    let setup = async {
        verify_auth(auth, &hello)?;
        let permit = slot.try_acquire_owned().context("已有主控端连接")?;
        #[cfg(target_os = "linux")]
        let (capture, display_coord, linux_injector) = tokio::task::spawn_blocking(move || {
            let auto_vdd = crate::config::AppConfig::load_effective_for_host().auto_virtual_display;
            let display_coord = Arc::new(HostDisplayCoordinator::new(auto_vdd));
            display_coord.prepare_initial_display((1920, 1080));
            let cap = create_platform_capturer(&display_coord)?;
            let inj = LinuxX11Injector::new(keymap, cap.display_size()).context(
                "Linux X11 远程键鼠输入不可用（请确认 X11 已启用 XTest 扩展并安装 libxtst6）",
            )?;
            Ok::<_, anyhow::Error>((cap, display_coord, inj))
        })
        .await??;
        #[cfg(not(target_os = "linux"))]
        let (capture, display_coord) = tokio::task::spawn_blocking(|| {
            let auto_vdd = crate::config::AppConfig::load_effective_for_host().auto_virtual_display;
            let display_coord = Arc::new(HostDisplayCoordinator::new(auto_vdd));
            #[cfg(windows)]
            my_remote_input::win32::wake_display();
            #[cfg(target_os = "macos")]
            let screen_ok = {
                my_remote_input::macos::wake_display();
                my_remote_media::macos_capture::has_screen_capture_access()
            };
            // 先于采集器初始化原始显示器面板记录并按需挂载活 Parsec 虚拟屏
            display_coord.prepare_initial_display((1920, 1080));
            let cap = create_platform_capturer(&display_coord)?;
            #[cfg(target_os = "macos")]
            {
                let _ = my_remote_input::macos::ensure_accessibility_or_open_settings(screen_ok);
            }
            Ok::<_, anyhow::Error>((cap, display_coord))
        })
        .await??;
        // 元组中 capture 排在 display_coord 之前，确保提前出错退出时先释放采集线程再收尾虚拟屏
        #[cfg(target_os = "linux")]
        {
            Ok::<_, anyhow::Error>((permit, capture, display_coord, linux_injector))
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok::<_, anyhow::Error>((permit, capture, display_coord))
        }
    }
    .await;

    #[cfg(target_os = "linux")]
    let (width, height) = setup
        .as_ref()
        .map(|(_, c, _, _)| c.display_size())
        .unwrap_or_default();
    #[cfg(not(target_os = "linux"))]
    let (width, height) = setup
        .as_ref()
        .map(|(_, c, _)| c.display_size())
        .unwrap_or_default();

    let active_mode = hello.preferred_color_mode;
    let welcome = HostWelcome {
        accepted: setup.is_ok(),
        reason: setup.as_ref().err().map(|e| format!("{e:#}")),
        host_name: local_hostname(),
        host_os: PlatformOs::current(),
        display_width: width,
        display_height: height,
        active_color_mode: active_mode,
    };
    write_framed_msg(&mut ctrl_tx, &welcome).await?;
    if !welcome.accepted {
        ctrl_tx.finish()?;
        let _ = timeout(Duration::from_secs(2), ctrl_tx.stopped()).await;
    }
    #[cfg(target_os = "linux")]
    let (_permit, capture, display_coord, linux_injector) = setup?;
    #[cfg(not(target_os = "linux"))]
    let (_permit, capture, display_coord) = setup?;
    #[cfg(windows)]
    let _awake_guard = my_remote_input::win32::DisplayAwakeGuard::acquire();
    #[cfg(target_os = "macos")]
    let _awake_guard = my_remote_input::macos::DisplayAwakeGuard::acquire();
    let session_stop = SessionStop(Arc::new(AtomicBool::new(false)));
    let stop_for_ctrl = session_stop.0.clone();
    let stop_for_cursor = session_stop.0.clone();
    let stop_for_input = session_stop.0.clone();
    let stop_for_video = session_stop.0.clone();
    let video_workers = TaskTracker::new();
    let workers_for_ctrl = video_workers.clone();
    #[cfg(windows)]
    let workers_for_watcher = video_workers.clone();
    let trusted_session = !matches!(auth, HostAuthPolicy::Assistance(_));

    tracing::info!(
        "已接受远控连接 {} ({})，共享主屏 {}×{}，画质模式={:?}",
        hello.client_name,
        conn.remote_address(),
        width,
        height,
        active_mode
    );
    announced_connected.store(true, Ordering::Release);
    if let Some(cb) = &on_event {
        cb(HostStatusEvent::ClientConnected {
            peer_addr: conn.remote_address(),
            client_name: hello.client_name.clone(),
            desktop_size: (width, height),
        });
    }

    let mode_atomic = Arc::new(AtomicU8::new(color_mode_to_u8(active_mode)));
    let mode_for_ctrl = mode_atomic.clone();
    let force_idr = Arc::new(AtomicBool::new(false));
    let force_idr_ctrl = force_idr.clone();
    #[cfg(windows)]
    let force_idr_for_watcher = force_idr.clone();
    let last_input_us = Arc::new(AtomicU64::new(now_us()));
    let last_input_for_in = last_input_us.clone();
    let left_button_down = Arc::new(AtomicBool::new(false));
    let left_down_for_in = left_button_down.clone();
    // 高 32 位为 width，低 32 位为 height，用于热切换分辨率时实时同步键鼠边界与状态查询
    let active_desktop_size = Arc::new(AtomicU64::new(
        ((width as u64) << 32) | (height as u64),
    ));
    let active_size_for_ctrl = active_desktop_size.clone();
    let active_size_for_in = active_desktop_size.clone();
    let active_size_for_watcher = active_desktop_size.clone();
    // 分辨率或 DPI 变更代次：每当显示模式热切换时递增，通知光标监听线程立即刷新标准句柄表并重采样
    let display_epoch = Arc::new(AtomicU64::new(0));
    let display_epoch_for_ctrl = display_epoch.clone();
    let display_epoch_for_cursor = display_epoch.clone();
    let display_epoch_for_video = display_epoch.clone();

    // 单一权威显示与虚拟屏会话协调器（统一管理分辨率/DPI、Parsec 虚拟屏与确定性断连收尾）
    let display_coord_for_ctrl = display_coord.clone();
    let display_coord_for_watcher = display_coord.clone();

    let primary_is_hdr = Arc::new(AtomicBool::new(capture.is_hdr_active()));
    let primary_is_hdr_for_video = primary_is_hdr.clone();
    let primary_is_hdr_for_ctrl = primary_is_hdr.clone();
    let primary_is_hdr_for_watcher = primary_is_hdr.clone();
    let auto_vdd_active = Arc::new(AtomicBool::new(
        display_coord.is_auto_fallback_active() || capture.is_auto_virtual_display_active(),
    ));
    let auto_vdd_for_video = auto_vdd_active.clone();
    let auto_vdd_for_watcher = auto_vdd_active.clone();
    let primary_capture_warning: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(capture.capture_health_warning()));
    let primary_capture_warning_for_video = primary_capture_warning.clone();
    let primary_capture_warning_for_ctrl = primary_capture_warning.clone();
    let primary_capture_warning_for_watcher = primary_capture_warning.clone();
    let default_desktop_frame_ready = Arc::new(AtomicBool::new(!capture.is_on_secure_desktop()));
    let default_frame_ready_for_video = default_desktop_frame_ready.clone();
    #[cfg(windows)]
    let default_frame_ready_for_watcher = default_desktop_frame_ready.clone();
    #[cfg(windows)]
    let rt_handle_for_watcher = tokio::runtime::Handle::current();

    // 会话级隐私屏保与断开自动锁屏控制器（仅对受信任会话读取默认策略；临时协助场景保留被控端现场可见）
    let host_cfg = crate::config::AppConfig::load_effective_for_host();
    let local_privacy_abort = Arc::new(AtomicBool::new(false));
    let abort_for_init = local_privacy_abort.clone();
    let init_priv_curtain = trusted_session && host_cfg.privacy_mode_default;
    let init_auto_lock = trusted_session && host_cfg.auto_lock_on_disconnect;
    let privacy_ctrl = Arc::new(std::sync::Mutex::new(
        tokio::task::spawn_blocking(move || {
            crate::win_privacy::SessionPrivacyController::new(
                init_priv_curtain,
                init_auto_lock,
                abort_for_init,
            )
        })
        .await?,
    ));
    let privacy_ctrl_for_ctrl = privacy_ctrl.clone();
    let privacy_ctrl_for_watcher = privacy_ctrl.clone();
    let local_abort_for_watcher = local_privacy_abort.clone();

    // 控制流统一出站队列（避免在 select! 中途取消 ctrl_rx 读流，同时支持显示器状态、剪贴板与实时光标形态并发推送）
    let (ctrl_out_tx, mut ctrl_out_rx) = mpsc::channel::<ControlMsg>(64);

    // 双向全能剪贴板同步（文本走 Stream 0，图片与多文件/目录走独立低优先级 Stream 3）
    let clipboard_sync = trusted_session.then(|| {
        Arc::new(crate::clipboard::ClipboardSyncHandle::start(
            ctrl_out_tx.clone(),
            false,
            true,
            "host",
        ))
    });
    let clip_for_ctrl = clipboard_sync.clone();
    let file_stop = tokio_util::sync::CancellationToken::new();
    let _file_scope = file_stop.clone().drop_guard();
    let file_server = if matches!(auth, HostAuthPolicy::MeshTrusted { .. })
        && hello.protocol_version >= FILE_TRANSFER_DESKTOP_PROTOCOL_VERSION
        && host_cfg.allow_file_transfer
    {
        match crate::file_transfer::Server::new(file_stop.clone()).await {
            Ok(server) => {
                let _ = ctrl_out_tx.try_send(ControlMsg::FileTransferAvailable);
                Some(server)
            }
            Err(error) => {
                tracing::warn!("当前被控会话的文件传输不可用: {error:#}");
                None
            }
        }
    } else {
        None
    };
    let client_supports_v11 =
        trusted_session && hello.protocol_version >= MULTI_MONITOR_DESKTOP_PROTOCOL_VERSION;
    let client_supports_v14 =
        trusted_session && hello.protocol_version >= VIRTUAL_DISPLAY_DESKTOP_PROTOCOL_VERSION;
    let initial_monitors = if client_supports_v11 {
        tokio::task::spawn_blocking(monitors::available)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let display_catalog: monitors::DisplayCatalog =
        Arc::new(std::sync::RwLock::new(initial_monitors));
    let display_catalog_for_ctrl = display_catalog.clone();
    let display_catalog_for_serve = display_catalog.clone();
    let display_catalog_for_watcher = display_catalog.clone();
    let inputs = monitors::DisplayInputs::default();
    let inputs_for_input = inputs.clone();
    let quality_by_display: Arc<[_]> = if hello.protocol_version
        >= STREAM_QUALITY_DESKTOP_PROTOCOL_VERSION
    {
        (0..=MAX_ADDITIONAL_DISPLAYS)
            .map(|_| watch::channel(StreamQuality::default()).0)
            .collect()
    } else {
        Arc::from([])
    };
    let baked_cursors: BakedCursorMap =
        Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let baked_cursors_for_watcher = baked_cursors.clone();
    let video_settings = VideoSettings {
        mode: mode_atomic.clone(),
        last_input_us: last_input_us.clone(),
        left_button_down: left_button_down.clone(),
        quality_by_display: quality_by_display.clone(),
        baked_cursors,
        stop: stop_for_video,
        video_workers: video_workers.clone(),
    };
    let secondary_video = video_settings.clone();
    {
        let initial_list: Vec<RemoteMonitor> = display_catalog
            .read()
            .unwrap()
            .iter()
            .map(|(monitor, _)| *monitor)
            .collect();
        if !initial_list.is_empty() {
            let _ = ctrl_out_tx.try_send(ControlMsg::MonitorList(initial_list));
        }
    }
    let clip_stream_task = clipboard_sync.clone().map(|sync| {
        let clip_stream_conn = conn.clone();
        tokio::spawn(async move {
            match clip_stream_conn.accept_bi().await {
                Ok((clip_tx, clip_rx)) => {
                    tracing::info!("剪贴板 Stream 3 双向通道已建立 (host)");
                    let _ = clip_tx.set_priority(-10);
                    let clipboard = async move {
                        if let Err(e) = sync.drive_bulk_io(clip_tx, clip_rx).await {
                            tracing::warn!("剪贴板流式通道异常结束 (host): {e:#}");
                        }
                    };
                    if !client_supports_v11 && file_server.is_none() {
                        clipboard.await;
                    } else {
                        let _ = tokio::join!(
                            clipboard,
                            monitors::serve(
                                &clip_stream_conn,
                                display_catalog_for_serve,
                                inputs,
                                secondary_video,
                                file_server,
                            ),
                        );
                    }
                }
                Err(e) => {
                    tracing::debug!("等待剪贴板流式通道结束 (host): {e:#}");
                }
            }
        })
    });

    // 握手成功后立刻推送一次远端显示器完整分辨率列表、当前 DPI 缩放、隐私/锁屏与虚拟显示器状态，主控端悬浮窗秒开可用
    if trusted_session {
        let initial_snap = display_coord.display_snapshot((width, height));
        let _ = ctrl_out_tx.try_send(ControlMsg::DisplayState(initial_snap));
        if client_supports_v11 {
            let initial_priv = privacy_ctrl.lock().unwrap().snapshot();
            let _ = ctrl_out_tx.try_send(ControlMsg::PrivacyState(initial_priv));
        }
        if client_supports_v14 {
            let initial_warn = primary_capture_warning.lock().unwrap().clone();
            let initial_vdd = enrich_vdd_snapshot(
                display_coord.vdd_snapshot(primary_is_hdr.load(Ordering::Relaxed)),
                initial_warn,
            );
            let _ = ctrl_out_tx.try_send(ControlMsg::VirtualDisplayState(initial_vdd));
        }
    }

    let ctrl_writer = async move {
        while let Some(msg) = ctrl_out_rx.recv().await {
            write_framed_msg(&mut ctrl_tx, &msg).await?;
        }
        Ok::<(), anyhow::Error>(())
    };

    // 每秒向主控端上报被控侧 QUIC 下行视频真实丢包率与发送速率（Stream 0 轻量遥测，非阻塞 try_send 永不堵流）
    let telem_conn = conn.clone();
    let telem_tx = ctrl_out_tx.clone();
    let telem_mode = mode_atomic.clone();
    let telem_size = active_desktop_size.clone();
    let telem_host_name = local_hostname();
    let host_telemetry = async move {
        let initial = telem_conn.stats();
        let mut prev_sent = initial.path.sent_packets;
        let mut prev_lost = initial.path.lost_packets;
        let mut prev_tx_bytes = initial.udp_tx.bytes;
        let mut tick = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let secs = tick.elapsed().as_secs_f64().max(0.1);
            tick = Instant::now();
            let stats = telem_conn.stats();
            let delta_sent = stats.path.sent_packets.saturating_sub(prev_sent);
            let delta_lost = stats.path.lost_packets.saturating_sub(prev_lost);
            let delta_tx_bytes = stats.udp_tx.bytes.saturating_sub(prev_tx_bytes);
            prev_sent = stats.path.sent_packets;
            prev_lost = stats.path.lost_packets;
            prev_tx_bytes = stats.udp_tx.bytes;

            let loss_rate = if delta_sent > 0 {
                (delta_lost as f32 / delta_sent as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let bitrate_kbps = ((delta_tx_bytes as f64 * 8.0) / secs / 1000.0).round() as u32;
            let packed = telem_size.load(Ordering::Relaxed);
            let resolution = ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32);
            let color_mode = u8_to_color_mode(telem_mode.load(Ordering::Relaxed));
            let snap = SessionHudSnapshot {
                peer_name: telem_host_name.clone(),
                link_mode: LinkMode::P2pDirect,
                rtt_ms: (telem_conn.rtt().as_secs_f64() * 1000.0) as f32,
                loss_rate,
                fps: 0,
                bitrate_kbps,
                color_mode,
                resolution,
                local_nat: NatType::Unknown(String::new()),
                remote_nat: NatType::Unknown(String::new()),
                warnings: Vec::new(),
            };
            let _ = telem_tx.try_send(ControlMsg::HudTelemetry(snap));
        }
    };

    let ctrl_out_for_reader = ctrl_out_tx.clone();
    let control_reader = async move {
        let current_fallback = || -> (u32, u32) {
            let packed = active_size_for_ctrl.load(Ordering::Relaxed);
            ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
        };
        loop {
            match read_framed_msg_limited::<_, ControlMsg>(
                &mut ctrl_rx,
                crate::clipboard::CONTROL_MSG_MAX_BYTES,
            )
            .await?
            {
                ControlMsg::Ping { seq, client_ts_us } => {
                    let _ = ctrl_out_for_reader
                        .send(ControlMsg::Pong {
                            seq,
                            client_ts_us,
                            host_ts_us: now_us(),
                        })
                        .await;
                }
                ControlMsg::SetColorMode(new_mode) => {
                    tracing::info!("主控端切换画质模式 -> {:?}", new_mode);
                    mode_for_ctrl.store(color_mode_to_u8(new_mode), Ordering::Relaxed);
                    force_idr_ctrl.store(true, Ordering::Relaxed);
                }
                ControlMsg::SetStreamQuality { display_id, quality } if quality.is_supported() => {
                    if let Some(quality_tx) = display_id
                        .checked_sub(1)
                        .and_then(|index| quality_by_display.get(index as usize))
                    {
                        quality_tx.send_replace(quality);
                    }
                }
                ControlMsg::RequestKeyFrame => {
                    force_idr_ctrl.store(true, Ordering::Relaxed);
                }
                ControlMsg::QueryDisplayState => {
                    let fb = current_fallback();
                    let coord_ref = display_coord_for_ctrl.clone();
                    let snap = workers_for_ctrl
                        .spawn_blocking(move || coord_ref.display_snapshot(fb))
                        .await?;
                    let _ = ctrl_out_for_reader
                        .send(ControlMsg::DisplayState(snap))
                        .await;
                }
                ControlMsg::SetDisplayConfig {
                    width: req_w,
                    height: req_h,
                    scale_percent,
                    restore_on_disconnect,
                    drag_wireframe,
                } if trusted_session => {
                    tracing::info!(
                        "主控端请求显示配置: res={:?}x{:?}, scale={:?}%, restore_on_disconnect={:?}, drag_wireframe={:?}",
                        req_w,
                        req_h,
                        scale_percent,
                        restore_on_disconnect,
                        drag_wireframe
                    );
                    let fb = current_fallback();
                    let coord_ref = display_coord_for_ctrl.clone();
                    let need_idr = req_w.is_some() || req_h.is_some() || scale_percent.is_some();
                    #[cfg(windows)]
                    let (mut snap, auto_vdd_updates) = {
                        let cat_ref = display_catalog_for_ctrl.clone();
                        let priv_ref = privacy_ctrl_for_ctrl.clone();
                        let hdr_ref = primary_is_hdr_for_ctrl.clone();
                        let stop_ref = stop_for_ctrl.clone();
                        let allow_auto_vdd = client_supports_v14;
                        workers_for_ctrl
                            .spawn_blocking(move || {
                            if stop_ref.load(Ordering::Acquire) || coord_ref.is_closed() {
                                return (coord_ref.display_snapshot(fb), None);
                            }
                            if allow_auto_vdd {
                                if let Some((tw, th)) = req_w.zip(req_h) {
                                    let cur_modes = coord_ref.display_snapshot(fb).available_modes;
                                    let vdd_installing = coord_ref.is_installing();
                                    let vdd_ready =
                                        my_remote_media::win_vdd::query_driver_status().is_ready();
                                    if should_auto_enable_vdd_for_resolution(
                                        Some((tw, th)),
                                        &cur_modes,
                                        vdd_ready,
                                        vdd_installing,
                                    ) {
                                        tracing::info!(
                                            "远端当前显示器不支持 {tw}×{th} 且虚拟显示器驱动已就绪，自动切入「仅用虚拟屏」精确适配..."
                                        );
                                        let was_on_vdd = coord_ref.is_exclusive()
                                            || coord_ref.is_auto_fallback_active();
                                        let (enabled, deferred) =
                                            match coord_ref.enable_exclusive(Some((tw, th))) {
                                                Ok(outcome) => {
                                                    let is_deferred = outcome
                                                        == EnableExclusiveOutcome::DeferredForSecureDesktop;
                                                    if !is_deferred {
                                                        coord_ref.set_notice(Some(if was_on_vdd {
                                                            format!(
                                                                "已自动刷新虚拟屏预置并切换至 {tw}×{th}"
                                                            )
                                                        } else {
                                                            format!(
                                                                "当前显示器不支持 {tw}×{th}，已自动切换至虚拟屏并适配（断开自动恢复原显示器）"
                                                            )
                                                        }));
                                                    }
                                                    (true, is_deferred)
                                                }
                                                Err(e) => {
                                                    tracing::warn!(
                                                        "自动切入虚拟屏适配 {tw}×{th} 失败，回退至当前显示器: {e:#}"
                                                    );
                                                    (false, false)
                                                }
                                            };
                                        if enabled {
                                            if deferred {
                                                let mut disp_snap = coord_ref.display_snapshot(fb);
                                                disp_snap.last_notice = Some(format!(
                                                    "远端正处于锁屏界面，已暂存 {tw}×{th} 虚拟屏适配，解锁后自动生效"
                                                ));
                                                let vdd_snap = coord_ref.vdd_snapshot(
                                                    hdr_ref.load(Ordering::Relaxed),
                                                );
                                                return (disp_snap, Some((vdd_snap, Vec::new())));
                                            }
                                            if stop_ref.load(Ordering::Acquire)
                                                || coord_ref.is_closed()
                                            {
                                                return (coord_ref.display_snapshot(fb), None);
                                            }
                                            priv_ref.lock().unwrap().refresh_curtain_now();
                                            let mut disp_snap = coord_ref.apply_display_config(
                                                Some(tw),
                                                Some(th),
                                                scale_percent,
                                                restore_on_disconnect,
                                                drag_wireframe,
                                                fb,
                                            );
                                            for wait_ms in [220u64, 420u64] {
                                                if (disp_snap.current_width, disp_snap.current_height)
                                                    == (tw, th)
                                                    || stop_ref.load(Ordering::Acquire)
                                                    || coord_ref.is_closed()
                                                {
                                                    break;
                                                }
                                                std::thread::sleep(Duration::from_millis(wait_ms));
                                                if stop_ref.load(Ordering::Acquire)
                                                    || coord_ref.is_closed()
                                                {
                                                    break;
                                                }
                                                disp_snap = coord_ref.apply_display_config(
                                                    Some(tw),
                                                    Some(th),
                                                    scale_percent,
                                                    restore_on_disconnect,
                                                    drag_wireframe,
                                                    fb,
                                                );
                                            }
                                            disp_snap.last_notice = Some(
                                                if (disp_snap.current_width, disp_snap.current_height)
                                                    == (tw, th)
                                                {
                                                    if was_on_vdd {
                                                        format!(
                                                            "已自动切换虚拟屏分辨率至 {tw}×{th}"
                                                        )
                                                    } else {
                                                        format!(
                                                            "当前显示器不支持 {tw}×{th}，已自动切换至虚拟屏并适配 {tw}×{th}（断开自动恢复原显示器）"
                                                        )
                                                    }
                                                } else {
                                                    format!(
                                                        "当前显示器不支持 {tw}×{th}，已切换至虚拟屏并适配最接近模式 {}×{}",
                                                        disp_snap.current_width,
                                                        disp_snap.current_height
                                                    )
                                                },
                                            );
                                            let mon_list = monitors::refresh_catalog(&cat_ref);
                                            let vdd_snap = coord_ref
                                                .vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                                            return (disp_snap, Some((vdd_snap, mon_list)));
                                        }
                                    }
                                }
                            }
                            let disp_snap = coord_ref.apply_display_config(
                                req_w,
                                req_h,
                                scale_percent,
                                restore_on_disconnect,
                                drag_wireframe,
                                fb,
                            );
                            (disp_snap, None)
                        })
                        .await?
                    };
                    #[cfg(not(windows))]
                    let snap = workers_for_ctrl
                        .spawn_blocking(move || {
                            coord_ref.apply_display_config(
                                req_w,
                                req_h,
                                scale_percent,
                                restore_on_disconnect,
                                drag_wireframe,
                                fb,
                            )
                        })
                        .await?;
                    #[cfg(windows)]
                    let pushed_auto_vdd = if let Some((vdd_snap, mon_list)) = auto_vdd_updates {
                        let cur_warn = primary_capture_warning_for_ctrl.lock().unwrap().clone();
                        let vdd_snap = enrich_vdd_snapshot(vdd_snap, cur_warn);
                        if !mon_list.is_empty() {
                            let _ = ctrl_out_for_reader
                                .send(ControlMsg::MonitorList(mon_list))
                                .await;
                        }
                        let _ = ctrl_out_for_reader
                            .send(ControlMsg::VirtualDisplayState(vdd_snap))
                            .await;
                        true
                    } else {
                        false
                    };
                    #[cfg(windows)]
                    if !pushed_auto_vdd && client_supports_v14 {
                        if let Some((tw, th)) = req_w.zip(req_h) {
                            if (snap.current_width, snap.current_height) != (tw, th)
                                && snap
                                    .last_notice
                                    .as_deref()
                                    .is_some_and(|n| n.contains("不支持") || n.contains("最接近"))
                                && !display_coord_for_ctrl.is_exclusive()
                                && my_remote_media::win_vdd::query_driver_status().is_ready()
                            {
                                if let Some(ref mut notice) = snap.last_notice {
                                    notice.push_str(
                                        "（若需精确匹配该分辨率，请开启下方「仅用虚拟屏」）",
                                    );
                                }
                            }
                        }
                    }
                    if need_idr {
                        force_idr_ctrl.store(true, Ordering::Relaxed);
                        display_epoch_for_ctrl.fetch_add(1, Ordering::Relaxed);
                    }
                    let _ = ctrl_out_for_reader
                        .send(ControlMsg::DisplayState(snap))
                        .await;
                }
                ControlMsg::RestoreOriginalDisplay if trusted_session => {
                    tracing::info!("主控端请求一键恢复原始分辨率与 DPI 缩放");
                    let fb = current_fallback();
                    let coord_ref = display_coord_for_ctrl.clone();
                    #[cfg(windows)]
                    let (snap, restored_vdd_updates) = {
                        let cat_ref = display_catalog_for_ctrl.clone();
                        let priv_ref = privacy_ctrl_for_ctrl.clone();
                        let hdr_ref = primary_is_hdr_for_ctrl.clone();
                        let allow_vdd_restore = client_supports_v14;
                        workers_for_ctrl
                            .spawn_blocking(move || {
                                let exited_vdd = if allow_vdd_restore && coord_ref.is_exclusive() {
                                    if let Err(e) = coord_ref.disable_all(false) {
                                        tracing::warn!("恢复原始显示设置时退出独占虚拟屏异常: {e:#}");
                                    }
                                    priv_ref.lock().unwrap().refresh_curtain_now();
                                    true
                                } else {
                                    false
                                };
                                let disp_snap = coord_ref.restore_original_display(fb);
                                let updates = if exited_vdd {
                                    let mon_list = monitors::refresh_catalog(&cat_ref);
                                    let vdd_snap =
                                        coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                                    Some((vdd_snap, mon_list))
                                } else {
                                    None
                                };
                                (disp_snap, updates)
                            })
                            .await?
                    };
                    #[cfg(not(windows))]
                    let snap = workers_for_ctrl
                        .spawn_blocking(move || coord_ref.restore_original_display(fb))
                        .await?;
                    force_idr_ctrl.store(true, Ordering::Relaxed);
                    display_epoch_for_ctrl.fetch_add(1, Ordering::Relaxed);
                    #[cfg(windows)]
                    if let Some((vdd_snap, mon_list)) = restored_vdd_updates {
                        let cur_warn = primary_capture_warning_for_ctrl.lock().unwrap().clone();
                        let vdd_snap = enrich_vdd_snapshot(vdd_snap, cur_warn);
                        if !mon_list.is_empty() {
                            let _ = ctrl_out_for_reader
                                .send(ControlMsg::MonitorList(mon_list))
                                .await;
                        }
                        let _ = ctrl_out_for_reader
                            .send(ControlMsg::VirtualDisplayState(vdd_snap))
                            .await;
                    }
                    let _ = ctrl_out_for_reader
                        .send(ControlMsg::DisplayState(snap))
                        .await;
                }
                ControlMsg::ClipboardText(text) => {
                    if let Some(sync) = &clip_for_ctrl {
                        sync.apply_remote_text(text);
                    }
                }
                ControlMsg::SendSecureAttentionSequence if trusted_session => {
                    tracing::info!("主控端请求发送 Windows Ctrl+Alt+Del (SAS)");
                    #[cfg(windows)]
                    {
                        let _ = tokio::task::spawn_blocking(|| {
                            if let Err(e) = my_remote_input::win32::send_secure_attention_sequence()
                            {
                                tracing::warn!(
                                    "发送 Ctrl+Alt+Del (SAS) 失败（需在 Windows 系统服务模式下运行）: {e:#}"
                                );
                            }
                        })
                        .await;
                    }
                }
                ControlMsg::QueryPrivacyState if trusted_session => {
                    let snap = privacy_ctrl_for_ctrl.lock().unwrap().snapshot();
                    let _ = ctrl_out_for_reader
                        .send(ControlMsg::PrivacyState(snap))
                        .await;
                }
                ControlMsg::SetPrivacyConfig {
                    privacy_curtain,
                    auto_lock_on_disconnect,
                } if trusted_session => {
                    tracing::info!(
                        "主控端更新隐私安全策略: privacy_curtain={:?}, auto_lock_on_disconnect={:?}",
                        privacy_curtain,
                        auto_lock_on_disconnect
                    );
                    let p_ref = privacy_ctrl_for_ctrl.clone();
                    let snap = tokio::task::spawn_blocking(move || {
                        let s = p_ref
                            .lock()
                            .unwrap()
                            .apply_config(privacy_curtain, auto_lock_on_disconnect);
                        crate::config::AppConfig::persist_host_privacy_prefs(
                            privacy_curtain.filter(|_| s.supports_privacy_curtain).map(|_| s.privacy_curtain_enabled),
                            auto_lock_on_disconnect.filter(|_| s.supports_auto_lock).map(|_| s.auto_lock_on_disconnect),
                        );
                        s
                    })
                    .await?;
                    let _ = ctrl_out_for_reader
                        .send(ControlMsg::PrivacyState(snap))
                        .await;
                }
                ControlMsg::EndSessionAndLockNow if trusted_session => {
                    tracing::info!("主控端请求立即锁屏并结束本次远控会话");
                    privacy_ctrl_for_ctrl
                        .lock()
                        .unwrap()
                        .arm_immediate_lock_on_exit();
                    return Ok(());
                }
                ControlMsg::QueryVirtualDisplayState if client_supports_v14 => {
                    let cur_warn = primary_capture_warning_for_ctrl.lock().unwrap().clone();
                    let snap = enrich_vdd_snapshot(
                        display_coord_for_ctrl
                            .vdd_snapshot(primary_is_hdr_for_ctrl.load(Ordering::Relaxed)),
                        cur_warn,
                    );
                    let _ = ctrl_out_for_reader
                        .send(ControlMsg::VirtualDisplayState(snap))
                        .await;
                }
                ControlMsg::VirtualDisplayCommand(action) if client_supports_v14 => {
                    tracing::info!("主控端请求虚拟显示器操作: {:?}", action);
                    match action {
                        VirtualDisplayAction::InstallDriver => {
                            let (already_busy, is_repair) = {
                                let cur = display_coord_for_ctrl
                                    .vdd_snapshot(primary_is_hdr_for_ctrl.load(Ordering::Relaxed));
                                if cur.driver_installing {
                                    (true, cur.driver_ready)
                                } else {
                                    let msg = if cur.driver_ready {
                                        "正在释放虚拟屏并写入 2K/4K 预置、绑定物理显卡后重载驱动..."
                                    } else {
                                        "正在远端下载验签并安装虚拟显示器驱动..."
                                    };
                                    display_coord_for_ctrl.set_installing(true, Some(msg.to_string()));
                                    (false, cur.driver_ready)
                                }
                            };
                            if !already_busy {
                                let busy_snap = display_coord_for_ctrl
                                    .vdd_snapshot(primary_is_hdr_for_ctrl.load(Ordering::Relaxed));
                                let _ = ctrl_out_for_reader
                                    .send(ControlMsg::VirtualDisplayState(busy_snap))
                                    .await;

                                let coord_ref = display_coord_for_ctrl.clone();
                                let cat_ref = display_catalog_for_ctrl.clone();
                                let priv_ref = privacy_ctrl_for_ctrl.clone();
                                let tx_ref = ctrl_out_for_reader.clone();
                                let hdr_ref = primary_is_hdr_for_ctrl.clone();
                                let warn_ref = primary_capture_warning_for_ctrl.clone();
                                let size_ref = active_size_for_ctrl.clone();
                                let idr_ref = force_idr_ctrl.clone();
                                let epoch_ref = display_epoch_for_ctrl.clone();
                                let stop_ref = stop_for_ctrl.clone();
                                tokio::spawn(async move {
                                    // 1. 单一拥有者同步释放全部会话虚拟屏句柄并切入 ReloadingDriver 状态，
                                    //    无需任何全局 AtomicUsize 或轮询等待！
                                    let coord_release = coord_ref.clone();
                                    let (was_exclusive, remembered_preferred) =
                                        tokio::task::spawn_blocking(move || {
                                            coord_release.begin_driver_reload()
                                        })
                                        .await
                                        .unwrap_or((false, None));

                                    let res = crate::vdd_installer::install_driver_with_preferred(
                                        remembered_preferred,
                                    )
                                    .await;
                                    coord_ref.finish_driver_reload();

                                    if stop_ref.load(Ordering::Acquire)
                                        || tx_ref.is_closed()
                                        || coord_ref.is_closed()
                                    {
                                        coord_ref.set_installing(false, None);
                                        return;
                                    }
                                    match res {
                                        Ok(minor) => {
                                            let packed = size_ref.load(Ordering::Relaxed);
                                            let fb = (
                                                (packed >> 32) as u32,
                                                (packed & 0xFFFF_FFFF) as u32,
                                            );
                                            let coord_post = coord_ref.clone();
                                            let stop_post = stop_ref.clone();
                                            let post_res = tokio::task::spawn_blocking(move || {
                                                let mut reenable_err: Option<String> = None;
                                                let mut reenabled_exclusive = false;
                                                if stop_post.load(Ordering::Acquire)
                                                    || coord_post.is_closed()
                                                {
                                                    return None;
                                                }
                                                let _ = coord_post.reconcile_live_state();
                                                if was_exclusive {
                                                    match coord_post
                                                        .enable_exclusive(remembered_preferred)
                                                    {
                                                        Ok(_) => {
                                                            reenabled_exclusive = true;
                                                        }
                                                        Err(e) => {
                                                            tracing::warn!(
                                                                "驱动重载后自动恢复独占虚拟屏失败: {e:#}"
                                                            );
                                                            reenable_err = Some(format!("{e:#}"));
                                                        }
                                                    }
                                                }
                                                #[cfg(windows)]
                                                {
                                                    let deadline = Instant::now()
                                                        + Duration::from_millis(3200);
                                                    while Instant::now() < deadline
                                                        && !stop_post.load(Ordering::Acquire)
                                                        && !my_remote_media::dxgi::has_real_attached_primary_output()
                                                    {
                                                        std::thread::sleep(Duration::from_millis(
                                                            120,
                                                        ));
                                                    }
                                                }
                                                if stop_post.load(Ordering::Acquire) {
                                                    return None;
                                                }
                                                std::thread::sleep(Duration::from_millis(220));
                                                if stop_post.load(Ordering::Acquire) {
                                                    return None;
                                                }
                                                priv_ref.lock().unwrap().refresh_curtain_now();
                                                let mut disp_snap = if reenabled_exclusive {
                                                    if let Some((rw, rh)) = remembered_preferred {
                                                        let first = coord_post.apply_display_config(
                                                            Some(rw),
                                                            Some(rh),
                                                            None,
                                                            None,
                                                            None,
                                                            fb,
                                                        );
                                                        if (first.current_width, first.current_height)
                                                            != (rw, rh)
                                                        {
                                                            std::thread::sleep(
                                                                Duration::from_millis(220),
                                                            );
                                                            coord_post.apply_display_config(
                                                                Some(rw),
                                                                Some(rh),
                                                                None,
                                                                None,
                                                                None,
                                                                fb,
                                                            )
                                                        } else {
                                                            first
                                                        }
                                                    } else {
                                                        coord_post.display_snapshot(fb)
                                                    }
                                                } else {
                                                    coord_post.display_snapshot(fb)
                                                };
                                                let mon_list = monitors::refresh_catalog(&cat_ref);
                                                if disp_snap.available_modes.is_empty() {
                                                    disp_snap = coord_post.display_snapshot(fb);
                                                }
                                                Some((disp_snap, mon_list, reenable_err))
                                            })
                                            .await;
                                            let Some((disp_snap, mon_list, reenable_err)) =
                                                post_res.ok().flatten()
                                            else {
                                                coord_ref.set_installing(false, None);
                                                return;
                                            };
                                            if stop_ref.load(Ordering::Acquire)
                                                || tx_ref.is_closed()
                                            {
                                                coord_ref.set_installing(false, None);
                                                return;
                                            }
                                            idr_ref.store(true, Ordering::Relaxed);
                                            epoch_ref.fetch_add(1, Ordering::Relaxed);
                                            let cur_warn = warn_ref.lock().unwrap().clone();
                                            let msg = if let Some(err_txt) = reenable_err {
                                                format!(
                                                    "虚拟屏驱动已重载完成 (v0.{minor})，但自动恢复独占虚拟屏失败: {err_txt}"
                                                )
                                            } else if is_repair {
                                                format!(
                                                    "虚拟屏驱动已重载完成 (v0.{minor})，2K/4K 预置与物理显卡绑定已生效"
                                                )
                                            } else {
                                                format!(
                                                    "虚拟显示器驱动已就绪 (v0.{minor})，现在可直接启用虚拟屏"
                                                )
                                            };
                                            coord_ref.set_installing(false, Some(msg));
                                            let done_snap = enrich_vdd_snapshot(
                                                coord_ref
                                                    .vdd_snapshot(hdr_ref.load(Ordering::Relaxed)),
                                                cur_warn,
                                            );
                                            if !mon_list.is_empty() {
                                                let _ = tx_ref
                                                    .send(ControlMsg::MonitorList(mon_list))
                                                    .await;
                                            }
                                            let _ = tx_ref
                                                .send(ControlMsg::DisplayState(disp_snap))
                                                .await;
                                            let _ = tx_ref
                                                .send(ControlMsg::VirtualDisplayState(done_snap))
                                                .await;
                                        }
                                        Err(e) => {
                                            let prefix = if is_repair {
                                                "修复/重载虚拟显示器驱动失败"
                                            } else {
                                                "安装虚拟显示器驱动失败"
                                            };
                                            coord_ref.set_installing(
                                                false,
                                                Some(format!("{prefix}: {e:#}")),
                                            );
                                            let done_snap = coord_ref
                                                .vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                                            let _ = tx_ref
                                                .send(ControlMsg::VirtualDisplayState(done_snap))
                                                .await;
                                        }
                                    }
                                });
                            }
                        }
                        VirtualDisplayAction::EnableExclusive {
                            width: req_w,
                            height: req_h,
                        } => {
                            let coord_ref = display_coord_for_ctrl.clone();
                            let cat_ref = display_catalog_for_ctrl.clone();
                            let priv_ref = privacy_ctrl_for_ctrl.clone();
                            let hdr_ref = primary_is_hdr_for_ctrl.clone();
                            let stop_ref = stop_for_ctrl.clone();
                            let fb = current_fallback();
                            let req_size = req_w.zip(req_h);
                            let (mut vdd_snap, disp_snap, mon_list, deferred) = workers_for_ctrl
                                .spawn_blocking(move || {
                                    if stop_ref.load(Ordering::Acquire) || coord_ref.is_closed() {
                                        return (
                                            coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed)),
                                            coord_ref.display_snapshot(fb),
                                            Vec::new(),
                                            false,
                                        );
                                    }
                                    let was_on_vdd = coord_ref.is_exclusive()
                                        || coord_ref.is_auto_fallback_active();
                                    let (ok, deferred) = match coord_ref.enable_exclusive(req_size)
                                    {
                                        Ok(outcome) => (
                                            true,
                                            outcome
                                                == EnableExclusiveOutcome::DeferredForSecureDesktop,
                                        ),
                                        Err(e) => {
                                            tracing::warn!("启用独占虚拟屏失败: {e:#}");
                                            (false, false)
                                        }
                                    };
                                    if deferred {
                                        let disp_snap = coord_ref.display_snapshot(fb);
                                        let vdd_snap = coord_ref
                                            .vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                                        return (vdd_snap, disp_snap, Vec::new(), true);
                                    }
                                    if stop_ref.load(Ordering::Acquire) || coord_ref.is_closed() {
                                        return (
                                            coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed)),
                                            coord_ref.display_snapshot(fb),
                                            Vec::new(),
                                            false,
                                        );
                                    }
                                    priv_ref.lock().unwrap().refresh_curtain_now();
                                    let mut disp_snap = if ok {
                                        if let Some((tw, th)) = req_size {
                                            let mut snap = coord_ref.apply_display_config(
                                                Some(tw),
                                                Some(th),
                                                None,
                                                None,
                                                None,
                                                fb,
                                            );
                                            for wait_ms in [220u64, 420u64] {
                                                if (snap.current_width, snap.current_height)
                                                    == (tw, th)
                                                    || stop_ref.load(Ordering::Acquire)
                                                    || coord_ref.is_closed()
                                                {
                                                    break;
                                                }
                                                std::thread::sleep(Duration::from_millis(wait_ms));
                                                if stop_ref.load(Ordering::Acquire)
                                                    || coord_ref.is_closed()
                                                {
                                                    break;
                                                }
                                                snap = coord_ref.apply_display_config(
                                                    Some(tw),
                                                    Some(th),
                                                    None,
                                                    None,
                                                    None,
                                                    fb,
                                                );
                                            }
                                            if (snap.current_width, snap.current_height) == (tw, th)
                                            {
                                                snap.last_notice = Some(if was_on_vdd {
                                                    format!("已将虚拟屏分辨率切换至 {tw}×{th}")
                                                } else {
                                                    format!(
                                                        "已自动切换至虚拟屏并适配 {tw}×{th}（断开自动恢复原显示器）"
                                                    )
                                                });
                                            }
                                            snap
                                        } else {
                                            coord_ref.display_snapshot(fb)
                                        }
                                    } else {
                                        coord_ref.display_snapshot(fb)
                                    };
                                    if disp_snap.available_modes.is_empty() {
                                        disp_snap = coord_ref.display_snapshot(fb);
                                    }
                                    let mon_list = monitors::refresh_catalog(&cat_ref);
                                    let vdd_snap =
                                        coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                                    (vdd_snap, disp_snap, mon_list, false)
                                })
                                .await?;
                            if !deferred
                                && disp_snap.available_modes.len() <= 1
                                && req_size.is_some_and(|(w, h)| {
                                    w != disp_snap.current_width || h != disp_snap.current_height
                                })
                            {
                                vdd_snap.last_notice = Some(
                                    "当前虚拟屏仅暴露单一分辨率，请点击「修复/重载驱动」写入 2K/4K 预置并绑定物理显卡"
                                        .to_string(),
                                );
                            }
                            let cur_warn = primary_capture_warning_for_ctrl.lock().unwrap().clone();
                            let vdd_snap = enrich_vdd_snapshot(vdd_snap, cur_warn);
                            if !deferred {
                                force_idr_ctrl.store(true, Ordering::Relaxed);
                                display_epoch_for_ctrl.fetch_add(1, Ordering::Relaxed);
                            }
                            if !mon_list.is_empty() {
                                let _ = ctrl_out_for_reader
                                    .send(ControlMsg::MonitorList(mon_list))
                                    .await;
                            }
                            let _ = ctrl_out_for_reader
                                .send(ControlMsg::DisplayState(disp_snap))
                                .await;
                            let _ = ctrl_out_for_reader
                                .send(ControlMsg::VirtualDisplayState(vdd_snap))
                                .await;
                        }
                        VirtualDisplayAction::AddExtendedDisplay
                        | VirtualDisplayAction::AddExtendedDisplayWithSize { .. } => {
                            let req_size = match action {
                                VirtualDisplayAction::AddExtendedDisplayWithSize {
                                    width: Some(w),
                                    height: Some(h),
                                } if w >= 800 && h >= 600 => Some((w, h)),
                                _ => {
                                    let fb = current_fallback();
                                    (fb.0 >= 1920 && fb.1 >= 1080).then_some(fb)
                                }
                            };
                            let coord_ref = display_coord_for_ctrl.clone();
                            let cat_ref = display_catalog_for_ctrl.clone();
                            let priv_ref = privacy_ctrl_for_ctrl.clone();
                            let hdr_ref = primary_is_hdr_for_ctrl.clone();
                            let fb = current_fallback();
                            let (vdd_snap, disp_snap, mon_list) = workers_for_ctrl
                                .spawn_blocking(move || {
                                    if let Err(e) = coord_ref.add_extended(req_size) {
                                        tracing::warn!("新增虚拟扩展副屏失败: {e:#}");
                                    }
                                    priv_ref.lock().unwrap().refresh_curtain_now();
                                    let mon_list = monitors::refresh_catalog(&cat_ref);
                                    let disp_snap = coord_ref.display_snapshot(fb);
                                    let vdd_snap =
                                        coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                                    (vdd_snap, disp_snap, mon_list)
                                })
                                .await?;
                            let _ = ctrl_out_for_reader
                                .send(ControlMsg::MonitorList(mon_list))
                                .await;
                            let _ = ctrl_out_for_reader
                                .send(ControlMsg::DisplayState(disp_snap))
                                .await;
                            let _ = ctrl_out_for_reader
                                .send(ControlMsg::VirtualDisplayState(vdd_snap))
                                .await;
                        }
                        VirtualDisplayAction::RemoveLastExtendedDisplay => {
                            let coord_ref = display_coord_for_ctrl.clone();
                            let cat_ref = display_catalog_for_ctrl.clone();
                            let priv_ref = privacy_ctrl_for_ctrl.clone();
                            let hdr_ref = primary_is_hdr_for_ctrl.clone();
                            let fb = current_fallback();
                            let (vdd_snap, disp_snap, mon_list) = workers_for_ctrl
                                .spawn_blocking(move || {
                                    let _ = coord_ref.remove_last_extended();
                                    priv_ref.lock().unwrap().refresh_curtain_now();
                                    let mon_list = monitors::refresh_catalog(&cat_ref);
                                    let disp_snap = coord_ref.display_snapshot(fb);
                                    let vdd_snap =
                                        coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                                    (vdd_snap, disp_snap, mon_list)
                                })
                                .await?;
                            let _ = ctrl_out_for_reader
                                .send(ControlMsg::MonitorList(mon_list))
                                .await;
                            let _ = ctrl_out_for_reader
                                .send(ControlMsg::DisplayState(disp_snap))
                                .await;
                            let _ = ctrl_out_for_reader
                                .send(ControlMsg::VirtualDisplayState(vdd_snap))
                                .await;
                        }
                        VirtualDisplayAction::DisableAll => {
                            let coord_ref = display_coord_for_ctrl.clone();
                            let cat_ref = display_catalog_for_ctrl.clone();
                            let priv_ref = privacy_ctrl_for_ctrl.clone();
                            let hdr_ref = primary_is_hdr_for_ctrl.clone();
                            let fb = current_fallback();
                            let (vdd_snap, disp_snap, mon_list) = workers_for_ctrl
                                .spawn_blocking(move || {
                                    let _ = coord_ref.disable_all(false);
                                    priv_ref.lock().unwrap().refresh_curtain_now();
                                    let mon_list = monitors::refresh_catalog(&cat_ref);
                                    let disp_snap = coord_ref.display_snapshot(fb);
                                    let vdd_snap =
                                        coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                                    (vdd_snap, disp_snap, mon_list)
                                })
                                .await?;
                            force_idr_ctrl.store(true, Ordering::Relaxed);
                            display_epoch_for_ctrl.fetch_add(1, Ordering::Relaxed);
                            let _ = ctrl_out_for_reader
                                .send(ControlMsg::MonitorList(mon_list))
                                .await;
                            let _ = ctrl_out_for_reader
                                .send(ControlMsg::DisplayState(disp_snap))
                                .await;
                            let _ = ctrl_out_for_reader
                                .send(ControlMsg::VirtualDisplayState(vdd_snap))
                                .await;
                        }
                    }
                }
                ControlMsg::SetMonitorResolution {
                    display_id,
                    width: req_w,
                    height: req_h,
                } if trusted_session && display_id >= 2 => {
                    tracing::info!(
                        "主控端请求切换副屏 {} 分辨率 -> {}×{}",
                        display_id,
                        req_w,
                        req_h
                    );
                    let cat_ref = display_catalog_for_ctrl.clone();
                    let coord_ref = display_coord_for_ctrl.clone();
                    let hdr_ref = primary_is_hdr_for_ctrl.clone();
                    let (mon_list_res, vdd_snap) = workers_for_ctrl
                        .spawn_blocking(move || {
                            let res =
                                monitors::set_monitor_resolution(&cat_ref, display_id, req_w, req_h);
                            let notice = match &res {
                                Ok(list) => list
                                    .iter()
                                    .find(|m| m.id == display_id)
                                    .map(|m| format!("屏幕 {display_id} 已切换为 {}×{}", m.width, m.height)),
                                Err(e) => Some(format!("切换屏幕 {display_id} 分辨率失败: {e:#}")),
                            };
                            if notice.is_some() {
                                coord_ref.set_notice(notice);
                            }
                            let vdd_snap = coord_ref.vdd_snapshot(hdr_ref.load(Ordering::Relaxed));
                            (res, vdd_snap)
                        })
                        .await?;
                    if let Ok(mon_list) = mon_list_res {
                        let _ = ctrl_out_for_reader
                            .send(ControlMsg::MonitorList(mon_list))
                            .await;
                    }
                    if client_supports_v14 {
                        let _ = ctrl_out_for_reader
                            .send(ControlMsg::VirtualDisplayState(vdd_snap))
                            .await;
                    }
                }
                _ => {}
            }
        }
    };

    // 实时光标形态与隐私遮罩状态监听任务：独立专用 OS 线程（绝不使用 Tokio 阻塞池线程，
    // 防止 CursorMonitor 调用 SetThreadDesktop + GDI 后污染 Tokio 线程池桌面绑定导致分辨率切换失败！）
    let (cursor_done_tx, cursor_watcher) = tokio::sync::oneshot::channel::<Result<()>>();
    let cursor_thread = std::thread::Builder::new()
        .name("lucidesk-cursor-watcher".to_string())
        .spawn(move || {
            let run = (|| -> Result<()> {
                let mut monitor = CursorMonitor::new();
                let mut seen_display_epoch = display_epoch_for_cursor.load(Ordering::Relaxed);
                let mut suppressing_baked_cursor = false;
                let mut last_priv_active = privacy_ctrl_for_watcher
                    .lock()
                    .unwrap()
                    .snapshot()
                    .privacy_curtain_active;
                let mut last_hdr_flag = primary_is_hdr_for_watcher.load(Ordering::Relaxed);
                let mut last_auto_vdd_flag = auto_vdd_for_watcher.load(Ordering::Relaxed);
                let mut last_capture_warn =
                    primary_capture_warning_for_watcher.lock().unwrap().clone();
                #[cfg(windows)]
                let mut deferred_default_since: Option<Instant> = None;
                let mut tick_count = 0u32;
                while !stop_for_cursor.load(Ordering::Relaxed) && !ctrl_out_tx.is_closed() {
                    if local_abort_for_watcher.load(Ordering::Relaxed) {
                        privacy_ctrl_for_watcher
                            .lock()
                            .unwrap()
                            .arm_immediate_lock_on_exit();
                        anyhow::bail!("被控端现场人员已通过本地快捷键结束远控并锁屏");
                    }
                    let cur_epoch = display_epoch_for_cursor.load(Ordering::Relaxed);
                    if cur_epoch != seen_display_epoch {
                        seen_display_epoch = cur_epoch;
                        monitor.invalidate_for_display_change();
                    }
                    let baked_now = is_current_cursor_baked(&baked_cursors_for_watcher);
                    if baked_now {
                        if !suppressing_baked_cursor {
                            suppressing_baked_cursor = true;
                            if ctrl_out_tx
                                .blocking_send(ControlMsg::CursorShape(
                                    my_remote_proto::CursorShapeUpdate::Hidden,
                                ))
                                .is_err()
                            {
                                break;
                            }
                        }
                    } else {
                        if suppressing_baked_cursor {
                            suppressing_baked_cursor = false;
                            monitor.invalidate_for_display_change();
                        }
                        if let Some(update) = monitor.poll_change() {
                            if ctrl_out_tx
                                .blocking_send(ControlMsg::CursorShape(update))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    tick_count = tick_count.wrapping_add(1);
                    if client_supports_v11 && tick_count % 15 == 0 {
                        let priv_snap = privacy_ctrl_for_watcher.lock().unwrap().snapshot();
                        if priv_snap.privacy_curtain_active != last_priv_active {
                            last_priv_active = priv_snap.privacy_curtain_active;
                            let _ = ctrl_out_tx.blocking_send(ControlMsg::PrivacyState(priv_snap));
                        }
                    }
                    #[cfg(windows)]
                    if client_supports_v14 && tick_count % 10 == 0 {
                        let has_deferred = display_coord_for_watcher.has_deferred_exclusive();
                        if has_deferred {
                            // 仅在普通 Default 桌面已稳定 >= 2.5 秒且已向主控端输出真实桌面画面后再执行
                            // 锁屏期暂存的分辨率升级，并在纯净 Default 桌面的 Tokio 阻塞线程中异步执行，
                            // 绝不阻塞解锁过程，也绝不在光标线程上调用 SetDisplayConfig / ChangeDisplaySettingsExW！
                            let ready_on_default =
                                my_remote_media::win_desktop::query_input_desktop_state()
                                    == Some(false)
                                    && default_frame_ready_for_watcher.load(Ordering::Acquire);
                            if ready_on_default {
                                let since = *deferred_default_since.get_or_insert_with(Instant::now);
                                if since.elapsed() >= Duration::from_millis(2500) {
                                    deferred_default_since = None;
                                    if let Some(req_size) =
                                        display_coord_for_watcher.take_deferred_exclusive()
                                    {
                                        let coord_bg = display_coord_for_watcher.clone();
                                        let priv_bg = privacy_ctrl_for_watcher.clone();
                                        let cat_bg = display_catalog_for_watcher.clone();
                                        let warn_bg = primary_capture_warning_for_watcher.clone();
                                        let hdr_bg = primary_is_hdr_for_watcher.clone();
                                        let size_bg = active_size_for_watcher.clone();
                                        let idr_bg = force_idr_for_watcher.clone();
                                        let epoch_bg = display_epoch_for_cursor.clone();
                                        let stop_bg = stop_for_cursor.clone();
                                        let out_bg = ctrl_out_tx.clone();
                                        let _enter = rt_handle_for_watcher.enter();
                                        workers_for_watcher.spawn_blocking(move || {
                                            if stop_bg.load(Ordering::Acquire)
                                                || coord_bg.is_closed()
                                            {
                                                return;
                                            }
                                            let cur_hdr = hdr_bg.load(Ordering::Relaxed);
                                            tracing::info!(
                                                "远端已稳定进入普通桌面，开始自动执行锁屏期间暂存的虚拟屏分辨率适配 (preferred={:?})",
                                                req_size
                                            );
                                            let (ok, still_deferred) =
                                                match coord_bg.enable_exclusive(req_size) {
                                                    Ok(outcome) => (
                                                        true,
                                                        outcome
                                                            == EnableExclusiveOutcome::DeferredForSecureDesktop,
                                                    ),
                                                    Err(e) => {
                                                        tracing::warn!(
                                                            "解锁后自动执行暂存虚拟屏适配失败: {e:#}"
                                                        );
                                                        (false, false)
                                                    }
                                                };
                                            if !ok
                                                || still_deferred
                                                || stop_bg.load(Ordering::Acquire)
                                                || coord_bg.is_closed()
                                            {
                                                return;
                                            }
                                            priv_bg.lock().unwrap().refresh_curtain_now();
                                            let packed = size_bg.load(Ordering::Relaxed);
                                            let fb = (
                                                (packed >> 32) as u32,
                                                (packed & 0xFFFF_FFFF) as u32,
                                            );
                                            let mut disp_snap = if let Some((tw, th)) = req_size {
                                                let mut snap = coord_bg.apply_display_config(
                                                    Some(tw),
                                                    Some(th),
                                                    None,
                                                    None,
                                                    None,
                                                    fb,
                                                );
                                                for wait_ms in [220u64, 420u64] {
                                                    if (snap.current_width, snap.current_height)
                                                        == (tw, th)
                                                        || stop_bg.load(Ordering::Acquire)
                                                    {
                                                        break;
                                                    }
                                                    std::thread::sleep(Duration::from_millis(wait_ms));
                                                    snap = coord_bg.apply_display_config(
                                                        Some(tw),
                                                        Some(th),
                                                        None,
                                                        None,
                                                        None,
                                                        fb,
                                                    );
                                                }
                                                if (snap.current_width, snap.current_height)
                                                    == (tw, th)
                                                {
                                                    snap.last_notice = Some(format!(
                                                        "已自动将虚拟屏分辨率适配至 {tw}×{th}"
                                                    ));
                                                }
                                                snap
                                            } else {
                                                coord_bg.display_snapshot(fb)
                                            };
                                            if disp_snap.available_modes.is_empty() {
                                                disp_snap = coord_bg.display_snapshot(fb);
                                            }
                                            idr_bg.store(true, Ordering::Relaxed);
                                            epoch_bg.fetch_add(1, Ordering::Relaxed);
                                            let mon_list = monitors::refresh_catalog(&cat_bg);
                                            let cur_warn = warn_bg.lock().unwrap().clone();
                                            let vdd_snap = enrich_vdd_snapshot(
                                                coord_bg.vdd_snapshot(cur_hdr),
                                                cur_warn,
                                            );
                                            if !mon_list.is_empty() {
                                                let _ = out_bg
                                                    .blocking_send(ControlMsg::MonitorList(mon_list));
                                            }
                                            let _ =
                                                out_bg.blocking_send(ControlMsg::DisplayState(disp_snap));
                                            let _ = out_bg.blocking_send(
                                                ControlMsg::VirtualDisplayState(vdd_snap),
                                            );
                                        });
                                    }
                                }
                            } else {
                                deferred_default_since = None;
                            }
                        } else {
                            deferred_default_since = None;
                        }
                    }
                    if client_supports_v14 && (tick_count % 15 == 0 || tick_count % 50 == 0) {
                        let vdd_reconciled = if tick_count % 50 == 0 {
                            display_coord_for_watcher.reconcile_live_state()
                        } else {
                            false
                        };
                        let cur_hdr = primary_is_hdr_for_watcher.load(Ordering::Relaxed);
                        let cur_auto_vdd = display_coord_for_watcher.is_auto_fallback_active()
                            || auto_vdd_for_watcher.load(Ordering::Relaxed);
                        let cur_warn = primary_capture_warning_for_watcher.lock().unwrap().clone();
                        if vdd_reconciled
                            || cur_hdr != last_hdr_flag
                            || cur_auto_vdd != last_auto_vdd_flag
                            || cur_warn != last_capture_warn
                        {
                            let auto_vdd_changed = cur_auto_vdd != last_auto_vdd_flag;
                            last_hdr_flag = cur_hdr;
                            last_auto_vdd_flag = cur_auto_vdd;
                            last_capture_warn = cur_warn.clone();
                            let vdd_snap = enrich_vdd_snapshot(
                                display_coord_for_watcher.vdd_snapshot(cur_hdr),
                                cur_warn,
                            );
                            let _ = ctrl_out_tx
                                .blocking_send(ControlMsg::VirtualDisplayState(vdd_snap));
                            if auto_vdd_changed || vdd_reconciled {
                                privacy_ctrl_for_watcher
                                    .lock()
                                    .unwrap()
                                    .refresh_curtain_now();
                                let packed = active_size_for_watcher.load(Ordering::Relaxed);
                                let fb = ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32);
                                let disp_snap = display_coord_for_watcher.display_snapshot(fb);
                                let _ =
                                    ctrl_out_tx.blocking_send(ControlMsg::DisplayState(disp_snap));
                                let mon_list =
                                    monitors::refresh_catalog(&display_catalog_for_watcher);
                                let _ =
                                    ctrl_out_tx.blocking_send(ControlMsg::MonitorList(mon_list));
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(())
            })();
            let _ = cursor_done_tx.send(run);
        });

    let input = async {
        let mut stream = conn.accept_uni().await?;
        let (ev_tx, ev_rx) = mpsc::channel::<InputEvent>(256);

        let reader = tokio::spawn(async move {
            loop {
                let ev = read_framed_msg_limited::<_, InputEvent>(&mut stream, 128).await?;
                if ev_tx.send(ev).await.is_err() {
                    break;
                }
            }
            Ok::<(), anyhow::Error>(())
        });

        // 将平台注入器固定在独立 OS 线程运行（绝不使用 Tokio 阻塞池线程，防止 SetThreadDesktop 污染 Tokio 线程池；
        // Windows 若发生 SetThreadDesktop ERROR_BUSY 则原地重建纯净 OS 输入线程，确保解锁后键鼠永不失效）
        let init_size = (width, height);
        let (inj_done_tx, injector_task) = tokio::sync::oneshot::channel::<Result<()>>();
        let _ = std::thread::Builder::new()
            .name("lucidesk-win-input".to_string())
            .spawn(move || {
                #[cfg(windows)]
                let run = {
                    let mut cur_ev_rx = ev_rx;
                    let mut cur_size = init_size;
                    let mut pending_retry: Option<InputEvent> = None;
                    loop {
                        let stop_c = stop_for_input.clone();
                        let last_in_c = last_input_for_in.clone();
                        let left_c = left_down_for_in.clone();
                        let size_c = active_size_for_in.clone();
                        let inputs_c = inputs_for_input.clone();
                        let mut rx_moved = cur_ev_rx;
                        let mut retry_moved = pending_retry.take();
                        let handle = std::thread::Builder::new()
                            .name("lucidesk-win-input-worker".to_string())
                            .spawn(move || {
                                let mut injector = WindowsInjector::new(keymap, cur_size);
                                let mut synced_size = cur_size;
                                let mut last_warn: Option<Instant> = None;
                                let mut buffered_non_move: Option<InputEvent> = retry_moved.take();
                                let mut pointer_display = None;
                                let mut pointer_ready = true;
                                while let Some(first_ev) = match buffered_non_move.take() {
                                    Some(ev) => Some(ev),
                                    None => rx_moved.blocking_recv(),
                                } {
                                    if stop_c.load(Ordering::Relaxed) {
                                        break;
                                    }
                                    let mut ev = first_ev;
                                    if ev.is_absolute_move() {
                                        while let Ok(next) = rx_moved.try_recv() {
                                            if next.is_absolute_move() {
                                                ev = next;
                                            } else {
                                                buffered_non_move = Some(next);
                                                break;
                                            }
                                        }
                                    }
                                    if matches!(
                                        &ev,
                                        InputEvent::MouseButton { pressed: true, .. }
                                            | InputEvent::MouseWheel { .. }
                                    ) && (!pointer_ready
                                        || pointer_display.is_some_and(|id| {
                                            monitors::input_area(&inputs_c, id).is_none()
                                        }))
                                    {
                                        continue;
                                    }
                                    last_in_c.store(now_us(), Ordering::Relaxed);
                                    match &ev {
                                        InputEvent::MouseButton {
                                            button: MouseButton::Left,
                                            pressed,
                                        } => left_c.store(*pressed, Ordering::Relaxed),
                                        InputEvent::ReleaseAll => {
                                            left_c.store(false, Ordering::Relaxed)
                                        }
                                        _ => {}
                                    }
                                    let packed = size_c.load(Ordering::Relaxed);
                                    let next_size =
                                        ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32);
                                    if next_size != synced_size
                                        && next_size.0 > 0
                                        && next_size.1 > 0
                                    {
                                        synced_size = next_size;
                                        injector.set_display_size(next_size);
                                    }
                                    let ev_for_retry = ev.clone();
                                    let result = match ev {
                                        InputEvent::MouseMoveOnDisplay { display_id, x, y } => {
                                            pointer_display = Some(display_id);
                                            let result = monitors::input_area(&inputs_c, display_id)
                                                .context("副屏已关闭或暂不可用")
                                                .and_then(|area| {
                                                    injector.move_on_display(area, x, y)
                                                });
                                            pointer_ready = result.is_ok();
                                            result
                                        }
                                        InputEvent::MouseMoveAbs { .. } => {
                                            pointer_display = None;
                                            let result = injector.inject(ev);
                                            pointer_ready = result.is_ok();
                                            result
                                        }
                                        _ => injector.inject(ev),
                                    };
                                    if injector.is_desktop_tainted() {
                                        tracing::warn!(
                                            "Windows 输入线程桌面绑定失效，立即重建纯净输入线程..."
                                        );
                                        return Some((
                                            rx_moved,
                                            synced_size,
                                            Some(ev_for_retry),
                                        ));
                                    }
                                    if let Err(e) = result {
                                        let should_log = last_warn
                                            .map(|t| t.elapsed() >= Duration::from_secs(5))
                                            .unwrap_or(true);
                                        if should_log {
                                            tracing::warn!(
                                                "键鼠注入被系统拦截（若需控制锁屏/UAC/管理员窗口，请在设置页启用系统服务）: {e:#}"
                                            );
                                            last_warn = Some(Instant::now());
                                        }
                                    }
                                }
                                let _ = injector.inject(InputEvent::ReleaseAll);
                                None
                            });
                        match handle.ok().and_then(|h| h.join().ok()).flatten() {
                            Some((rx_back, next_size, retry_ev))
                                if !stop_for_input.load(Ordering::Relaxed) =>
                            {
                                cur_ev_rx = rx_back;
                                cur_size = next_size;
                                pending_retry = retry_ev;
                                std::thread::sleep(Duration::from_millis(40));
                            }
                            _ => break,
                        }
                    }
                    Ok(())
                };

                #[cfg(not(windows))]
                let run = (|| -> Result<()> {
                    let mut ev_rx = ev_rx;
                    #[cfg(target_os = "macos")]
                    let mut injector = MacOsInjector::new(keymap, init_size);
                    #[cfg(target_os = "linux")]
                    let mut injector = linux_injector;
                    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
                    let mut injector = DryRunInjector::new(keymap);

                    let mut synced_size = init_size;
                    let mut last_warn: Option<Instant> = None;
                    let mut buffered_non_move: Option<InputEvent> = None;
                    let mut pointer_display = None;
                    let mut pointer_ready = true;

                    while let Some(first_ev) = match buffered_non_move.take() {
                        Some(ev) => Some(ev),
                        None => ev_rx.blocking_recv(),
                    } {
                        if stop_for_input.load(Ordering::Relaxed) {
                            break;
                        }
                        let mut ev = first_ev;
                        if ev.is_absolute_move() {
                            while let Ok(next) = ev_rx.try_recv() {
                                if next.is_absolute_move() {
                                    ev = next;
                                } else {
                                    buffered_non_move = Some(next);
                                    break;
                                }
                            }
                        }

                        if matches!(
                            &ev,
                            InputEvent::MouseButton { pressed: true, .. }
                                | InputEvent::MouseWheel { .. }
                        ) && (!pointer_ready
                            || pointer_display
                                .is_some_and(|id| monitors::input_area(&inputs_for_input, id).is_none()))
                        {
                            continue;
                        }

                        last_input_for_in.store(now_us(), Ordering::Relaxed);
                        match &ev {
                            InputEvent::MouseButton {
                                button: MouseButton::Left,
                                pressed,
                            } => left_down_for_in.store(*pressed, Ordering::Relaxed),
                            InputEvent::ReleaseAll => left_down_for_in.store(false, Ordering::Relaxed),
                            _ => {}
                        }
                        let packed = active_size_for_in.load(Ordering::Relaxed);
                        let cur_size = ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32);
                        if cur_size != synced_size && cur_size.0 > 0 && cur_size.1 > 0 {
                            synced_size = cur_size;
                            injector.set_display_size(cur_size);
                        }
                        let result = match ev {
                            InputEvent::MouseMoveOnDisplay { display_id, x, y } => {
                                pointer_display = Some(display_id);
                                let result = monitors::input_area(&inputs_for_input, display_id)
                                    .context("副屏已关闭或暂不可用")
                                    .and_then(|area| injector.move_on_display(area, x, y));
                                pointer_ready = result.is_ok();
                                result
                            }
                            InputEvent::MouseMoveAbs { .. } => {
                                pointer_display = None;
                                let result = injector.inject(ev);
                                pointer_ready = result.is_ok();
                                result
                            }
                            _ => injector.inject(ev),
                        };
                        if let Err(e) = result {
                            let should_log = last_warn
                                .map(|t| t.elapsed() >= Duration::from_secs(5))
                                .unwrap_or(true);
                            if should_log {
                                tracing::warn!("键鼠注入失败: {e:#}");
                                last_warn = Some(Instant::now());
                            }
                        }
                    }
                    let _ = injector.inject(InputEvent::ReleaseAll);
                    Ok(())
                })();
                let _ = inj_done_tx.send(run);
            });

        let _ = reader.await;
        let _ = injector_task.await;
        Ok::<(), anyhow::Error>(())
    };

    let res = tokio::select! {
        result = control_reader => result,
        result = ctrl_writer => result,
        _ = host_telemetry => Ok(()),
        result = cursor_watcher => match result {
            Ok(inner) => inner,
            Err(e) => Err(e.into()),
        },
        result = input => result,
        result = async {
            let mut stream = conn.open_uni().await?;
            video(&mut stream, capture, video_settings, VideoOutput::Primary {
                force_idr,
                desktop_size: active_desktop_size,
                display_epoch: display_epoch_for_video,
                primary_is_hdr: primary_is_hdr_for_video,
                auto_vdd_active: auto_vdd_for_video,
                capture_warning: primary_capture_warning_for_video,
                default_desktop_frame_ready: default_frame_ready_for_video,
            }).await
        } => result,
        _ = conn.closed() => Ok(()),
        _ = session_shutdown.changed() => Ok(()),
    };
    // === 确定性顺序关闭栅栏 (Deterministic Teardown Barrier) ===
    // 1. 广播会话停止信号并中断流式副屏/文件/剪贴板异步任务
    drop(session_stop);
    file_stop.cancel();
    if let Some(task) = clip_stream_task {
        task.abort();
    }
    // 2. 同步等待所有主屏/副屏视频采集工作线程及后台显示任务退出，确保 DxgiCapturer 与全部 DXGI/GDI 句柄彻底释放！
    video_workers.close();
    if timeout(Duration::from_millis(1500), video_workers.wait())
        .await
        .is_err()
    {
        tracing::warn!("等待视频采集与显示工作线程退出超时 (1500ms)，继续执行确定性收尾");
    }
    // 3. 同步等待光标/状态巡检 OS 线程退出，杜绝其继续操作协调器或触发锁屏后暂存升级
    if let Ok(handle) = cursor_thread {
        let _ = timeout(
            Duration::from_millis(500),
            tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            }),
        )
        .await;
    }
    // 4. 在隐私遮罩仍覆盖物理屏幕期间，由 HostDisplayCoordinator 执行确定性收尾：
    //    标记 Closed -> 卸载会话虚拟屏 -> 还原原物理 CCD 拓扑 -> 按面板类型条件恢复原物理屏分辨率/DPI（跳过临时虚拟屏 1080p 回滚）
    let coord_cleanup = display_coord.clone();
    let _ = tokio::task::spawn_blocking(move || {
        coord_cleanup.teardown_for_shutdown();
    })
    .await;
    // 5. 刷新隐私遮罩并执行断开自动锁屏与撤罩，最后释放剪贴板同步
    privacy_ctrl.lock().unwrap().refresh_curtain_now();
    let priv_cleanup = privacy_ctrl.clone();
    let _ = tokio::task::spawn_blocking(move || {
        priv_cleanup.lock().unwrap().finish_session();
    })
    .await;
    drop(privacy_ctrl);
    drop(clipboard_sync);
    res
}

fn mark_rects_in_refine_map(
    refine_at_ms: &mut [u64],
    width: u32,
    height: u32,
    cols: u32,
    rects: &[DirtyRect],
    stamp_ms: u64,
) {
    if rects.is_empty() {
        refine_at_ms.fill(stamp_ms);
        return;
    }
    for rect in rects {
        let right = rect.x.saturating_add(rect.width).min(width);
        let bottom = rect.y.saturating_add(rect.height).min(height);
        if right <= rect.x || bottom <= rect.y {
            continue;
        }
        for row in rect.y / DEFAULT_TILE_SIZE..bottom.div_ceil(DEFAULT_TILE_SIZE) {
            let base = (row * cols) as usize;
            let c0 = (rect.x / DEFAULT_TILE_SIZE) as usize;
            let c1 = right.div_ceil(DEFAULT_TILE_SIZE) as usize;
            refine_at_ms[base + c0..base + c1].fill(stamp_ms);
        }
    }
}

fn clear_rects_in_refine_map(
    refine_at_ms: &mut [u64],
    width: u32,
    height: u32,
    cols: u32,
    rects: &[DirtyRect],
) {
    for rect in rects {
        let right = rect.x.saturating_add(rect.width).min(width);
        let bottom = rect.y.saturating_add(rect.height).min(height);
        if right <= rect.x || bottom <= rect.y {
            continue;
        }
        for row in rect.y / DEFAULT_TILE_SIZE..bottom.div_ceil(DEFAULT_TILE_SIZE) {
            let base = (row * cols) as usize;
            let c0 = (rect.x / DEFAULT_TILE_SIZE) as usize;
            let c1 = right.div_ceil(DEFAULT_TILE_SIZE) as usize;
            refine_at_ms[base + c0..base + c1].fill(0);
        }
    }
}

/// 在布尔位图中去重标记绕过硬件 H.264 直通更新过的 32×32 瓦片，维护唯一失步瓦片总数。
/// 终端连续打字、光标闪烁或小加载图标反复更新同一批瓦片不会重复计数；
/// 仅当真正有 >= 1/3 屏幕面积与 H.264 参考帧失步（如缓存命中切页）时才触发重同步 IDR。
fn mark_rects_in_unsynced_grid(
    unsynced_grid: &mut [bool],
    unsynced_count: &mut usize,
    width: u32,
    height: u32,
    cols: u32,
    rects: &[DirtyRect],
) {
    if unsynced_grid.is_empty() || cols == 0 {
        return;
    }
    if rects.is_empty() {
        unsynced_grid.fill(true);
        *unsynced_count = unsynced_grid.len();
        return;
    }
    let rows = (unsynced_grid.len() / cols as usize) as u32;
    for rect in rects {
        let right = rect.x.saturating_add(rect.width).min(width);
        let bottom = rect.y.saturating_add(rect.height).min(height);
        if right <= rect.x || bottom <= rect.y {
            continue;
        }
        let r0 = rect.y / DEFAULT_TILE_SIZE;
        let r1 = bottom.div_ceil(DEFAULT_TILE_SIZE).min(rows);
        let c0 = (rect.x / DEFAULT_TILE_SIZE) as usize;
        let c1 = (right.div_ceil(DEFAULT_TILE_SIZE) as usize).min(cols as usize);
        for row in r0..r1 {
            let base = (row * cols) as usize;
            for cell in &mut unsynced_grid[base + c0..base + c1] {
                if !*cell {
                    *cell = true;
                    *unsynced_count += 1;
                }
            }
        }
    }
}

/// 仅提取已经静止超过 `min_age_ms` 的成熟脏瓦片（逐瓦片独立老化，不因屏幕其他区域微动而被饿死）
/// 返回 `(本批成熟瓦片, 是否仍有任何待锐化瓦片, 是否仍有已成熟待排空的下一批瓦片)`
fn take_next_mature_refine_chunk(
    refine_at_ms: &mut [u64],
    width: u32,
    height: u32,
    cols: u32,
    rows: u32,
    now_ms: u64,
    min_age_ms: u64,
    max_tiles: usize,
) -> (Vec<DirtyRect>, bool, bool) {
    let mut chunk = Vec::new();
    let mut any_remaining = false;
    let mut more_mature = false;
    for row in 0..rows {
        let y = row * DEFAULT_TILE_SIZE;
        let th = (height - y).min(DEFAULT_TILE_SIZE);
        for col in 0..cols {
            let idx = (row * cols + col) as usize;
            let stamp = refine_at_ms[idx];
            if stamp == 0 {
                continue;
            }
            let mature = stamp == 1 || now_ms.saturating_sub(stamp) >= min_age_ms;
            if mature {
                if chunk.len() < max_tiles {
                    refine_at_ms[idx] = 0;
                    let x = col * DEFAULT_TILE_SIZE;
                    let tw = (width - x).min(DEFAULT_TILE_SIZE);
                    chunk.push(DirtyRect {
                        x,
                        y,
                        width: tw,
                        height: th,
                    });
                } else {
                    any_remaining = true;
                    more_mature = true;
                }
            } else {
                any_remaining = true;
            }
        }
    }
    (chunk, any_remaining, more_mature)
}

type BakedCursorMap = Arc<std::sync::Mutex<std::collections::HashMap<u32, ((i32, i32, i32, i32), bool)>>>;

struct BakedCursorEntryGuard {
    map: BakedCursorMap,
    display_id: u32,
}

impl Drop for BakedCursorEntryGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.map.lock() {
            guard.remove(&self.display_id);
        }
    }
}

fn is_current_cursor_baked(map: &BakedCursorMap) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

        let Ok(guard) = map.lock() else {
            return false;
        };
        if guard.is_empty() || !guard.values().any(|&(_, baked)| baked) {
            return false;
        }
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_ok() {
            guard.values().any(|&((l, t, r, b), baked)| {
                baked && pt.x >= l && pt.x < r && pt.y >= t && pt.y < b
            })
        } else {
            guard.len() == 1 && guard.values().next().is_some_and(|&(_, baked)| baked)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = map;
        false
    }
}

#[derive(Clone)]
struct VideoSettings {
    mode: Arc<AtomicU8>,
    last_input_us: Arc<AtomicU64>,
    left_button_down: Arc<AtomicBool>,
    quality_by_display: Arc<[watch::Sender<StreamQuality>]>,
    baked_cursors: BakedCursorMap,
    stop: Arc<AtomicBool>,
    video_workers: TaskTracker,
}

/// 纯逻辑判定：当主控端请求切换目标分辨率 `(tw, th)` 时，若当前显示器模式表中不存在精确匹配项，
/// 且远端 Parsec 虚拟显示器驱动已就绪且未处于安装/重载中，则自动切入「仅用虚拟屏」精确适配，
/// 避免把物理显示器降级为比例近似但模糊的低分辨率模式（如 3420×2214 -> 1920×1200）。
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn should_auto_enable_vdd_for_resolution(
    requested: Option<(u32, u32)>,
    available_modes: &[DisplayModeInfo],
    vdd_driver_ready: bool,
    vdd_installing: bool,
) -> bool {
    let Some((tw, th)) = requested else {
        return false;
    };
    if !(800..=7680).contains(&tw) || !(600..=4320).contains(&th) {
        return false;
    }
    if !vdd_driver_ready || vdd_installing {
        return false;
    }
    !available_modes.iter().any(|m| m.width == tw && m.height == th)
}

fn enrich_vdd_snapshot(
    mut snap: RemoteVirtualDisplayState,
    capture_warn: Option<String>,
) -> RemoteVirtualDisplayState {
    if snap.driver_installing {
        return snap;
    }
    if let Some(warn) = capture_warn {
        snap.last_notice = Some(warn);
        return snap;
    }
    if snap.driver_ready && snap.mode != VirtualDisplayMode::Off {
        let cfg = my_remote_media::win_vdd::inspect_parsec_vdd_config(None);
        if !cfg.is_fully_configured()
            && snap
                .last_notice
                .as_deref()
                .is_none_or(|n| !n.contains("修复/重载驱动"))
        {
            snap.last_notice = Some(
                "提示：虚拟屏尚未完成 2K/4K 预置与物理显卡绑定，请点击「修复/重载驱动」解锁高分辨率与流畅帧率"
                    .to_string(),
            );
        }
    }
    snap
}

enum VideoOutput {
    Primary {
        force_idr: Arc<AtomicBool>,
        desktop_size: Arc<AtomicU64>,
        display_epoch: Arc<AtomicU64>,
        primary_is_hdr: Arc<AtomicBool>,
        auto_vdd_active: Arc<AtomicBool>,
        capture_warning: Arc<std::sync::Mutex<Option<String>>>,
        default_desktop_frame_ready: Arc<AtomicBool>,
    },
    Secondary {
        display_id: u32,
        area: monitors::InputArea,
    },
}

#[cfg(windows)]
struct HighResTimerGuard {
    active: bool,
}

#[cfg(windows)]
impl HighResTimerGuard {
    fn acquire() -> Self {
        let ok = unsafe { windows::Win32::Media::timeBeginPeriod(1) == 0 };
        Self { active: ok }
    }
}

#[cfg(windows)]
impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                let _ = windows::Win32::Media::timeEndPeriod(1);
            }
        }
    }
}

fn video_encoder_config(
    width: u32,
    height: u32,
    quality: Option<StreamQuality>,
) -> VideoEncoderConfig {
    let mut config = VideoEncoderConfig::for_display(width, height);
    if let Some(quality) = quality {
        config.bitrate_bps = u32::from(quality.bitrate_mbps) * 1_000_000;
        config.max_fps = u32::from(quality.max_fps);
        config.use_target_bitrate = true;
    }
    config
}

async fn video(
    stream: &mut SendStream,
    mut capture: Box<dyn ScreenCapturer>,
    settings: VideoSettings,
    output: VideoOutput,
) -> Result<()> {
    let VideoSettings {
        mode: mode_atomic,
        last_input_us,
        left_button_down,
        quality_by_display,
        baked_cursors,
        stop,
        video_workers,
    } = settings;
    let display_id_key = match &output {
        VideoOutput::Primary { .. } => 1u32,
        VideoOutput::Secondary { display_id, .. } => *display_id,
    };
    let display_index = match &output {
        VideoOutput::Primary { .. } => 0,
        VideoOutput::Secondary { display_id, .. } => (*display_id - 1) as usize,
    };
    let quality_tx = quality_by_display.get(display_index).cloned();
    let (tx, mut rx) = mpsc::channel::<VideoFramePacket>(4);

    let worker = video_workers.spawn_blocking(move || -> Result<()> {
        #[cfg(windows)]
        let _high_res_timer = HighResTimerGuard::acquire();
        let _baked_guard = BakedCursorEntryGuard {
            map: baked_cursors.clone(),
            display_id: display_id_key,
        };
        let mut last_baked_state: Option<((i32, i32, i32, i32), bool)> = None;
        let (mut width, mut height) = capture.display_size();
        let mut cols = width.div_ceil(DEFAULT_TILE_SIZE).max(1);
        let mut rows = height.div_ceil(DEFAULT_TILE_SIZE).max(1);
        let mut tile_encoder = Tile444Encoder::new(DEFAULT_TILE_SIZE, BATCH_ZSTD_LIVE_LEVEL);
        let mut encoder_quality = quality_tx.as_ref().map(|tx| *tx.borrow());
        let mut last_capture_at: Option<Instant> = None;

        // 优先激活平台原生硬件 H.264 编码器。
        let encoder_config = video_encoder_config(width, height, encoder_quality);
        let mut hw_encoder = match create_video_encoder(encoder_config) {
            Ok(enc) => {
                tracing::info!(
                    "桌面串流已启用混合省流硬件引擎: {} ({}×{} -> 编码 {:?}) + 32×32 精细 4:4:4 + 8192-LRU 瓦片缓存",
                    enc.backend_name(),
                    width,
                    height,
                    enc.encode_dimensions()
                );
                Some(enc)
            }
            Err(e) => {
                tracing::warn!("硬件 H.264 编码器暂不可用，自动使用共享字典 4:4:4 + LRU 无损引擎: {e:#}");
                None
            }
        };

        let session_start = Instant::now();
        let elapsed_ms = || -> u64 { session_start.elapsed().as_millis() as u64 + 2 };

        // 逐 32×32 瓦片独立锐化计时表：0=已是无损4:4:4，1=立即锐化，>1=进入NV12层的毫秒时间戳
        let mut pending_refine_at_ms = vec![0u64; (cols * rows) as usize];
        let mut has_pending_refine = false;
        let mut actively_draining_refine = false;
        let mut has_captured_any = false;
        let mut need_h264_idr = true;
        let mut h264_unsynced_grid = vec![false; (cols * rows) as usize];
        let mut h264_unsynced_tiles: usize = 0;
        let mut last_h264_idr_ms: u64 = 0;
        let mut last_h264_emit_ms: u64 = 0;
        let mut last_mode = u8_to_color_mode(mode_atomic.load(Ordering::Relaxed));
        let mut id = 0u64;
        let mut ambient_small_streak = 0u32;
        let mut consecutive_h264_frames = 0u32;
        let mut last_ambient_send_at = Instant::now() - AMBIENT_IDLE_FRAME_INTERVAL;

        // 辅助闭包：对已静止 >= 120ms 的单瓦片使用共享字典 Zstd (level 3) + 8192-LRU 缓存补发 4:4:4 锐化分片
        let try_emit_refine_chunk =
            |capture: &dyn ScreenCapturer,
             tile_encoder: &mut Tile444Encoder,
             pending_refine_at_ms: &mut [u64],
             has_pending_refine: &mut bool,
             actively_draining_refine: &mut bool,
             cur_mode: ColorMode,
             now_ms: u64,
             has_captured_any: bool,
             width: u32,
             height: u32,
             cols: u32,
             rows: u32,
             id: &mut u64|
             -> Result<bool> {
                *actively_draining_refine = false;
                if !has_captured_any
                    || !*has_pending_refine
                    || !(cur_mode == ColorMode::BuildToLossless444 || cur_mode == ColorMode::Yuv444)
                {
                    return Ok(true);
                }
                let bgra = capture.latest_bgra();
                if bgra.len() != (width as usize) * (height as usize) * 4 {
                    return Ok(true);
                }
                let (chunk, any_remaining, more_mature) = take_next_mature_refine_chunk(
                    pending_refine_at_ms,
                    width,
                    height,
                    cols,
                    rows,
                    now_ms,
                    REFINE_IDLE_DELAY_MS,
                    REFINE_CHUNK_MAX_TILES,
                );
                *has_pending_refine = any_remaining;
                if chunk.is_empty() {
                    return Ok(true);
                }
                *actively_draining_refine = more_mature;
                if let Some((pkt, stats)) = tile_encoder.encode_batch_cached(
                    *id,
                    now_us(),
                    width,
                    height,
                    bgra,
                    true,
                    &chunk,
                    false,
                    Some(BATCH_ZSTD_REFINE_LEVEL),
                )? {
                    tracing::debug!(
                        "4:4:4 锐化补帧: tiles={} hits={} misses={} wire={:.1}KB",
                        stats.total_tiles,
                        stats.cache_hits,
                        stats.cache_misses,
                        stats.compressed_bytes as f64 / 1024.0
                    );
                    if tx.blocking_send(pkt).is_err() {
                        return Ok(false);
                    }
                    *id += 1;
                }
                Ok(true)
            };

        let mut last_area = None;
        let mut last_capture_warning = capture.capture_health_warning();
        while !tx.is_closed() && !stop.load(Ordering::Acquire) {
            let cur_mode = u8_to_color_mode(mode_atomic.load(Ordering::Relaxed));
            if cur_mode != last_mode {
                last_mode = cur_mode;
                ambient_small_streak = 0;
                if cur_mode == ColorMode::Yuv444 {
                    // 切到纯无损 4:4:4 时标记 stamp=1 立即补发全屏锐利层（充分利用已预热的 8192-LRU 缓存）
                    pending_refine_at_ms.fill(1);
                    has_pending_refine = true;
                } else {
                    need_h264_idr = true;
                }
            }
            if matches!(&output, VideoOutput::Primary { force_idr, .. }
                if force_idr.swap(false, Ordering::Relaxed))
            {
                need_h264_idr = true;
                ambient_small_streak = 0;
            }

            // 常态 16ms 捕获节拍（60fps 极速响应）；当已有停稳 >= 120ms 的成熟瓦片正在分片排空时缩至 1ms，
            // 使整屏 4:4:4 锐化在 ~10ms（单次 VSync）内一气呵成，避免肉眼可见自上而下分块刷新条带，同时保留 1ms 抢占响应！
            let target_quality = quality_tx.as_ref().map(|tx| *tx.borrow());
            if !actively_draining_refine {
                if let Some(quality) = target_quality {
                    let interval = Duration::from_secs(1) / u32::from(quality.max_fps);
                    // 60fps 模式下留出 2ms VBlank 提前量（配合 timeBeginPeriod(1)），防止在 60Hz 显示器/Parsec VDD 上
                    // 因捕获耗时 + sleep 略超 16.67ms 错失垂直同步导致实际帧率腰斩至 30fps；
                    // 144Hz/240Hz 高刷屏仍平滑限流在 ~60fps，低帧率限速档（15/30fps）保持精确节拍。
                    let paced_interval = if quality.max_fps >= 60 {
                        interval.saturating_sub(Duration::from_millis(2))
                    } else {
                        interval
                    };
                    if let Some(wait) = last_capture_at
                        .and_then(|last| paced_interval.checked_sub(last.elapsed()))
                    {
                        std::thread::sleep(wait);
                    }
                }
            }
            let poll_ms = if actively_draining_refine { 1 } else { 16 };
            let captured = capture.capture_in_place(poll_ms)?;
            let cur_baked = capture.baked_cursor_state();
            if cur_baked != last_baked_state {
                last_baked_state = cur_baked;
                if let Ok(mut guard) = baked_cursors.lock() {
                    if let Some(st) = cur_baked {
                        guard.insert(display_id_key, st);
                    } else {
                        guard.remove(&display_id_key);
                    }
                }
            }
            if captured.is_some() {
                // 仅在真正采到新帧后记录节拍起点，避免 capture_in_place 自身阻塞/抖动吃掉帧间隔预算，
                // 也避免静态空轮询误触发下一次真实画面变化的额外等待。
                last_capture_at = Some(Instant::now());
            }
            if let VideoOutput::Primary {
                primary_is_hdr,
                auto_vdd_active,
                capture_warning,
                default_desktop_frame_ready,
                ..
            } = &output
            {
                primary_is_hdr.store(capture.is_hdr_active(), Ordering::Relaxed);
                auto_vdd_active.store(capture.is_auto_virtual_display_active(), Ordering::Relaxed);
                if capture.is_on_secure_desktop() {
                    default_desktop_frame_ready.store(false, Ordering::Release);
                } else if captured.is_some() {
                    default_desktop_frame_ready.store(true, Ordering::Release);
                }
                let cur_warn = capture.capture_health_warning();
                if cur_warn != last_capture_warning {
                    last_capture_warning = cur_warn.clone();
                    if let Ok(mut guard) = capture_warning.lock() {
                        *guard = cur_warn;
                    }
                }
            }
            if let VideoOutput::Secondary { area, .. } = &output {
                let current_area = capture.input_area();
                if current_area != last_area {
                    *area.lock().unwrap() = current_area;
                    last_area = current_area;
                }
            }
            let tick_ms = elapsed_ms();

            // 检测采集器桌面切换（如 Winlogon 锁屏解锁进入 Default）与分辨率热切换，无缝原地重建编码器！
            let desktop_switched = capture.take_desktop_switched();
            let (cur_w, cur_h) = capture.display_size();
            let resolution_changed = cur_w > 0 && cur_h > 0 && (cur_w != width || cur_h != height);
            if desktop_switched && !resolution_changed {
                tracing::info!(
                    "视频管线检测到远端桌面会话切换（如锁屏解锁），重建硬件编码器并强制刷新关键帧..."
                );
                need_h264_idr = true;
                last_h264_idr_ms = 0;
                last_h264_emit_ms = 0;
                ambient_small_streak = 0;
                has_pending_refine = false;
                actively_draining_refine = false;
                tile_encoder.reset();
                if let VideoOutput::Primary { display_epoch, .. } = &output {
                    display_epoch.fetch_add(1, Ordering::Relaxed);
                }
            }
            if resolution_changed {
                tracing::info!(
                    "视频管线检测到分辨率热切换: {}×{} -> {}×{}，正在无缝重建编码器...",
                    width,
                    height,
                    cur_w,
                    cur_h
                );
                width = cur_w;
                height = cur_h;
                cols = width.div_ceil(DEFAULT_TILE_SIZE).max(1);
                rows = height.div_ceil(DEFAULT_TILE_SIZE).max(1);
                pending_refine_at_ms = vec![0u64; (cols * rows) as usize];
                has_pending_refine = false;
                actively_draining_refine = false;
                has_captured_any = false;
                need_h264_idr = true;
                h264_unsynced_grid = vec![false; (cols * rows) as usize];
                h264_unsynced_tiles = 0;
                last_h264_idr_ms = 0;
                last_h264_emit_ms = 0;
                ambient_small_streak = 0;
                tile_encoder.reset();
                if let VideoOutput::Primary {
                    desktop_size,
                    display_epoch,
                    ..
                } = &output
                {
                    desktop_size.store(
                        (u64::from(width) << 32) | u64::from(height),
                        Ordering::Relaxed,
                    );
                    display_epoch.fetch_add(1, Ordering::Relaxed);
                }
            }
            if resolution_changed || desktop_switched || target_quality != encoder_quality {
                encoder_quality = target_quality;
                need_h264_idr = true;
                last_h264_idr_ms = 0;
                last_h264_emit_ms = 0;
                // Release the old encoder before opening another hardware session.
                drop(hw_encoder.take());
                let encoder_config = video_encoder_config(width, height, encoder_quality);
                hw_encoder = match create_video_encoder(encoder_config) {
                    Ok(enc) => {
                        tracing::info!(
                            "已重建硬件 H.264 编码器: {} ({}×{} -> 编码 {:?}, 串流设置 {:?})",
                            enc.backend_name(),
                            width,
                            height,
                            enc.encode_dimensions(),
                            encoder_quality
                        );
                        Some(enc)
                    }
                    Err(e) => {
                        tracing::warn!("重建硬件编码器失败，切回 4:4:4 无损引擎: {e:#}");
                        None
                    }
                };
            }

            match captured {
                Some((timestamp_us, dirty_rects)) => {
                    actively_draining_refine = false;
                    has_captured_any = true;
                    let bgra = capture.latest_bgra();
                    if bgra.len() != (width as usize) * (height as usize) * 4 {
                        continue;
                    }

                    // 1. 像素级真实变更检测：首帧 / 强刷 IDR / 尚无参考帧时走全帧；其余帧精确比对像素差异
                    let force_full =
                        id == 0 || need_h264_idr || !tile_encoder.has_reference(width, height);
                    let changed = if force_full {
                        Vec::new()
                    } else {
                        tile_encoder.find_changed_tiles(width, height, bgra, &dirty_rects)
                    };

                    // 像素完全未变（DWM 幽灵重绘 / 虚拟屏空刷新）：0 字节跳过，并趁机推进待执行的 4:4:4 锐化！
                    if !force_full && changed.is_empty() {
                        consecutive_h264_frames = 0;
                        if !try_emit_refine_chunk(
                            capture.as_ref(),
                            &mut tile_encoder,
                            &mut pending_refine_at_ms,
                            &mut has_pending_refine,
                            &mut actively_draining_refine,
                            cur_mode,
                            tick_ms,
                            has_captured_any,
                            width,
                            height,
                            cols,
                            rows,
                            &mut id,
                        )? {
                            break;
                        }
                        continue;
                    }

                    // 2. 低动静态自适应降帧：用户 600ms 无键鼠操作且仅有极小区域持续闪烁（加载图标/小广告/时钟）
                    //    自动降频至 ~15 FPS 省流 75%；一旦出现大变化或用户操作立即秒回 60 FPS！
                    if !force_full {
                        let input_recent = now_us()
                            .saturating_sub(last_input_us.load(Ordering::Relaxed))
                            < AMBIENT_IDLE_INPUT_QUIET_US;
                        if !input_recent && changed.len() <= AMBIENT_IDLE_TILE_THRESHOLD {
                            ambient_small_streak = ambient_small_streak.saturating_add(1);
                            if ambient_small_streak >= AMBIENT_IDLE_STREAK_TRIGGER
                                && last_ambient_send_at.elapsed() < AMBIENT_IDLE_FRAME_INTERVAL
                            {
                                if !try_emit_refine_chunk(
                                    capture.as_ref(),
                                    &mut tile_encoder,
                                    &mut pending_refine_at_ms,
                                    &mut has_pending_refine,
                                    &mut actively_draining_refine,
                                    cur_mode,
                                    tick_ms,
                                    has_captured_any,
                                    width,
                                    height,
                                    cols,
                                    rows,
                                    &mut id,
                                )? {
                                    break;
                                }
                                continue;
                            }
                            last_ambient_send_at = Instant::now();
                        } else {
                            ambient_small_streak = 0;
                        }
                    } else {
                        ambient_small_streak = 0;
                    }

                    let use_hybrid = hw_encoder.is_some() && cur_mode != ColorMode::Yuv444;
                    let is_dragging = left_button_down.load(Ordering::Relaxed);
                    if use_hybrid {
                        // 3. 混合模式快路径：
                        //    A) 局部小变化（<= 240 块 32×32 瓦片，如打字/菜单/通知）直接秒发共享字典 4:4:4 + LRU，不唤醒 H.264；
                        //    B) 切标签页 / Alt+Tab 切回已看过的静态界面（仅在静止首动且非拖窗态探测，避免连续拖窗每帧白做上千次哈希！）
                        let direct_batch_444 = if !force_full
                            && cur_mode == ColorMode::BuildToLossless444
                        {
                            if changed.len() <= DIRECT_LOSSLESS_TILE_THRESHOLD {
                                true
                            } else if consecutive_h264_frames == 0 && !is_dragging {
                                let (hits, misses) =
                                    tile_encoder.probe_cache_hits(width, height, bgra, &changed);
                                hits * 4 >= changed.len() * 3 && misses <= 192
                            } else {
                                false
                            }
                        } else {
                            false
                        };

                        if direct_batch_444 {
                            consecutive_h264_frames = 0;
                            mark_rects_in_unsynced_grid(
                                &mut h264_unsynced_grid,
                                &mut h264_unsynced_tiles,
                                width,
                                height,
                                cols,
                                &changed,
                            );
                            if let Some((pkt, _stats)) = tile_encoder.encode_batch_cached(
                                id,
                                timestamp_us,
                                width,
                                height,
                                bgra,
                                true,
                                &changed,
                                false,
                                Some(BATCH_ZSTD_LIVE_LEVEL),
                            )? {
                                clear_rects_in_refine_map(
                                    &mut pending_refine_at_ms,
                                    width,
                                    height,
                                    cols,
                                    &changed,
                                );
                                if tx.blocking_send(pkt).is_err() {
                                    break;
                                }
                                id += 1;
                            }
                            // 局部微动后顺带推进其他已经停稳 >= 120ms 的旧模糊瓦片锐化，绝不被小动画饿死！
                            if !try_emit_refine_chunk(
                                capture.as_ref(),
                                &mut tile_encoder,
                                &mut pending_refine_at_ms,
                                &mut has_pending_refine,
                                &mut actively_draining_refine,
                                cur_mode,
                                tick_ms,
                                has_captured_any,
                                width,
                                height,
                                cols,
                                rows,
                                &mut id,
                            )? {
                                break;
                            }
                            continue;
                        }

                        // 4. 动态大变化 / 首帧 / 滚动 / 拖窗 / 视频：走长 GOP 高质量硬件 H.264 60 FPS！
                        // 在以下三种跨态跃迁下主动请求干净 IDR（400ms 冷却保护），彻底杜绝旧参考帧残差与跨段旧帧闪回：
                        // a) 4:4:4 直通已累计改写 >= 1/3 屏幕；
                        // b) H.264 刚从静默/4:4:4 唤醒，且历史失步瓦片 + 本帧变化合计 >= 1/3 屏幕；
                        // c) H.264 已静默 >= 500ms 后突发 >= 35% 整屏切页（如 Cmd+Tab、Mission Control、浏览器切页）。
                        let total_tiles = (cols as usize) * (rows as usize);
                        let idr_cooldown_ok = last_h264_idr_ms == 0
                            || tick_ms.saturating_sub(last_h264_idr_ms) >= 400;
                        let wake_combined_resync = consecutive_h264_frames == 0
                            && h264_unsynced_tiles > 0
                            && h264_unsynced_tiles.saturating_add(changed.len()) * 3 >= total_tiles;
                        let wake_scene_cut_idr = consecutive_h264_frames == 0
                            && last_h264_emit_ms > 0
                            && tick_ms.saturating_sub(last_h264_emit_ms) >= 500
                            && changed.len().saturating_mul(100) >= total_tiles.saturating_mul(35);
                        let resync_idr = idr_cooldown_ok
                            && (h264_unsynced_tiles * 3 >= total_tiles
                                || wake_combined_resync
                                || wake_scene_cut_idr);
                        let want_idr = need_h264_idr || resync_idr;
                        let enc = hw_encoder.as_mut().unwrap();
                        let mut encode_res =
                            enc.encode_bgra(bgra, width, height, timestamp_us, want_idr);
                        if matches!(encode_res, Ok(None)) && force_full {
                            // 异步硬件编码器（如重建后首帧）若仅吞入首帧未立即吐出 IDR，立即补喂一次触发出帧，
                            // 绝不在静止桌面（例如刚解锁 Windows 桌面）因丢弃首帧而导致客户端画面永久冻结！
                            encode_res = enc.encode_bgra(
                                bgra,
                                width,
                                height,
                                timestamp_us.saturating_add(16_667),
                                true,
                            );
                        }
                        match encode_res {
                            Ok(Some(h264)) => {
                                let was_full = force_full;
                                need_h264_idr = false;
                                last_h264_emit_ms = tick_ms;
                                if h264_unsynced_tiles > 0 {
                                    h264_unsynced_grid.fill(false);
                                    h264_unsynced_tiles = 0;
                                }
                                if h264.is_keyframe {
                                    last_h264_idr_ms = tick_ms;
                                }
                                // 合并运动脏区并闭合滚动行间细小空白孔洞；大范围变化自动切整屏统一 NV12 层，杜绝 32×32 方框拼图！
                                let dirty_hints = if was_full {
                                    Vec::new()
                                } else {
                                    coalesce_tiles_to_rects(
                                        &changed,
                                        H264_DIRTY_HINTS_MAX,
                                        width,
                                        height,
                                    )
                                };

                                let mut tiles = Vec::with_capacity(1 + dirty_hints.len());
                                tiles.push(EncodedTile {
                                    rect: DirtyRect {
                                        x: 0,
                                        y: 0,
                                        width: h264.width,
                                        height: h264.height,
                                    },
                                    data: h264.annex_b,
                                });
                                for &r in &dirty_hints {
                                    tiles.push(EncodedTile {
                                        rect: r,
                                        data: Vec::new(),
                                    });
                                }

                                // 同步更新像素参考帧，确保下一帧的零变更跳过与脏区范围 100% 精准
                                tile_encoder.update_reference_rects(
                                    width,
                                    height,
                                    bgra,
                                    &changed,
                                    was_full,
                                );

                                let pkt = VideoFramePacket {
                                    frame_id: id,
                                    timestamp_us,
                                    screen_width: width,
                                    screen_height: height,
                                    codec: FrameCodec::H264AnnexB,
                                    is_refinement: h264.is_keyframe,
                                    tiles,
                                };
                                if cur_mode == ColorMode::BuildToLossless444 {
                                    if was_full || dirty_hints.is_empty() {
                                        pending_refine_at_ms.fill(tick_ms);
                                    } else {
                                        mark_rects_in_refine_map(
                                            &mut pending_refine_at_ms,
                                            width,
                                            height,
                                            cols,
                                            &dirty_hints,
                                            tick_ms,
                                        );
                                    }
                                    has_pending_refine = true;
                                }
                                if tx.blocking_send(pkt).is_err() {
                                    break;
                                }
                                id += 1;
                                consecutive_h264_frames = consecutive_h264_frames.saturating_add(1);

                                // 仅当角落有局部小范围视频/动画（<= 480 瓦片）且未按住左键拖窗时，才顺带补发其他静止区 4:4:4；
                                // 在滚屏、切屏、Mission Control 等大范围动态期间严禁中途穿插 1400 块 32×32 无损瓦片，待停稳 120ms 后一次性平滑锐化！
                                if !was_full
                                    && !dirty_hints.is_empty()
                                    && !is_dragging
                                    && changed.len() <= H264_LOCAL_MOTION_REFINE_MAX_TILES
                                {
                                    if !try_emit_refine_chunk(
                                        capture.as_ref(),
                                        &mut tile_encoder,
                                        &mut pending_refine_at_ms,
                                        &mut has_pending_refine,
                                        &mut actively_draining_refine,
                                        cur_mode,
                                        tick_ms,
                                        has_captured_any,
                                        width,
                                        height,
                                        cols,
                                        rows,
                                        &mut id,
                                    )? {
                                        break;
                                    }
                                }
                            }
                            Ok(None) => {
                                // 若是关键全帧（如刚解锁/刚建流）且硬件编码器仍在预热未产出，立刻改发 4:4:4 无损关键帧兜底出图，
                                // 杜绝静态解锁桌面停在上一张锁屏画面卡死！
                                if force_full {
                                    if let Some((pkt, _stats)) = tile_encoder
                                        .encode_batch_with_damage(
                                            id,
                                            timestamp_us,
                                            width,
                                            height,
                                            bgra,
                                            true,
                                            false,
                                            &dirty_rects,
                                            Some(BATCH_ZSTD_LIVE_LEVEL),
                                        )?
                                    {
                                        pending_refine_at_ms.fill(0);
                                        has_pending_refine = false;
                                        if tx.blocking_send(pkt).is_err() {
                                            break;
                                        }
                                        id += 1;
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "硬件 H.264 编码异常，本会话无缝降级至共享字典 4:4:4 + LRU 无损引擎: {e:#}"
                                );
                                hw_encoder = None;
                                tile_encoder.reset();
                            }
                        }
                    } else {
                        // 纯无损 4:4:4 模式（共享字典批量 Zstd + 8192-LRU 瓦片缓存）
                        let encoded = if force_full {
                            tile_encoder.encode_batch_with_damage(
                                id,
                                timestamp_us,
                                width,
                                height,
                                bgra,
                                true,
                                false,
                                &dirty_rects,
                                Some(BATCH_ZSTD_LIVE_LEVEL),
                            )?
                        } else {
                            tile_encoder.encode_batch_cached(
                                id,
                                timestamp_us,
                                width,
                                height,
                                bgra,
                                false,
                                &changed,
                                false,
                                Some(BATCH_ZSTD_LIVE_LEVEL),
                            )?
                        };
                        if let Some((pkt, _stats)) = encoded {
                            if force_full {
                                pending_refine_at_ms.fill(0);
                                has_pending_refine = false;
                            } else {
                                clear_rects_in_refine_map(
                                    &mut pending_refine_at_ms,
                                    width,
                                    height,
                                    cols,
                                    &changed,
                                );
                            }
                            need_h264_idr = false;
                            mark_rects_in_unsynced_grid(
                                &mut h264_unsynced_grid,
                                &mut h264_unsynced_tiles,
                                width,
                                height,
                                cols,
                                if force_full { &[] } else { &changed },
                            );
                            if tx.blocking_send(pkt).is_err() {
                                break;
                            }
                            id += 1;
                        }
                    }
                }
                None => {
                    consecutive_h264_frames = 0;
                    // 画面静默：分片补发所有已停稳 >= 120ms 的 Build-to-Lossless 4:4:4 无损锐化瓦片！
                    if !try_emit_refine_chunk(
                        capture.as_ref(),
                        &mut tile_encoder,
                        &mut pending_refine_at_ms,
                        &mut has_pending_refine,
                        &mut actively_draining_refine,
                        cur_mode,
                        tick_ms,
                        has_captured_any,
                        width,
                        height,
                        cols,
                        rows,
                        &mut id,
                    )? {
                        break;
                    }
                }
            }
        }
        Ok(())
    });

    while let Some(packet) = rx.recv().await {
        write_framed_msg(stream, &packet).await?;
    }
    worker.await??;
    Err(anyhow!("采集器已停止"))
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use my_remote_net::quic_transport::QuicViewerClient;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F24};
    use windows::Win32::{
        Foundation::POINT,
        UI::WindowsAndMessaging::{GetPhysicalCursorPos, SetPhysicalCursorPos},
    };

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "Requires an unlocked Windows desktop; moves the pointer one pixel and injects F24 on loopback"]
    async fn paired_loopback_releases_real_key_on_disconnect() -> Result<()> {
        physical_pixels()?;
        let server = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr();
        let client = QuicViewerClient::new_pinned(server.certificate_fingerprint())?;
        let test_token = format!("{:032x}", rand::random::<u128>());
        let policy = HostAuthPolicy::PairingCode(test_token.clone());
        let host = tokio::spawn(async move {
            let conn = server.accept().await.context("listener closed")?.await?;
            let (_stop_tx, stop_rx) = watch::channel(false);
            let announced = AtomicBool::new(false);
            session(
                &conn,
                &policy,
                Arc::new(Semaphore::new(1)),
                stop_rx,
                None,
                &announced,
            )
            .await
        });
        let conn = client.connect(addr).await?;
        let (mut tx, mut rx) = conn.open_bi().await?;
        write_framed_msg(
            &mut tx,
            &ClientHello {
                protocol_version: DESKTOP_PROTOCOL_VERSION,
                client_name: "loopback".into(),
                client_os: PlatformOs::Windows,
                auth_token: test_token,
                preferred_color_mode: ColorMode::Yuv444,
                preferred_keymap: KeymapProfile::Native,
            },
        )
        .await?;
        let welcome: HostWelcome = read_framed_msg(&mut rx).await?;
        ensure!(welcome.accepted, "{:?}", welcome.reason);
        let mut video = conn.accept_uni().await?;
        let frame: VideoFramePacket =
            timeout(Duration::from_secs(10), read_framed_msg(&mut video)).await??;
        let mut decoder = my_remote_media::tile_codec::Tile444Decoder::new();
        decoder.apply_packet(&frame)?;
        assert_eq!(
            decoder.dimensions(),
            (welcome.display_width, welcome.display_height)
        );
        let is_down = || unsafe { GetAsyncKeyState(VK_F24.0.into()) < 0 };
        ensure!(!is_down(), "F24 is already held");
        let mut input = conn.open_uni().await?;
        let position = || -> Result<POINT> {
            let mut point = POINT::default();
            unsafe {
                GetPhysicalCursorPos(&mut point)?;
            }
            Ok(point)
        };
        let before = position()?;
        ensure!(
            (0..welcome.display_width as i32).contains(&before.x)
                && (0..welcome.display_height as i32).contains(&before.y),
            "测试时请将光标放在主屏"
        );
        let target = POINT {
            x: if before.x > 0 { before.x - 1 } else { 1 },
            y: before.y,
        };
        write_framed_msg(
            &mut input,
            &InputEvent::MouseMoveAbs {
                x: target.x,
                y: target.y,
            },
        )
        .await?;
        timeout(Duration::from_secs(2), async {
            while position()? != target {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("未观察到目标像素上的光标")??;
        unsafe {
            SetPhysicalCursorPos(before.x, before.y)?;
        }
        write_framed_msg(
            &mut input,
            &InputEvent::Key {
                key: LogicalKey::Raw(0x76),
                pressed: true,
            },
        )
        .await?;
        let observed = timeout(Duration::from_secs(2), async {
            while !is_down() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        conn.close(0u32.into(), b"test disconnect");
        let _ = timeout(Duration::from_secs(3), host).await??;
        observed.context("未观察到远端 F24 按下")?;
        assert!(!is_down(), "断线后 F24 仍被按住");
        Ok(())
    }
}

#[cfg(test)]
mod refine_sync_tests {
    use super::*;

    #[test]
    fn unsynced_grid_deduplicates_repeated_typing_and_detects_large_tab_switch() {
        let (w, h) = (1920u32, 1080u32);
        let cols = w.div_ceil(DEFAULT_TILE_SIZE);
        let rows = h.div_ceil(DEFAULT_TILE_SIZE);
        let total = (cols * rows) as usize;
        let mut grid = vec![false; total];
        let mut count = 0usize;

        // 模拟终端同一行连续打字 300 帧（每次 8 块瓦片）：若简单累加会达到 2400 > total/3，去重后恒为 8
        let typing_line: Vec<DirtyRect> = (0..8u32)
            .map(|c| DirtyRect {
                x: c * 32,
                y: 64,
                width: 32,
                height: 32,
            })
            .collect();
        for _ in 0..300 {
            mark_rects_in_unsynced_grid(&mut grid, &mut count, w, h, cols, &typing_line);
        }
        assert_eq!(count, 8);
        assert!(count * 3 < total, "连续打字不应误触发整屏重同步 IDR");

        // 模拟 Alt+Tab 缓存切窗覆盖上半屏：唯一失步瓦片数立即达到 >= 1/3 屏幕阈值
        mark_rects_in_unsynced_grid(
            &mut grid,
            &mut count,
            w,
            h,
            cols,
            &[DirtyRect {
                x: 0,
                y: 0,
                width: w,
                height: h / 2,
            }],
        );
        assert!(count * 3 >= total, "大范围直通切页后应准确触发 H.264 参考帧重同步");
    }

    #[test]
    fn refine_chunk_only_requests_1ms_burst_when_mature_tiles_remain() {
        let (w, h) = (320u32, 160u32); // 10×5 = 50 tiles
        let (cols, rows) = (10u32, 5u32);
        let mut stamps = vec![0u64; 50];
        // 前 6 块已满 120ms（stamp=100, now=250），最后 2 块刚进入 NV12 未成熟（stamp=220）
        for s in &mut stamps[0..6] {
            *s = 100;
        }
        stamps[48] = 220;
        stamps[49] = 220;

        // 第 1 批限额 4 块：取出 4 块成熟瓦片，还剩 2 块成熟瓦片 -> more_mature=true
        let (c1, rem1, mature1) =
            take_next_mature_refine_chunk(&mut stamps, w, h, cols, rows, 250, 120, 4);
        assert_eq!(c1.len(), 4);
        assert!(rem1);
        assert!(mature1, "仍有已成熟瓦片待排空时应保持 1ms 极速节拍");

        // 第 2 批限额 4 块：取出剩余 2 块成熟瓦片，仅剩 2 块未成熟瓦片 -> rem2=true 但 more_mature=false
        let (c2, rem2, mature2) =
            take_next_mature_refine_chunk(&mut stamps, w, h, cols, rows, 250, 120, 4);
        assert_eq!(c2.len(), 2);
        assert!(rem2, "仍有未满 120ms 的瓦片待后续老化");
        assert!(!mature2, "仅剩未成熟瓦片时应恢复 16ms 常态节拍而非 1ms 空轮询");
    }

    #[tokio::test]
    async fn wrong_pairing_token_does_not_consume_invitation() -> Result<()> {
        use my_remote_net::quic_transport::QuicViewerClient;

        let server = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr();
        let client = QuicViewerClient::new_pinned(server.certificate_fingerprint())?;
        let host = tokio::spawn(async move {
            let auth = HostAuthPolicy::Assistance("expected-token".into());
            let (_, (_, _, hello)) =
                accept_assistance_client(&server, &auth, Duration::from_secs(5)).await?;
            Ok::<_, anyhow::Error>(hello.auth_token)
        });

        let viewer = &client;
        let send_hello = |token: &'static str| async move {
            let conn = viewer.connect(addr).await?;
            let (mut tx, _rx) = conn.open_bi().await?;
            write_framed_msg(
                &mut tx,
                &ClientHello {
                    protocol_version: LEGACY_DESKTOP_PROTOCOL_VERSION,
                    client_name: "Android".into(),
                    client_os: PlatformOs::Other,
                    auth_token: token.into(),
                    preferred_color_mode: ColorMode::Yuv444,
                    preferred_keymap: KeymapProfile::Native,
                },
            )
            .await?;
            Ok::<_, anyhow::Error>(conn)
        };
        let rejected = send_hello("wrong-token").await?;
        timeout(Duration::from_secs(3), rejected.closed()).await?;
        let _accepted = send_hello("expected-token").await?;
        assert_eq!(host.await??, "expected-token");
        Ok(())
    }

    #[tokio::test]
    async fn rejected_connection_does_not_emit_client_disconnected_event() -> Result<()> {
        let server = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr();
        let fp = server.certificate_fingerprint().to_string();

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let disconnected_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dc_cb = disconnected_count.clone();
        let on_event: Arc<dyn Fn(HostStatusEvent) + Send + Sync> = Arc::new(move |ev| {
            if matches!(ev, HostStatusEvent::ClientDisconnected { .. }) {
                dc_cb.fetch_add(1, Ordering::Relaxed);
            }
        });

        let host = tokio::spawn(serve_with_server(
            server,
            HostAuthPolicy::PairingCode("expected-secret".to_string()),
            shutdown_rx,
            Some(on_event),
        ));

        let client = my_remote_net::quic_transport::QuicViewerClient::new_pinned(&fp)?;
        let conn = client.connect(addr).await?;
        let (mut tx, mut rx) = conn.open_bi().await?;
        write_framed_msg(
            &mut tx,
            &ClientHello {
                protocol_version: DESKTOP_PROTOCOL_VERSION,
                client_name: "unauthorized-peer".to_string(),
                client_os: PlatformOs::current(),
                auth_token: "wrong-secret".to_string(),
                preferred_color_mode: ColorMode::BuildToLossless444,
                preferred_keymap: KeymapProfile::Native,
            },
        )
        .await?;
        let welcome: HostWelcome = read_framed_msg_limited(&mut rx, 4096).await?;
        assert!(!welcome.accepted);
        conn.close(0u32.into(), b"done");

        tokio::time::sleep(Duration::from_millis(120)).await;
        let _ = shutdown_tx.send(true);
        let _ = timeout(Duration::from_secs(3), host).await??;

        assert_eq!(
            disconnected_count.load(Ordering::Relaxed),
            0,
            "被拒绝的连接绝不应触发 ClientDisconnected 从而清掉当前正在受控提示"
        );
        Ok(())
    }

    #[test]
    fn host_auto_vdd_for_resolution_triggers_only_when_unsupported_and_driver_ready() {
        let physical_modes = vec![
            DisplayModeInfo {
                width: 2560,
                height: 1440,
                refresh_hz: 100,
            },
            DisplayModeInfo {
                width: 1920,
                height: 1200,
                refresh_hz: 100,
            },
            DisplayModeInfo {
                width: 1920,
                height: 1080,
                refresh_hz: 100,
            },
        ];

        // 物理屏不支持 MacBook 3420×2214 且虚拟屏驱动就绪 -> 应自动切入虚拟屏精确适配
        assert!(should_auto_enable_vdd_for_resolution(
            Some((3420, 2214)),
            &physical_modes,
            true,
            false
        ));
        // 物理屏原生支持 2560×1440 -> 直接切物理屏，不启用虚拟屏
        assert!(!should_auto_enable_vdd_for_resolution(
            Some((2560, 1440)),
            &physical_modes,
            true,
            false
        ));
        // 驱动未安装、正在重载或未请求分辨率时均不触发
        assert!(!should_auto_enable_vdd_for_resolution(
            Some((3420, 2214)),
            &physical_modes,
            false,
            false
        ));
        assert!(!should_auto_enable_vdd_for_resolution(
            Some((3420, 2214)),
            &physical_modes,
            true,
            true
        ));
        assert!(!should_auto_enable_vdd_for_resolution(
            None,
            &physical_modes,
            true,
            false
        ));
        assert!(!should_auto_enable_vdd_for_resolution(
            Some((640, 480)),
            &physical_modes,
            true,
            false
        ));
    }

    #[tokio::test]
    async fn deterministic_teardown_barrier_drops_video_capturer_before_display_teardown(
    ) -> Result<()> {
        use my_remote_net::quic_transport::{QuicHostServer, QuicViewerClient};
        use std::sync::Mutex;

        struct DropOrderCapturer {
            inner: my_remote_media::SyntheticCodeCapturer,
            events: Arc<Mutex<Vec<&'static str>>>,
            first_frame_sent: Arc<AtomicBool>,
        }

        impl ScreenCapturer for DropOrderCapturer {
            fn display_size(&self) -> (u32, u32) {
                self.inner.display_size()
            }

            fn capture_next_frame(
                &mut self,
                timeout_ms: u32,
            ) -> Result<Option<my_remote_media::CapturedFrame>> {
                self.inner.capture_next_frame(timeout_ms)
            }

            fn capture_in_place(
                &mut self,
                timeout_ms: u32,
            ) -> Result<Option<(u64, Vec<DirtyRect>)>> {
                let res = self.inner.capture_in_place(timeout_ms);
                self.first_frame_sent.store(true, Ordering::Release);
                res
            }

            fn latest_bgra(&self) -> &[u8] {
                self.inner.latest_bgra()
            }
        }

        impl Drop for DropOrderCapturer {
            fn drop(&mut self) {
                self.events.lock().unwrap().push("capturer_dropped");
            }
        }

        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let first_frame_sent = Arc::new(AtomicBool::new(false));
        let capturer = Box::new(DropOrderCapturer {
            inner: my_remote_media::SyntheticCodeCapturer::new(320, 180),
            events: events.clone(),
            first_frame_sent: first_frame_sent.clone(),
        });

        let server = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr();
        let client = QuicViewerClient::new_pinned(server.certificate_fingerprint())?;

        let client_task = tokio::spawn(async move {
            let conn = client.connect(addr).await?;
            let mut uni = conn.accept_uni().await?;
            let _pkt: VideoFramePacket = read_framed_msg(&mut uni).await?;
            tokio::time::sleep(Duration::from_millis(80)).await;
            conn.close(0u32.into(), b"done");
            Ok::<_, anyhow::Error>(())
        });

        let conn = server.accept().await.context("listener closed")?.await?;
        let mut stream = conn.open_uni().await?;

        let stop = Arc::new(AtomicBool::new(false));
        let video_workers = TaskTracker::new();
        let settings = VideoSettings {
            mode: Arc::new(AtomicU8::new(color_mode_to_u8(ColorMode::Yuv444))),
            last_input_us: Arc::new(AtomicU64::new(now_us())),
            left_button_down: Arc::new(AtomicBool::new(false)),
            quality_by_display: Arc::from([]),
            baked_cursors: Arc::new(Mutex::new(std::collections::HashMap::new())),
            stop: stop.clone(),
            video_workers: video_workers.clone(),
        };

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let ready_flag = first_frame_sent.clone();
        tokio::spawn(async move {
            while !ready_flag.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let _ = shutdown_tx.send(true);
        });

        // 模拟真实会话 tokio::select! 在采集运行中被外部断连/关闭打断
        let _ = tokio::select! {
            res = video(
                &mut stream,
                capturer,
                settings,
                VideoOutput::Primary {
                    force_idr: Arc::new(AtomicBool::new(false)),
                    desktop_size: Arc::new(AtomicU64::new((320u64 << 32) | 180u64)),
                    display_epoch: Arc::new(AtomicU64::new(0)),
                    primary_is_hdr: Arc::new(AtomicBool::new(false)),
                    auto_vdd_active: Arc::new(AtomicBool::new(false)),
                    capture_warning: Arc::new(Mutex::new(None)),
                    default_desktop_frame_ready: Arc::new(AtomicBool::new(true)),
                },
            ) => res,
            _ = shutdown_rx.changed() => Ok(()),
        };

        // 确定性顺序关闭栅栏：先置 stop 并同步等待 video_workers 彻底退出，再执行显示收尾！
        stop.store(true, Ordering::Release);
        video_workers.close();
        timeout(Duration::from_millis(1500), video_workers.wait())
            .await
            .context("video_workers 未在超时内退出")?;
        events.lock().unwrap().push("display_teardown");

        let _ = timeout(Duration::from_secs(3), client_task).await;
        assert_eq!(
            *events.lock().unwrap(),
            vec!["capturer_dropped", "display_teardown"],
            "视频采集器必须先于显示/虚拟屏收尾彻底释放"
        );
        Ok(())
    }
}
