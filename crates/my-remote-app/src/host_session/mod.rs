//! 被控端桌面会话子系统 (`host_session/`)
//!
//! 职责拆分：
//! - `mod.rs`：服务入口、鉴权策略、连接接收入口与对齐的关闭超时预算；
//! - `handshake.rs`：QUIC 握手认证、键盘映射协商与平台采集器构建；
//! - `session.rs`：单一 `CancellationToken` + `TaskTracker` 编排的会话全生命周期与并行确定性关闭栅栏；
//! - `control_router.rs`：Stream 0 控制消息分发（分辨率/DPI/虚拟屏/隐私/质量/剪贴板/SAS）；
//! - `input_pipeline.rs`：Stream 1 高优键鼠接收与独立纯净 OS 注入线程；
//! - `video_pipeline.rs`：硬件 H.264 + 4:4:4 共享字典无损 Build-to-Lossless 混合视频管线；
//! - `monitors.rs`：多副屏热枚举、分辨率切换与子通道复用（含文件传输路由）。

mod audio_pipeline;
mod control_router;
mod handshake;
mod input_pipeline;
mod monitors;
mod preview;
mod session;
mod slot;
mod video_pipeline;
#[cfg(any(target_os = "linux", all(test, unix)))]
mod wayland;

pub use slot::{HostServerControl, HostSessionSlot};

use anyhow::{Context, Result};
use my_remote_net::quic_transport::QuicHostServer;
use my_remote_proto::DisplayModeInfo;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::timeout;

#[cfg(windows)]
use windows::Win32::UI::HiDpi::*;

pub const WRONG_PASSWORD_MARKER: &str = "WRONG_PASSWORD";

/// 单次服务器停止时等待活跃会话完成优雅收尾的超时预算（3,200ms）：
/// 严格小于 Windows `ManagedWorker::stop_and_close_async` 的 4,500ms 预算，确保不会触发 `TerminateProcess` 拦腰截断。
const SERVER_SHUTDOWN_GRACE_MS: u64 = 3_200;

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

/// 被控端运行状态通知（供 GUI 与系统服务显示当前是否被远端控制）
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

#[inline]
pub(super) fn lock_unpoisoned<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[inline]
pub(super) fn read_unpoisoned<T>(rw: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    rw.read().unwrap_or_else(|e| e.into_inner())
}

#[inline]
pub(super) fn write_unpoisoned<T>(rw: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    rw.write().unwrap_or_else(|e| e.into_inner())
}

#[cfg(windows)]
pub fn physical_pixels() -> Result<()> {
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_err() {
            anyhow::ensure!(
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

    serve_with_server(
        server,
        HostAuthPolicy::PairingCode(token),
        rx,
        None,
        Arc::new(HostSessionSlot::new()),
    )
    .await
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

/// Windows 系统服务集成模式启动桌面被控端（支持优雅停止与状态回调）
#[cfg(windows)]
pub async fn run_host_server(
    bind: SocketAddr,
    auth: HostAuthPolicy,
    shutdown: watch::Receiver<bool>,
    on_event: Option<Arc<dyn Fn(HostStatusEvent) + Send + Sync>>,
) -> Result<()> {
    let slot = Arc::new(HostSessionSlot::new());
    run_host_server_with_slot(bind, auth, shutdown, on_event, slot).await
}

/// 创建被控端会话槽与外部控制句柄（支持本机一键断开当前远控连接）
pub fn create_host_control() -> (Arc<HostSessionSlot>, HostServerControl) {
    let slot = Arc::new(HostSessionSlot::new());
    let ctrl = HostServerControl::new(Arc::clone(&slot));
    (slot, ctrl)
}

pub async fn run_host_server_with_slot(
    bind: SocketAddr,
    auth: HostAuthPolicy,
    shutdown: watch::Receiver<bool>,
    on_event: Option<Arc<dyn Fn(HostStatusEvent) + Send + Sync>>,
    slot: Arc<HostSessionSlot>,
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
    serve_with_server(server, auth, shutdown, on_event, slot).await
}

pub(crate) async fn serve_mobile(
    connection: &my_remote_net::quic_transport::QuicConnection,
    credential: String,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    if *shutdown.borrow() {
        return Ok(());
    }
    let hello = tokio::select! {
        biased;
        _ = shutdown.changed() => return Ok(()),
        result = handshake::read_client_hello(connection) => result?,
    };
    let auth = HostAuthPolicy::Assistance(credential);
    let announced = AtomicBool::new(false);
    session::session_with_hello(
        connection,
        hello,
        &auth,
        Arc::new(HostSessionSlot::new()),
        shutdown,
        None,
        &announced,
    ).await
}

pub(crate) async fn serve_assistance(
    server: &QuicHostServer,
    token: String,
    invitation_lifetime: Duration,
    shutdown: watch::Receiver<bool>,
    on_event: Arc<dyn Fn(HostStatusEvent) + Send + Sync>,
) -> Result<()> {
    let auth = HostAuthPolicy::Assistance(token);
    let (conn, hello) = handshake::accept_assistance_client(server, &auth, invitation_lifetime).await?;
    let announced = AtomicBool::new(false);
    session::session_with_hello(
        &conn,
        hello,
        &auth,
        Arc::new(HostSessionSlot::new()),
        shutdown,
        Some(on_event),
        &announced,
    )
    .await
}

/// 手机无线扩展副屏专用接收入口：不改动电脑物理主屏，动态挂载虚拟副屏供手机显示与触控
pub(crate) async fn serve_assistance_extended_display(
    server: &QuicHostServer,
    token: String,
    invitation_lifetime: Duration,
    shutdown: watch::Receiver<bool>,
    on_event: Arc<dyn Fn(HostStatusEvent) + Send + Sync>,
) -> Result<()> {
    let auth = HostAuthPolicy::Assistance(token);
    let (conn, (tx, rx, mut hello)) =
        handshake::accept_assistance_client(server, &auth, invitation_lifetime).await?;
    if !matches!(
        hello.session_mode,
        my_remote_proto::SessionMode::ExtendedDisplay { .. }
    ) {
        hello.session_mode = my_remote_proto::SessionMode::ExtendedDisplay {
            width: 1920,
            height: 1080,
            dpi_scale: 100,
        };
    }
    let announced = AtomicBool::new(false);
    session::session_with_hello(
        &conn,
        (tx, rx, hello),
        &auth,
        Arc::new(HostSessionSlot::new()),
        shutdown,
        Some(on_event),
        &announced,
    )
    .await
}

async fn serve_with_server(
    server: QuicHostServer,
    auth: HostAuthPolicy,
    mut shutdown: watch::Receiver<bool>,
    on_event: Option<Arc<dyn Fn(HostStatusEvent) + Send + Sync>>,
    slot: Arc<HostSessionSlot>,
) -> Result<()> {
    let local_addr = server.local_addr();
    if let Some(cb) = &on_event {
        cb(HostStatusEvent::Listening(local_addr));
    }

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
                        let res = session::run_session(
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

    let _ = timeout(Duration::from_millis(SERVER_SHUTDOWN_GRACE_MS), async {
        while sessions.join_next().await.is_some() {}
    })
    .await;
    sessions.shutdown().await;
    server.shutdown(Duration::from_millis(300)).await;
    if let Some(cb) = &on_event {
        cb(HostStatusEvent::Stopped);
    }
    Ok(())
}

/// 纯逻辑判定：当主控端请求切换目标分辨率 `(tw, th)` 时，若当前显示器模式表中不存在精确匹配项，
/// 且远端 Parsec 虚拟显示器驱动已就绪且未处于安装/重载中，则自动切入「仅用虚拟屏」精确适配。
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

#[cfg(test)]
mod tests {
    use super::*;
    use my_remote_proto::*;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn wrong_pairing_token_does_not_consume_invitation() -> Result<()> {
        use my_remote_net::quic_transport::QuicViewerClient;

        let server = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr();
        let client = QuicViewerClient::new_pinned(server.certificate_fingerprint())?;
        let host = tokio::spawn(async move {
            let auth = HostAuthPolicy::Assistance("expected-token".into());
            let (_, (_, _, hello)) =
                handshake::accept_assistance_client(&server, &auth, Duration::from_secs(5)).await?;
            Ok::<_, anyhow::Error>(hello.auth_token)
        });

        let viewer = &client;
        let send_hello = |token: &'static str| async move {
            let conn = viewer.connect(addr).await?;
            let (mut tx, _rx) = conn.open_bi().await?;
            write_framed_msg(
                &mut tx,
                &ClientHello {
                    protocol_version: DESKTOP_PROTOCOL_VERSION,
                    client_name: "Android".into(),
                    client_os: PlatformOs::Other,
                    auth_token: token.into(),
                    preferred_color_mode: ColorMode::Yuv444,
                    preferred_keymap: KeymapProfile::Native,
                    force_takeover: false,
                    session_mode: SessionMode::Desktop,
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
        let disconnected_count = Arc::new(AtomicUsize::new(0));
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
            Arc::new(HostSessionSlot::new()),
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
                force_takeover: false,
                session_mode: SessionMode::Desktop,
            },
        )
        .await?;
        let welcome: HostWelcome = read_framed_msg_limited(&mut rx, 4096).await?;
        assert!(!welcome.accepted);
        conn.close(0u32.into(), b"done");

        tokio::time::sleep(Duration::from_millis(120)).await;
        let _ = shutdown_tx.send(true);
        let _ = timeout(Duration::from_secs(3), host).await??;

        assert_eq!(disconnected_count.load(Ordering::Relaxed), 0);
        Ok(())
    }

    #[tokio::test]
    async fn preview_request_is_routed_without_creating_a_session() -> Result<()> {
        let server = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr();
        let fp = server.certificate_fingerprint().to_string();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let connected = Arc::new(AtomicUsize::new(0));
        let connected_cb = connected.clone();
        let on_event: Arc<dyn Fn(HostStatusEvent) + Send + Sync> = Arc::new(move |ev| {
            if matches!(ev, HostStatusEvent::ClientConnected { .. }) {
                connected_cb.fetch_add(1, Ordering::Relaxed);
            }
        });
        let host = tokio::spawn(serve_with_server(
            server,
            HostAuthPolicy::PairingCode("expected-secret".to_string()),
            shutdown_rx,
            Some(on_event),
            Arc::new(HostSessionSlot::new()),
        ));

        let client = my_remote_net::quic_transport::QuicViewerClient::new_pinned(&fp)?;
        let conn = client.connect(addr).await?;
        let (mut tx, mut rx) = conn.open_bi().await?;
        write_framed_msg(
            &mut tx,
            &DesktopPreviewRequest::new("viewer".into(), "wrong-secret".into(), 960, 540),
        )
        .await?;
        let resp: DesktopPreviewResponse =
            timeout(Duration::from_secs(5), read_framed_msg(&mut rx)).await??;
        assert_eq!(resp.preview_protocol, DESKTOP_PREVIEW_PROTOCOL);
        assert_eq!(resp.status, DesktopPreviewStatus::Unauthorized);
        assert!(resp.jpeg.is_empty());
        conn.close(0u32.into(), b"done");

        tokio::time::sleep(Duration::from_millis(120)).await;
        let _ = shutdown_tx.send(true);
        let _ = timeout(Duration::from_secs(4), host).await??;
        assert_eq!(connected.load(Ordering::Relaxed), 0);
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
                height: 1080,
                refresh_hz: 100,
            },
        ];

        assert!(should_auto_enable_vdd_for_resolution(
            Some((3420, 2214)),
            &physical_modes,
            true,
            false
        ));
        assert!(!should_auto_enable_vdd_for_resolution(
            Some((2560, 1440)),
            &physical_modes,
            true,
            false
        ));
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

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "Requires an unlocked Windows desktop; moves the pointer one pixel and injects F24 on loopback"]
    async fn paired_loopback_releases_real_key_on_disconnect() -> Result<()> {
        use my_remote_net::quic_transport::QuicViewerClient;
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_F24};
        use windows::Win32::UI::WindowsAndMessaging::{GetPhysicalCursorPos, SetPhysicalCursorPos};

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
            session::run_session(
                &conn,
                &policy,
                Arc::new(HostSessionSlot::new()),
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
                force_takeover: false,
                session_mode: SessionMode::Desktop,
            },
        )
        .await?;
        let welcome: HostWelcome = read_framed_msg(&mut rx).await?;
        anyhow::ensure!(welcome.accepted, "{:?}", welcome.reason);
        let mut video_stream = conn.accept_uni().await?;
        let frame: VideoFramePacket =
            timeout(Duration::from_secs(10), read_framed_msg(&mut video_stream)).await??;
        let mut decoder = my_remote_media::tile_codec::Tile444Decoder::new();
        decoder.apply_packet(&frame)?;
        assert_eq!(
            decoder.dimensions(),
            (welcome.display_width, welcome.display_height)
        );
        let is_down = || unsafe { GetAsyncKeyState(VK_F24.0.into()) < 0 };
        anyhow::ensure!(!is_down(), "F24 is already held");
        let mut input = conn.open_uni().await?;
        let position = || -> Result<POINT> {
            let mut point = POINT::default();
            unsafe {
                GetPhysicalCursorPos(&mut point)?;
            }
            Ok(point)
        };
        let before = position()?;
        anyhow::ensure!(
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

    #[tokio::test]
    async fn host_session_slot_takeover_kicks_active_and_hands_over_cleanly() -> Result<()> {
        let slot = Arc::new(HostSessionSlot::new());
        let addr_a: SocketAddr = "127.0.0.1:41001".parse()?;
        let addr_b: SocketAddr = "127.0.0.1:41002".parse()?;

        let (guard_a, kick_rx_a) = slot
            .acquire("PC-A".to_string(), addr_a, false)
            .await
            .expect("first acquire should succeed");
        assert_eq!(slot.active_client_name().as_deref(), Some("PC-A"));

        // 不带 force_takeover 必须立即返回被 PC-A 占用
        let busy = slot
            .acquire("PC-B".to_string(), addr_b, false)
            .await
            .err()
            .expect("non-force acquire must report busy");
        assert_eq!(busy.occupied_by, "PC-A");

        // 模拟 PC-A 收到 KickNotice 后优雅释放槽位
        let a_task = tokio::spawn(async move {
            let notice = timeout(Duration::from_secs(2), kick_rx_a)
                .await
                .expect("kick wait timed out")
                .expect("kick channel closed");
            assert_eq!(notice.by_client, "PC-B");
            assert!(notice.reason.contains("PC-B"));
            guard_a.release().await;
        });

        let (guard_b, _kick_rx_b) = slot
            .acquire("PC-B".to_string(), addr_b, true)
            .await
            .expect("force takeover should succeed after old guard releases");
        a_task.await?;
        assert_eq!(slot.active_client_name().as_deref(), Some("PC-B"));
        guard_b.release().await;
        assert_eq!(slot.active_client_name(), None);
        Ok(())
    }

    #[tokio::test]
    async fn host_control_disconnect_kicks_active_controller_over_loopback_quic() -> Result<()> {
        let server = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr();
        let fp = server.certificate_fingerprint().to_string();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let slot = Arc::new(HostSessionSlot::new());
        let (guard_a, kick_rx_a) = slot
            .acquire("PC-OCCUPY".to_string(), "127.0.0.1:41010".parse()?, false)
            .await
            .expect("occupy slot");

        let a_task = tokio::spawn(async move {
            let notice = timeout(Duration::from_secs(3), kick_rx_a)
                .await
                .expect("kick notice timeout")
                .expect("kick rx dropped");
            assert_eq!(notice.by_client, "PC-MANAGER");
            guard_a.release().await;
        });

        let host = tokio::spawn(serve_with_server(
            server,
            HostAuthPolicy::PairingCode("valid-token".to_string()),
            shutdown_rx,
            None,
            Arc::clone(&slot),
        ));

        let client = my_remote_net::quic_transport::QuicViewerClient::new_pinned(&fp)?;

        // 1. 错误 token 必须被拒绝且不踢出当前控制端
        let conn1 = client.connect(addr).await?;
        let (mut tx1, mut rx1) = conn1.open_bi().await?;
        write_framed_msg(
            &mut tx1,
            &HostControlRequest::disconnect_active("PC-INTRUDER".into(), "bad-token".into()),
        )
        .await?;
        let resp1: HostControlResponse =
            timeout(Duration::from_secs(3), read_framed_msg_limited(&mut rx1, 4096)).await??;
        assert_eq!(resp1.control_protocol, HOST_CONTROL_PROTOCOL);
        assert_eq!(resp1.status, HostControlStatus::Unauthorized);
        assert_eq!(slot.active_client_name().as_deref(), Some("PC-OCCUPY"));
        conn1.close(0u32.into(), b"done");

        // 2. 合法 token 必须断开 PC-OCCUPY 并返回其名称
        let conn2 = client.connect(addr).await?;
        let (mut tx2, mut rx2) = conn2.open_bi().await?;
        write_framed_msg(
            &mut tx2,
            &HostControlRequest::disconnect_active("PC-MANAGER".into(), "valid-token".into()),
        )
        .await?;
        let resp2: HostControlResponse =
            timeout(Duration::from_secs(3), read_framed_msg_limited(&mut rx2, 4096)).await??;
        assert_eq!(resp2.control_protocol, HOST_CONTROL_PROTOCOL);
        assert_eq!(resp2.status, HostControlStatus::Ok);
        assert_eq!(resp2.disconnected_client.as_deref(), Some("PC-OCCUPY"));
        conn2.close(0u32.into(), b"done");
        a_task.await?;
        assert_eq!(slot.active_client_name(), None);

        // 3. 再次调用应返回 NoActiveSession
        let conn3 = client.connect(addr).await?;
        let (mut tx3, mut rx3) = conn3.open_bi().await?;
        write_framed_msg(
            &mut tx3,
            &HostControlRequest::disconnect_active("PC-MANAGER".into(), "valid-token".into()),
        )
        .await?;
        let resp3: HostControlResponse =
            timeout(Duration::from_secs(3), read_framed_msg_limited(&mut rx3, 4096)).await??;
        assert_eq!(resp3.status, HostControlStatus::NoActiveSession);
        conn3.close(0u32.into(), b"done");

        let _ = shutdown_tx.send(true);
        let _ = timeout(Duration::from_secs(4), host).await??;
        Ok(())
    }
}
