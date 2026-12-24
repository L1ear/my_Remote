//! 主控端远控会话引擎：
//! - Happy Eyeballs 风格 QUIC 竞速拨号（含按需系统服务虚拟 IP 异步等待，随时可 0ms 取消）；
//! - 统一监管控制流收发 (`ctrl_task` + `ctrl_recv_task` 纳入主 `select!`)，断链即时收敛；
//! - 双车道高可靠输入流（键盘/点击/松键/滚轮零丢包，高频移动按 8ms/16ms 合并节流）；
//! - 多副屏热开窗与硬件 H.264 + 4:4:4 混合解码管线。

use super::audio_client::{run_viewer_audio_stream, ViewerAudioCmd};
use super::{
    lock_unpoisoned, write_unpoisoned, ConnectStage, ConnectedSessionInfo, EngineCommand,
    EngineUiSnapshot, FrameBufferState, GuiWake, InputSender, NetworkTelemetry,
    PendingConnectStatus, RemoteDisplayStream, SessionHandles, SessionId, ViewerAudioUiState,
};
use crate::config::{local_hostname, SavedPeer, NEED_PASSWORD_MARKER};
use crate::host_session::WRONG_PASSWORD_MARKER;
use anyhow::{anyhow, Result};
use my_remote_media::cursor_capture::{RemoteCursorCache, ResolvedCursor};
use my_remote_media::tile_codec::{
    decode_batch_packet_with_cache, decode_packet_tiles_parallel, Tile444Cache, Tile444Decoder,
};
use my_remote_media::video_codec::{create_video_decoder, VideoDecoder};
use my_remote_net::quic_transport::{QuicConnection, QuicViewerClient, RecvStream, SendStream};
use my_remote_proto::*;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

pub(super) enum SessionEnd {
    ClosedByUser,
    NeedPassword { wrong: bool },
    HostBusy { occupied_by: String },
    Kicked { by_client: String, reason: String },
}

pub(crate) fn compute_packet_loss_pct(delta_lost: u64, delta_sent: u64) -> f64 {
    if delta_sent == 0 {
        0.0
    } else {
        ((delta_lost as f64 / delta_sent as f64) * 100.0).clamp(0.0, 100.0)
    }
}

pub(crate) fn smooth_jitter_ms(prev_jitter: f64, prev_rtt: Option<f64>, cur_rtt: f64) -> f64 {
    match prev_rtt {
        Some(prev) => {
            let delta = (cur_rtt - prev).abs();
            prev_jitter + (delta - prev_jitter) * 0.25
        }
        None => 0.0,
    }
}

fn is_direct_link_mode(mode: Option<&LinkMode>) -> bool {
    matches!(mode, Some(LinkMode::P2pDirect | LinkMode::LanDirect))
}

pub(super) fn fire_udp_wake_probe(target_ip: IpAddr) {
    let wake_target = SocketAddr::new(target_ip, 9);
    tokio::spawn(async move {
        if let Ok(sock) = tokio::net::UdpSocket::bind("0.0.0.0:0").await {
            let _ = sock.send_to(&[0u8], wake_target).await;
        }
    });
}

async fn connect_quic_attempt_with_reprobe<F>(
    client: &Arc<QuicViewerClient>,
    target_ip: &str,
    target_addr: SocketAddr,
    attempt_timeout: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
    peer_modes: &Arc<Mutex<HashMap<String, LinkMode>>>,
    set_stage: &F,
) -> Result<Option<QuicConnection>>
where
    F: Fn(&str, ConnectStage),
{
    let initial_direct = {
        let map = lock_unpoisoned(peer_modes);
        is_direct_link_mode(map.get(target_ip))
    };

    let mut probes: JoinSet<Result<QuicConnection>> = JoinSet::new();
    let spawn_probe = |set: &mut JoinSet<Result<QuicConnection>>| {
        let c = client.clone();
        set.spawn(async move { c.connect(target_addr).await });
    };

    spawn_probe(&mut probes);

    let deadline = tokio::time::Instant::now() + attempt_timeout;
    let early_reprobe_at =
        (!initial_direct).then(|| tokio::time::Instant::now() + Duration::from_millis(650));
    let mut early_reprobe_fired = initial_direct;
    let mut direct_reprobe_fired = initial_direct;
    let mut last_err: Option<anyhow::Error> = None;

    let mut mode_poll = tokio::time::interval(Duration::from_millis(120));
    mode_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if *cancel_rx.borrow() {
            return Ok(None);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(last_err.unwrap_or_else(|| {
                anyhow!(
                    "连接 {} 超时（请确认对端已打开 Lucidesk 澄屏并开启「允许被控」）",
                    target_addr
                )
            }));
        }

        tokio::select! {
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    return Ok(None);
                }
            }
            _ = tokio::time::sleep_until(deadline) => {
                return Err(last_err.unwrap_or_else(|| {
                    anyhow!(
                        "连接 {} 超时（请确认对端已打开 Lucidesk 澄屏并开启「允许被控」）",
                        target_addr
                    )
                }));
            }
            _ = async {
                match early_reprobe_at {
                    Some(t) if !early_reprobe_fired => tokio::time::sleep_until(t).await,
                    _ => std::future::pending::<()>().await,
                }
            } => {
                early_reprobe_fired = true;
                spawn_probe(&mut probes);
            }
            _ = mode_poll.tick(), if !direct_reprobe_fired => {
                let now_direct = {
                    let map = lock_unpoisoned(peer_modes);
                    is_direct_link_mode(map.get(target_ip))
                };
                if now_direct {
                    direct_reprobe_fired = true;
                    early_reprobe_fired = true;
                    set_stage("P2P 直连已建立，正在快速握手加密通道...", ConnectStage::DirectHandshake);
                    spawn_probe(&mut probes);
                }
            }
            joined = probes.join_next() => {
                match joined {
                    Some(Ok(Ok(conn))) => return Ok(Some(conn)),
                    Some(Ok(Err(e))) => {
                        last_err = Some(e);
                        if probes.is_empty() {
                            return Err(last_err.unwrap_or_else(|| anyhow!("无法连接到 {}", target_addr)));
                        }
                    }
                    Some(Err(join_err)) => {
                        last_err = Some(anyhow!("连接任务异常终止: {join_err}"));
                        if probes.is_empty() {
                            return Err(last_err.unwrap_or_else(|| anyhow!("无法连接到 {}", target_addr)));
                        }
                    }
                    None => {
                        return Err(last_err.unwrap_or_else(|| anyhow!("无法连接到 {}", target_addr)));
                    }
                }
            }
        }
    }
}

pub(super) struct ViewerSessionParams {
    pub session_id: SessionId,
    pub target_name: String,
    pub target_ip: String,
    pub target_addr: SocketAddr,
    pub client: Arc<QuicViewerClient>,
    pub auth_token: String,
    pub password_supplied: bool,
    pub force_takeover: bool,
    pub view_only: bool,
    pub assisted: bool,
    pub cancel_rx: watch::Receiver<bool>,
    pub ctrl_cmd_tx: mpsc::UnboundedSender<ControlMsg>,
    pub ctrl_cmd_rx: mpsc::UnboundedReceiver<ControlMsg>,
    pub display_rx: mpsc::UnboundedReceiver<(u32, Option<u64>)>,
    pub audio_cmd_rx: mpsc::UnboundedReceiver<ViewerAudioCmd>,
    pub state: Arc<Mutex<EngineUiSnapshot>>,
    pub handles: Arc<SessionHandles>,
    pub wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
    pub peer_modes: Arc<Mutex<HashMap<String, LinkMode>>>,
    pub engine_cmd_tx: Option<mpsc::UnboundedSender<EngineCommand>>,
}

pub(super) async fn run_viewer_session_task(params: ViewerSessionParams) -> Result<SessionEnd> {
    let ViewerSessionParams {
        session_id,
        target_name,
        target_ip,
        target_addr,
        client,
        auth_token,
        password_supplied,
        force_takeover,
        view_only,
        assisted,
        mut cancel_rx,
        ctrl_cmd_tx,
        mut ctrl_cmd_rx,
        display_rx,
        audio_cmd_rx,
        state,
        handles,
        wake,
        peer_modes,
        engine_cmd_tx,
    } = params;

    let frames = handles.frames.clone();
    let input_slot = handles.input_tx.clone();
    let input_gate = handles.input_gate.clone();
    let clipboard_slot = handles.clipboard_sync.clone();

    let set_stage = |stage: &str, stage_kind: ConnectStage| {
        let mut st = lock_unpoisoned(&state);
        st.pending_connect = Some(PendingConnectStatus::Connecting {
            session_id,
            target_name: target_name.clone(),
            target_ip: target_ip.clone(),
            stage: stage.to_string(),
            stage_kind,
            assisted,
        });
        drop(st);
        (wake)(GuiWake::StateChanged);
    };

    let unlock = super::linux_unlock::enabled(target_addr.ip(), assisted, view_only);
    if unlock {
        set_stage("正在检查 Linux 桌面…", ConnectStage::NegotiatingSession);
        tokio::select! {
            biased;
            _ = cancel_rx.changed() => return Ok(SessionEnd::ClosedByUser),
            result = super::linux_unlock::run(target_addr.ip(), true) => result?,
        }
    }
    let conn = if assisted {
        set_stage("正在建立端到端加密协助会话…", ConnectStage::AssistanceConnecting);
        if *cancel_rx.borrow() {
            return Ok(SessionEnd::ClosedByUser);
        }
        tokio::select! {
            biased;
            _ = cancel_rx.changed() => return Ok(SessionEnd::ClosedByUser),
            result = timeout(Duration::from_secs(12), client.connect(target_addr)) => result??,
        }
    } else {
        let initially_direct = {
            let map = lock_unpoisoned(&peer_modes);
            is_direct_link_mode(map.get(&target_ip))
        };
        if initially_direct {
            set_stage(
                "P2P 直连已就绪，正在建立加密会话...",
                ConnectStage::DirectHandshake,
            );
        } else {
            set_stage(
                "正在通过控制面唤醒对端并建立 P2P 直连...",
                ConnectStage::PunchingP2p,
            );
        }

        let mut last_err = None;
        let mut connected_conn = None;
        for attempt in 1..=3 {
            if *cancel_rx.borrow() {
                return Ok(SessionEnd::ClosedByUser);
            }
            if attempt > 1 {
                let now_direct = {
                    let map = lock_unpoisoned(&peer_modes);
                    is_direct_link_mode(map.get(&target_ip))
                };
                if !now_direct {
                    fire_udp_wake_probe(target_addr.ip());
                    set_stage(
                        &format!("等待对端响应与 P2P 打洞收敛（第 {attempt}/3 次重试）..."),
                        ConnectStage::PunchingP2p,
                    );
                } else {
                    set_stage(
                        &format!("P2P 直连已就绪，正在重连被控端（第 {attempt}/3 次重试）..."),
                        ConnectStage::DirectHandshake,
                    );
                }
            }
            match connect_quic_attempt_with_reprobe(
                &client,
                &target_ip,
                target_addr,
                Duration::from_secs(7),
                &mut cancel_rx,
                &peer_modes,
                &set_stage,
            )
            .await
            {
                Ok(Some(c)) => {
                    connected_conn = Some(c);
                    break;
                }
                Ok(None) => return Ok(SessionEnd::ClosedByUser),
                Err(e) => last_err = Some(e),
            }
            if attempt < 3 {
                tokio::select! {
                    _ = cancel_rx.changed() => {
                        if *cancel_rx.borrow() {
                            return Ok(SessionEnd::ClosedByUser);
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(1000)) => {}
                }
            }
        }

        connected_conn
            .ok_or_else(|| last_err.unwrap_or_else(|| anyhow!("无法连接到 {}", target_addr)))?
    };

    if unlock {
        set_stage("正在通过 SSH 验证 Linux 桌面并解锁…", ConnectStage::NegotiatingSession);
        tokio::select! {
            biased;
            _ = cancel_rx.changed() => return Ok(SessionEnd::ClosedByUser),
            _ = conn.closed() => return Err(anyhow!("解锁期间远控连接已结束")),
            result = super::linux_unlock::run(target_addr.ip(), false) => result?,
        }
    }

    set_stage("正在验证会话并协商画面参数…", ConnectStage::NegotiatingSession);
    let remembered_peer = if assisted {
        None
    } else {
        lock_unpoisoned(&state)
            .config
            .find_saved_peer(&target_ip)
            .cloned()
    };
    let preferred_color_mode = if assisted {
        ColorMode::BuildToLossless444
    } else {
        remembered_peer
            .as_ref()
            .and_then(|p| p.color_mode)
            .or_else(|| lock_unpoisoned(&state).config.default_color_mode)
            .unwrap_or(ColorMode::BuildToLossless444)
    };
    let hello = ClientHello {
        protocol_version: DESKTOP_PROTOCOL_VERSION,
        client_name: local_hostname(),
        client_os: PlatformOs::current(),
        auth_token,
        preferred_color_mode,
        preferred_keymap: KeymapProfile::Native,
        force_takeover,
        session_mode: SessionMode::Desktop,
    };
    let (mut ctrl_tx, mut ctrl_rx, welcome) = tokio::select! {
        _ = cancel_rx.changed() => {
            conn.close(0u32.into(), b"cancelled");
            return Ok(SessionEnd::ClosedByUser);
        }
        result = exchange_desktop_hello(&conn, &hello) => result?,
    };
    if !welcome.accepted {
        conn.close(0u32.into(), b"auth rejected");
        if let Some(occupied_by) = welcome.busy_by {
            return Ok(SessionEnd::HostBusy { occupied_by });
        }
        let reason = welcome.reason.unwrap_or_else(|| "被控端拒绝连接".to_string());
        if reason.contains(NEED_PASSWORD_MARKER) {
            return Ok(SessionEnd::NeedPassword {
                wrong: password_supplied,
            });
        }
        if reason.contains(WRONG_PASSWORD_MARKER) {
            return Ok(SessionEnd::NeedPassword { wrong: true });
        }
        return Err(anyhow!("{reason}"));
    }

    let host_caps = welcome.capabilities;
    let desktop = (welcome.display_width, welcome.display_height);
    anyhow::ensure!(
        crate::desktop_size_supported(desktop),
        "不支持的远端桌面分辨率 {}×{}",
        desktop.0,
        desktop.1
    );

    if !assisted {
        if let (Some(tx), Some(fp)) = (&engine_cmd_tx, client.verified_peer_fingerprint()) {
            let _ = tx.send(EngineCommand::PinMeshPeerFingerprint {
                virtual_ipv4: target_ip.clone(),
                fingerprint: fp,
            });
        }
    }

    let stream_qualities = restore_stream_qualities(
        &mut ctrl_tx,
        host_caps.stream_quality,
        remembered_peer.as_ref(),
    )
    .await?;

    {
        let mut fb = lock_unpoisoned(&frames);
        fb.decoder = Tile444Decoder::new();
        fb.desktop_size = desktop;
        fb.pending_lossless_rects.clear();
        fb.pending_nv12 = None;
        fb.primary_replay = None;
        fb.period_bytes = 0;
        fb.period_frames = 0;
        fb.period_decode_us = 0;
        fb.period_decode_frames = 0;
        fb.decode_ms = 0.0;
        fb.total_frames = 0;
        fb.generation = fb.generation.wrapping_add(1);
    }

    let (input_sender, mut move_rx, mut reliable_rx) = InputSender::channel(256);
    *write_unpoisoned(&input_slot) = Some(input_sender);
    input_gate.set_connected(view_only);

    let (clip_ctrl_tx, mut clip_ctrl_rx) = mpsc::channel::<ControlMsg>(16);

    let clip_prog_state = state.clone();
    let clip_prog_wake = wake.clone();
    let clip_prog_rt = tokio::runtime::Handle::current();
    let clip_prog_seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let clip_prog_seq_cb = clip_prog_seq.clone();
    let progress_cb: crate::clipboard::ClipboardProgressCallback = Arc::new(move |prog| {
        let seq = clip_prog_seq_cb.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let auto_clear = prog
            .as_ref()
            .is_some_and(|p| p.completed || p.error.is_some());
        {
            let mut st = lock_unpoisoned(&clip_prog_state);
            if let Some(info) = st.session_mut(session_id) {
                info.clipboard_transfer = prog;
            } else {
                return;
            }
        }
        (clip_prog_wake)(GuiWake::StateChanged);
        if auto_clear {
            let st_delayed = clip_prog_state.clone();
            let wake_delayed = clip_prog_wake.clone();
            let seq_ref = clip_prog_seq_cb.clone();
            clip_prog_rt.spawn(async move {
                tokio::time::sleep(Duration::from_millis(2000)).await;
                if seq_ref.load(std::sync::atomic::Ordering::Relaxed) == seq {
                    let mut changed = false;
                    {
                        let mut st = lock_unpoisoned(&st_delayed);
                        if let Some(info) = st.session_mut(session_id) {
                            if info.clipboard_transfer.is_some() {
                                info.clipboard_transfer = None;
                                changed = true;
                            }
                        }
                    }
                    if changed {
                        (wake_delayed)(GuiWake::StateChanged);
                    }
                }
            });
        }
    });

    let clipboard_sync = (!assisted).then(|| {
        Arc::new(crate::clipboard::ClipboardSyncHandle::start_with_progress(
            clip_ctrl_tx,
            !view_only,
            !view_only,
            "viewer",
            Some(progress_cb),
        ))
    });
    let prev_clip = std::mem::replace(&mut *lock_unpoisoned(&clipboard_slot), clipboard_sync.clone());
    drop(prev_clip);

    let clip_stream_task = if let Some(sync) = clipboard_sync
        .clone()
        .filter(|_| host_caps.clipboard_bulk)
    {
        let (mut clip_tx, clip_rx) = conn.open_bi().await?;
        write_framed_msg(&mut clip_tx, &BiStreamHeader::ClipboardBulk).await?;
        tracing::info!("剪贴板双向大文件通道已建立 (viewer)");
        Some(tokio::spawn(async move {
            let _ = clip_tx.set_priority(-10);
            if let Err(e) = sync.drive_bulk_io(clip_tx, clip_rx).await {
                tracing::warn!("剪贴板流式通道异常结束 (viewer): {e:#}");
            }
        }))
    } else {
        None
    };

    let initial_mode = lock_unpoisoned(&peer_modes)
        .get(&target_ip)
        .cloned()
        .unwrap_or(LinkMode::P2pDirect);
    let host_name = if welcome.host_name.is_empty() {
        target_name.clone()
    } else {
        welcome.host_name.clone()
    };

    let init_codec_label = match welcome.active_color_mode {
        ColorMode::BuildToLossless444 => "H.264 硬解 + 4:4:4".to_string(),
        ColorMode::Yuv444 => "BGRA 4:4:4 无损".to_string(),
        ColorMode::Yuv420 => "H.264 极速 4:2:0".to_string(),
    };

    let init_speaker_volume = remembered_peer
        .as_ref()
        .and_then(|p| p.remote_speaker_volume)
        .unwrap_or(100)
        .min(150);
    let supports_audio = !assisted && host_caps.remote_audio;

    {
        let mut st = lock_unpoisoned(&state);
        if matches!(
            st.pending_connect,
            Some(PendingConnectStatus::Connecting { session_id: sid, .. }) if sid == session_id
        ) {
            st.pending_connect = None;
        }
        st.sessions.retain(|s| s.session_id != session_id);
        st.sessions.push(ConnectedSessionInfo {
            session_id,
            host_name: host_name.clone(),
            host_ip: target_ip.clone(),
            host_os: welcome.host_os,
            desktop_size: desktop,
            view_only,
            assisted,
            color_mode: welcome.active_color_mode,
            codec_label: init_codec_label,
            rtt_ms: conn.rtt().as_secs_f64() * 1000.0,
            fps: 0.0,
            mbps: 0.0,
            link_mode: initial_mode,
            telemetry: NetworkTelemetry {
                mtu: conn.stats().path.current_mtu,
                cwnd_kb: (conn.stats().path.cwnd / 1024).min(u32::MAX as u64) as u32,
                ..Default::default()
            },
            display_state: None,
            privacy_state: None,
            virtual_display_state: None,
            audio_state: None,
            local_audio: ViewerAudioUiState {
                speaker_volume: init_speaker_volume,
                ..Default::default()
            },
            supports_audio,
            auto_exclusive_virtual_display: !assisted
                && !view_only
                && remembered_peer
                    .as_ref()
                    .and_then(|p| p.auto_exclusive_virtual_display)
                    .unwrap_or(false),
            supports_secondary_resolution: !assisted && host_caps.secondary_resolution,
            monitors: Vec::new(),
            display_streams: HashMap::new(),
            stream_qualities,
            remote_cursor: ResolvedCursor::default(),
            clipboard_transfer: None,
            file_transfer: (!assisted && host_caps.file_transfer)
                .then(|| crate::file_transfer::Client::new(conn.clone())),
        });
    }
    (wake)(GuiWake::StateChanged);

    let audio_cancel = CancellationToken::new();
    let audio_task = if supports_audio {
        let a_conn = conn.clone();
        let a_state = state.clone();
        let a_wake = wake.clone();
        let a_cancel = audio_cancel.clone();
        Some(tokio::spawn(async move {
            if let Err(e) = run_viewer_audio_stream(
                a_conn,
                session_id,
                init_speaker_volume,
                audio_cmd_rx,
                a_state,
                a_wake,
                a_cancel,
            )
            .await
            {
                tracing::debug!("远程音频流结束 (session={session_id}): {e:#}");
            }
        }))
    } else {
        drop(audio_cmd_rx);
        None
    };

    // 控制流下发任务（无界可靠命令队列 + 有界剪贴板文本队列合并，绝不丢弃控制指令）
    let mut ctrl_task = tokio::spawn(async move {
        let mut clip_open = true;
        loop {
            let msg = tokio::select! {
                biased;
                cmd = ctrl_cmd_rx.recv() => match cmd {
                    Some(m) => m,
                    None => break,
                },
                clip_msg = clip_ctrl_rx.recv(), if clip_open => match clip_msg {
                    Some(m) => m,
                    None => {
                        clip_open = false;
                        continue;
                    }
                },
            };
            write_framed_msg(&mut ctrl_tx, &msg).await?;
        }
        Ok::<(), anyhow::Error>(())
    });

    let host_loss_slot: Arc<Mutex<Option<(f64, Instant)>>> = Arc::new(Mutex::new(None));
    let host_loss_for_recv = host_loss_slot.clone();
    let kicked_slot: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));
    let kicked_for_recv = kicked_slot.clone();
    let ctrl_rx_state = state.clone();
    let ctrl_rx_wake = wake.clone();
    let clip_for_recv = clipboard_sync.clone();
    let ctrl_tx_for_recv = ctrl_cmd_tx.clone();
    let remembered_for_recv = remembered_peer;
    let mut ctrl_recv_task = tokio::spawn(async move {
        let mut cursor_cache = RemoteCursorCache::new();
        let mut synced_initial_display = assisted || view_only;
        let mut synced_initial_privacy = assisted || view_only;
        let mut synced_initial_audio = assisted;
        loop {
            let msg = read_framed_msg_limited::<_, ControlMsg>(
                &mut ctrl_rx,
                crate::clipboard::CONTROL_MSG_MAX_BYTES,
            )
            .await?;
            match msg {
                ControlMsg::DisplayState(ds) => {
                    if !synced_initial_display {
                        synced_initial_display = true;
                        if let Some(peer) = &remembered_for_recv {
                            let want_restore = peer
                                .restore_display_on_disconnect
                                .filter(|&w| w != ds.restore_on_disconnect);
                            let want_wire = peer
                                .drag_wireframe
                                .filter(|&w| ds.supports_drag_wireframe && w != ds.drag_wireframe);
                            if want_restore.is_some() || want_wire.is_some() {
                                let _ = ctrl_tx_for_recv.send(ControlMsg::SetDisplayConfig {
                                    width: None,
                                    height: None,
                                    scale_percent: None,
                                    restore_on_disconnect: want_restore,
                                    drag_wireframe: want_wire,
                                });
                            }
                        }
                    }
                    {
                        let mut st = lock_unpoisoned(&ctrl_rx_state);
                        if let Some(info) = st.session_mut(session_id) {
                            info.display_state = Some(ds);
                        } else {
                            break;
                        }
                    }
                    (ctrl_rx_wake)(GuiWake::StateChanged);
                }
                ControlMsg::PrivacyState(ps) => {
                    if !synced_initial_privacy {
                        synced_initial_privacy = true;
                        if let Some(peer) = &remembered_for_recv {
                            let want_curtain = peer.privacy_curtain.filter(|&w| {
                                ps.supports_privacy_curtain && w != ps.privacy_curtain_enabled
                            });
                            let want_lock = peer.auto_lock_on_disconnect.filter(|&w| {
                                ps.supports_auto_lock && w != ps.auto_lock_on_disconnect
                            });
                            if want_curtain.is_some() || want_lock.is_some() {
                                let _ = ctrl_tx_for_recv.send(ControlMsg::SetPrivacyConfig {
                                    privacy_curtain: want_curtain,
                                    auto_lock_on_disconnect: want_lock,
                                });
                            }
                        }
                    }
                    {
                        let mut st = lock_unpoisoned(&ctrl_rx_state);
                        if let Some(info) = st.session_mut(session_id) {
                            info.privacy_state = Some(ps);
                        } else {
                            break;
                        }
                    }
                    (ctrl_rx_wake)(GuiWake::StateChanged);
                }
                ControlMsg::AudioState(ast) if !assisted && host_caps.remote_audio => {
                    if !synced_initial_audio {
                        synced_initial_audio = true;
                        if let Some(peer) = &remembered_for_recv {
                            let want_spk = peer
                                .remote_speaker_enabled
                                .filter(|&w| w != ast.speaker_streaming);
                            let want_mute = peer
                                .mute_host_speaker
                                .filter(|&w| {
                                    ast.supports_mute_host_speaker && w != ast.host_speaker_muted
                                });
                            if want_spk.is_some() || want_mute.is_some() {
                                let _ = ctrl_tx_for_recv.send(ControlMsg::SetAudioConfig(
                                    RemoteAudioConfig {
                                        speaker_enabled: want_spk,
                                        mute_host_speaker: want_mute,
                                        mic_enabled: None,
                                        host_mic_target_id: None,
                                    },
                                ));
                            }
                        }
                    }
                    {
                        let mut st = lock_unpoisoned(&ctrl_rx_state);
                        if let Some(info) = st.session_mut(session_id) {
                            info.audio_state = Some(ast);
                        } else {
                            break;
                        }
                    }
                    (ctrl_rx_wake)(GuiWake::StateChanged);
                }
                ControlMsg::SessionKicked { by_client, reason } => {
                    tracing::info!("会话收到被踢出通知: by={by_client}, reason={reason}");
                    *lock_unpoisoned(&kicked_for_recv) = Some((by_client, reason));
                    break;
                }
                ControlMsg::MonitorList(list) if host_caps.multi_monitor => {
                    let mut displays = list;
                    displays.truncate(MAX_ADDITIONAL_DISPLAYS);
                    displays.retain(|m| {
                        m.id >= 2 && crate::desktop_size_supported((m.width, m.height))
                    });
                    displays.sort_by_key(|m| m.id);
                    displays.dedup_by_key(|m| m.id);
                    if let Some(info) = lock_unpoisoned(&ctrl_rx_state).session_mut(session_id) {
                        info.monitors = displays;
                    }
                    (ctrl_rx_wake)(GuiWake::StateChanged);
                }
                ControlMsg::CursorShape(upd) => {
                    if let Ok(resolved) = cursor_cache.apply(upd) {
                        {
                            let mut st = lock_unpoisoned(&ctrl_rx_state);
                            if let Some(info) = st.session_mut(session_id) {
                                info.remote_cursor = resolved;
                            } else {
                                break;
                            }
                        }
                        (ctrl_rx_wake)(GuiWake::StateChanged);
                    }
                }
                ControlMsg::ClipboardText(text) => {
                    if let Some(sync) = &clip_for_recv {
                        sync.apply_remote_text(text);
                    }
                }
                ControlMsg::HudTelemetry(snap) => {
                    let loss_pct = (snap.loss_rate as f64 * 100.0).clamp(0.0, 100.0);
                    *lock_unpoisoned(&host_loss_for_recv) = Some((loss_pct, Instant::now()));
                }
                ControlMsg::VirtualDisplayState(vds)
                    if !assisted && host_caps.virtual_display =>
                {
                    {
                        let mut st = lock_unpoisoned(&ctrl_rx_state);
                        if let Some(info) = st.session_mut(session_id) {
                            info.virtual_display_state = Some(vds);
                        } else {
                            break;
                        }
                    }
                    (ctrl_rx_wake)(GuiWake::StateChanged);
                }
                _ => {}
            }
        }
        Ok::<(), anyhow::Error>(())
    });

    // 高可靠双车道输入发送任务：
    // - 任何键盘/点击/滚轮/ReleaseAll 优先从 `reliable_rx` 取出，发送前立刻冲刷最新合并坐标，0px 点击偏差、0 丢键；
    // - 高频绝对移动从 `move_rx` 读取并按 8ms 悬停 / 16ms 拖窗节流去重。
    let in_conn = conn.clone();
    let mut input_task = tokio::spawn(async move {
        const MOUSE_MOVE_HOVER_INTERVAL: Duration = Duration::from_millis(8);
        const MOUSE_MOVE_DRAG_INTERVAL: Duration = Duration::from_millis(16);
        let mut stream = in_conn.open_uni().await?;
        let _ = stream.set_priority(10);
        let mut pending_move: Option<InputEvent> = None;
        let mut last_sent_move = None;
        let mut left_down = false;
        let mut last_move_sent_at = Instant::now() - MOUSE_MOVE_DRAG_INTERVAL;
        loop {
            let move_interval = if left_down {
                MOUSE_MOVE_DRAG_INTERVAL
            } else {
                MOUSE_MOVE_HOVER_INTERVAL
            };
            let next = if pending_move.is_some() {
                let due = tokio::time::Instant::from_std(last_move_sent_at + move_interval);
                tokio::select! {
                    biased;
                    ev = reliable_rx.recv() => ev,
                    ev = move_rx.recv() => ev,
                    _ = tokio::time::sleep_until(due) => {
                        if let Some(movement) = pending_move.take() {
                            write_framed_msg(&mut stream, &movement).await?;
                            last_sent_move = Some(movement);
                            last_move_sent_at = Instant::now();
                        }
                        continue;
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    ev = reliable_rx.recv() => ev,
                    ev = move_rx.recv() => ev,
                }
            };
            if let Some(ev) = next {
                if ev.is_absolute_move() {
                    if last_sent_move.as_ref() == Some(&ev) {
                        pending_move = None;
                    } else if pending_move.is_none() && last_move_sent_at.elapsed() >= move_interval
                    {
                        write_framed_msg(&mut stream, &ev).await?;
                        last_sent_move = Some(ev);
                        last_move_sent_at = Instant::now();
                    } else {
                        pending_move = Some(ev);
                    }
                    continue;
                }
                // 发送非移动事件前，先吸收队列里最新的移动坐标，保证点击/滚轮零偏差
                while let Ok(newer_move) = move_rx.try_recv() {
                    if newer_move.is_absolute_move() {
                        pending_move = Some(newer_move);
                    }
                }
                if let Some(movement) = pending_move.take() {
                    if last_sent_move.as_ref() != Some(&movement) {
                        write_framed_msg(&mut stream, &movement).await?;
                        last_sent_move = Some(movement);
                        last_move_sent_at = Instant::now();
                    }
                }
                match &ev {
                    InputEvent::MouseButton {
                        button: MouseButton::Left,
                        pressed,
                    } => left_down = *pressed,
                    InputEvent::ReleaseAll => {
                        left_down = false;
                        last_sent_move = None;
                    }
                    _ => {}
                }
                write_framed_msg(&mut stream, &ev).await?;
            } else {
                break;
            }
        }
        Ok::<(), anyhow::Error>(())
    });

    let vid_conn = conn.clone();
    let vid_frames = frames.clone();
    let vid_state = state.clone();
    let vid_wake = wake.clone();
    let vid_ctrl = ctrl_cmd_tx.clone();
    let mut video_task = tokio::spawn(async move {
        let mut stream = vid_conn.accept_uni().await?;
        receive_video(
            &mut stream,
            session_id,
            vid_frames,
            desktop,
            vid_wake,
            None,
            Some((vid_state, vid_ctrl)),
        )
        .await
    });

    let display_task = drive_display_windows(
        conn.clone(),
        session_id,
        display_rx,
        state.clone(),
        wake.clone(),
    );

    let stat_conn = conn.clone();
    let stat_frames = frames.clone();
    let stat_state = state.clone();
    let stat_wake = wake.clone();
    let stat_ip = target_ip.clone();
    let stat_modes = peer_modes.clone();
    let stat_host_loss = host_loss_slot;
    let stats_task = tokio::spawn(async move {
        let session_started = Instant::now();
        let init_stats = stat_conn.stats();
        let mut prev_sent_pkts = init_stats.path.sent_packets;
        let mut prev_lost_pkts = init_stats.path.lost_packets;
        let mut prev_congestion = init_stats.path.congestion_events;
        let mut prev_rx_bytes = init_stats.udp_rx.bytes;
        let mut prev_tx_bytes = init_stats.udp_tx.bytes;
        let mut prev_rtt_ms: Option<f64> = None;
        let mut jitter_ms = 0.0;
        let mut last_decode_ms = 0.0;
        let mut tick = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let secs = tick.elapsed().as_secs_f64().max(0.1);
            tick = Instant::now();
            let (bytes, pf, dec_us, dec_frames) = {
                let mut fb = lock_unpoisoned(&stat_frames);
                let b = std::mem::take(&mut fb.period_bytes);
                let f = std::mem::take(&mut fb.period_frames);
                let du = std::mem::take(&mut fb.period_decode_us);
                let df = std::mem::take(&mut fb.period_decode_frames);
                if df > 0 {
                    fb.decode_ms = (du as f64 / df as f64) / 1000.0;
                }
                (b, f, du, df)
            };
            if dec_frames > 0 {
                last_decode_ms = (dec_us as f64 / dec_frames as f64) / 1000.0;
            }
            let rtt_ms = stat_conn.rtt().as_secs_f64() * 1000.0;
            jitter_ms = smooth_jitter_ms(jitter_ms, prev_rtt_ms, rtt_ms);
            prev_rtt_ms = Some(rtt_ms);

            let qstats = stat_conn.stats();
            let delta_sent = qstats.path.sent_packets.saturating_sub(prev_sent_pkts);
            let delta_lost = qstats.path.lost_packets.saturating_sub(prev_lost_pkts);
            let congestion_delta = qstats
                .path
                .congestion_events
                .saturating_sub(prev_congestion);
            let delta_rx_bytes = qstats.udp_rx.bytes.saturating_sub(prev_rx_bytes);
            let delta_tx_bytes = qstats.udp_tx.bytes.saturating_sub(prev_tx_bytes);
            prev_sent_pkts = qstats.path.sent_packets;
            prev_lost_pkts = qstats.path.lost_packets;
            prev_congestion = qstats.path.congestion_events;
            prev_rx_bytes = qstats.udp_rx.bytes;
            prev_tx_bytes = qstats.udp_tx.bytes;

            let viewer_loss_pct = compute_packet_loss_pct(delta_lost, delta_sent);
            let (host_loss_pct, host_loss_reported) = {
                let guard = lock_unpoisoned(&stat_host_loss);
                match *guard {
                    Some((pct, at)) if at.elapsed() <= Duration::from_secs(4) => (pct, true),
                    _ => (0.0, false),
                }
            };
            let loss_rate_pct = viewer_loss_pct.max(host_loss_pct);

            let fps = pf as f64 / secs;
            let mbps = (bytes as f64 * 8.0) / secs / 1_000_000.0;
            let rx_total_mbps = (delta_rx_bytes as f64 * 8.0) / secs / 1_000_000.0;
            let tx_kbps = (delta_tx_bytes as f64 * 8.0) / secs / 1_000.0;
            let mode = lock_unpoisoned(&stat_modes)
                .get(&stat_ip)
                .cloned()
                .unwrap_or(LinkMode::P2pDirect);
            {
                let mut st = lock_unpoisoned(&stat_state);
                if let Some(info) = st.session_mut(session_id) {
                    info.rtt_ms = rtt_ms;
                    info.fps = fps;
                    info.mbps = mbps;
                    info.link_mode = mode;
                    info.telemetry = NetworkTelemetry {
                        jitter_ms,
                        loss_rate_pct,
                        decode_ms: last_decode_ms,
                        rx_total_mbps,
                        tx_kbps,
                        total_rx_bytes: qstats.udp_rx.bytes,
                        total_tx_bytes: qstats.udp_tx.bytes,
                        cwnd_kb: (qstats.path.cwnd / 1024).min(u32::MAX as u64) as u32,
                        mtu: qstats.path.current_mtu,
                        congestion_delta,
                        session_secs: session_started.elapsed().as_secs(),
                        host_loss_reported,
                    };
                    for frames in info
                        .display_streams
                        .values()
                        .filter_map(|s| s.frames.as_ref().ok())
                    {
                        let mut frames = lock_unpoisoned(frames);
                        frames.fps = std::mem::take(&mut frames.period_frames) as f64 / secs;
                        frames.mbps = std::mem::take(&mut frames.period_bytes) as f64 * 8.0
                            / secs
                            / 1_000_000.0;
                        let du = std::mem::take(&mut frames.period_decode_us);
                        let df = std::mem::take(&mut frames.period_decode_frames);
                        if df > 0 {
                            frames.decode_ms = (du as f64 / df as f64) / 1000.0;
                        }
                    }
                } else {
                    break;
                }
            }
            (stat_wake)(GuiWake::StateChanged);
        }
    });

    let result: Result<SessionEnd> = tokio::select! {
        _ = cancel_rx.changed() => Ok(SessionEnd::ClosedByUser),
        res = &mut video_task => match res {
            Ok(Ok(())) => Ok(SessionEnd::ClosedByUser),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(anyhow!("视频解码任务异常: {e}")),
        },
        res = &mut input_task => match res {
            Ok(Ok(())) => Ok(SessionEnd::ClosedByUser),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(anyhow!("键鼠发送任务异常: {e}")),
        },
        res = &mut ctrl_task => match res {
            Ok(Ok(())) => Ok(SessionEnd::ClosedByUser),
            Ok(Err(e)) => Err(e.context("控制流发送中断")),
            Err(e) => Err(anyhow!("控制流发送任务异常: {e}")),
        },
        res = &mut ctrl_recv_task => {
            if let Some((by_client, reason)) = lock_unpoisoned(&kicked_slot).take() {
                Ok(SessionEnd::Kicked { by_client, reason })
            } else {
                match res {
                    Ok(Ok(())) => Ok(SessionEnd::ClosedByUser),
                    Ok(Err(e)) => Err(e.context("控制流接收中断")),
                    Err(e) => Err(anyhow!("控制流接收任务异常: {e}")),
                }
            }
        }
        _ = display_task => Ok(SessionEnd::ClosedByUser),
        reason = conn.closed() => {
            if let Some((by_client, r)) = lock_unpoisoned(&kicked_slot).take() {
                Ok(SessionEnd::Kicked { by_client, reason: r })
            } else {
                Err(anyhow!("{reason}"))
            }
        }
    };

    audio_cancel.cancel();
    input_gate.set_disconnected();
    conn.close(0u32.into(), b"session ended");
    let old_clip = lock_unpoisoned(&clipboard_slot).take();
    input_task.abort();
    video_task.abort();
    ctrl_task.abort();
    ctrl_recv_task.abort();
    if let Some(task) = clip_stream_task {
        task.abort();
    }
    if let Some(task) = audio_task {
        let _ = timeout(Duration::from_millis(400), task).await;
    }
    stats_task.abort();
    if let Some(clip) = old_clip {
        clip.shutdown_and_join().await;
    }
    if let Some(clip) = clipboard_sync {
        clip.shutdown_and_join().await;
    }
    result
}

async fn exchange_desktop_hello(
    conn: &QuicConnection,
    hello: &ClientHello,
) -> Result<(SendStream, RecvStream, HostWelcome)> {
    let (mut tx, mut rx) = conn.open_bi().await?;
    write_framed_msg(&mut tx, hello).await?;
    let welcome = timeout(
        // Wayland hosts wait for local portal consent and the first frame.
        Duration::from_secs(65),
        read_framed_msg_limited(&mut rx, 4096),
    )
    .await??;
    Ok((tx, rx, welcome))
}

pub(super) async fn restore_stream_qualities(
    ctrl_tx: &mut (impl tokio::io::AsyncWrite + Unpin),
    supports_stream_quality: bool,
    remembered_peer: Option<&SavedPeer>,
) -> Result<Option<HashMap<u32, StreamQuality>>> {
    if !supports_stream_quality {
        return Ok(None);
    }

    let mut qualities = HashMap::new();
    if let Some(peer) = remembered_peer {
        for (&display_id, &quality) in &peer.stream_qualities {
            if (1..=MAX_ADDITIONAL_DISPLAYS as u32 + 1).contains(&display_id)
                && quality.is_supported()
            {
                let message = ControlMsg::SetStreamQuality {
                    display_id,
                    quality,
                };
                write_framed_msg(ctrl_tx, &message).await?;
                qualities.insert(display_id, quality);
            }
        }
    }
    Ok(Some(qualities))
}

struct DisplayWorker {
    task_id: tokio::task::Id,
    request_id: u64,
    closing: CancellationToken,
    reopen: Option<u64>,
}

pub(super) async fn drive_display_windows(
    conn: QuicConnection,
    session_id: SessionId,
    mut requests: mpsc::UnboundedReceiver<(u32, Option<u64>)>,
    state: Arc<Mutex<EngineUiSnapshot>>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
) {
    let mut streams = JoinSet::new();
    let mut active: HashMap<u32, DisplayWorker> = HashMap::new();
    let start = |streams: &mut JoinSet<_>, id, request_id| {
        let (conn, state, wake) = (conn.clone(), state.clone(), wake.clone());
        let closing = CancellationToken::new();
        let worker_closing = closing.clone();
        let task = streams.spawn(async move {
            let result =
                receive_display(conn, session_id, id, request_id, state, wake, worker_closing)
                    .await;
            (id, result)
        });
        DisplayWorker {
            task_id: task.id(),
            request_id,
            closing,
            reopen: None,
        }
    };
    loop {
        tokio::select! {
            request = requests.recv() => match request {
                Some((id, request_id)) => {
                    let supported = lock_unpoisoned(&state)
                        .session(session_id)
                        .is_some_and(|info| info.monitors.iter().any(|m| m.id == id));
                    if !supported {
                        continue;
                    }
                    if let Some(worker) = active.get_mut(&id) {
                        worker.closing.cancel();
                        worker.reopen = request_id;
                    }
                    if let Some(info) = lock_unpoisoned(&state).session_mut(session_id) {
                        info.display_streams.remove(&id);
                    }
                    if let Some(request_id) = request_id.filter(|_| !active.contains_key(&id)) {
                        active.insert(id, start(&mut streams, id, request_id));
                    }
                    (wake)(GuiWake::StateChanged);
                }
                None => break,
            },
            Some(result) = streams.join_next(), if !streams.is_empty() => {
                let (id, error) = match result {
                    Ok((id, result)) => (id, result.err().map(|err| format!("{err:#}"))),
                    Err(error) => {
                        let Some((&id, _)) = active.iter().find(|(_, worker)| worker.task_id == error.id()) else {
                            continue;
                        };
                        (id, Some(error.to_string()))
                    }
                };
                let Some(worker) = active.remove(&id) else {
                    continue;
                };
                if let Some(next) = worker.reopen {
                    active.insert(id, start(&mut streams, id, next));
                } else if !worker.closing.is_cancelled() {
                    let error = error.unwrap_or_else(|| "副屏连接已结束".into());
                    let mut snapshot = lock_unpoisoned(&state);
                    if let Some(info) = snapshot.session_mut(session_id) {
                        info.display_streams.insert(id, RemoteDisplayStream {
                            request_id: worker.request_id,
                            frames: Err(error.clone()),
                        });
                        snapshot.toast = Some((format!("屏幕 {id}：{error}"), true));
                    }
                    drop(snapshot);
                    (wake)(GuiWake::StateChanged);
                }
            }
        }
    }
}

async fn receive_display(
    conn: QuicConnection,
    session_id: SessionId,
    id: u32,
    request_id: u64,
    state: Arc<Mutex<EngineUiSnapshot>>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
    closing: CancellationToken,
) -> Result<()> {
    let (mut request, mut stream) = tokio::select! {
        _ = closing.cancelled() => return Ok(()),
        stream = conn.open_bi() => stream?,
    };
    let receive = async {
        write_framed_msg(&mut request, &BiStreamHeader::SecondaryDisplay { display_id: id })
            .await?;
        let reply: Result<(u32, u32), String> = timeout(
            Duration::from_secs(8),
            read_framed_msg_limited(&mut stream, 4096),
        )
        .await??;
        let size = reply.map_err(anyhow::Error::msg)?;
        anyhow::ensure!(crate::desktop_size_supported(size), "无效的副屏尺寸");
        let frames = Arc::new(Mutex::new(FrameBufferState {
            desktop_size: size,
            generation: 1,
            ..Default::default()
        }));
        {
            let mut snapshot = lock_unpoisoned(&state);
            let Some(info) = snapshot.session_mut(session_id) else {
                return Ok(());
            };
            if closing.is_cancelled() {
                return Ok(());
            }
            info.display_streams.insert(
                id,
                RemoteDisplayStream {
                    request_id,
                    frames: Ok(frames.clone()),
                },
            );
        }
        (wake)(GuiWake::StateChanged);
        receive_video(&mut stream, session_id, frames, size, wake, Some(id), None).await
    };
    tokio::select! {
        biased;
        _ = closing.cancelled() => {
            let _ = request.finish();
            let _ = timeout(Duration::from_secs(2), async {
                while stream.read_chunk(64 * 1024, true).await?.is_some() {}
                Ok::<(), anyhow::Error>(())
            }).await;
            Ok(())
        },
        result = receive => result,
    }
}

type PrimaryVideoState = (Arc<Mutex<EngineUiSnapshot>>, mpsc::UnboundedSender<ControlMsg>);

#[inline]
fn rects_overlap(a: DirtyRect, b: DirtyRect) -> bool {
    a.x < b.x.saturating_add(b.width)
        && b.x < a.x.saturating_add(a.width)
        && a.y < b.y.saturating_add(b.height)
        && b.y < a.y.saturating_add(a.height)
}

/// 合并待上传的 H.264 NV12 脏区提示，并仅依据本次新到达的 `dirty_hints` 裁剪旧 4:4:4 瓦片队列，
/// 避免更早一帧未上传的 `prev_hints` 反向删掉夹在两帧 H.264 之间到达的更新 4:4:4 瓦片。
pub(crate) fn merge_incoming_nv12_hints(
    prev_hints: Option<Vec<DirtyRect>>,
    dirty_hints: Vec<DirtyRect>,
    pending_lossless_rects: &mut Vec<DirtyRect>,
) -> Vec<DirtyRect> {
    if dirty_hints.is_empty() {
        pending_lossless_rects.clear();
    } else if !pending_lossless_rects.is_empty() {
        pending_lossless_rects.retain(|r| !dirty_hints.iter().any(|h| rects_overlap(*r, *h)));
    }
    match prev_hints {
        Some(prev) if !prev.is_empty() && !dirty_hints.is_empty() => {
            let mut all = prev;
            all.extend(dirty_hints);
            all
        }
        Some(_) => Vec::new(),
        None => dirty_hints,
    }
}

async fn receive_video(
    stream: &mut RecvStream,
    session_id: SessionId,
    frames: Arc<Mutex<FrameBufferState>>,
    desktop: (u32, u32),
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
    display_id: Option<u32>,
    primary: Option<PrimaryVideoState>,
) -> Result<()> {
    let (pkt_tx, mut pkt_rx) = mpsc::channel::<VideoFramePacket>(6);

    let mut decode_worker = tokio::task::spawn_blocking(move || -> Result<()> {
        let mut cur_desktop = desktop;
        let mut pending_res_switch = false;
        let mut h264_decoder: Option<Box<dyn VideoDecoder>> = None;
        let mut tile_cache = Tile444Cache::new();
        let mut h264_backend_logged = false;

        while let Some(packet) = pkt_rx.blocking_recv() {
            let pkt_dims = (packet.screen_width, packet.screen_height);
            anyhow::ensure!(
                crate::desktop_size_supported(pkt_dims),
                "不支持的远端桌面分辨率 {}×{}",
                pkt_dims.0,
                pkt_dims.1
            );
            let pkt_bytes: u64 = packet.tiles.iter().map(|t| t.data.len() as u64).sum();

            if pkt_dims != cur_desktop {
                tracing::info!(
                    "主控端收到远端分辨率热切换: {}×{} -> {}×{}",
                    cur_desktop.0,
                    cur_desktop.1,
                    pkt_dims.0,
                    pkt_dims.1
                );
                cur_desktop = pkt_dims;
                pending_res_switch = true;
                h264_decoder = None;
                tile_cache.clear();
                if let Some((_, ctrl)) = &primary {
                    let _ = ctrl.send(ControlMsg::QueryDisplayState);
                }
            }

            match packet.codec {
                FrameCodec::H264AnnexB => {
                    let Some(encoded) = packet.tiles.first() else {
                        continue;
                    };
                    let enc_w = encoded.rect.width;
                    let enc_h = encoded.rect.height;
                    let dirty_hints: Vec<DirtyRect> =
                        packet.tiles[1..].iter().map(|t| t.rect).collect();

                    if h264_decoder.is_none() {
                        let dec = create_video_decoder()?;
                        if !h264_backend_logged {
                            tracing::info!(
                                "控制端已激活硬件 H.264 解码器: {}",
                                dec.backend_name()
                            );
                            h264_backend_logged = true;
                        }
                        h264_decoder = Some(dec);
                    }

                    let Some(dec) = h264_decoder.as_mut() else {
                        continue;
                    };
                    dec.configure_dimensions(enc_w, enc_h)?;
                    let decode_started = Instant::now();
                    if let Some(nv12) = dec.decode(&encoded.data, packet.timestamp_us)? {
                        let decode_us = decode_started.elapsed().as_micros() as u64;
                        let mut switched = false;
                        let mut fb = lock_unpoisoned(&frames);
                        if pending_res_switch {
                            fb.decoder = Tile444Decoder::new();
                            fb.desktop_size = pkt_dims;
                            fb.pending_lossless_rects.clear();
                            fb.pending_nv12 = None;
                            fb.primary_replay = None;
                            fb.generation = fb.generation.wrapping_add(1);
                            pending_res_switch = false;
                            switched = true;
                        }
                        let wake_needed = switched
                            || (fb.pending_nv12.is_none() && fb.pending_lossless_rects.is_empty());
                        let prev_hints = fb.pending_nv12.take().map(|(_, hints)| hints);
                        let merged_hints = merge_incoming_nv12_hints(
                            prev_hints,
                            dirty_hints,
                            &mut fb.pending_lossless_rects,
                        );
                        fb.pending_nv12 = Some((nv12, merged_hints));
                        fb.period_bytes += pkt_bytes;
                        fb.period_frames += 1;
                        fb.period_decode_us += decode_us;
                        fb.period_decode_frames += 1;
                        fb.total_frames += 1;
                        drop(fb);
                        if switched {
                            if let Some((state, _)) = &primary {
                                if let Some(info) = lock_unpoisoned(state).session_mut(session_id) {
                                    info.desktop_size = pkt_dims;
                                }
                            }
                            (wake)(GuiWake::StateChanged);
                        } else if wake_needed {
                            (wake)(GuiWake::VideoFrame {
                                session_id,
                                display_id,
                            });
                        }
                    } else {
                        let mut fb = lock_unpoisoned(&frames);
                        fb.period_bytes += pkt_bytes;
                    }
                }
                FrameCodec::Lossless444BatchZstd | FrameCodec::Lossless444TileZstd => {
                    let decode_started = Instant::now();
                    let decoded_tiles = if packet.codec == FrameCodec::Lossless444BatchZstd {
                        decode_batch_packet_with_cache(&packet, &mut tile_cache)?.0
                    } else {
                        decode_packet_tiles_parallel(&packet)?
                    };
                    let decode_us = decode_started.elapsed().as_micros() as u64;
                    let mut switched = false;
                    let mut fb = lock_unpoisoned(&frames);
                    if pending_res_switch && !decoded_tiles.is_empty() {
                        fb.decoder = Tile444Decoder::new();
                        fb.desktop_size = pkt_dims;
                        fb.pending_lossless_rects.clear();
                        fb.pending_nv12 = None;
                        fb.primary_replay = None;
                        fb.generation = fb.generation.wrapping_add(1);
                        pending_res_switch = false;
                        switched = true;
                    }
                    let wake_needed = switched
                        || (fb.pending_nv12.is_none() && fb.pending_lossless_rects.is_empty());
                    fb.decoder
                        .blit_decoded_tiles(pkt_dims.0, pkt_dims.1, &decoded_tiles)?;
                    for tile in &decoded_tiles {
                        fb.pending_lossless_rects.push(tile.rect);
                    }
                    fb.period_bytes += pkt_bytes;
                    fb.period_frames += 1;
                    fb.period_decode_us += decode_us;
                    fb.period_decode_frames += 1;
                    fb.total_frames += 1;
                    drop(fb);
                    if switched {
                        if let Some((state, _)) = &primary {
                            if let Some(info) = lock_unpoisoned(state).session_mut(session_id) {
                                info.desktop_size = pkt_dims;
                            }
                        }
                        (wake)(GuiWake::StateChanged);
                    } else if wake_needed && !decoded_tiles.is_empty() {
                        (wake)(GuiWake::VideoFrame {
                            session_id,
                            display_id,
                        });
                    }
                }
                other => {
                    return Err(anyhow!("暂不支持的视频编码格式: {:?}", other));
                }
            }
        }
        Ok(())
    });

    loop {
        let packet = tokio::select! {
            result = &mut decode_worker => return result?,
            packet = read_framed_msg::<_, VideoFramePacket>(&mut *stream) => packet,
        };
        let Ok(packet) = packet else {
            break;
        };
        if pkt_tx.send(packet).await.is_err() {
            break;
        }
    }
    drop(pkt_tx);
    decode_worker.await??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_incoming_nv12_hints_preserves_interleaved_lossless_updates() {
        let tile_a = DirtyRect {
            x: 0,
            y: 0,
            width: 32,
            height: 32,
        };
        let tile_b = DirtyRect {
            x: 64,
            y: 0,
            width: 32,
            height: 32,
        };
        let tile_c = DirtyRect {
            x: 128,
            y: 0,
            width: 32,
            height: 32,
        };

        // 场景 1：H.264 #1 覆盖全屏（prev_hints=[]），接着 4:4:4 更新 tile_a，
        // 随后 H.264 #2 仅更新 tile_b（不重叠 tile_a）：必须保留 tile_a 的更新 4:4:4 瓦片！
        let mut pending_lossless = vec![tile_a];
        let merged = merge_incoming_nv12_hints(Some(Vec::new()), vec![tile_b], &mut pending_lossless);
        assert!(merged.is_empty(), "合并后的 NV12 仍需先清全屏蒙版");
        assert_eq!(
            pending_lossless,
            vec![tile_a],
            "更早的全屏 H.264 不得反向删掉后到达且未被新 H.264 覆盖的 4:4:4 瓦片"
        );

        // 场景 2：H.264 #1 覆盖 tile_a，接着 4:4:4 更新 tile_a 与 tile_c，
        // 随后 H.264 #2 覆盖 tile_c：仅剔除被新帧覆盖的 tile_c，保留 tile_a！
        let mut pending_lossless = vec![tile_a, tile_c];
        let merged = merge_incoming_nv12_hints(Some(vec![tile_a]), vec![tile_c], &mut pending_lossless);
        assert_eq!(merged, vec![tile_a, tile_c]);
        assert_eq!(pending_lossless, vec![tile_a]);

        // 场景 3：新到达的 H.264 为全屏（dirty_hints=[]）：清空所有更早入队的 4:4:4 瓦片
        let mut pending_lossless = vec![tile_a, tile_b];
        let merged = merge_incoming_nv12_hints(Some(vec![tile_a]), Vec::new(), &mut pending_lossless);
        assert!(merged.is_empty());
        assert!(pending_lossless.is_empty());
    }
}
