//! 单个被控端远控会话编排器：
//! - 统一采用单一 `CancellationToken` + `TaskTracker` 监管全部子任务、阻塞工作线程与专用 OS 线程；
//! - 确定性并行收尾栅栏：
//!   1. 广播 `cancel.cancel()`，同步并行回收视频/显示任务 (`video_workers`)、光标巡检线程与剪贴板流；
//!   2. 由 `HostDisplayCoordinator` 独占卸载会话虚拟屏并按面板类型条件恢复物理屏；
//!   3. 并行在 `spawn_blocking` 中完成隐私锁屏撤罩与剪贴板线程退出（绝不在 Tokio 异步线程上同步 `join()`）。

use super::audio_pipeline::HostAudioController;
use super::control_router::{enrich_vdd_snapshot, run_control_reader, ControlContext};
use super::handshake::{
    create_capturer_for_mode, read_host_request, resolve_keymap, verify_auth, ClientHandshake,
    HostRequest,
};
use super::input_pipeline::{run_input_pipeline, InputPipelineContext};
use super::monitors;
use super::slot::{HostSessionSlot, SlotBusyError};
use super::video_pipeline::{
    color_mode_to_u8, is_current_cursor_baked, u8_to_color_mode, video, BakedCursorMap,
    VideoOutput, VideoSettings,
};
use super::{lock_unpoisoned, read_unpoisoned, HostAuthPolicy, HostStatusEvent};
use crate::config::local_hostname;
use crate::privacy::SessionPrivacyController;
use anyhow::{anyhow, Result};
#[cfg(target_os = "linux")]
use anyhow::Context;
use my_remote_media::cursor_capture::CursorMonitor;
#[cfg(windows)]
use my_remote_media::display_orchestrator::EnableExclusiveOutcome;
use my_remote_media::display_orchestrator::HostDisplayCoordinator;
use my_remote_net::quic_transport::QuicConnection;
use my_remote_proto::{
    write_framed_msg, ControlMsg, HostCapabilities, HostWelcome, LinkMode, NatType, PlatformOs,
    RemoteMonitor, SessionHudSnapshot, SessionMode, StreamQuality, DESKTOP_PROTOCOL_VERSION,
    MAX_ADDITIONAL_DISPLAYS,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

#[cfg(target_os = "linux")]
use my_remote_input::linux::LinuxX11Injector;

pub(super) async fn run_session(
    conn: &QuicConnection,
    auth: &HostAuthPolicy,
    slot: Arc<HostSessionSlot>,
    session_shutdown: watch::Receiver<bool>,
    on_event: Option<Arc<dyn Fn(HostStatusEvent) + Send + Sync>>,
    announced_connected: &AtomicBool,
) -> Result<()> {
    let hello = match read_host_request(conn).await? {
        HostRequest::Desktop(hello) => hello,
        HostRequest::Preview { tx, request } => {
            return super::preview::serve_preview(conn, tx, request, auth, &slot).await;
        }
        HostRequest::Control { tx, request } => {
            return super::preview::serve_host_control(conn, tx, request, auth, &slot).await;
        }
    };
    session_with_hello(
        conn,
        hello,
        auth,
        slot,
        session_shutdown,
        on_event,
        announced_connected,
    )
    .await
}

pub(super) async fn session_with_hello(
    conn: &QuicConnection,
    (mut ctrl_tx, ctrl_rx, hello): ClientHandshake,
    auth: &HostAuthPolicy,
    slot: Arc<HostSessionSlot>,
    mut session_shutdown: watch::Receiver<bool>,
    on_event: Option<Arc<dyn Fn(HostStatusEvent) + Send + Sync>>,
    announced_connected: &AtomicBool,
) -> Result<()> {
    let keymap = resolve_keymap(&hello);
    let session_mode = hello.session_mode;
    let is_extended_display = matches!(session_mode, SessionMode::ExtendedDisplay { .. });
    let mut busy_by: Option<String> = None;

    #[cfg(target_os = "linux")]
    let portal = !is_extended_display && crate::is_wayland();
    #[cfg(not(target_os = "linux"))]
    let portal = false;
    #[cfg(target_os = "linux")]
    let pointer = super::wayland::PointerSlot::default();
    let setup = async {
        verify_auth(auth, &hello)?;
        let (slot_guard, kick_rx) = match slot
            .acquire(
                hello.client_name.clone(),
                conn.remote_address(),
                hello.force_takeover,
            )
            .await
        {
            Ok(pair) => pair,
            Err(SlotBusyError { occupied_by }) => {
                busy_by = Some(occupied_by.clone());
                return Err(anyhow!("已有主控端「{occupied_by}」正在控制本机"));
            }
        };

        #[cfg(target_os = "linux")]
        let restore_scope = match auth {
            HostAuthPolicy::MeshTrusted { network_token, .. } if portal => {
                super::wayland::restore_scope(network_token, conn.remote_address().ip())
            }
            _ => None,
        };
        #[cfg(target_os = "linux")]
        let setup_pointer = pointer.clone();
        #[cfg(target_os = "linux")]
        let setup_conn = conn.clone();
        #[cfg(target_os = "linux")]
        let setup_shutdown = session_shutdown.clone();
        #[cfg(target_os = "linux")]
        let (capture, initial_area, display_coord, linux_injector) =
            tokio::task::spawn_blocking(move || {
                let auto_vdd =
                    crate::config::AppConfig::load_effective_for_host().auto_virtual_display;
                let display_coord = Arc::new(HostDisplayCoordinator::new(auto_vdd));
                if portal {
                    let (cap, inj) = super::wayland::open(keymap, restore_scope, setup_pointer, || {
                        setup_conn.close_reason().is_some() || *setup_shutdown.borrow()
                    })?;
                    return Ok::<_, anyhow::Error>((cap, None, display_coord, inj));
                }
                let (cap, area) = create_capturer_for_mode(&display_coord, session_mode)?;
                let inj = LinuxX11Injector::new(keymap, cap.display_size()).context(
                    "Linux X11 远程键鼠输入不可用（请确认 X11 已启用 XTest 扩展并安装 libxtst6）",
                )?;
                let inj: Box<dyn my_remote_input::InputInjector> = Box::new(inj);
                Ok((cap, area, display_coord, inj))
            })
            .await??;
        #[cfg(not(target_os = "linux"))]
        let (capture, initial_area, display_coord) = tokio::task::spawn_blocking(move || {
            let auto_vdd =
                crate::config::AppConfig::load_effective_for_host().auto_virtual_display;
            let display_coord = Arc::new(HostDisplayCoordinator::new(auto_vdd));
            #[cfg(windows)]
            my_remote_input::win32::wake_display();
            #[cfg(target_os = "macos")]
            let screen_ok = {
                my_remote_input::macos::wake_display();
                my_remote_media::macos_capture::has_screen_capture_access()
            };
            let (cap, area) = create_capturer_for_mode(&display_coord, session_mode)?;
            #[cfg(target_os = "macos")]
            {
                let _ = my_remote_input::macos::ensure_accessibility_or_open_settings(screen_ok);
            }
            Ok::<_, anyhow::Error>((cap, area, display_coord))
        })
        .await??;
        #[cfg(target_os = "linux")]
        {
            Ok::<_, anyhow::Error>((
                slot_guard,
                kick_rx,
                capture,
                initial_area,
                display_coord,
                linux_injector,
            ))
        }
        #[cfg(not(target_os = "linux"))]
        {
            Ok::<_, anyhow::Error>((slot_guard, kick_rx, capture, initial_area, display_coord))
        }
    }
    .await;

    #[cfg(target_os = "linux")]
    let (width, height) = setup
        .as_ref()
        .map(|(_, _, c, _, _, _)| c.display_size())
        .unwrap_or_default();
    #[cfg(not(target_os = "linux"))]
    let (width, height) = setup
        .as_ref()
        .map(|(_, _, c, _, _)| c.display_size())
        .unwrap_or_default();

    let trusted_session = !matches!(auth, HostAuthPolicy::Assistance(_)) && !is_extended_display;
    let host_cfg = crate::config::AppConfig::load_effective_for_host();
    let allow_file_transfer = trusted_session
        && matches!(auth, HostAuthPolicy::MeshTrusted { .. })
        && host_cfg.allow_file_transfer;
    let capabilities = HostCapabilities {
        multi_monitor: trusted_session && !portal,
        stream_quality: true,
        file_transfer: allow_file_transfer,
        virtual_display: trusted_session && !portal,
        secondary_resolution: trusted_session && !portal,
        clipboard_bulk: trusted_session,
        remote_audio: trusted_session,
        remote_mic: trusted_session,
        session_takeover: true,
        extended_display_session: !portal,
    };

    let active_mode = hello.preferred_color_mode;
    let welcome = HostWelcome {
        accepted: setup.is_ok(),
        reason: setup.as_ref().err().map(|e| format!("{e:#}")),
        protocol_version: DESKTOP_PROTOCOL_VERSION,
        host_name: local_hostname(),
        host_os: PlatformOs::current(),
        display_width: width,
        display_height: height,
        active_color_mode: active_mode,
        capabilities,
        busy_by,
    };
    write_framed_msg(&mut ctrl_tx, &welcome).await?;
    if !welcome.accepted {
        ctrl_tx.finish()?;
        let _ = timeout(Duration::from_secs(2), ctrl_tx.stopped()).await;
    }
    #[cfg(target_os = "linux")]
    let (slot_guard, mut kick_rx, capture, initial_area, display_coord, linux_injector) = setup?;
    #[cfg(not(target_os = "linux"))]
    let (slot_guard, mut kick_rx, capture, initial_area, display_coord) = setup?;
    #[cfg(windows)]
    let _awake_guard = my_remote_input::win32::DisplayAwakeGuard::acquire();
    #[cfg(target_os = "macos")]
    let _awake_guard = my_remote_input::macos::DisplayAwakeGuard::acquire();

    // 统一会话级取消令牌与任务追踪器
    let cancel = CancellationToken::new();
    let _cancel_drop_guard = cancel.clone().drop_guard();
    let video_workers = TaskTracker::new();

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
    let force_idr = Arc::new(AtomicBool::new(false));
    let last_input_us = Arc::new(AtomicU64::new(crate::now_us()));
    let left_button_down = Arc::new(AtomicBool::new(false));
    let active_desktop_size = Arc::new(AtomicU64::new(((width as u64) << 32) | (height as u64)));
    let display_epoch = Arc::new(AtomicU64::new(0));
    let primary_is_hdr = Arc::new(AtomicBool::new(capture.is_hdr_active()));
    let auto_vdd_active = Arc::new(AtomicBool::new(
        display_coord.is_auto_fallback_active() || capture.is_auto_virtual_display_active(),
    ));
    let (capture_warning_tx, _capture_warning_rx) =
        watch::channel(capture.capture_health_warning());
    let capture_warning = Arc::new(capture_warning_tx);
    let default_desktop_frame_ready = Arc::new(AtomicBool::new(!capture.is_on_secure_desktop()));

    let local_privacy_abort = Arc::new(AtomicBool::new(false));
    let abort_for_init = local_privacy_abort.clone();
    let init_priv_curtain = trusted_session && host_cfg.privacy_mode_default;
    let init_auto_lock = trusted_session && host_cfg.auto_lock_on_disconnect;
    let privacy_ctrl = Arc::new(Mutex::new(
        tokio::task::spawn_blocking(move || {
            SessionPrivacyController::new(init_priv_curtain, init_auto_lock, abort_for_init)
        })
        .await?,
    ));

    let (ctrl_out_tx, mut ctrl_out_rx) = mpsc::channel::<ControlMsg>(64);
    let primary_input_area: Option<monitors::InputArea> =
        is_extended_display.then(|| Arc::new(Mutex::new(initial_area)));

    let audio_ctrl = HostAudioController::new(
        trusted_session,
        is_extended_display,
        ctrl_out_tx.clone(),
        cancel.clone(),
    );

    let clipboard_sync = trusted_session.then(|| {
        Arc::new(crate::clipboard::ClipboardSyncHandle::start(
            ctrl_out_tx.clone(),
            false,
            true,
            "host",
        ))
    });

    let file_server = if allow_file_transfer {
        Some(crate::file_transfer::Server::new(cancel.clone()).await)
    } else {
        None
    };

    let initial_monitors = if trusted_session {
        tokio::task::spawn_blocking(monitors::available)
            .await
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let display_catalog: monitors::DisplayCatalog = Arc::new(RwLock::new(initial_monitors));
    let inputs = monitors::DisplayInputs::default();
    let quality_by_display: Arc<[_]> = (0..=MAX_ADDITIONAL_DISPLAYS)
        .map(|_| watch::channel(StreamQuality::default()).0)
        .collect();
    let baked_cursors: BakedCursorMap = Arc::new(Mutex::new(HashMap::new()));

    let video_settings = VideoSettings {
        mode: mode_atomic.clone(),
        last_input_us: last_input_us.clone(),
        left_button_down: left_button_down.clone(),
        quality_by_display: quality_by_display.clone(),
        baked_cursors: baked_cursors.clone(),
        cancel: cancel.clone(),
        video_workers: video_workers.clone(),
    };
    let secondary_video = video_settings.clone();

    {
        let initial_list: Vec<RemoteMonitor> = read_unpoisoned(&display_catalog)
            .iter()
            .map(|(monitor, _)| *monitor)
            .collect();
        if !initial_list.is_empty() {
            let _ = ctrl_out_tx.try_send(ControlMsg::MonitorList(initial_list));
        }
    }

    let substream_task = if trusted_session || file_server.is_some() {
        let sub_conn = conn.clone();
        let cat_serve = display_catalog.clone();
        let inputs_serve = inputs.clone();
        let clip_serve = clipboard_sync.clone();
        let audio_serve = trusted_session.then(|| audio_ctrl.clone());
        Some(tokio::spawn(async move {
            let _ = monitors::serve_substreams(
                &sub_conn,
                trusted_session,
                cat_serve,
                inputs_serve,
                secondary_video,
                clip_serve,
                file_server,
                audio_serve,
            )
            .await;
        }))
    } else {
        None
    };

    if trusted_session {
        let initial_snap = display_coord.display_snapshot((width, height));
        let _ = ctrl_out_tx.try_send(ControlMsg::DisplayState(initial_snap));
        let initial_priv = lock_unpoisoned(&privacy_ctrl).snapshot();
        let _ = ctrl_out_tx.try_send(ControlMsg::PrivacyState(initial_priv));
        let initial_warn = capture_warning.borrow().clone();
        let initial_vdd = enrich_vdd_snapshot(
            display_coord.vdd_snapshot(primary_is_hdr.load(Ordering::Relaxed)),
            initial_warn,
        );
        let _ = ctrl_out_tx.try_send(ControlMsg::VirtualDisplayState(initial_vdd));
        let audio_init = audio_ctrl.clone();
        tokio::spawn(async move {
            audio_init.push_state().await;
        });
    }

    let ctrl_writer_task = tokio::spawn(async move {
        while let Some(msg) = ctrl_out_rx.recv().await {
            write_framed_msg(&mut ctrl_tx, &msg).await?;
        }
        let _ = ctrl_tx.finish();
        Ok::<(), anyhow::Error>(())
    });

    let host_telemetry = run_host_telemetry(
        conn.clone(),
        ctrl_out_tx.clone(),
        mode_atomic.clone(),
        active_desktop_size.clone(),
        cancel.clone(),
    );

    let control_reader = run_control_reader(
        ctrl_rx,
        ControlContext {
            trusted_session,
            cancel: cancel.clone(),
            workers: video_workers.clone(),
            ctrl_out_tx: ctrl_out_tx.clone(),
            mode_atomic: mode_atomic.clone(),
            force_idr: force_idr.clone(),
            active_desktop_size: active_desktop_size.clone(),
            display_epoch: display_epoch.clone(),
            quality_by_display: quality_by_display.clone(),
            display_coord: display_coord.clone(),
            display_catalog: display_catalog.clone(),
            privacy_ctrl: privacy_ctrl.clone(),
            primary_is_hdr: primary_is_hdr.clone(),
            capture_warning: capture_warning.clone(),
            clipboard_sync: clipboard_sync.clone(),
            audio_ctrl: audio_ctrl.clone(),
        },
    );

    let (cursor_thread, cursor_watcher) = spawn_cursor_and_status_watcher(WatcherContext {
        #[cfg(target_os = "linux")]
        pointer,
        trusted_session,
        cancel: cancel.clone(),
        ctrl_out_tx: ctrl_out_tx.clone(),
        display_epoch: display_epoch.clone(),
        baked_cursors: baked_cursors.clone(),
        privacy_ctrl: privacy_ctrl.clone(),
        local_abort: local_privacy_abort.clone(),
        primary_is_hdr: primary_is_hdr.clone(),
        auto_vdd_active: auto_vdd_active.clone(),
        capture_warning: capture_warning.clone(),
        display_coord: display_coord.clone(),
        display_catalog: display_catalog.clone(),
        active_desktop_size: active_desktop_size.clone(),
        #[cfg(windows)]
        default_desktop_frame_ready: default_desktop_frame_ready.clone(),
        #[cfg(windows)]
        force_idr: force_idr.clone(),
        #[cfg(windows)]
        workers: video_workers.clone(),
        #[cfg(windows)]
        rt_handle: tokio::runtime::Handle::current(),
    });

    let input = run_input_pipeline(
        conn,
        InputPipelineContext {
            #[cfg(not(target_os = "linux"))]
            keymap,
            init_size: (width, height),
            last_input_us: last_input_us.clone(),
            left_button_down: left_button_down.clone(),
            active_desktop_size: active_desktop_size.clone(),
            inputs: inputs.clone(),
            primary_input_area: primary_input_area.clone(),
            cancel: cancel.clone(),
            #[cfg(target_os = "linux")]
            linux_injector,
        },
    );

    let mut ctrl_writer_join = ctrl_writer_task;
    let res = tokio::select! {
        result = control_reader => result,
        result = &mut ctrl_writer_join => match result {
            Ok(inner) => inner,
            Err(e) => Err(e.into()),
        },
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
                display_epoch,
                primary_is_hdr,
                auto_vdd_active,
                capture_warning,
                default_desktop_frame_ready,
                primary_input_area,
            }).await
        } => result,
        kick = &mut kick_rx => {
            if let Ok(notice) = kick {
                tracing::info!(
                    "当前会话收到踢出指令: by={}, reason={}",
                    notice.by_client,
                    notice.reason
                );
                let _ = ctrl_out_tx
                    .send(ControlMsg::SessionKicked {
                        by_client: notice.by_client,
                        reason: notice.reason.clone(),
                    })
                    .await;
                drop(ctrl_out_tx);
                let _ = timeout(Duration::from_millis(200), &mut ctrl_writer_join).await;
                Err(anyhow!("{}", notice.reason))
            } else {
                Ok(())
            }
        }
        _ = conn.closed() => Ok(()),
        _ = session_shutdown.changed() => Ok(()),
    };

    // === 确定性顺序关闭栅栏（并行回收无依赖子阶段，单会话清理控制在 <= 1,800ms） ===
    // 1. 广播统一取消令牌，同时唤醒视频采集、音频管线、控制阻塞任务、光标线程、输入线程、剪贴板流与文件服务
    cancel.cancel();
    video_workers.close();
    ctrl_writer_join.abort();

    // 2. 并行等待采集/显示工作线程、光标线程、音频/子流任务退出，确保全部 DXGI/GDI/WASAPI 句柄彻底释放
    let wait_workers = async {
        if timeout(Duration::from_millis(1200), video_workers.wait())
            .await
            .is_err()
        {
            tracing::warn!("等待视频采集与显示工作线程退出超时 (1200ms)，继续执行确定性收尾");
        }
    };
    let wait_cursor = async {
        if let Ok(handle) = cursor_thread {
            let _ = timeout(
                Duration::from_millis(450),
                tokio::task::spawn_blocking(move || {
                    let _ = handle.join();
                }),
            )
            .await;
        }
    };
    let wait_substreams = async {
        if let Some(task) = substream_task {
            let _ = timeout(Duration::from_millis(350), task).await;
        }
    };
    let audio_cleanup = {
        let a = audio_ctrl.clone();
        tokio::task::spawn_blocking(move || a.teardown_sync())
    };
    let (_, _, _, _) = tokio::join!(wait_workers, wait_cursor, wait_substreams, audio_cleanup);

    // 3. 在隐私遮罩仍覆盖物理屏幕期间，由 HostDisplayCoordinator 执行确定性收尾（含卸载手机副屏虚拟显示器）
    let coord_cleanup = display_coord.clone();
    let _ = tokio::task::spawn_blocking(move || {
        coord_cleanup.teardown_for_shutdown();
    })
    .await;

    // 4. 并行执行隐私锁屏撤罩与剪贴板后台线程优雅回收（绝不阻塞 Tokio 异步线程）
    lock_unpoisoned(&privacy_ctrl).refresh_curtain_now();
    let priv_cleanup = privacy_ctrl.clone();
    let privacy_join = tokio::task::spawn_blocking(move || {
        lock_unpoisoned(&priv_cleanup).finish_session();
    });
    let clip_join = async {
        if let Some(sync) = clipboard_sync {
            sync.shutdown_and_join().await;
        }
    };
    let _ = tokio::join!(privacy_join, clip_join);
    drop(privacy_ctrl);

    // 5. 全部硬件资源（DXGI / VDD / 音频静音守护）清理完毕后再释放槽位，通知等待接管的新主控端
    slot_guard.release().await;
    res
}

async fn run_host_telemetry(
    conn: QuicConnection,
    ctrl_out_tx: mpsc::Sender<ControlMsg>,
    mode_atomic: Arc<AtomicU8>,
    active_desktop_size: Arc<AtomicU64>,
    cancel: CancellationToken,
) {
    let host_name = local_hostname();
    let initial = conn.stats();
    let mut prev_sent = initial.path.sent_packets;
    let mut prev_lost = initial.path.lost_packets;
    let mut prev_tx_bytes = initial.udp_tx.bytes;
    let mut tick = Instant::now();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        let secs = tick.elapsed().as_secs_f64().max(0.1);
        tick = Instant::now();
        let stats = conn.stats();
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
        let packed = active_desktop_size.load(Ordering::Relaxed);
        let resolution = ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32);
        let color_mode = u8_to_color_mode(mode_atomic.load(Ordering::Relaxed));
        let snap = SessionHudSnapshot {
            peer_name: host_name.clone(),
            link_mode: LinkMode::P2pDirect,
            rtt_ms: (conn.rtt().as_secs_f64() * 1000.0) as f32,
            loss_rate,
            fps: 0,
            bitrate_kbps,
            color_mode,
            resolution,
            local_nat: NatType::Unknown(String::new()),
            remote_nat: NatType::Unknown(String::new()),
            warnings: Vec::new(),
        };
        let _ = ctrl_out_tx.try_send(ControlMsg::HudTelemetry(snap));
    }
}

struct WatcherContext {
    #[cfg(target_os = "linux")]
    pointer: super::wayland::PointerSlot,
    trusted_session: bool,
    cancel: CancellationToken,
    ctrl_out_tx: mpsc::Sender<ControlMsg>,
    display_epoch: Arc<AtomicU64>,
    baked_cursors: BakedCursorMap,
    privacy_ctrl: Arc<Mutex<SessionPrivacyController>>,
    local_abort: Arc<AtomicBool>,
    primary_is_hdr: Arc<AtomicBool>,
    auto_vdd_active: Arc<AtomicBool>,
    capture_warning: Arc<watch::Sender<Option<String>>>,
    display_coord: Arc<HostDisplayCoordinator>,
    display_catalog: monitors::DisplayCatalog,
    active_desktop_size: Arc<AtomicU64>,
    #[cfg(windows)]
    default_desktop_frame_ready: Arc<AtomicBool>,
    #[cfg(windows)]
    force_idr: Arc<AtomicBool>,
    #[cfg(windows)]
    workers: TaskTracker,
    #[cfg(windows)]
    rt_handle: tokio::runtime::Handle,
}

fn spawn_cursor_and_status_watcher(
    ctx: WatcherContext,
) -> (
    std::io::Result<std::thread::JoinHandle<()>>,
    tokio::sync::oneshot::Receiver<Result<()>>,
) {
    let (cursor_done_tx, cursor_watcher) = tokio::sync::oneshot::channel::<Result<()>>();
    let handle = std::thread::Builder::new()
        .name("lucidesk-cursor-watcher".to_string())
        .spawn(move || {
            let run = (|| -> Result<()> {
                let mut monitor = CursorMonitor::new();
                #[cfg(target_os = "linux")]
                let portal_cursor = crate::is_wayland();
                #[cfg(not(target_os = "linux"))]
                let portal_cursor = false;
                let local_pointer = portal_cursor
                    && std::env::var("LUCIDESK_LOCAL_POINTER").as_deref() == Ok("1");
                let mut seen_display_epoch = ctx.display_epoch.load(Ordering::Relaxed);
                let mut suppressing_baked_cursor = false;
                let mut last_priv_active =
                    lock_unpoisoned(&ctx.privacy_ctrl).snapshot().privacy_curtain_active;
                let mut last_hdr_flag = ctx.primary_is_hdr.load(Ordering::Relaxed);
                let mut last_auto_vdd_flag = ctx.auto_vdd_active.load(Ordering::Relaxed);
                let mut last_capture_warn = ctx.capture_warning.borrow().clone();
                #[cfg(windows)]
                let mut deferred_default_since: Option<Instant> = None;
                let mut tick_count = 0u32;

                while !ctx.cancel.is_cancelled() && !ctx.ctrl_out_tx.is_closed() {
                    if ctx.local_abort.load(Ordering::Relaxed) {
                        lock_unpoisoned(&ctx.privacy_ctrl).arm_immediate_lock_on_exit();
                        anyhow::bail!("被控端现场人员已通过本地快捷键结束远控并锁屏");
                    }
                    let cur_epoch = ctx.display_epoch.load(Ordering::Relaxed);
                    if cur_epoch != seen_display_epoch {
                        seen_display_epoch = cur_epoch;
                        monitor.invalidate_for_display_change();
                    }
                    let baked_now = portal_cursor || is_current_cursor_baked(&ctx.baked_cursors);
                    #[cfg(target_os = "linux")]
                    if local_pointer {
                        let shape = lock_unpoisoned(&ctx.pointer).take();
                        if let Some((w,h,x,y,rgba)) = shape {
                            if let Some(update) = monitor.portal_bitmap(w,h,x,y,rgba) {
                                tracing::debug!("Wayland pointer {w}x{h} hot={x},{y}");
                                if ctx.ctrl_out_tx.blocking_send(ControlMsg::CursorShape(update)).is_err() {
                                    break;
                                }
                                suppressing_baked_cursor = true;
                            }
                        }
                    }
                    if baked_now {
                        if !suppressing_baked_cursor {
                            suppressing_baked_cursor = true;
                            if ctx
                                .ctrl_out_tx
                                .blocking_send(ControlMsg::CursorShape(
                                    if local_pointer {
                                        my_remote_proto::CursorShapeUpdate::Standard(
                                            my_remote_proto::StandardCursor::Default,
                                        )
                                    } else {
                                        my_remote_proto::CursorShapeUpdate::Hidden
                                    },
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
                            if ctx
                                .ctrl_out_tx
                                .blocking_send(ControlMsg::CursorShape(update))
                                .is_err()
                            {
                                break;
                            }
                        }
                    }

                    tick_count = tick_count.wrapping_add(1);
                    if ctx.trusted_session && tick_count % 15 == 0 {
                        let priv_snap = lock_unpoisoned(&ctx.privacy_ctrl).snapshot();
                        if priv_snap.privacy_curtain_active != last_priv_active {
                            last_priv_active = priv_snap.privacy_curtain_active;
                            let _ = ctx
                                .ctrl_out_tx
                                .blocking_send(ControlMsg::PrivacyState(priv_snap));
                        }
                    }

                    #[cfg(windows)]
                    if ctx.trusted_session && tick_count % 10 == 0 {
                        if ctx.display_coord.has_deferred_exclusive() {
                            let ready_on_default =
                                my_remote_media::win_desktop::query_input_desktop_state()
                                    == Some(false)
                                    && ctx.default_desktop_frame_ready.load(Ordering::Acquire);
                            if ready_on_default {
                                let since =
                                    *deferred_default_since.get_or_insert_with(Instant::now);
                                if since.elapsed() >= Duration::from_millis(2500) {
                                    deferred_default_since = None;
                                    if let Some(req_size) =
                                        ctx.display_coord.take_deferred_exclusive()
                                    {
                                        let coord_bg = ctx.display_coord.clone();
                                        let priv_bg = ctx.privacy_ctrl.clone();
                                        let cat_bg = ctx.display_catalog.clone();
                                        let warn_bg = ctx.capture_warning.clone();
                                        let hdr_bg = ctx.primary_is_hdr.clone();
                                        let size_bg = ctx.active_desktop_size.clone();
                                        let idr_bg = ctx.force_idr.clone();
                                        let epoch_bg = ctx.display_epoch.clone();
                                        let cancel_bg = ctx.cancel.clone();
                                        let out_bg = ctx.ctrl_out_tx.clone();
                                        let _enter = ctx.rt_handle.enter();
                                        ctx.workers.spawn_blocking(move || {
                                            if cancel_bg.is_cancelled() || coord_bg.is_closed() {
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
                                                || cancel_bg.is_cancelled()
                                                || coord_bg.is_closed()
                                            {
                                                return;
                                            }
                                            lock_unpoisoned(&priv_bg).refresh_curtain_now();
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
                                                        || cancel_bg.is_cancelled()
                                                        || coord_bg.is_closed()
                                                    {
                                                        break;
                                                    }
                                                    std::thread::sleep(Duration::from_millis(
                                                        wait_ms,
                                                    ));
                                                    if cancel_bg.is_cancelled()
                                                        || coord_bg.is_closed()
                                                    {
                                                        break;
                                                    }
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
                                            let cur_warn = warn_bg.borrow().clone();
                                            let vdd_snap = enrich_vdd_snapshot(
                                                coord_bg.vdd_snapshot(cur_hdr),
                                                cur_warn,
                                            );
                                            if !mon_list.is_empty() {
                                                let _ = out_bg.blocking_send(
                                                    ControlMsg::MonitorList(mon_list),
                                                );
                                            }
                                            let _ = out_bg
                                                .blocking_send(ControlMsg::DisplayState(disp_snap));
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

                    if ctx.trusted_session && (tick_count % 15 == 0 || tick_count % 50 == 0) {
                        let vdd_reconciled = if tick_count % 50 == 0 {
                            ctx.display_coord.reconcile_live_state()
                        } else {
                            false
                        };
                        let cur_hdr = ctx.primary_is_hdr.load(Ordering::Relaxed);
                        let cur_auto_vdd = ctx.display_coord.is_auto_fallback_active()
                            || ctx.auto_vdd_active.load(Ordering::Relaxed);
                        let cur_warn = ctx.capture_warning.borrow().clone();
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
                                ctx.display_coord.vdd_snapshot(cur_hdr),
                                cur_warn,
                            );
                            let _ = ctx
                                .ctrl_out_tx
                                .blocking_send(ControlMsg::VirtualDisplayState(vdd_snap));
                            if auto_vdd_changed || vdd_reconciled {
                                lock_unpoisoned(&ctx.privacy_ctrl).refresh_curtain_now();
                                let packed = ctx.active_desktop_size.load(Ordering::Relaxed);
                                let fb = ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32);
                                let disp_snap = ctx.display_coord.display_snapshot(fb);
                                let _ = ctx
                                    .ctrl_out_tx
                                    .blocking_send(ControlMsg::DisplayState(disp_snap));
                                let mon_list = monitors::refresh_catalog(&ctx.display_catalog);
                                let _ = ctx
                                    .ctrl_out_tx
                                    .blocking_send(ControlMsg::MonitorList(mon_list));
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(())
            })();
            let _ = cursor_done_tx.send(run);
        });
    (handle, cursor_watcher)
}
