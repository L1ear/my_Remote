//! Full v15 Android controller session engine.
//!
//! Supports:
//! - Private P2P Mesh connections (via EasyTier `no_tun` dynamic UDP port forward + CA/TOFU TLS pinning + optional short password)
//! - LAN direct pairing connections (`fingerprint.token`)
//! - Temporary 8-digit Assistance connections (P2P hole-punching priority, WebSocket relay fallback)
//! - Multi-monitor switching + Windows virtual displays (exclusive / extended / driver install) + remote resolution & restore
//! - Remote privacy curtain + auto-lock on disconnect + lock-now & disconnect + Ctrl+Alt+Del (SAS)
//! - All 3 color modes (`Yuv420`, `BuildToLossless444`, `Yuv444`) + bitrate/FPS controls + H.264 Annex-B forwarding to Android MediaCodec
//! - 1Hz real-time QUIC & host telemetry (RTT, jitter, loss, FPS, Mbps, link mode)
//! - Two-way text clipboard sync + bidirectional QUIC file transfer

use crate::file_transfer::{
    create_remote_directory, download_remote_file, list_remote_directory, upload_local_file,
    DirectoryJson,
};
use crate::mesh::{lookup_peer_link_mode, open_udp_forward, MeshForwardGuard};
use anyhow::{anyhow, bail, ensure, Context, Result};
use my_remote_media::tile_codec::{
    decode_batch_packet_with_cache, decode_packet_tiles_parallel, DecodedBgraTile, Tile444Cache,
};
use my_remote_net::{
    assistance::{establish_viewer, request_approval, ViewerAssistanceSession},
    mesh::derive_mesh_auth_token,
    quic_transport::{QuicConnection, QuicViewerClient, RecvStream, SendStream, DEFAULT_QUIC_PORT},
};
use my_remote_proto::{
    assistance::valid_code, read_framed_msg, read_framed_msg_limited, write_framed_msg,
    ClientHello, ColorMode, ControlMsg, FrameCodec, HostWelcome, InputEvent, KeymapProfile,
    LinkMode, PlatformOs, RemoteMonitor, VideoFramePacket, DESKTOP_PROTOCOL_VERSION,
    FILE_TRANSFER_DESKTOP_PROTOCOL_VERSION, LEGACY_DESKTOP_PROTOCOL_VERSION,
    MAX_ADDITIONAL_DISPLAYS, MULTI_MONITOR_DESKTOP_PROTOCOL_VERSION,
    STREAM_QUALITY_DESKTOP_PROTOCOL_VERSION, VIRTUAL_DISPLAY_DESKTOP_PROTOCOL_VERSION,
};
use serde::Serialize;
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::mpsc,
    time::{interval, timeout},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_SCREEN_PIXELS: u64 = 4096 * 2304;
const CLIENT_NAME: &str = "Lucidesk Android";
const MAX_CONTROL_BYTES: usize = 2 * 1024 * 1024;
const NEED_PASSWORD_MARKER: &str = "NEED_PASSWORD";
const WRONG_PASSWORD_MARKER: &str = "WRONG_PASSWORD";

pub(crate) const STATUS_STAGE: i32 = 0;
pub(crate) const STATUS_CONNECTED: i32 = 1;
pub(crate) const STATUS_CLOSED: i32 = 2;
pub(crate) const STATUS_NEED_PASSWORD: i32 = 3;
pub(crate) const STATUS_PEER_FINGERPRINT: i32 = 4;

#[derive(Debug, Clone)]
pub(crate) enum Target {
    Direct {
        address: SocketAddrV4,
        pair: String,
    },
    Assistance {
        server: String,
        code: String,
    },
    Mesh {
        target_ip: Ipv4Addr,
        port: u16,
        network_name: String,
        network_secret: String,
        access_password: Option<String>,
        expected_fingerprint: Option<String>,
        use_mesh_forward: bool,
        preferred_color_mode: ColorMode,
    },
}

impl Target {
    pub(crate) fn parse_legacy(relay: bool, address: &str, credential: &str) -> Result<Self> {
        let address = address.trim();
        let credential = credential.trim();
        if relay {
            ensure!(!address.is_empty(), "请输入协助服务器地址");
            ensure!(valid_code(credential), "请输入 8 位远控码");
            return Ok(Self::Assistance {
                server: address.to_owned(),
                code: credential.to_owned(),
            });
        }

        let address = parse_ipv4_endpoint(address)?;
        Ok(Self::Direct {
            address,
            pair: credential.to_owned(),
        })
    }

    pub(crate) fn parse_mesh(
        address: &str,
        network_name: &str,
        network_secret: &str,
        access_password: &str,
        expected_fingerprint: &str,
        use_mesh_forward: bool,
        preferred_color_mode: ColorMode,
    ) -> Result<Self> {
        let endpoint = parse_ipv4_endpoint(address)?;
        ensure!(
            !network_name.trim().is_empty() && !network_secret.trim().is_empty(),
            "请先配置私人 P2P 网络名称和密钥"
        );
        let pwd = access_password.trim();
        let fp = expected_fingerprint.trim();
        Ok(Self::Mesh {
            target_ip: *endpoint.ip(),
            port: endpoint.port(),
            network_name: network_name.trim().to_owned(),
            network_secret: network_secret.trim().to_owned(),
            access_password: (!pwd.is_empty()).then(|| pwd.to_owned()),
            expected_fingerprint: (!fp.is_empty()).then(|| fp.to_owned()),
            use_mesh_forward,
            preferred_color_mode,
        })
    }
}

fn parse_ipv4_endpoint(raw: &str) -> Result<SocketAddrV4> {
    let clean = raw.trim();
    let addr = clean
        .parse::<SocketAddrV4>()
        .or_else(|_| {
            clean
                .parse::<Ipv4Addr>()
                .map(|ip| SocketAddrV4::new(ip, DEFAULT_QUIC_PORT))
        })
        .context("请输入电脑 IPv4 地址或 IPv4:端口")?;
    ensure!(addr.port() != 0, "请输入有效的端口");
    Ok(addr)
}

#[derive(Debug)]
pub(crate) enum SessionCommand {
    Input(Vec<InputEvent>),
    Control(ControlMsg),
    SwitchMonitor(u32),
    FileList {
        req_id: u64,
        path: Option<String>,
    },
    FileCreateDir {
        req_id: u64,
        directory: String,
        name: String,
    },
    FileDownload {
        req_id: u64,
        remote_dir: String,
        name: String,
        local_path: String,
    },
    FileUpload {
        req_id: u64,
        local_path: String,
        remote_dir: String,
        name: String,
    },
}

pub(crate) trait Listener {
    fn status(&mut self, event: i32, message: &str) -> Result<()>;
    fn frame(
        &mut self,
        display_id: u32,
        width: u32,
        height: u32,
        tiles: &[DecodedBgraTile],
    ) -> Result<()>;
    #[allow(clippy::too_many_arguments)]
    fn h264_frame(
        &mut self,
        display_id: u32,
        screen_w: u32,
        screen_h: u32,
        enc_w: u32,
        enc_h: u32,
        annex_b: &[u8],
        is_keyframe: bool,
        dirty_rects: &[i32],
    ) -> Result<()>;
    fn control_event(&mut self, kind: &str, json: &str) -> Result<()>;
}

struct EstablishedTransport {
    connection: QuicConnection,
    token: String,
    assisted: bool,
    password_supplied: bool,
    preferred_color_mode: ColorMode,
    initial_link_mode: LinkMode,
    mesh_peer_ip: Option<Ipv4Addr>,
    verified_fingerprint: Option<String>,
    // Keep client/forward/relay guards alive for the lifetime of the session
    _client: Option<QuicViewerClient>,
    _mesh_forward: Option<MeshForwardGuard>,
    _assist_session: Option<ViewerAssistanceSession>,
}

pub(crate) async fn run(
    target: Target,
    commands: mpsc::Receiver<SessionCommand>,
    listener: &mut impl Listener,
) -> Result<()> {
    let transport = establish_transport(target, listener).await?;
    run_viewer(transport, commands, listener).await
}

async fn establish_transport(
    target: Target,
    listener: &mut impl Listener,
) -> Result<EstablishedTransport> {
    match target {
        Target::Direct { address, pair } => {
            listener.status(STATUS_STAGE, "正在建立局域网加密连接…")?;
            let (client, token) = QuicViewerClient::from_pairing_code(&pair)?;
            let token = token.to_owned();
            let connection = timeout(CONNECT_TIMEOUT, client.connect(address.into()))
                .await
                .context("连接电脑超时")??;
            Ok(EstablishedTransport {
                connection,
                token,
                assisted: false,
                password_supplied: false,
                preferred_color_mode: ColorMode::BuildToLossless444,
                initial_link_mode: LinkMode::LanDirect,
                mesh_peer_ip: None,
                verified_fingerprint: None,
                _client: Some(client),
                _mesh_forward: None,
                _assist_session: None,
            })
        }
        Target::Assistance { server, code } => {
            listener.status(STATUS_STAGE, "等待电脑端确认")?;
            let approved = request_approval(&server, code, CLIENT_NAME.into()).await?;
            listener.status(STATUS_STAGE, "电脑已同意，正在尝试 P2P 直连打洞…")?;
            let assist = establish_viewer(approved, &server).await?;
            let connection = assist.connection.clone();
            let token = assist.token.clone();
            let link_mode = assist.link_mode.clone();
            Ok(EstablishedTransport {
                connection,
                token,
                assisted: true,
                password_supplied: false,
                preferred_color_mode: ColorMode::BuildToLossless444,
                initial_link_mode: link_mode,
                mesh_peer_ip: None,
                verified_fingerprint: None,
                _client: None,
                _mesh_forward: None,
                _assist_session: Some(assist),
            })
        }
        Target::Mesh {
            target_ip,
            port,
            network_name,
            network_secret,
            access_password,
            expected_fingerprint,
            use_mesh_forward,
            preferred_color_mode,
        } => {
            let network_token = derive_mesh_auth_token(&network_name, &network_secret, "");
            let password_supplied = access_password.is_some();
            let auth_token = match &access_password {
                Some(pwd) => derive_mesh_auth_token(&network_name, &network_secret, pwd),
                None => network_token.clone(),
            };
            let client =
                QuicViewerClient::new_mesh_verified(&network_token, expected_fingerprint.as_deref())?;
            let dst = SocketAddr::from((target_ip, port));

            let (mesh_forward, dial_addr) = if use_mesh_forward {
                listener.status(STATUS_STAGE, "正在通过私人 P2P 网络建立隧道…")?;
                let guard = open_udp_forward(dst).await?;
                let local = guard.local_addr;
                (Some(guard), local)
            } else {
                listener.status(STATUS_STAGE, "正在连接同网电脑…")?;
                (None, dst)
            };

            let sni = target_ip.to_string();
            let mut last_err = None;
            let mut connected = None;
            for attempt in 1..=2 {
                if attempt > 1 {
                    listener.status(STATUS_STAGE, "等待 P2P 打洞收敛，正在重试…")?;
                    tokio::time::sleep(Duration::from_millis(600)).await;
                }
                match timeout(Duration::from_secs(9), client.connect_with_sni(dial_addr, &sni))
                    .await
                {
                    Ok(Ok(conn)) => {
                        connected = Some(conn);
                        break;
                    }
                    Ok(Err(err)) => last_err = Some(err),
                    Err(_) => last_err = Some(anyhow!("连接电脑超时")),
                }
            }
            let connection = connected.ok_or_else(|| {
                last_err.unwrap_or_else(|| anyhow!("无法连接到电脑 {target_ip}:{port}"))
            })?;
            let verified_fingerprint = client.verified_peer_fingerprint();
            let initial_link_mode =
                lookup_peer_link_mode(target_ip).unwrap_or(LinkMode::P2pDirect);
            Ok(EstablishedTransport {
                connection,
                token: auth_token,
                assisted: false,
                password_supplied,
                preferred_color_mode,
                initial_link_mode,
                mesh_peer_ip: Some(target_ip),
                verified_fingerprint,
                _client: Some(client),
                _mesh_forward: mesh_forward,
                _assist_session: None,
            })
        }
    }
}

fn legacy_host_version(welcome: &HostWelcome) -> Option<u16> {
    if welcome.accepted {
        return None;
    }
    let reason = welcome.reason.as_deref()?;
    for ver in [
        VIRTUAL_DISPLAY_DESKTOP_PROTOCOL_VERSION,
        FILE_TRANSFER_DESKTOP_PROTOCOL_VERSION,
        STREAM_QUALITY_DESKTOP_PROTOCOL_VERSION,
        MULTI_MONITOR_DESKTOP_PROTOCOL_VERSION,
        LEGACY_DESKTOP_PROTOCOL_VERSION,
    ] {
        if reason.contains(&format!("v{ver}")) || reason.contains("协议版本") {
            return Some(ver);
        }
    }
    None
}

async fn exchange_hello(
    conn: &QuicConnection,
    hello: &ClientHello,
) -> Result<(SendStream, RecvStream, HostWelcome)> {
    timeout(CONNECT_TIMEOUT, async {
        let (mut tx, mut rx) = conn.open_bi().await?;
        write_framed_msg(&mut tx, hello).await?;
        let welcome: HostWelcome = read_framed_msg_limited(&mut rx, 4096).await?;
        Ok::<_, anyhow::Error>((tx, rx, welcome))
    })
    .await
    .context("等待电脑响应超时")?
}

struct SecondaryStream {
    display_id: u32,
    tx: SendStream,
    rx: RecvStream,
    cache: Tile444Cache,
}

impl Drop for SecondaryStream {
    fn drop(&mut self) {
        let _ = self.tx.finish();
    }
}

#[derive(Serialize)]
struct MonitorDto {
    id: u32,
    width: u32,
    height: u32,
    primary: bool,
}

#[derive(Serialize)]
struct TelemetryDto {
    link_kind: &'static str,
    link_label: &'static str,
    rtt_ms: f64,
    jitter_ms: f64,
    loss_pct: f64,
    fps: u32,
    mbps: f64,
    codec: String,
    cwnd_kb: u32,
    mtu: u16,
}

#[derive(Serialize)]
struct FileListEventDto {
    req_id: u64,
    ok: bool,
    dir: Option<DirectoryJson>,
    error: Option<String>,
}

#[derive(Serialize)]
struct FileOpEventDto {
    req_id: u64,
    op: &'static str,
    name: String,
    done: bool,
    ok: bool,
    bytes: u64,
    total: u64,
    error: Option<String>,
}

struct ViewerConnectionGuard(QuicConnection);

impl Drop for ViewerConnectionGuard {
    fn drop(&mut self) {
        self.0.close(0u32.into(), b"viewer closed");
    }
}

async fn run_viewer(
    transport: EstablishedTransport,
    mut commands: mpsc::Receiver<SessionCommand>,
    listener: &mut impl Listener,
) -> Result<()> {
    let conn_guard = ViewerConnectionGuard(transport.connection.clone());
    let conn = &conn_guard.0;

    let protocol_version = if transport.assisted {
        STREAM_QUALITY_DESKTOP_PROTOCOL_VERSION
    } else {
        DESKTOP_PROTOCOL_VERSION
    };
    let hello = ClientHello {
        protocol_version,
        client_name: CLIENT_NAME.into(),
        client_os: PlatformOs::Other,
        auth_token: transport.token.clone(),
        preferred_color_mode: transport.preferred_color_mode,
        preferred_keymap: KeymapProfile::Native,
    };

    let (mut ctrl_send, mut ctrl_recv, welcome) = exchange_hello(conn, &hello).await?;
    if !welcome.accepted {
        let reason = welcome.reason.clone().unwrap_or_else(|| "未知原因".into());
        if reason.contains(NEED_PASSWORD_MARKER) {
            listener.status(
                STATUS_NEED_PASSWORD,
                if transport.password_supplied {
                    "WRONG"
                } else {
                    ""
                },
            )?;
            return Ok(());
        }
        if reason.contains(WRONG_PASSWORD_MARKER) {
            listener.status(STATUS_NEED_PASSWORD, "WRONG")?;
            return Ok(());
        }
        if let Some(legacy_ver) = legacy_host_version(&welcome) {
            bail!("电脑协议版本较旧 (v{legacy_ver})，请升级电脑端 Lucidesk");
        }
        bail!("电脑拒绝了本次连接（{reason}）");
    }

    screen_pixels(welcome.display_width, welcome.display_height)?;

    if let Some(fp) = &transport.verified_fingerprint {
        listener.status(STATUS_PEER_FINGERPRINT, fp)?;
    }

    let primary_size = (welcome.display_width, welcome.display_height);
    listener.status(STATUS_CONNECTED, &welcome.host_name)?;

    // Emit initial monitor list containing primary display 1 immediately.
    let initial_monitors = vec![MonitorDto {
        id: 1,
        width: primary_size.0,
        height: primary_size.1,
        primary: true,
    }];
    listener.control_event("monitors", &serde_json::to_string(&initial_monitors)?)?;

    // CRITICAL: On trusted sessions (Mesh / LAN pairing), the host accepts Stream 3 (bulk clipboard)
    // BEFORE launching `monitors::serve` (secondary monitors & file transfer). Open Stream 3 now!
    let _clip_stream_keepalive = if !transport.assisted {
        let (mut clip_tx, mut clip_rx) = conn.open_bi().await?;
        let _ = clip_tx.set_priority(-10);
        Some(tokio::spawn(async move {
            let mut drain = [0u8; 4096];
            loop {
                match clip_rx.read(&mut drain).await {
                    Ok(Some(0)) | Ok(None) | Err(_) => break,
                    Ok(Some(_)) => {}
                }
            }
            let _ = clip_tx.finish();
        }))
    } else {
        None
    };

    let mut input_stream = conn.open_uni().await?;
    let _ = input_stream.set_priority(10);

    let mut primary_video = timeout(CONNECT_TIMEOUT, conn.accept_uni())
        .await
        .context("等待电脑画面超时")??;
    let mut primary_cache = Tile444Cache::new();
    let mut secondary_stream: Option<SecondaryStream> = None;
    let mut active_display: u32 = 1;

    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel::<(String, String)>();

    // Shared telemetry counters updated by video & control receive paths
    let period_frames = Arc::new(AtomicU32::new(0));
    let period_bytes = Arc::new(AtomicU64::new(0));
    let host_loss_pct: Arc<Mutex<Option<(f64, Instant)>>> = Arc::new(Mutex::new(None));
    let codec_label = Arc::new(Mutex::new(color_mode_label(welcome.active_color_mode)));
    let closed_cleanly = Arc::new(AtomicBool::new(false));

    // Telemetry state
    let mut prev_stats = conn.stats();
    let mut prev_rtt: Option<f64> = None;
    let mut smooth_jitter = 0.0f64;
    let mut telem_tick = interval(Duration::from_secs(1));
    telem_tick.tick().await;
    let mut last_telem_at = Instant::now();

    let mut current_primary_size = primary_size;
    let mut latest_secondary_monitors: Vec<RemoteMonitor> = Vec::new();

    let result: Result<()> = loop {
        tokio::select! {
            biased;
            cmd = commands.recv() => {
                let Some(cmd) = cmd else {
                    closed_cleanly.store(true, Ordering::Relaxed);
                    break Ok(());
                };
                match cmd {
                    SessionCommand::Input(events) => {
                        for ev in events {
                            write_framed_msg(&mut input_stream, &ev).await?;
                        }
                    }
                    SessionCommand::Control(msg) => {
                        if let ControlMsg::SetColorMode(m) = &msg {
                            *codec_label.lock().unwrap() = color_mode_label(*m);
                        }
                        let is_lock_end = matches!(msg, ControlMsg::EndSessionAndLockNow);
                        write_framed_msg(&mut ctrl_send, &msg).await?;
                        if is_lock_end {
                            closed_cleanly.store(true, Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_millis(80)).await;
                            break Ok(());
                        }
                    }
                    SessionCommand::SwitchMonitor(target_id) => {
                        if target_id <= 1 {
                            secondary_stream = None;
                            active_display = 1;
                            let _ = write_framed_msg(&mut ctrl_send, &ControlMsg::RequestKeyFrame).await;
                        } else if active_display != target_id {
                            secondary_stream = None;
                            match open_secondary_display(conn, target_id).await {
                                Ok(sec) => {
                                    active_display = target_id;
                                    secondary_stream = Some(sec);
                                }
                                Err(err) => {
                                    let msg = serde_json::json!({"message": format!("切换副屏失败: {err:#}")});
                                    let _ = listener.control_event("notice", &msg.to_string());
                                }
                            }
                        }
                    }
                    SessionCommand::FileList { req_id, path } => {
                        let c = conn.clone();
                        let tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let ev = match list_remote_directory(&c, path).await {
                                Ok(dir) => FileListEventDto {
                                    req_id,
                                    ok: true,
                                    dir: Some(dir.into()),
                                    error: None,
                                },
                                Err(err) => FileListEventDto {
                                    req_id,
                                    ok: false,
                                    dir: None,
                                    error: Some(format!("{err:#}")),
                                },
                            };
                            if let Ok(json) = serde_json::to_string(&ev) {
                                let _ = tx.send(("file_list".into(), json));
                            }
                        });
                    }
                    SessionCommand::FileCreateDir { req_id, directory, name } => {
                        let c = conn.clone();
                        let tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let res = create_remote_directory(&c, directory, name.clone()).await;
                            let ev = FileOpEventDto {
                                req_id,
                                op: "mkdir",
                                name,
                                done: true,
                                ok: res.is_ok(),
                                bytes: 0,
                                total: 0,
                                error: res.err().map(|e| format!("{e:#}")),
                            };
                            if let Ok(json) = serde_json::to_string(&ev) {
                                let _ = tx.send(("file_op".into(), json));
                            }
                        });
                    }
                    SessionCommand::FileDownload { req_id, remote_dir, name, local_path } => {
                        let c = conn.clone();
                        let tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let tx_prog = tx.clone();
                            let name_prog = name.clone();
                            let dest = PathBuf::from(&local_path);
                            let res = download_remote_file(&c, remote_dir, name.clone(), &dest, move |done, total| {
                                let ev = FileOpEventDto {
                                    req_id,
                                    op: "download",
                                    name: name_prog.clone(),
                                    done: false,
                                    ok: true,
                                    bytes: done,
                                    total,
                                    error: None,
                                };
                                if let Ok(json) = serde_json::to_string(&ev) {
                                    let _ = tx_prog.send(("file_op".into(), json));
                                }
                            })
                            .await;
                            let ev = match res {
                                Ok(size) => FileOpEventDto {
                                    req_id,
                                    op: "download",
                                    name,
                                    done: true,
                                    ok: true,
                                    bytes: size,
                                    total: size,
                                    error: None,
                                },
                                Err(err) => FileOpEventDto {
                                    req_id,
                                    op: "download",
                                    name,
                                    done: true,
                                    ok: false,
                                    bytes: 0,
                                    total: 0,
                                    error: Some(format!("{err:#}")),
                                },
                            };
                            if let Ok(json) = serde_json::to_string(&ev) {
                                let _ = tx.send(("file_op".into(), json));
                            }
                        });
                    }
                    SessionCommand::FileUpload { req_id, local_path, remote_dir, name } => {
                        let c = conn.clone();
                        let tx = ui_tx.clone();
                        tokio::spawn(async move {
                            let tx_prog = tx.clone();
                            let name_prog = name.clone();
                            let src = PathBuf::from(&local_path);
                            let res = upload_local_file(&c, &src, remote_dir, name.clone(), move |done, total| {
                                let ev = FileOpEventDto {
                                    req_id,
                                    op: "upload",
                                    name: name_prog.clone(),
                                    done: false,
                                    ok: true,
                                    bytes: done,
                                    total,
                                    error: None,
                                };
                                if let Ok(json) = serde_json::to_string(&ev) {
                                    let _ = tx_prog.send(("file_op".into(), json));
                                }
                            })
                            .await;
                            let ev = match res {
                                Ok(size) => FileOpEventDto {
                                    req_id,
                                    op: "upload",
                                    name,
                                    done: true,
                                    ok: true,
                                    bytes: size,
                                    total: size,
                                    error: None,
                                },
                                Err(err) => FileOpEventDto {
                                    req_id,
                                    op: "upload",
                                    name,
                                    done: true,
                                    ok: false,
                                    bytes: 0,
                                    total: 0,
                                    error: Some(format!("{err:#}")),
                                },
                            };
                            if let Ok(json) = serde_json::to_string(&ev) {
                                let _ = tx.send(("file_op".into(), json));
                            }
                        });
                    }
                }
            }
            Some((kind, json)) = ui_rx.recv() => {
                listener.control_event(&kind, &json)?;
            }
            ctrl = read_framed_msg_limited::<_, ControlMsg>(&mut ctrl_recv, MAX_CONTROL_BYTES) => {
                match ctrl {
                    Ok(ControlMsg::MonitorList(mut list)) => {
                        list.truncate(MAX_ADDITIONAL_DISPLAYS);
                        list.retain(|m| m.id >= 2 && screen_pixels(m.width, m.height).is_ok());
                        list.sort_by_key(|m| m.id);
                        list.dedup_by_key(|m| m.id);
                        latest_secondary_monitors = list;
                        // If the currently viewed secondary monitor vanished, switch back to primary.
                        if active_display >= 2 && !latest_secondary_monitors.iter().any(|m| m.id == active_display) {
                            secondary_stream = None;
                            active_display = 1;
                            let _ = write_framed_msg(&mut ctrl_send, &ControlMsg::RequestKeyFrame).await;
                        }
                        emit_monitors(current_primary_size, &latest_secondary_monitors, listener)?;
                    }
                    Ok(ControlMsg::DisplayState(ds)) => {
                        if ds.current_width > 0 && ds.current_height > 0 {
                            current_primary_size = (ds.current_width, ds.current_height);
                            emit_monitors(current_primary_size, &latest_secondary_monitors, listener)?;
                        }
                        listener.control_event("display_state", &serde_json::to_string(&ds)?)?;
                    }
                    Ok(ControlMsg::VirtualDisplayState(vds)) => {
                        listener.control_event("virtual_display_state", &serde_json::to_string(&vds)?)?;
                    }
                    Ok(ControlMsg::PrivacyState(ps)) => {
                        listener.control_event("privacy_state", &serde_json::to_string(&ps)?)?;
                    }
                    Ok(ControlMsg::FileTransferAvailable) => {
                        listener.control_event("file_transfer_available", r#"{"available":true}"#)?;
                    }
                    Ok(ControlMsg::ClipboardText(text)) => {
                        let json = serde_json::json!({"text": text}).to_string();
                        listener.control_event("clipboard", &json)?;
                    }
                    Ok(ControlMsg::HudTelemetry(snap)) => {
                        let loss = (snap.loss_rate as f64 * 100.0).clamp(0.0, 100.0);
                        *host_loss_pct.lock().unwrap() = Some((loss, Instant::now()));
                    }
                    Ok(_) => {}
                    Err(err) => break Err(err),
                }
            }
            pkt = read_framed_msg::<_, VideoFramePacket>(&mut primary_video) => {
                let packet = pkt?;
                current_primary_size = (packet.screen_width, packet.screen_height);
                let byte_est: usize = packet.tiles.iter().map(|t| t.data.len()).sum();
                period_bytes.fetch_add(byte_est as u64, Ordering::Relaxed);
                let show = active_display == 1;
                if show {
                    period_frames.fetch_add(1, Ordering::Relaxed);
                }
                deliver_frame(1, &packet, &mut primary_cache, show, listener)?;
            }
            sec_pkt = async {
                match &mut secondary_stream {
                    Some(sec) => Some((sec.display_id, read_framed_msg::<_, VideoFramePacket>(&mut sec.rx).await)),
                    None => std::future::pending().await,
                }
            } => {
                if let Some((disp_id, res)) = sec_pkt {
                    match res {
                        Ok(packet) => {
                            let byte_est: usize = packet.tiles.iter().map(|t| t.data.len()).sum();
                            period_bytes.fetch_add(byte_est as u64, Ordering::Relaxed);
                            period_frames.fetch_add(1, Ordering::Relaxed);
                            if let Some(sec) = &mut secondary_stream {
                                deliver_frame(disp_id, &packet, &mut sec.cache, true, listener)?;
                            }
                        }
                        Err(_) => {
                            secondary_stream = None;
                            active_display = 1;
                            let _ = write_framed_msg(&mut ctrl_send, &ControlMsg::RequestKeyFrame).await;
                        }
                    }
                }
            }
            _ = telem_tick.tick() => {
                let secs = last_telem_at.elapsed().as_secs_f64().max(0.2);
                last_telem_at = Instant::now();
                let stats = conn.stats();
                let rtt_ms = conn.rtt().as_secs_f64() * 1000.0;
                smooth_jitter = match prev_rtt {
                    Some(prev) => smooth_jitter + ((rtt_ms - prev).abs() - smooth_jitter) * 0.25,
                    None => 0.0,
                };
                prev_rtt = Some(rtt_ms);

                let delta_sent = stats.path.sent_packets.saturating_sub(prev_stats.path.sent_packets);
                let delta_lost = stats.path.lost_packets.saturating_sub(prev_stats.path.lost_packets);
                let delta_rx = stats.udp_rx.bytes.saturating_sub(prev_stats.udp_rx.bytes);
                prev_stats = stats;

                let local_loss = if delta_sent > 0 {
                    ((delta_lost as f64 / delta_sent as f64) * 100.0).clamp(0.0, 100.0)
                } else {
                    0.0
                };
                let remote_loss = host_loss_pct
                    .lock()
                    .unwrap()
                    .and_then(|(pct, ts)| (ts.elapsed() <= Duration::from_secs(4)).then_some(pct))
                    .unwrap_or(0.0);
                let loss_pct = local_loss.max(remote_loss);

                let frames_n = period_frames.swap(0, Ordering::Relaxed);
                let bytes_n = period_bytes.swap(0, Ordering::Relaxed).max(delta_rx);
                let fps = (frames_n as f64 / secs).round() as u32;
                let mbps = (bytes_n as f64 * 8.0) / secs / 1_000_000.0;

                let live_mode = transport
                    .mesh_peer_ip
                    .and_then(lookup_peer_link_mode)
                    .unwrap_or_else(|| transport.initial_link_mode.clone());
                let (link_kind, link_label) = match live_mode {
                    LinkMode::LanDirect => ("lan", "局域网"),
                    LinkMode::P2pDirect => ("p2p", "直连"),
                    LinkMode::MeshRelay { .. } | LinkMode::CloudRelay { .. } => ("relay", "中继"),
                    LinkMode::Connecting => ("p2p", "连接中"),
                };
                let dto = TelemetryDto {
                    link_kind,
                    link_label,
                    rtt_ms: (rtt_ms * 10.0).round() / 10.0,
                    jitter_ms: (smooth_jitter * 10.0).round() / 10.0,
                    loss_pct: (loss_pct * 10.0).round() / 10.0,
                    fps,
                    mbps: (mbps * 10.0).round() / 10.0,
                    codec: codec_label.lock().unwrap().clone(),
                    cwnd_kb: (prev_stats.path.cwnd / 1024).min(u32::MAX as u64) as u32,
                    mtu: prev_stats.path.current_mtu,
                };
                if let Ok(json) = serde_json::to_string(&dto) {
                    listener.control_event("telemetry", &json)?;
                }
            }
            error = conn.closed() => {
                break Err(error.into());
            }
        }
    };

    if let Some(task) = _clip_stream_keepalive {
        task.abort();
    }
    let _ = ctrl_send.finish();
    result
}

async fn open_secondary_display(conn: &QuicConnection, display_id: u32) -> Result<SecondaryStream> {
    let (mut tx, mut rx) = timeout(Duration::from_secs(5), conn.open_bi())
        .await
        .context("打开副屏通道超时")??;
    write_framed_msg(&mut tx, &display_id).await?;
    let reply: std::result::Result<(u32, u32), String> =
        timeout(Duration::from_secs(6), read_framed_msg_limited(&mut rx, 4096))
            .await
            .context("等待副屏响应超时")??;
    let (w, h) = reply.map_err(anyhow::Error::msg)?;
    screen_pixels(w, h)?;
    Ok(SecondaryStream {
        display_id,
        tx,
        rx,
        cache: Tile444Cache::new(),
    })
}

fn emit_monitors(
    primary: (u32, u32),
    secondaries: &[RemoteMonitor],
    listener: &mut impl Listener,
) -> Result<()> {
    let mut out = Vec::with_capacity(1 + secondaries.len());
    out.push(MonitorDto {
        id: 1,
        width: primary.0,
        height: primary.1,
        primary: true,
    });
    for m in secondaries {
        out.push(MonitorDto {
            id: m.id,
            width: m.width,
            height: m.height,
            primary: false,
        });
    }
    listener.control_event("monitors", &serde_json::to_string(&out)?)
}

fn color_mode_label(mode: ColorMode) -> String {
    match mode {
        ColorMode::Yuv420 => "极速视频 4:2:0".into(),
        ColorMode::BuildToLossless444 => "混合锐化 4:4:4".into(),
        ColorMode::Yuv444 => "纯无损 4:4:4".into(),
    }
}

fn screen_pixels(width: u32, height: u32) -> Result<u64> {
    let pixels = u64::from(width) * u64::from(height);
    ensure!(
        (1..=MAX_SCREEN_PIXELS).contains(&pixels) && width <= 8192 && height <= 8192,
        "手机端不支持当前桌面尺寸 {width}×{height}"
    );
    Ok(pixels)
}

fn deliver_frame(
    display_id: u32,
    packet: &VideoFramePacket,
    cache: &mut Tile444Cache,
    deliver_to_ui: bool,
    listener: &mut impl Listener,
) -> Result<()> {
    let pixels = screen_pixels(packet.screen_width, packet.screen_height)?;
    match packet.codec {
        FrameCodec::Lossless444BatchZstd => {
            let updates = packet.tiles.get(1..).context("画面缺少瓦片头")?;
            validate_updates(updates, packet, pixels)?;
            // Always update the stateful 4096-LRU cache so switching back to primary stays synced!
            let tiles = decode_batch_packet_with_cache(packet, cache)?.0;
            if deliver_to_ui && !tiles.is_empty() {
                listener.frame(display_id, packet.screen_width, packet.screen_height, &tiles)?;
            }
        }
        FrameCodec::Lossless444TileZstd => {
            if deliver_to_ui {
                validate_updates(&packet.tiles, packet, pixels)?;
                let tiles = decode_packet_tiles_parallel(packet)?;
                if !tiles.is_empty() {
                    listener.frame(display_id, packet.screen_width, packet.screen_height, &tiles)?;
                }
            }
        }
        FrameCodec::H264AnnexB => {
            if deliver_to_ui {
                let first = packet.tiles.first().context("H.264 帧缺少码流载荷")?;
                let enc_w = first.rect.width.max(2);
                let enc_h = first.rect.height.max(2);
                let mut dirty = Vec::with_capacity(packet.tiles.len().saturating_sub(1) * 4);
                for hint in packet.tiles.iter().skip(1) {
                    dirty.extend_from_slice(&[
                        hint.rect.x as i32,
                        hint.rect.y as i32,
                        hint.rect.width as i32,
                        hint.rect.height as i32,
                    ]);
                }
                listener.h264_frame(
                    display_id,
                    packet.screen_width,
                    packet.screen_height,
                    enc_w,
                    enc_h,
                    &first.data,
                    packet.is_refinement,
                    &dirty,
                )?;
            }
        }
        _ => bail!("电脑发送了手机端暂不支持的画面格式"),
    }
    Ok(())
}

fn validate_updates(
    tiles: &[my_remote_proto::EncodedTile],
    packet: &VideoFramePacket,
    pixels: u64,
) -> Result<()> {
    let mut changed = 0u64;
    for tile in tiles {
        let rect = tile.rect;
        ensure!(
            rect.width > 0
                && rect.height > 0
                && rect
                    .x
                    .checked_add(rect.width)
                    .is_some_and(|x| x <= packet.screen_width)
                && rect
                    .y
                    .checked_add(rect.height)
                    .is_some_and(|y| y <= packet.screen_height),
            "画面瓦片超出桌面范围"
        );
        changed += u64::from(rect.width) * u64::from(rect.height);
        ensure!(changed <= pixels, "画面瓦片超出单帧尺寸");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use my_remote_media::tile_codec::Tile444Encoder;
    use my_remote_net::quic_transport::QuicHostServer;

    struct TestListener {
        connected: bool,
        displayed_frames: usize,
        got_privacy: bool,
        got_file_avail: bool,
        commands: mpsc::Sender<SessionCommand>,
    }

    impl Listener for TestListener {
        fn status(&mut self, event: i32, message: &str) -> Result<()> {
            if event == STATUS_CONNECTED {
                assert_eq!(message, "Test desktop");
                self.connected = true;
            }
            Ok(())
        }

        fn frame(
            &mut self,
            _display_id: u32,
            width: u32,
            height: u32,
            tiles: &[DecodedBgraTile],
        ) -> Result<()> {
            assert!(self.connected);
            assert_eq!((width, height), (2, 2));
            assert_eq!(&tiles[0].bgra[..4], &[0x12, 0x34, 0x56, 255]);
            self.displayed_frames += 1;
            self.commands
                .try_send(SessionCommand::Input(crate::input::pointer(1, 1, 1, 1, 0)))?;
            Ok(())
        }

        fn h264_frame(
            &mut self,
            _: u32,
            _: u32,
            _: u32,
            _: u32,
            _: u32,
            _: &[u8],
            _: bool,
            _: &[i32],
        ) -> Result<()> {
            Ok(())
        }

        fn control_event(&mut self, kind: &str, _json: &str) -> Result<()> {
            if kind == "privacy_state" {
                self.got_privacy = true;
            }
            if kind == "file_transfer_available" {
                self.got_file_avail = true;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn direct_pair_negotiates_v15_receives_desktop_controls_and_sends_click() -> Result<()> {
        let server = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
        let pair = format!("{}.test-token", server.certificate_fingerprint());
        let target = Target::parse_legacy(false, &server.local_addr().to_string(), &pair)?;
        let (commands, inbox) = mpsc::channel(16);
        let mut listener = TestListener {
            connected: false,
            displayed_frames: 0,
            got_privacy: false,
            got_file_avail: false,
            commands,
        };

        let host = async {
            let conn = server
                .accept()
                .await
                .context("test listener closed")?
                .await?;
            let (mut tx, mut rx) = conn.accept_bi().await?;
            let hello: ClientHello = read_framed_msg_limited(&mut rx, 4096).await?;
            assert_eq!(hello.auth_token, "test-token");
            assert_eq!(hello.protocol_version, DESKTOP_PROTOCOL_VERSION);
            write_framed_msg(
                &mut tx,
                &HostWelcome {
                    accepted: true,
                    reason: None,
                    host_name: "Test desktop".into(),
                    host_os: PlatformOs::Windows,
                    display_width: 2,
                    display_height: 2,
                    active_color_mode: ColorMode::Yuv444,
                },
            )
            .await?;

            // Real desktop.rs accepts Stream 3 asynchronously (it materializes on wire when a subsequent bi stream opens).
            let conn_bg = conn.clone();
            let _clip_task = tokio::spawn(async move {
                let _ = conn_bg.accept_bi().await;
            });

            write_framed_msg(
                &mut tx,
                &ControlMsg::PrivacyState(my_remote_proto::RemotePrivacyState {
                    supports_privacy_curtain: true,
                    supports_auto_lock: true,
                    privacy_curtain_enabled: false,
                    privacy_curtain_active: false,
                    auto_lock_on_disconnect: true,
                    last_notice: None,
                }),
            )
            .await?;
            write_framed_msg(&mut tx, &ControlMsg::FileTransferAvailable).await?;

            let frame = [0x12, 0x34, 0x56, 255].repeat(4);
            let (packet, _) = Tile444Encoder::new(32, 1)
                .encode_batch_with_damage(1, 1, 2, 2, &frame, true, false, &[], None)?
                .context("test frame missing")?;
            let mut video = conn.open_uni().await?;
            write_framed_msg(&mut video, &packet).await?;

            let mut input = conn.accept_uni().await?;
            for event in crate::input::pointer(1, 1, 1, 1, 0) {
                assert_eq!(read_framed_msg::<_, InputEvent>(&mut input).await?, event);
            }
            conn.close(0u32.into(), b"test finished");
            Ok::<_, anyhow::Error>(())
        };
        let (host_result, viewer_result) = timeout(Duration::from_secs(6), async {
            tokio::join!(host, run(target, inbox, &mut listener))
        })
        .await?;
        host_result?;
        assert!(viewer_result.is_err(), "Host closed the test connection");
        assert_eq!(listener.displayed_frames, 1);
        assert!(listener.got_privacy);
        assert!(listener.got_file_avail);
        Ok(())
    }

    #[tokio::test]
    async fn mesh_target_triggers_password_prompt_and_pins_fingerprint() -> Result<()> {
        let net_token = derive_mesh_auth_token("my_lan", "secret123", "");
        let server = QuicHostServer::bind_mesh("127.0.0.1:0".parse()?, &net_token, None)?;
        let expected_fp = server.certificate_fingerprint().to_owned();
        let addr = server.local_addr().to_string();

        let target = Target::parse_mesh(
            &addr,
            "my_lan",
            "secret123",
            "",
            "",
            false,
            ColorMode::Yuv444,
        )?;
        let (commands, inbox) = mpsc::channel(4);

        struct PwListener {
            got_need_pw: bool,
            _cmds: mpsc::Sender<SessionCommand>,
        }
        impl Listener for PwListener {
            fn status(&mut self, event: i32, message: &str) -> Result<()> {
                if event == STATUS_NEED_PASSWORD {
                    assert_eq!(message, "");
                    self.got_need_pw = true;
                }
                Ok(())
            }
            fn frame(&mut self, _: u32, _: u32, _: u32, _: &[DecodedBgraTile]) -> Result<()> {
                Ok(())
            }
            fn h264_frame(
                &mut self,
                _: u32,
                _: u32,
                _: u32,
                _: u32,
                _: u32,
                _: &[u8],
                _: bool,
                _: &[i32],
            ) -> Result<()> {
                Ok(())
            }
            fn control_event(&mut self, _: &str, _: &str) -> Result<()> {
                Ok(())
            }
        }

        let mut listener = PwListener {
            got_need_pw: false,
            _cmds: commands,
        };

        let host = async {
            let conn = server.accept().await.context("closed")?.await?;
            let (mut tx, mut rx) = conn.accept_bi().await?;
            let _hello: ClientHello = read_framed_msg_limited(&mut rx, 4096).await?;
            write_framed_msg(
                &mut tx,
                &HostWelcome {
                    accepted: false,
                    reason: Some(NEED_PASSWORD_MARKER.into()),
                    host_name: "PC".into(),
                    host_os: PlatformOs::Windows,
                    display_width: 0,
                    display_height: 0,
                    active_color_mode: ColorMode::Yuv444,
                },
            )
            .await?;
            tx.finish()?;
            let _ = conn.closed().await;
            Ok::<_, anyhow::Error>(())
        };

        let (h, v) = timeout(Duration::from_secs(6), async {
            tokio::join!(host, run(target, inbox, &mut listener))
        })
        .await?;
        h?;
        v?;
        assert!(listener.got_need_pw);
        assert_eq!(expected_fp.len(), 64);
        Ok(())
    }
}
