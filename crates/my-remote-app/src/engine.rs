//! 统一后台引擎：集成 EasyTier 组网、自动被控桌面服务、同网免密/短密码鉴权与一键按需串流

use crate::assistance::{self, ShareStatus};
use crate::config::{
    derive_mesh_auth_token, guess_os_from_hostname, local_hostname, AppConfig, SavedPeer, ScaleMode,
    ServiceLiveStatus, WorkerLiveStatus, NEED_PASSWORD_MARKER,
};
use crate::desktop::{
    run_host_server, HostAuthPolicy, HostStatusEvent, WRONG_PASSWORD_MARKER,
};
use crate::updater::{self, UpdateStatus};
use crate::win_service::{self, WindowsServiceState};
use anyhow::{anyhow, Result};
use my_remote_media::cursor_capture::{RemoteCursorCache, ResolvedCursor};
use my_remote_media::tile_codec::{
    decode_batch_packet_with_cache, decode_packet_tiles_parallel, Tile444Cache, Tile444Decoder,
};
use my_remote_media::video_codec::{create_video_decoder, Nv12Frame, VideoDecoder};
use my_remote_media::win_vdd::{self, VirtualDisplayDriverStatus};
use my_remote_net::nic_filter::enumerate_nics;
use my_remote_net::quic_transport::{QuicConnection, QuicViewerClient, RecvStream, SendStream};
use my_remote_net::run_network_doctor;
use my_remote_proto::*;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

/// 发送给 winit 主事件循环的轻量唤醒事件
#[derive(Debug, Clone, Copy)]
pub enum GuiWake {
    StateChanged,
    VideoFrame(Option<u32>),
    WebIpc,
    FileTransferUpdated,
    OpenFileTransfer,
    #[cfg(windows)]
    SyncHubDpi,
    ToggleFullscreen,
    CycleScaleMode,
    ToggleHotkeyCapture,
    TogglePanMode,
    ShowWindow,
    TrayToggleAllowIncoming,
    QuitApp,
}

/// 共享解码帧缓冲（由后台线程无锁解码后快速交付，wgpu 渲染线程按脏区或 NV12 增量上传）
#[derive(Default)]
pub struct FrameBufferState {
    pub decoder: Tile444Decoder,
    pub desktop_size: (u32, u32),
    /// 待上传的 4:4:4 无损脏瓦片矩形列表（逐块独立上传，消灭整屏外接矩形重传）
    pub pending_lossless_rects: Vec<DirtyRect>,
    /// 待上传的最新硬件 H.264 解码 NV12 帧 + 本帧脏区提示
    pub pending_nv12: Option<(Nv12Frame, Vec<DirtyRect>)>,
    pub(crate) primary_replay: Option<PrimaryFrameReplay>,
    pub period_bytes: u64,
    pub period_frames: u64,
    pub period_decode_us: u64,
    pub period_decode_frames: u64,
    pub fps: f64,
    pub mbps: f64,
    pub decode_ms: f64,
    pub total_frames: u64,
    pub generation: u64,
}

#[derive(Default)]
pub(crate) struct PrimaryFrameReplay {
    pub(crate) nv12: Option<Nv12Frame>,
    pub(crate) tile_mask: Vec<u8>,
}

impl std::fmt::Debug for FrameBufferState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrameBufferState")
            .field("desktop_size", &self.desktop_size)
            .field("total_frames", &self.total_frames)
            .finish_non_exhaustive()
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum MeshStatus {
    Stopped,
    NeedsAdmin,
    Starting(String),
    ExternalActive {
        virtual_ipv4: String,
    },
    Running {
        virtual_ipv4: Option<String>,
        my_hostname: String,
        nat_type: String,
        public_ips: Vec<String>,
        lazy_p2p: bool,
        temporary_for_session: bool,
    },
    Error(String),
}

impl MeshStatus {
    pub fn virtual_ipv4(&self) -> Option<&str> {
        match self {
            MeshStatus::ExternalActive { virtual_ipv4 } => Some(virtual_ipv4.as_str()),
            MeshStatus::Running {
                virtual_ipv4: Some(ip),
                ..
            } => Some(ip.as_str()),
            _ => None,
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum HostServiceStatus {
    Off,
    WaitingForMesh,
    Listening {
        addr: String,
        require_password: bool,
    },
    UnderControl {
        client_name: String,
        peer_addr: String,
    },
    /// 由 Windows LocalSystem 系统服务接管（支持锁屏解锁、UAC 弹窗控制与开机无人值守）
    SystemServiceManaged {
        addr: Option<String>,
        under_control_client: Option<String>,
    },
    Error(String),
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct PeerCardModel {
    pub hostname: String,
    pub virtual_ipv4: String,
    pub os_hint: String,
    pub online: bool,
    pub link_mode: Option<LinkMode>,
    pub rtt_ms: Option<f64>,
    pub nat_type: String,
    pub protos: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct RemoteDisplayStream {
    pub request_id: u64,
    pub frames: Result<Arc<Mutex<FrameBufferState>>, String>,
}

/// 实时网络与串流性能监控快照（融合主控 QUIC 传输层、本地帧解码耗时与被控端下行视频丢包遥测）
#[derive(Debug, Clone, Default)]
pub struct NetworkTelemetry {
    /// 平滑 RTT 抖动（ms，EWMA |ΔRTT|）
    pub jitter_ms: f64,
    /// 综合 QUIC 实时丢包率（%，取主控上行与被控视频下行的较大值）
    pub loss_rate_pct: f64,
    /// 最近一秒窗口内的单帧平均解码耗时（ms，对应 UU 远程的 `ms frm`）
    pub decode_ms: f64,
    /// 最近一秒 QUIC UDP 总下行速率（Mbps，含重传/控制开销）
    pub rx_total_mbps: f64,
    /// 最近一秒 QUIC UDP 上行速率（Kbps）
    pub tx_kbps: f64,
    /// 本次会话累计下行字节数
    pub total_rx_bytes: u64,
    /// 本次会话累计上行字节数
    pub total_tx_bytes: u64,
    /// QUIC 当前拥塞窗口（KB）
    pub cwnd_kb: u32,
    /// QUIC 路径当前 MTU
    pub mtu: u16,
    /// 最近一秒 QUIC 拥塞事件增量
    pub congestion_delta: u64,
    /// 会话已持续秒数
    pub session_secs: u64,
    /// 是否已收到被控端主动回传的下行视频丢包遥测
    pub host_loss_reported: bool,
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
            // RFC 3550 风格平滑抖动估计（收敏更快，适合 1Hz HUD 采样）
            prev_jitter + (delta - prev_jitter) * 0.25
        }
        None => 0.0,
    }
}

#[derive(Debug, Clone)]
pub struct ConnectedSessionInfo {
    pub host_name: String,
    pub host_ip: String,
    pub host_os: PlatformOs,
    pub desktop_size: (u32, u32),
    pub view_only: bool,
    pub assisted: bool,
    pub color_mode: ColorMode,
    pub codec_label: String,
    pub rtt_ms: f64,
    pub fps: f64,
    pub mbps: f64,
    pub link_mode: LinkMode,
    /// 详细网络与编解码实时遥测（抖动、丢包率、帧解码耗时、上下行流量与拥塞状态）
    pub telemetry: NetworkTelemetry,
    /// 远端主显示器实时分辨率列表与系统 DPI 缩放状态（由被控端控制流推送）
    pub display_state: Option<RemoteDisplayState>,
    /// 远端会话隐私屏保与断开自动锁屏实时状态（由被控端控制流推送）
    pub privacy_state: Option<RemotePrivacyState>,
    /// 远端会话虚拟显示器与 HDR 状态（由 v14+ 被控端控制流实时推送）
    pub virtual_display_state: Option<RemoteVirtualDisplayState>,
    /// 记忆偏好：下次连接该设备时是否自动启用「仅用虚拟屏」并匹配主控端本机分辨率
    pub auto_exclusive_virtual_display: bool,
    /// 被控端是否协商了 v15+ 副屏分辨率与带目标尺寸虚拟副屏控制
    pub supports_secondary_resolution: bool,
    pub monitors: Vec<RemoteMonitor>,
    pub display_streams: HashMap<u32, RemoteDisplayStream>,
    /// Present when the peer negotiated per-display stream quality controls.
    pub stream_qualities: Option<HashMap<u32, StreamQuality>>,
    /// 远端实时鼠标光标形态（标准矢量光标 / 自定义 RGBA 位图 / 隐藏）
    pub remote_cursor: ResolvedCursor,
    /// 独立 QUIC Stream 3 上的图片/文件剪贴板分块传输实时进度（用于 HUD 轻量进度条）
    pub clipboard_transfer: Option<crate::clipboard::ClipboardTransferProgress>,
    pub file_transfer: Option<crate::file_transfer::Client>,
}

#[derive(Debug, Clone)]
pub enum SessionStatus {
    Idle,
    Connecting {
        target_name: String,
        target_ip: String,
        stage: String,
        assisted: bool,
    },
    NeedPassword {
        target_name: String,
        target_ip: String,
        view_only: bool,
        error: Option<String>,
    },
    Connected(ConnectedSessionInfo),
}

/// 供 GUI 零阻塞读取的完整前端状态快照
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct EngineUiSnapshot {
    pub config: AppConfig,
    pub is_elevated: bool,
    pub has_embedded_easytier: bool,
    pub win_service_state: WindowsServiceState,
    pub autostart_enabled: bool,
    pub vdd_status: VirtualDisplayDriverStatus,
    pub vdd_busy: bool,
    pub mesh_status: MeshStatus,
    pub host_status: HostServiceStatus,
    pub share_status: ShareStatus,
    pub peers: Vec<PeerCardModel>,
    pub session_status: SessionStatus,
    pub toast: Option<(String, bool)>,
    pub last_doctor_summary: Option<String>,
    pub update_status: UpdateStatus,
    pub exit_for_update: bool,
}

impl EngineUiSnapshot {
    pub fn new(config: AppConfig) -> Self {
        let peers = config
            .saved_peers
            .iter()
            .map(|p| PeerCardModel {
                hostname: p.hostname.clone(),
                virtual_ipv4: p.virtual_ipv4.clone(),
                os_hint: p.os_hint.clone(),
                online: false,
                link_mode: None,
                rtt_ms: p.last_rtt_ms,
                nat_type: "-".to_string(),
                protos: Vec::new(),
            })
            .collect();
        Self {
            config,
            is_elevated: is_process_elevated(),
            has_embedded_easytier: cfg!(feature = "embedded-easytier"),
            win_service_state: win_service::query_service_state(),
            autostart_enabled: crate::autostart::is_enabled(),
            vdd_status: win_vdd::query_driver_status(),
            vdd_busy: false,
            mesh_status: MeshStatus::Stopped,
            host_status: HostServiceStatus::Off,
            share_status: ShareStatus::Idle,
            peers,
            session_status: SessionStatus::Idle,
            toast: None,
            last_doctor_summary: None,
            update_status: UpdateStatus::Idle,
            exit_for_update: false,
        }
    }
}

#[derive(Debug, Clone)]
pub enum EngineCommand {
    SaveConfig {
        config: AppConfig,
        silent: bool,
    },
    ToggleAlwaysOnMesh(bool),
    ToggleAllowIncoming(bool),
    RunQuickDoctor,
    ConnectPeer {
        target_name: String,
        target_ip: String,
        view_only: bool,
        access_password: Option<String>,
    },
    StartAssistance,
    StartLanPairing,
    AllowAssistance,
    StopAssistance,
    ConnectAssistance(String),
    SetViewOnly(bool),
    SetColorMode(ColorMode),
    SetStreamQuality {
        display_id: u32,
        bitrate_mbps: Option<u8>,
        max_fps: Option<u8>,
    },
    SetRemoteDisplayOpen {
        display_id: u32,
        request_id: Option<u64>,
    },
    /// 实时切换远端主机显示器分辨率 / 系统 DPI 缩放 / 断连自动恢复 / 线框拖窗开关
    SetRemoteDisplayConfig {
        width: Option<u32>,
        height: Option<u32>,
        scale_percent: Option<u32>,
        restore_on_disconnect: Option<bool>,
        drag_wireframe: Option<bool>,
    },
    /// 一键恢复远端主机原始分辨率与系统 DPI 缩放
    RestoreRemoteDisplay,
    /// 控制远端 Windows 虚拟显示器（独占虚拟主屏 / 新增扩展虚拟副屏 / 关闭恢复 / 远程安装驱动）
    VirtualDisplayCommand(VirtualDisplayAction),
    /// 切换并记忆当前设备的「连接时自动启用虚拟屏适配本机分辨率」偏好（开启时若当前未开虚拟屏则立即启用）
    SetAutoExclusiveVirtualDisplay {
        enabled: bool,
        width: Option<u32>,
        height: Option<u32>,
    },
    /// 实时切换指定远端副屏 (`display_id >= 2`，含虚拟扩展副屏与物理副屏) 的分辨率
    SetSecondaryDisplayResolution {
        display_id: u32,
        width: u32,
        height: u32,
    },
    /// 发送 Windows 原生 Ctrl+Alt+Del 安全注意序列 (SAS，用于锁屏/登录页解锁)
    SendSecureAttentionSequence,
    /// 实时切换本次远控会话的隐私屏保遮挡或断开自动锁屏开关
    SetRemotePrivacyConfig {
        privacy_curtain: Option<bool>,
        auto_lock_on_disconnect: Option<bool>,
    },
    /// 静默记忆主控端会话窗口内的本地缩放模式与全局热键透传偏好
    RememberSessionUiPrefs {
        host_ip: String,
        scale_mode: Option<ScaleMode>,
        capture_hotkeys: Option<bool>,
    },
    /// 立即锁定远端主机屏幕并断开本次远控会话
    LockAndDisconnectRemote,
    /// 安装（或修复）并启动跨平台系统守护服务（Windows SCM / macOS LaunchDaemon / Linux systemd）
    InstallWindowsService,
    /// 停止并卸载跨平台系统守护服务
    UninstallWindowsService,
    /// 开关桌面端开机自动启动（静默进系统托盘）
    SetAutostart(bool),
    /// 一键下载验签并安装 Windows Parsec 虚拟显示器驱动（关屏/无头不黑屏）
    InstallVirtualDisplayDriver,
    /// 卸载 Windows Parsec 虚拟显示器驱动
    UninstallVirtualDisplayDriver,
    /// 从 GitHub Releases 检查是否存在新版本（manual=false 时后台静默不弹错）
    CheckForUpdates { manual: bool },
    /// 下载、验签并原子热替换安装当前检测到的新版本（含系统服务自动重启）
    InstallAvailableUpdate,
    CancelOrDisconnect,
    DismissPasswordPrompt,
    DismissToast,
    RemoveSavedPeer(String),
    /// [内部] 私人网络首次通过 CA 校验后持久钉扎目标设备的 TLS 身份证书指纹
    PinMeshPeerFingerprint {
        virtual_ipv4: String,
        fingerprint: String,
    },
    Shutdown,
}

/// 前端 GUI 持有的引擎控制句柄
pub struct EngineHandle {
    pub cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    pub state: Arc<Mutex<EngineUiSnapshot>>,
    pub frames: Arc<Mutex<FrameBufferState>>,
    pub input_tx: Arc<RwLock<Option<mpsc::Sender<InputEvent>>>>,
    pub clipboard_sync: Arc<Mutex<Option<Arc<crate::clipboard::ClipboardSyncHandle>>>>,
}

impl EngineHandle {
    pub fn send(&self, cmd: EngineCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn snapshot(&self) -> EngineUiSnapshot {
        self.state.lock().unwrap().clone()
    }

    pub fn send_input(&self, ev: InputEvent) {
        if let Ok(guard) = self.input_tx.read() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.try_send(ev);
            }
        }
    }

    pub fn sync_clipboard_now(&self) {
        if let Ok(guard) = self.clipboard_sync.lock() {
            if let Some(cb) = guard.as_ref() {
                cb.trigger_immediate_sync();
            }
        }
    }
}

/// 检测本机是否已具备管理员/root 权限（Windows 创建 Wintun 虚拟网卡所需）
#[cfg(windows)]
pub fn is_process_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

#[cfg(unix)]
pub fn is_process_elevated() -> bool {
    unsafe { libc::geteuid() == 0 }
}

#[cfg(all(not(windows), not(unix)))]
pub fn is_process_elevated() -> bool {
    false
}

/// 检测系统上是否已经由外部进程拉起了 EasyTier 虚拟网卡 (`et_*`)
pub fn detect_external_easytier_ip() -> Option<String> {
    let nics = enumerate_nics().ok()?;
    for nic in nics {
        let name_l = nic.name.to_lowercase();
        let desc_l = nic.description.to_lowercase();
        let is_et = name_l.starts_with("et_")
            || name_l.contains("easytier")
            || desc_l.contains("easytier");
        if is_et && !nic.ipv4.is_loopback() && !nic.ipv4.is_link_local() {
            return Some(nic.ipv4.to_string());
        }
    }
    None
}

struct RunningHost {
    bound_addr: SocketAddr,
    auth_fingerprint: String,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

struct ActiveSessionTask {
    cancel_tx: watch::Sender<bool>,
    ctrl_tx: mpsc::Sender<ControlMsg>,
    display_tx: mpsc::UnboundedSender<(u32, Option<u64>)>,
    task: JoinHandle<()>,
}

/// 在已有的 Tokio Runtime 中启动统一后台引擎并返回前端句柄
pub fn spawn_engine(
    rt: &tokio::runtime::Handle,
    wake_fn: Arc<dyn Fn(GuiWake) + Send + Sync>,
) -> EngineHandle {
    let config = AppConfig::load();
    let state = Arc::new(Mutex::new(EngineUiSnapshot::new(config.clone())));
    let frames = Arc::new(Mutex::new(FrameBufferState::default()));
    let input_tx: Arc<RwLock<Option<mpsc::Sender<InputEvent>>>> = Arc::new(RwLock::new(None));
    let clipboard_sync: Arc<Mutex<Option<Arc<crate::clipboard::ClipboardSyncHandle>>>> =
        Arc::new(Mutex::new(None));
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();

    let handle = EngineHandle {
        cmd_tx: cmd_tx.clone(),
        state: state.clone(),
        frames: frames.clone(),
        input_tx: input_tx.clone(),
        clipboard_sync: clipboard_sync.clone(),
    };

    rt.spawn(engine_loop(
        config,
        cmd_rx,
        cmd_tx,
        state,
        frames,
        input_tx,
        clipboard_sync,
        wake_fn,
    ));

    handle
}

struct ActiveShare {
    stop: watch::Sender<bool>,
    allow: mpsc::Sender<()>,
    task: JoinHandle<()>,
}

enum ViewerRequest {
    Mesh {
        target_addr: SocketAddr,
        network_token: String,
        expected_fingerprint: Option<String>,
        auth_token: String,
        password_supplied: bool,
    },
    Assistance {
        endpoint: String,
        code: String,
    },
}

struct EngineRuntime {
    config: AppConfig,
    cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    state: Arc<Mutex<EngineUiSnapshot>>,
    frames: Arc<Mutex<FrameBufferState>>,
    input_tx: Arc<RwLock<Option<mpsc::Sender<InputEvent>>>>,
    clipboard_sync: Arc<Mutex<Option<Arc<crate::clipboard::ClipboardSyncHandle>>>>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
    running_host: Option<RunningHost>,
    active_share: Option<ActiveShare>,
    active_session: Option<ActiveSessionTask>,
    latest_peer_modes: Arc<Mutex<HashMap<String, LinkMode>>>,
    last_host_bind_attempt: Instant,
    synced_user_creds_to_svc: bool,
}

impl EngineRuntime {
    fn notify(&self, wake: GuiWake) {
        (self.wake)(wake);
    }

    fn set_toast(&self, msg: impl Into<String>, is_error: bool) {
        self.state.lock().unwrap().toast = Some((msg.into(), is_error));
        self.notify(GuiWake::StateChanged);
    }

    fn current_mesh_ip(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap()
            .mesh_status
            .virtual_ipv4()
            .map(ToString::to_string)
    }

    fn auth_fingerprint(cfg: &AppConfig) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}",
            cfg.network_name.trim(),
            cfg.network_secret.trim(),
            cfg.require_access_password,
            cfg.access_password.trim(),
            cfg.desktop_port,
            cfg.allow_file_transfer
        )
    }

    fn build_host_policy(cfg: &AppConfig) -> HostAuthPolicy {
        let network_token = derive_mesh_auth_token(&cfg.network_name, &cfg.network_secret, "");
        let password_token =
            if cfg.require_access_password && !cfg.access_password.trim().is_empty() {
                Some(derive_mesh_auth_token(
                    &cfg.network_name,
                    &cfg.network_secret,
                    &cfg.access_password,
                ))
            } else {
                None
            };
        HostAuthPolicy::MeshTrusted {
            network_token,
            password_token,
        }
    }

    async fn stop_host(&mut self) {
        if let Some(h) = self.running_host.take() {
            let _ = h.shutdown_tx.send(true);
            let _ = timeout(Duration::from_secs(2), h.task).await;
        }
        self.state.lock().unwrap().host_status = HostServiceStatus::Off;
        self.notify(GuiWake::StateChanged);
    }

    /// 若用户目录已有网络凭据而新安装的系统服务配置为空，自动同步一次，升级免重填
    fn auto_sync_existing_creds_to_service(&mut self) {
        if self.synced_user_creds_to_svc || !self.config.has_network_credentials() {
            return;
        }
        let svc_path = AppConfig::service_config_path();
        if svc_path.exists() {
            let svc_cfg = AppConfig::load_from(&svc_path);
            if !svc_cfg.has_network_credentials() {
                if self.config.save_to(&svc_path).is_ok() {
                    self.synced_user_creds_to_svc = true;
                }
            } else {
                self.synced_user_creds_to_svc = true;
            }
        }
    }

    async fn reconcile_background_services(&mut self) {
        // 统一走跨平台系统守护服务（Windows SCM / macOS LaunchDaemon / Linux systemd）管理虚拟网卡与 EasyTier；
        // GUI 不再以便携模式在用户进程内自行拉起 TUN 虚拟网卡。
        let svc_state = win_service::query_service_state();
        {
            let mut st = self.state.lock().unwrap();
            if st.win_service_state != svc_state {
                st.win_service_state = svc_state;
            }
        }
        if svc_state.is_active() {
            self.auto_sync_existing_creds_to_service();
            self.apply_system_service_live_status();
            if win_service::service_manages_desktop_host() {
                if self.running_host.is_some() {
                    self.stop_host().await;
                }
            } else {
                // macOS / Linux：由当前桌面用户会话负责录屏与键鼠注入，直接监听系统服务建好的虚拟 IP
                self.reconcile_host_service().await;
            }
            return;
        }

        // 兼容开发调试时外部手动拉起的 EasyTier 网卡（如 `mesh-up`）
        if let Some(ext_ip) = detect_external_easytier_ip() {
            let need_notify = {
                let mut st = self.state.lock().unwrap();
                let need_update = !matches!(
                    &st.mesh_status,
                    MeshStatus::ExternalActive { virtual_ipv4 } if virtual_ipv4 == &ext_ip
                );
                if need_update {
                    st.mesh_status = MeshStatus::ExternalActive {
                        virtual_ipv4: ext_ip,
                    };
                }
                need_update
            };
            if need_notify {
                self.notify(GuiWake::StateChanged);
            }
            self.reconcile_host_service().await;
            return;
        }

        if self.running_host.is_some() {
            self.stop_host().await;
        }
        let mut st = self.state.lock().unwrap();
        let next_status = if !self.config.has_network_credentials() {
            MeshStatus::Stopped
        } else {
            MeshStatus::NeedsAdmin
        };
        let changed = match (&st.mesh_status, &next_status) {
            (MeshStatus::Stopped, MeshStatus::Stopped)
            | (MeshStatus::NeedsAdmin, MeshStatus::NeedsAdmin) => false,
            _ => true,
        };
        if changed {
            st.mesh_status = next_status;
            drop(st);
            self.notify(GuiWake::StateChanged);
        }
    }

    fn is_connecting(&self) -> bool {
        matches!(
            self.state.lock().unwrap().session_status,
            SessionStatus::Connecting { assisted: false, .. }
        )
    }

    /// 自动回收已自然退出（对端断开、拨号超时或退回密码框）的会话任务句柄，防止残留僵尸 `ActiveSessionTask`
    fn reap_finished_session(&mut self) {
        if self
            .active_session
            .as_ref()
            .is_some_and(|s| s.task.is_finished())
        {
            self.active_session = None;
        }
    }

    /// 判定当前是否存在真正已建立且运行中的远控会话（排除已结束的旧句柄、拨号中与密码弹窗态）
    fn has_live_connected_session(&mut self) -> bool {
        self.reap_finished_session();
        self.active_session.is_some()
            && matches!(
                self.state.lock().unwrap().session_status,
                SessionStatus::Connected(_)
            )
    }

    /// 连接建立期间以 200ms 轻量刷新对端链路模式，确保 P2P 打洞成功瞬间触发 QUIC 快速竞速重探
    async fn refresh_peer_modes_fast(&mut self) {
        if win_service::query_service_state().is_active() {
            self.apply_system_service_live_status();
        }
    }

    fn apply_system_service_live_status(&mut self) {
        let live = ServiceLiveStatus::load_fresh(12);
        let worker = if win_service::service_manages_desktop_host() {
            WorkerLiveStatus::load_fresh(12)
        } else {
            None
        };

        if let Some(svc) = live {
            let mut config_dirty = false;
            let mut mode_map = HashMap::new();
            let mut online_ips = HashMap::new();

            for p in &svc.peers {
                mode_map.insert(p.virtual_ipv4.clone(), p.link_mode.clone());
                online_ips.insert(
                    p.virtual_ipv4.clone(),
                    PeerCardModel {
                        hostname: p.hostname.clone(),
                        virtual_ipv4: p.virtual_ipv4.clone(),
                        os_hint: p.os_hint.clone(),
                        online: true,
                        link_mode: Some(p.link_mode.clone()),
                        rtt_ms: p.rtt_ms,
                        nat_type: if p.nat_type.is_empty() {
                            "-".to_string()
                        } else {
                            p.nat_type.clone()
                        },
                        protos: p.protos.clone(),
                    },
                );
                let prev_len = self.config.saved_peers.len();
                self.config
                    .upsert_saved_peer(&p.hostname, &p.virtual_ipv4, &p.os_hint, p.rtt_ms);
                if self.config.saved_peers.len() != prev_len {
                    config_dirty = true;
                }
            }
            if config_dirty {
                let _ = self.config.save();
            }
            *self.latest_peer_modes.lock().unwrap() = mode_map;

            let mut merged: Vec<PeerCardModel> = online_ips.values().cloned().collect();
            merged.sort_by(|a, b| a.virtual_ipv4.cmp(&b.virtual_ipv4));
            let mut offline: Vec<PeerCardModel> = self
                .config
                .saved_peers
                .iter()
                .filter(|sp| {
                    !online_ips.contains_key(&sp.virtual_ipv4)
                        && svc.virtual_ipv4.as_deref() != Some(sp.virtual_ipv4.as_str())
                })
                .map(|sp| PeerCardModel {
                    hostname: sp.hostname.clone(),
                    virtual_ipv4: sp.virtual_ipv4.clone(),
                    os_hint: sp.os_hint.clone(),
                    online: false,
                    link_mode: None,
                    rtt_ms: sp.last_rtt_ms,
                    nat_type: "-".to_string(),
                    protos: Vec::new(),
                })
                .collect();
            offline.sort_by(|a, b| a.virtual_ipv4.cmp(&b.virtual_ipv4));
            merged.extend(offline);

            let fallback_ip = if self.config.has_network_credentials() {
                svc.virtual_ipv4
                    .clone()
                    .or_else(detect_external_easytier_ip)
            } else {
                svc.virtual_ipv4.clone()
            };
            let host_addr = worker
                .as_ref()
                .and_then(|w| w.listening_addr.clone())
                .or(svc.host_addr.clone());
            let under_control_client = worker.and_then(|w| w.under_control_client);

            {
                let mut st = self.state.lock().unwrap();
                st.config = self.config.clone();
                st.mesh_status = if let Some(err) = svc.last_error {
                    MeshStatus::Error(err)
                } else if !self.config.has_network_credentials() && fallback_ip.is_none() {
                    MeshStatus::Stopped
                } else {
                    MeshStatus::Running {
                        virtual_ipv4: fallback_ip,
                        my_hostname: if svc.my_hostname.is_empty() {
                            local_hostname()
                        } else {
                            svc.my_hostname
                        },
                        nat_type: svc.nat_type,
                        public_ips: Vec::new(),
                        lazy_p2p: svc.lazy_p2p,
                        temporary_for_session: false,
                    }
                };
                if win_service::service_manages_desktop_host() {
                    st.host_status = if svc.allow_incoming {
                        HostServiceStatus::SystemServiceManaged {
                            addr: host_addr,
                            under_control_client,
                        }
                    } else {
                        HostServiceStatus::Off
                    };
                }
                st.peers = merged;
            }
            self.notify(GuiWake::StateChanged);
            return;
        }

        // 服务刚启动还未写出首次快照时，先用外部网卡探测占位
        let ext_ip = detect_external_easytier_ip();
        {
            let mut st = self.state.lock().unwrap();
            if let Some(ip) = ext_ip {
                st.mesh_status = MeshStatus::ExternalActive { virtual_ipv4: ip };
            } else {
                st.mesh_status = MeshStatus::Starting("系统服务正在初始化组网...".to_string());
            }
            if win_service::service_manages_desktop_host() {
                st.host_status = HostServiceStatus::SystemServiceManaged {
                    addr: None,
                    under_control_client: None,
                };
            }
        }
        self.notify(GuiWake::StateChanged);
    }

    async fn reconcile_host_service(&mut self) {
        if !self.config.allow_incoming || !self.config.has_network_credentials() {
            if self.running_host.is_some() {
                self.stop_host().await;
            } else {
                let mut st = self.state.lock().unwrap();
                if !matches!(st.host_status, HostServiceStatus::Off) {
                    st.host_status = HostServiceStatus::Off;
                    drop(st);
                    self.notify(GuiWake::StateChanged);
                }
            }
            return;
        }

        let Some(mesh_ip_str) = self.current_mesh_ip() else {
            if self.running_host.is_some() {
                self.stop_host().await;
            }
            let mut st = self.state.lock().unwrap();
            if !matches!(st.host_status, HostServiceStatus::WaitingForMesh) {
                st.host_status = HostServiceStatus::WaitingForMesh;
                drop(st);
                self.notify(GuiWake::StateChanged);
            }
            return;
        };

        let Ok(ip) = mesh_ip_str.parse::<IpAddr>() else {
            return;
        };
        let want_addr = SocketAddr::new(ip, self.config.desktop_port);
        let want_fp = Self::auth_fingerprint(&self.config);

        if let Some(running) = &self.running_host {
            if running.bound_addr == want_addr
                && running.auth_fingerprint == want_fp
                && !running.task.is_finished()
            {
                return;
            }
            self.stop_host().await;
        }

        // 避免 Wintun 地址 DAD 期间过于密集重试
        if self.last_host_bind_attempt.elapsed() < Duration::from_secs(2) {
            return;
        }
        self.last_host_bind_attempt = Instant::now();

        let policy = Self::build_host_policy(&self.config);
        let require_password = self.config.require_access_password
            && !self.config.access_password.trim().is_empty();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let st_cb = self.state.clone();
        let wake_cb = self.wake.clone();
        let on_event: Arc<dyn Fn(HostStatusEvent) + Send + Sync> = Arc::new(move |ev| {
            {
                let mut st = st_cb.lock().unwrap();
                match ev {
                    HostStatusEvent::Listening(addr) => {
                        st.host_status = HostServiceStatus::Listening {
                            addr: addr.to_string(),
                            require_password,
                        };
                    }
                    HostStatusEvent::ClientConnected {
                        peer_addr,
                        client_name,
                        ..
                    } => {
                        st.host_status = HostServiceStatus::UnderControl {
                            client_name,
                            peer_addr: peer_addr.to_string(),
                        };
                    }
                    HostStatusEvent::ClientDisconnected { peer_addr, .. } => {
                        let is_active_peer = match &st.host_status {
                            HostServiceStatus::UnderControl {
                                peer_addr: cur_peer,
                                ..
                            } => *cur_peer == peer_addr.to_string(),
                            _ => true,
                        };
                        if is_active_peer {
                            st.host_status = HostServiceStatus::Listening {
                                addr: want_addr.to_string(),
                                require_password,
                            };
                        }
                    }
                    HostStatusEvent::Stopped => {
                        st.host_status = HostServiceStatus::Off;
                    }
                }
            }
            (wake_cb)(GuiWake::StateChanged);
        });

        let st_err = self.state.clone();
        let wake_err = self.wake.clone();
        let task = tokio::spawn(async move {
            if let Err(e) = run_host_server(want_addr, policy, shutdown_rx, Some(on_event)).await {
                let msg = format!("{e:#}");
                tracing::warn!("集成桌面被控端监听失败 ({want_addr}): {msg}");
                st_err.lock().unwrap().host_status = HostServiceStatus::Error(msg);
                (wake_err)(GuiWake::StateChanged);
            }
        });

        self.running_host = Some(RunningHost {
            bound_addr: want_addr,
            auth_fingerprint: want_fp,
            shutdown_tx,
            task,
        });
    }

    async fn handle_connect_peer(
        &mut self,
        target_name: String,
        target_ip: String,
        view_only: bool,
        access_password: Option<String>,
    ) {
        // 先中断旧连接（若有）
        self.cancel_or_disconnect_session().await;

        let target_ip_clean = target_ip.trim().to_string();
        let Ok(parsed_ip) = target_ip_clean.parse::<IpAddr>() else {
            self.set_toast(format!("无效的目标 IP 地址: {target_ip_clean}"), true);
            return;
        };

        if !self.config.has_network_credentials() {
            self.set_toast("请先在「设置 → 私人网络」填写私人网络名称与密钥", true);
            return;
        }

        // 更新 UI 为连接中
        {
            let mut st = self.state.lock().unwrap();
            st.toast = None;
            st.session_status = SessionStatus::Connecting {
                target_name: target_name.clone(),
                target_ip: target_ip_clean.clone(),
                stage: "正在准备 P2P 虚拟组网...".to_string(),
                assisted: false,
            };
        }
        self.notify(GuiWake::StateChanged);

        // 确保系统守护服务（或外部 EasyTier 网卡）已分配虚拟 IP；若服务正在初始化则最多等待 10 秒
        if self.current_mesh_ip().is_none() {
            let svc_active = win_service::query_service_state().is_active();
            if !svc_active && detect_external_easytier_ip().is_none() {
                self.state.lock().unwrap().session_status = SessionStatus::Idle;
                self.set_toast(
                    format!(
                        "{}未运行，请先点击左下角「安装并启动服务」或在「设置 → 系统服务」开启",
                        win_service::platform_service_label()
                    ),
                    true,
                );
                return;
            }

            if svc_active {
                self.auto_sync_existing_creds_to_service();
                self.state.lock().unwrap().session_status = SessionStatus::Connecting {
                    target_name: target_name.clone(),
                    target_ip: target_ip_clean.clone(),
                    stage: "正在等待系统服务分配虚拟 IP...".to_string(),
                    assisted: false,
                };
                self.notify(GuiWake::StateChanged);

                let wait_start = Instant::now();
                while wait_start.elapsed() < Duration::from_secs(10) {
                    self.apply_system_service_live_status();
                    if self.current_mesh_ip().is_some() {
                        break;
                    }
                    if matches!(self.state.lock().unwrap().mesh_status, MeshStatus::Error(_)) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            } else {
                self.reconcile_background_services().await;
            }

            if self.current_mesh_ip().is_none() {
                let err_hint = match &self.state.lock().unwrap().mesh_status {
                    MeshStatus::Error(e) => format!("系统服务组网异常: {e}"),
                    _ => "系统守护服务暂未分配到虚拟 IP，请检查「设置 → 系统服务」与网络配置"
                        .to_string(),
                };
                self.state.lock().unwrap().session_status = SessionStatus::Idle;
                self.set_toast(err_hint, true);
                return;
            }
        }

        // 抢跑预打洞：立即向目标虚拟 IP 丢弃端口 (UDP/9) 发 1 字节探测包，
        // 经由系统守护服务创建的虚拟网卡触发内核 Patch 11a（控制面精准单点唤醒）与 Patch 11b（短窗 OSPF 兜底）！
        fire_udp_wake_probe(parsed_ip);

        let target_addr = SocketAddr::new(parsed_ip, self.config.desktop_port);
        let network_token = derive_mesh_auth_token(
            &self.config.network_name,
            &self.config.network_secret,
            "",
        );
        let auth_token = derive_mesh_auth_token(
            &self.config.network_name,
            &self.config.network_secret,
            access_password.as_deref().unwrap_or(""),
        );
        let password_supplied = access_password.is_some();
        let expected_fingerprint = self
            .config
            .find_saved_peer(&target_ip_clean)
            .and_then(|p| p.cert_fingerprint.clone());

        // 记忆私人网络设备，便于下次离线也能一键拉起连接。
        self.config.upsert_saved_peer(
            &target_name,
            &target_ip_clean,
            guess_os_from_hostname(&target_name),
            None,
        );
        let _ = self.config.save();

        self.start_viewer_task(
            ViewerRequest::Mesh {
                target_addr,
                network_token,
                expected_fingerprint,
                auth_token,
                password_supplied,
            },
            target_name,
            target_ip_clean,
            view_only,
        );
    }

    async fn connect_assistance(&mut self, code: String) {
        let code: String = code.chars().filter(|ch| !matches!(ch, ' ' | '-')).collect();
        if !my_remote_proto::assistance::valid_code(&code) {
            self.set_toast("请输入 8 位数字远控码", true);
            return;
        }
        let endpoint = self.config.assistance_endpoint().to_owned();
        if endpoint.is_empty() {
            self.set_toast("请先在设置里填写临时协助服务器", true);
            return;
        }
        self.cancel_or_disconnect_session().await;
        let name = String::from("临时协助");
        let target = String::from("协助中继");
        {
            let mut state = self.state.lock().unwrap();
            state.toast = None;
            state.session_status = SessionStatus::Connecting {
                target_name: name.clone(),
                target_ip: target.clone(),
                stage: "正在匹配远控码并等待对方确认…".to_string(),
                assisted: true,
            };
        }
        self.notify(GuiWake::StateChanged);
        self.start_viewer_task(
            ViewerRequest::Assistance { endpoint, code },
            name,
            target,
            false,
        );
    }

    fn start_assistance(&mut self, lan: bool) {
        if !lan && !cfg!(any(windows, target_os = "macos")) {
            self.set_toast("临时协助的被控端支持 Windows 和 macOS", true);
            return;
        }
        if lan && !self.config.allow_incoming {
            self.set_toast("开启「允许被控」后可生成局域网配对码", true);
            return;
        }
        if self
            .active_share
            .as_ref()
            .is_some_and(|share| !share.task.is_finished())
        {
            return;
        }
        let endpoint = self.config.assistance_endpoint().to_owned();
        if !lan && endpoint.is_empty() {
            self.set_toast("请先在设置里填写临时协助服务器", true);
            return;
        }

        let (stop, stop_rx) = watch::channel(false);
        let (allow, allow_rx) = mpsc::channel(1);
        let state = self.state.clone();
        let wake = self.wake.clone();
        {
            let mut snap = state.lock().unwrap();
            snap.share_status = ShareStatus::Opening;
            snap.toast = None;
        }
        self.notify(GuiWake::StateChanged);
        let task = tokio::spawn(async move {
            let state_for_update = state.clone();
            let wake_for_update = wake.clone();
            let update = Arc::new(move |status| {
                state_for_update.lock().unwrap().share_status = status;
                (wake_for_update)(GuiWake::StateChanged);
            });
            let result = if lan {
                assistance::share_lan(stop_rx, update).await
            } else {
                assistance::share(&endpoint, stop_rx, allow_rx, update).await
            };
            {
                let mut snap = state.lock().unwrap();
                snap.share_status = ShareStatus::Idle;
                if let Err(err) = result {
                    let mode = if lan { "局域网配对" } else { "临时协助" };
                    snap.toast = Some((format!("{mode}结束: {err:#}"), true));
                }
            }
            (wake)(GuiWake::StateChanged);
        });
        self.active_share = Some(ActiveShare { stop, allow, task });
    }

    async fn stop_assistance(&mut self) {
        if let Some(active) = self.active_share.take() {
            let _ = active.stop.send(true);
            let _ = active.task.await;
        }
    }

    fn start_viewer_task(
        &mut self,
        request: ViewerRequest,
        target_name: String,
        target_ip_clean: String,
        view_only: bool,
    ) {
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let cancel_for_relay = cancel_tx.clone();
        let (ctrl_cmd_tx, ctrl_cmd_rx) = mpsc::channel::<ControlMsg>(32);
        let (display_tx, display_rx) = mpsc::unbounded_channel();
        let state = self.state.clone();
        let frames = self.frames.clone();
        let input_slot = self.input_tx.clone();
        let clipboard_slot = self.clipboard_sync.clone();
        let wake = self.wake.clone();
        let peer_modes = self.latest_peer_modes.clone();
        let engine_cmd_tx = self.cmd_tx.clone();

        let ctrl_cmd_tx_for_task = ctrl_cmd_tx.clone();
        let task = tokio::spawn(async move {
            let outcome = async {
                let (client, target_addr, auth_token, password_supplied, relay_task, peer_modes) =
                    match request {
                        ViewerRequest::Mesh {
                            target_addr,
                            network_token,
                            expected_fingerprint,
                            auth_token,
                            password_supplied,
                        } => (
                            Arc::new(QuicViewerClient::new_mesh_verified(
                                &network_token,
                                expected_fingerprint.as_deref(),
                            )?),
                            target_addr,
                            auth_token,
                            password_supplied,
                            None,
                            peer_modes,
                        ),
                        ViewerRequest::Assistance { endpoint, code } => {
                            let (relay, fingerprint, token) = tokio::select! {
                                biased;
                                _ = cancel_rx.changed() => return Ok(SessionEnd::ClosedByUser),
                                result = my_remote_net::assistance::request(&endpoint, code, local_hostname()) => result?,
                            };
                            let client = Arc::new(QuicViewerClient::new_pinned(&fingerprint)?);
                            let client_addr =
                                SocketAddr::from(([127, 0, 0, 1], client.local_addr()?.port()));
                            let bridge = my_remote_net::assistance::bind_bridge(client_addr).await?;
                            let bridge_addr = bridge.local_addr()?;
                            let relay_task =
                                tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                                    if let Err(error) = relay.forward(bridge).await {
                                        tracing::debug!("临时协助中继断开: {error:#}");
                                    }
                                    let _ = cancel_for_relay.send(true);
                                }));
                            let link = LinkMode::CloudRelay { endpoint };
                            let modes = HashMap::from([(target_ip_clean.clone(), link)]);
                            (
                                client,
                                bridge_addr,
                                token,
                                false,
                                Some(relay_task),
                                Arc::new(Mutex::new(modes)),
                            )
                        }
                    };
                run_viewer_session_task(
                    target_name.clone(),
                    target_ip_clean.clone(),
                    target_addr,
                    client,
                    auth_token,
                    password_supplied,
                    view_only,
                    relay_task.is_some(),
                    cancel_rx,
                    ctrl_cmd_tx_for_task,
                    ctrl_cmd_rx,
                    display_rx,
                    state.clone(),
                    frames,
                    input_slot.clone(),
                    clipboard_slot.clone(),
                    wake.clone(),
                    peer_modes,
                    Some(engine_cmd_tx),
                )
                .await
            }
            .await;

            // 清理输入与剪贴板同步句柄（先移出锁再 Drop，避免在持锁期间 join 后台线程）
            *input_slot.write().unwrap() = None;
            let old_clip = clipboard_slot.lock().unwrap().take();
            drop(old_clip);

            match outcome {
                Ok(SessionEnd::ClosedByUser) => {
                    state.lock().unwrap().session_status = SessionStatus::Idle;
                    (wake)(GuiWake::StateChanged);
                }
                Ok(SessionEnd::NeedPassword { wrong }) => {
                    state.lock().unwrap().session_status = SessionStatus::NeedPassword {
                        target_name,
                        target_ip: target_ip_clean,
                        view_only,
                        error: if wrong {
                            Some("访问密码错误，请重新输入".to_string())
                        } else {
                            None
                        },
                    };
                    (wake)(GuiWake::StateChanged);
                }
                Err(e) => {
                    let mut st = state.lock().unwrap();
                    st.session_status = SessionStatus::Idle;
                    st.toast = Some((format!("连接中断: {e:#}"), true));
                    drop(st);
                    (wake)(GuiWake::StateChanged);
                }
            }
        });

        self.active_session = Some(ActiveSessionTask {
            cancel_tx,
            ctrl_tx: ctrl_cmd_tx,
            display_tx,
            task,
        });
    }

    async fn cancel_or_disconnect_session(&mut self) {
        if let Some(mut sess) = self.active_session.take() {
            let _ = sess.cancel_tx.send(true);
            if timeout(Duration::from_secs(2), &mut sess.task).await.is_err() {
                sess.task.abort();
                let _ = sess.task.await;
            }
        }
        *self.input_tx.write().unwrap() = None;
        let old_clip = self.clipboard_sync.lock().unwrap().take();
        drop(old_clip);
        {
            let mut st = self.state.lock().unwrap();
            if !matches!(st.session_status, SessionStatus::NeedPassword { .. }) {
                st.session_status = SessionStatus::Idle;
            }
        }
        self.notify(GuiWake::StateChanged);
    }
}

enum SessionEnd {
    ClosedByUser,
    NeedPassword { wrong: bool },
}

fn is_direct_link_mode(mode: Option<&LinkMode>) -> bool {
    matches!(mode, Some(LinkMode::P2pDirect | LinkMode::LanDirect))
}

fn fire_udp_wake_probe(target_ip: IpAddr) {
    let wake_target = SocketAddr::new(target_ip, 9);
    tokio::spawn(async move {
        if let Ok(sock) = tokio::net::UdpSocket::bind("0.0.0.0:0").await {
            let _ = sock.send_to(&[0u8], wake_target).await;
        }
    });
}

/// Happy Eyeballs 风格 QUIC 竞速握手：
/// - 0ms 立即发起主握手（局域网 / 已直连 / 可用中继 1-RTT 秒连）；
/// - 若目标尚未 P2P 直连，一旦检测到链路升级为 `P2pDirect`（或经过 650ms 典型打洞收敛窗），
///   立即并行补发新 QUIC Initial 竞速，消除 `quinn` 指数 PTO 退避带来的 1~2.4 秒空等。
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
    F: Fn(&str),
{
    let initial_direct = {
        let map = peer_modes.lock().unwrap();
        is_direct_link_mode(map.get(target_ip))
    };

    let mut probes: tokio::task::JoinSet<Result<QuicConnection>> = tokio::task::JoinSet::new();
    let spawn_probe = |set: &mut tokio::task::JoinSet<Result<QuicConnection>>| {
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
                    let map = peer_modes.lock().unwrap();
                    is_direct_link_mode(map.get(target_ip))
                };
                if now_direct {
                    direct_reprobe_fired = true;
                    early_reprobe_fired = true;
                    set_stage("P2P 直连已建立，正在快速握手加密通道...");
                    spawn_probe(&mut probes);
                }
            }
            joined = probes.join_next() => {
                match joined {
                    Some(Ok(Ok(conn))) => {
                        return Ok(Some(conn));
                    }
                    Some(Ok(Err(e))) => {
                        last_err = Some(e);
                        if probes.is_empty() {
                            return Err(last_err.unwrap());
                        }
                    }
                    Some(Err(join_err)) => {
                        last_err = Some(anyhow!("连接任务异常终止: {join_err}"));
                        if probes.is_empty() {
                            return Err(last_err.unwrap());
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

#[allow(clippy::too_many_arguments)]
async fn run_viewer_session_task(
    target_name: String,
    target_ip: String,
    target_addr: SocketAddr,
    client: Arc<QuicViewerClient>,
    auth_token: String,
    password_supplied: bool,
    view_only: bool,
    assisted: bool,
    mut cancel_rx: watch::Receiver<bool>,
    ctrl_cmd_tx: mpsc::Sender<ControlMsg>,
    mut ctrl_cmd_rx: mpsc::Receiver<ControlMsg>,
    display_rx: mpsc::UnboundedReceiver<(u32, Option<u64>)>,
    state: Arc<Mutex<EngineUiSnapshot>>,
    frames: Arc<Mutex<FrameBufferState>>,
    input_slot: Arc<RwLock<Option<mpsc::Sender<InputEvent>>>>,
    clipboard_slot: Arc<Mutex<Option<Arc<crate::clipboard::ClipboardSyncHandle>>>>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
    peer_modes: Arc<Mutex<HashMap<String, LinkMode>>>,
    engine_cmd_tx: Option<mpsc::UnboundedSender<EngineCommand>>,
) -> Result<SessionEnd> {
    let set_stage = |stage: &str| {
        state.lock().unwrap().session_status = SessionStatus::Connecting {
            target_name: target_name.clone(),
            target_ip: target_ip.clone(),
            stage: stage.to_string(),
            assisted,
        };
        (wake)(GuiWake::StateChanged);
    };

    let mut conn = if assisted {
        set_stage("正在建立端到端加密协助会话…");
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
            let map = peer_modes.lock().unwrap();
            is_direct_link_mode(map.get(&target_ip))
        };
        if initially_direct {
            set_stage("P2P 直连已就绪，正在建立加密会话...");
        } else {
            set_stage("正在通过控制面唤醒对端并建立 P2P 直连...");
        }

        // 最多 3 次自动重试，覆盖按需拉起 Wintun 路由、跨 NAT 唤醒打洞或目标刚上线时的短暂暖机
        let mut last_err = None;
        let mut connected_conn = None;
        for attempt in 1..=3 {
            if *cancel_rx.borrow() {
                return Ok(SessionEnd::ClosedByUser);
            }
            if attempt > 1 {
                let now_direct = {
                    let map = peer_modes.lock().unwrap();
                    is_direct_link_mode(map.get(&target_ip))
                };
                if !now_direct {
                    fire_udp_wake_probe(target_addr.ip());
                    set_stage(&format!(
                        "等待对端响应与 P2P 打洞收敛（第 {attempt}/3 次重试）..."
                    ));
                } else {
                    set_stage(&format!(
                        "P2P 直连已就绪，正在重连被控端（第 {attempt}/3 次重试）..."
                    ));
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

        connected_conn.ok_or_else(|| {
            last_err.unwrap_or_else(|| anyhow!("无法连接到 {}", target_addr))
        })?
    };

    set_stage("正在验证会话并协商画面参数…");
    let remembered_peer = if assisted {
        None
    } else {
        state
            .lock()
            .unwrap()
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
            .or_else(|| state.lock().unwrap().config.default_color_mode)
            .unwrap_or(ColorMode::BuildToLossless444)
    };
    let mut hello = ClientHello {
        // The assistance relay is bound to the approved connection.
        protocol_version: if assisted {
            MULTI_MONITOR_DESKTOP_PROTOCOL_VERSION
        } else {
            DESKTOP_PROTOCOL_VERSION
        },
        client_name: local_hostname(),
        client_os: PlatformOs::current(),
        auth_token,
        preferred_color_mode,
        preferred_keymap: KeymapProfile::Native,
    };
    let (mut ctrl_tx, mut ctrl_rx, mut welcome) = exchange_desktop_hello(&conn, &hello).await?;
    if !assisted {
        if let Some(legacy_version) = legacy_host_version(&welcome) {
            conn.close(0u32.into(), b"retry legacy desktop protocol");
            hello.protocol_version = legacy_version;
            conn = timeout(Duration::from_secs(10), client.connect(target_addr)).await??;
            (ctrl_tx, ctrl_rx, welcome) = exchange_desktop_hello(&conn, &hello).await?;
        }
    }
    if !welcome.accepted {
        conn.close(0u32.into(), b"auth rejected");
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

    let desktop = (welcome.display_width, welcome.display_height);
    anyhow::ensure!(
        crate::desktop_size_supported(desktop),
        "不支持的远端桌面分辨率 {}×{}",
        desktop.0,
        desktop.1
    );

    // 私人网络首次通过 CA + IP SAN 校验后，将目标设备持久证书指纹钉扎至 SavedPeer，防范后续同网冒充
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
        hello.protocol_version,
        remembered_peer.as_ref(),
    )
    .await?;

    // 重置帧缓冲准备接收首帧
    {
        let mut fb = frames.lock().unwrap();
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

    let (in_tx, mut in_rx) = mpsc::channel::<InputEvent>(512);
    *input_slot.write().unwrap() = Some(in_tx);

    // 双向全能剪贴板同步（Stream 0 文本 + Stream 3 低优先级图片/文件分块流 + HUD 实时进度回调）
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
            let mut st = clip_prog_state.lock().unwrap();
            if let SessionStatus::Connected(info) = &mut st.session_status {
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
                        let mut st = st_delayed.lock().unwrap();
                        if let SessionStatus::Connected(info) = &mut st.session_status {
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
            ctrl_cmd_tx.clone(),
            !view_only,
            !view_only,
            "viewer",
            Some(progress_cb),
        ))
    });
    let prev_clip = std::mem::replace(&mut *clipboard_slot.lock().unwrap(), clipboard_sync.clone());
    drop(prev_clip);

    let clip_stream_task = if let Some(sync) = clipboard_sync.clone() {
        // Reserve the clipboard stream before the GUI can open any secondary display streams,
        // and immediately transmit a lightweight activation frame so QUIC delivers the STREAM
        // frame to wake up the host's accept_bi() right away (otherwise host -> viewer files
        // and images stay deadlocked until the viewer happens to copy bulk data first).
        let (mut clip_tx, clip_rx) = conn.open_bi().await?;
        crate::clipboard::activate_bulk_stream(&mut clip_tx).await?;
        tracing::info!("剪贴板 Stream 3 双向通道已激活 (viewer)");
        Some(tokio::spawn(async move {
            let _ = clip_tx.set_priority(-10);
            if let Err(e) = sync.drive_bulk_io(clip_tx, clip_rx).await {
                tracing::warn!("剪贴板流式通道异常结束 (viewer): {e:#}");
            }
        }))
    } else {
        None
    };

    let initial_mode = peer_modes
        .lock()
        .unwrap()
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

    {
        let mut st = state.lock().unwrap();
        st.session_status = SessionStatus::Connected(ConnectedSessionInfo {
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
            auto_exclusive_virtual_display: !assisted
                && !view_only
                && remembered_peer
                    .as_ref()
                    .and_then(|p| p.auto_exclusive_virtual_display)
                    .unwrap_or(false),
            supports_secondary_resolution: !assisted
                && hello.protocol_version >= SECONDARY_DISPLAY_CONFIG_PROTOCOL_VERSION,
            monitors: Vec::new(),
            display_streams: HashMap::new(),
            stream_qualities,
            remote_cursor: ResolvedCursor::default(),
            clipboard_transfer: None,
            file_transfer: None,
        });
    }
    (wake)(GuiWake::StateChanged);

    // 控制流下发任务（画质模式 / 分辨率与 DPI 缩放切换 / 关键帧请求）
    let ctrl_task = tokio::spawn(async move {
        while let Some(msg) = ctrl_cmd_rx.recv().await {
            write_framed_msg(&mut ctrl_tx, &msg).await?;
        }
        Ok::<(), anyhow::Error>(())
    });

    // 控制流接收任务（实时接收远端显示器状态、剪贴板文本、光标形态与下行丢包遥测，并在首包自动对齐记忆偏好）
    let host_loss_slot: Arc<Mutex<Option<(f64, Instant)>>> = Arc::new(Mutex::new(None));
    let host_loss_for_recv = host_loss_slot.clone();
    let ctrl_rx_state = state.clone();
    let ctrl_rx_wake = wake.clone();
    let clip_for_recv = clipboard_sync.clone();
    let file_connection = conn.clone();
    let ctrl_tx_for_recv = ctrl_cmd_tx.clone();
    let remembered_for_recv = remembered_peer;
    let ctrl_recv_task = tokio::spawn(async move {
        let mut cursor_cache = RemoteCursorCache::new();
        let mut synced_initial_display = assisted || view_only;
        let mut synced_initial_privacy = assisted || view_only;
        loop {
            match read_framed_msg_limited::<_, ControlMsg>(
                &mut ctrl_rx,
                crate::clipboard::CONTROL_MSG_MAX_BYTES,
            )
            .await
            {
                Ok(ControlMsg::DisplayState(ds)) => {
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
                                let _ = ctrl_tx_for_recv.try_send(ControlMsg::SetDisplayConfig {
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
                        let mut st = ctrl_rx_state.lock().unwrap();
                        if let SessionStatus::Connected(info) = &mut st.session_status {
                            info.display_state = Some(ds);
                        } else {
                            break;
                        }
                    }
                    (ctrl_rx_wake)(GuiWake::StateChanged);
                }
                Ok(ControlMsg::PrivacyState(ps)) => {
                    if !synced_initial_privacy {
                        synced_initial_privacy = true;
                        if let Some(peer) = &remembered_for_recv {
                            let want_curtain = peer
                                .privacy_curtain
                                .filter(|&w| ps.supports_privacy_curtain && w != ps.privacy_curtain_enabled);
                            let want_lock = peer
                                .auto_lock_on_disconnect
                                .filter(|&w| ps.supports_auto_lock && w != ps.auto_lock_on_disconnect);
                            if want_curtain.is_some() || want_lock.is_some() {
                                let _ = ctrl_tx_for_recv.try_send(ControlMsg::SetPrivacyConfig {
                                    privacy_curtain: want_curtain,
                                    auto_lock_on_disconnect: want_lock,
                                });
                            }
                        }
                    }
                    {
                        let mut st = ctrl_rx_state.lock().unwrap();
                        if let SessionStatus::Connected(info) = &mut st.session_status {
                            info.privacy_state = Some(ps);
                        } else {
                            break;
                        }
                    }
                    (ctrl_rx_wake)(GuiWake::StateChanged);
                }
                Ok(ControlMsg::MonitorList(list))
                    if hello.protocol_version >= MULTI_MONITOR_DESKTOP_PROTOCOL_VERSION =>
                {
                    let mut displays = list;
                    displays.truncate(MAX_ADDITIONAL_DISPLAYS);
                    displays.retain(|m| {
                        m.id >= 2 && crate::desktop_size_supported((m.width, m.height))
                    });
                    displays.sort_by_key(|m| m.id);
                    displays.dedup_by_key(|m| m.id);
                    if let SessionStatus::Connected(info) =
                        &mut ctrl_rx_state.lock().unwrap().session_status
                    {
                        info.monitors = displays;
                    }
                    (ctrl_rx_wake)(GuiWake::StateChanged);
                }
                Ok(ControlMsg::CursorShape(upd)) => {
                    if let Ok(resolved) = cursor_cache.apply(upd) {
                        {
                            let mut st = ctrl_rx_state.lock().unwrap();
                            if let SessionStatus::Connected(info) = &mut st.session_status {
                                info.remote_cursor = resolved;
                            } else {
                                break;
                            }
                        }
                        (ctrl_rx_wake)(GuiWake::StateChanged);
                    }
                }
                Ok(ControlMsg::ClipboardText(text)) => {
                    if let Some(sync) = &clip_for_recv {
                        sync.apply_remote_text(text);
                    }
                }
                Ok(ControlMsg::HudTelemetry(snap)) => {
                    let loss_pct = (snap.loss_rate as f64 * 100.0).clamp(0.0, 100.0);
                    *host_loss_for_recv.lock().unwrap() = Some((loss_pct, Instant::now()));
                }
                Ok(ControlMsg::FileTransferAvailable)
                    if !assisted
                        && hello.protocol_version >= FILE_TRANSFER_DESKTOP_PROTOCOL_VERSION =>
                {
                    if let SessionStatus::Connected(info) =
                        &mut ctrl_rx_state.lock().unwrap().session_status
                    {
                        info.file_transfer = Some(crate::file_transfer::Client::new(
                            file_connection.clone(),
                        ));
                    }
                    (ctrl_rx_wake)(GuiWake::StateChanged);
                }
                Ok(ControlMsg::VirtualDisplayState(vds))
                    if !assisted
                        && hello.protocol_version >= VIRTUAL_DISPLAY_DESKTOP_PROTOCOL_VERSION =>
                {
                    {
                        let mut st = ctrl_rx_state.lock().unwrap();
                        if let SessionStatus::Connected(info) = &mut st.session_status {
                            info.virtual_display_state = Some(vds);
                        } else {
                            break;
                        }
                    }
                    (ctrl_rx_wake)(GuiWake::StateChanged);
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });

    // 高优输入发送任务：悬停 125Hz (8ms) / 左键拖窗缩放自动对齐 60Hz (16ms) + 重复坐标去重，
    // 防止高回报率鼠标洪峰堵死 Electron/Chromium 拖窗与 WM_SIZE 布局 IPC；
    // 任意点击/松键/滚轮/键盘事件前立刻冲刷最新坐标，保证 0px 点击偏差与 0ms 首发移动延迟。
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
                    ev = in_rx.recv() => ev,
                    _ = tokio::time::sleep_until(due) => {
                        let movement = pending_move.take().unwrap();
                        write_framed_msg(&mut stream, &movement).await?;
                        last_sent_move = Some(movement);
                        last_move_sent_at = Instant::now();
                        continue;
                    }
                }
            } else {
                in_rx.recv().await
            };
            if next.as_ref().is_some_and(InputEvent::is_absolute_move) {
                let movement = next.unwrap();
                if last_sent_move.as_ref() == Some(&movement) {
                    pending_move = None;
                } else if pending_move.is_none() && last_move_sent_at.elapsed() >= move_interval {
                    write_framed_msg(&mut stream, &movement).await?;
                    last_sent_move = Some(movement);
                    last_move_sent_at = Instant::now();
                } else {
                    pending_move = Some(movement);
                }
                continue;
            }
            if let Some(movement) = pending_move.take() {
                write_framed_msg(&mut stream, &movement).await?;
                last_sent_move = Some(movement);
                last_move_sent_at = Instant::now();
            }
            let Some(event) = next else {
                break;
            };
            match &event {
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
            write_framed_msg(&mut stream, &event).await?;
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
            vid_frames,
            desktop,
            vid_wake,
            None,
            Some((vid_state, vid_ctrl)),
        )
        .await
    });

    let display_task = drive_display_windows(conn.clone(), display_rx, state.clone(), wake.clone());

    // 每秒遥测更新任务（RTT / 抖动 / 双向 QUIC 丢包 / 帧解码耗时 / 上下行吞吐 / P2P 状态）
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
                let mut fb = stat_frames.lock().unwrap();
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
                let guard = stat_host_loss.lock().unwrap();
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
            let mode = stat_modes
                .lock()
                .unwrap()
                .get(&stat_ip)
                .cloned()
                .unwrap_or(LinkMode::P2pDirect);
            {
                let mut st = stat_state.lock().unwrap();
                if let SessionStatus::Connected(info) = &mut st.session_status {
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
                        let mut frames = frames.lock().unwrap();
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
        _ = display_task => Ok(SessionEnd::ClosedByUser),
        reason = conn.closed() => Err(anyhow!("{reason}")),
    };

    conn.close(0u32.into(), b"session ended");
    let old_clip = clipboard_slot.lock().unwrap().take();
    input_task.abort();
    video_task.abort();
    ctrl_task.abort();
    ctrl_recv_task.abort();
    if let Some(task) = clip_stream_task {
        task.abort();
    }
    stats_task.abort();
    drop(old_clip);
    drop(clipboard_sync);
    result
}

fn legacy_host_version(welcome: &HostWelcome) -> Option<u16> {
    if welcome.accepted {
        return None;
    }
    let reason = welcome.reason.as_deref()?;
    if !reason.starts_with("桌面协议版本不匹配 (") {
        return None;
    }
    let (_, host_info) = reason.split_once("被控端=v")?;
    let (version, _) = host_info.split_once('，')?;
    let version = version.parse().ok()?;
    match version {
        LEGACY_DESKTOP_PROTOCOL_VERSION..DESKTOP_PROTOCOL_VERSION => Some(version),
        _ => None,
    }
}

async fn exchange_desktop_hello(
    conn: &QuicConnection,
    hello: &ClientHello,
) -> Result<(SendStream, RecvStream, HostWelcome)> {
    let (mut tx, mut rx) = conn.open_bi().await?;
    write_framed_msg(&mut tx, hello).await?;
    let welcome = timeout(
        Duration::from_secs(15),
        read_framed_msg_limited(&mut rx, 4096),
    )
    .await??;
    Ok((tx, rx, welcome))
}

async fn restore_stream_qualities(
    ctrl_tx: &mut (impl tokio::io::AsyncWrite + Unpin),
    protocol_version: u16,
    remembered_peer: Option<&SavedPeer>,
) -> Result<Option<HashMap<u32, StreamQuality>>> {
    if protocol_version < STREAM_QUALITY_DESKTOP_PROTOCOL_VERSION {
        return Ok(None);
    }

    let mut qualities = HashMap::new();
    if let Some(peer) = remembered_peer {
        for (&display_id, &quality) in &peer.stream_qualities {
            if (1..=MAX_ADDITIONAL_DISPLAYS as u32 + 1).contains(&display_id)
                && quality.is_supported()
            {
                let message = ControlMsg::SetStreamQuality { display_id, quality };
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

async fn drive_display_windows(
    conn: QuicConnection,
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
            let result = receive_display(conn, id, request_id, state, wake, worker_closing).await;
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
                    let supported = matches!(&state.lock().unwrap().session_status,
                        SessionStatus::Connected(info) if info.monitors.iter().any(|m| m.id == id));
                    if !supported {
                        continue;
                    }
                    if let Some(worker) = active.get_mut(&id) {
                        worker.closing.cancel();
                        worker.reopen = request_id;
                    }
                    if let SessionStatus::Connected(info) = &mut state.lock().unwrap().session_status {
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
                let worker = active.remove(&id).expect("display worker was registered");
                if let Some(next) = worker.reopen {
                    active.insert(id, start(&mut streams, id, next));
                } else if !worker.closing.is_cancelled() {
                    let error = error.unwrap_or_else(|| "副屏连接已结束".into());
                    let mut snapshot = state.lock().unwrap();
                    if let SessionStatus::Connected(info) = &mut snapshot.session_status {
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
        write_framed_msg(&mut request, &id).await?;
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
            let mut snapshot = state.lock().unwrap();
            let SessionStatus::Connected(info) = &mut snapshot.session_status else {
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
        receive_video(&mut stream, frames, size, wake, Some(id), None).await
    };
    tokio::select! {
        biased;
        _ = closing.cancelled() => {
            // A new stream for this display must wait for the host to release its input area.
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

type PrimaryVideoState = (Arc<Mutex<EngineUiSnapshot>>, mpsc::Sender<ControlMsg>);

async fn receive_video(
    stream: &mut RecvStream,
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

        let rects_overlap = |a: DirtyRect, b: DirtyRect| -> bool {
            a.x < b.x.saturating_add(b.width)
                && b.x < a.x.saturating_add(a.width)
                && a.y < b.y.saturating_add(b.height)
                && b.y < a.y.saturating_add(a.height)
        };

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
                // 彻底重置硬件解码器与 4:4:4 瓦片缓存，杜绝旧 SPS/PPS 或旧分辨率纹理残留；
                // 但先保持旧画面直到新分辨率首帧解码产出后再原子切换，彻底消除切换瞬间黑屏闪动！
                h264_decoder = None;
                tile_cache.clear();
                if let Some((_, ctrl)) = &primary {
                    let _ = ctrl.try_send(ControlMsg::QueryDisplayState);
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
                            tracing::info!("控制端已激活硬件 H.264 解码器: {}", dec.backend_name());
                            h264_backend_logged = true;
                        }
                        h264_decoder = Some(dec);
                    }

                    // 完全在锁外执行 H.264 解码并计时（驱动 HUD `ms frm` 帧解码耗时监控）！
                    let dec = h264_decoder.as_mut().unwrap();
                    dec.configure_dimensions(enc_w, enc_h)?;
                    let decode_started = Instant::now();
                    if let Some(nv12) = dec.decode(&encoded.data, packet.timestamp_us)? {
                        let decode_us = decode_started.elapsed().as_micros() as u64;
                        let mut switched = false;
                        let mut fb = frames.lock().unwrap();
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
                        // 若有未渲染的旧 NV12 帧，合并脏区提示后替换为最新帧，确保零堆积延迟
                        let merged_hints = match fb.pending_nv12.take() {
                            Some((_, prev_hints))
                                if !prev_hints.is_empty() && !dirty_hints.is_empty() =>
                            {
                                let mut all = prev_hints;
                                all.extend(dirty_hints);
                                all
                            }
                            Some(_) => Vec::new(),
                            None => dirty_hints,
                        };
                        if merged_hints.is_empty() {
                            fb.pending_lossless_rects.clear();
                        } else if !fb.pending_lossless_rects.is_empty() {
                            // 丢弃与最新 H.264 运动区域重叠的旧 4:4:4 排队瓦片，避免回退旧画面
                            fb.pending_lossless_rects
                                .retain(|r| !merged_hints.iter().any(|h| rects_overlap(*r, *h)));
                        }
                        fb.pending_nv12 = Some((nv12, merged_hints));
                        fb.period_bytes += pkt_bytes;
                        fb.period_frames += 1;
                        fb.period_decode_us += decode_us;
                        fb.period_decode_frames += 1;
                        fb.total_frames += 1;
                        drop(fb);
                        if switched {
                            if let Some((state, _)) = &primary {
                                if let SessionStatus::Connected(info) =
                                    &mut state.lock().unwrap().session_status
                                {
                                    info.desktop_size = pkt_dims;
                                }
                            }
                            (wake)(GuiWake::StateChanged);
                        } else if wake_needed {
                            (wake)(GuiWake::VideoFrame(display_id));
                        }
                    } else {
                        let mut fb = frames.lock().unwrap();
                        fb.period_bytes += pkt_bytes;
                    }
                }
                FrameCodec::Lossless444BatchZstd | FrameCodec::Lossless444TileZstd => {
                    // 完全在锁外执行 rayon 多核并行 + TLS 复用 Zstd 解码并计时（兼容旧包格式）
                    let decode_started = Instant::now();
                    let decoded_tiles = if packet.codec == FrameCodec::Lossless444BatchZstd {
                        decode_batch_packet_with_cache(&packet, &mut tile_cache)?.0
                    } else {
                        decode_packet_tiles_parallel(&packet)?
                    };
                    let decode_us = decode_started.elapsed().as_micros() as u64;
                    let mut switched = false;
                    let mut fb = frames.lock().unwrap();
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
                            if let SessionStatus::Connected(info) =
                                &mut state.lock().unwrap().session_status
                            {
                                info.desktop_size = pkt_dims;
                            }
                        }
                        (wake)(GuiWake::StateChanged);
                    } else if wake_needed && !decoded_tiles.is_empty() {
                        (wake)(GuiWake::VideoFrame(display_id));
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
    Ok::<(), anyhow::Error>(())
}

#[allow(clippy::too_many_arguments)]
async fn engine_loop(
    config: AppConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<EngineCommand>,
    cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    state: Arc<Mutex<EngineUiSnapshot>>,
    frames: Arc<Mutex<FrameBufferState>>,
    input_tx: Arc<RwLock<Option<mpsc::Sender<InputEvent>>>>,
    clipboard_sync: Arc<Mutex<Option<Arc<crate::clipboard::ClipboardSyncHandle>>>>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
) {
    let mut rt = EngineRuntime {
        config,
        cmd_tx: cmd_tx.clone(),
        state,
        frames,
        input_tx,
        clipboard_sync,
        wake,
        running_host: None,
        active_share: None,
        active_session: None,
        latest_peer_modes: Arc::new(Mutex::new(HashMap::new())),
        last_host_bind_attempt: Instant::now() - Duration::from_secs(10),
        synced_user_creds_to_svc: false,
    };

    // 启动时后台清扫一次超过 2 小时的历史剪贴板临时缓存目录
    tokio::task::spawn_blocking(|| {
        let root = crate::clipboard::resolve_staging_root_dir();
        crate::clipboard::cleanup_stale_staging_dirs(&root);
    });

    // 启动即完成一次状态探测与后台自动就绪
    rt.reconcile_background_services().await;

    // 启动 3 秒后静默检查一次 GitHub Releases 新版本（零阻塞、不打扰首屏与 P2P 建连）
    if rt.config.auto_check_updates
        && updater::effective_github_repo(&rt.config.update_repo).is_some()
    {
        let auto_cmd_tx = cmd_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            let _ = auto_cmd_tx.send(EngineCommand::CheckForUpdates { manual: false });
        });
    }

    let mut ticker = tokio::time::interval(Duration::from_millis(1500));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut fast_connect_ticker = tokio::time::interval(Duration::from_millis(200));
    fast_connect_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        rt.reap_finished_session();
        let connecting_now = rt.is_connecting();
        tokio::select! {
            _ = ticker.tick() => {
                rt.reconcile_background_services().await;
            }
            _ = fast_connect_ticker.tick(), if connecting_now => {
                rt.refresh_peer_modes_fast().await;
            }
            Some(cmd) = cmd_rx.recv() => {
                match cmd {
                    EngineCommand::SaveConfig {
                        config: mut new_cfg,
                        silent,
                    } => {
                        // The settings draft can be older than the engine's device preferences.
                        new_cfg.saved_peers = std::mem::take(&mut rt.config.saved_peers);
                        if rt.config.allow_incoming && !new_cfg.allow_incoming {
                            rt.stop_assistance().await;
                        }
                        rt.config = new_cfg;
                        if let Err(e) = rt.config.save() {
                            rt.set_toast(format!("保存配置失败: {e:#}"), true);
                        } else {
                            rt.config.sync_to_service_config_if_present();
                            rt.state.lock().unwrap().config = rt.config.clone();
                            if silent {
                                rt.notify(GuiWake::StateChanged);
                            } else {
                                rt.set_toast("配置已保存并同步到系统服务", false);
                            }
                        }
                        rt.reconcile_background_services().await;
                    }
                    EngineCommand::ToggleAlwaysOnMesh(enabled) => {
                        rt.config.always_on_mesh = enabled;
                        let _ = rt.config.save();
                        rt.config.sync_to_service_config_if_present();
                        rt.state.lock().unwrap().config = rt.config.clone();
                        if win_service::query_service_state().is_active() {
                            rt.set_toast(
                                if enabled {
                                    "已同步系统服务切为后台常驻组网模式"
                                } else {
                                    "已同步系统服务切回按需打洞待机模式"
                                },
                                false,
                            );
                        } else if rt.config.has_network_credentials() {
                            rt.set_toast("配置已保存，请启动系统守护服务以应用私人网络设置", true);
                        } else {
                            rt.set_toast("配置已保存", false);
                        }
                        rt.reconcile_background_services().await;
                    }
                    EngineCommand::ToggleAllowIncoming(enabled) => {
                        if !enabled {
                            rt.stop_assistance().await;
                        }
                        rt.config.allow_incoming = enabled;
                        let _ = rt.config.save();
                        rt.config.sync_to_service_config_if_present();
                        rt.state.lock().unwrap().config = rt.config.clone();
                        if win_service::query_service_state().is_active() {
                            if win_service::service_manages_desktop_host() {
                                rt.set_toast(
                                    if enabled {
                                        "已同步系统服务开启允许被控（支持锁屏/UAC）"
                                    } else {
                                        "已同步系统服务暂停被控监听"
                                    },
                                    false,
                                );
                            } else if enabled {
                                rt.reconcile_host_service().await;
                                rt.set_toast("已开启允许被控监听", false);
                            } else {
                                rt.stop_host().await;
                                rt.set_toast("已关闭被控监听", false);
                            }
                        } else {
                            if !enabled {
                                rt.stop_host().await;
                            }
                            rt.set_toast("配置已保存，请先启动系统守护服务以生效", true);
                        }
                    }
                    EngineCommand::RunQuickDoctor => {
                        let peers = if rt.config.bootstrap_peers.is_empty() {
                            vec!["tcp://dreamlife.indevs.in:11010".to_string()]
                        } else {
                            rt.config.bootstrap_peers.clone()
                        };
                        let state_c = rt.state.clone();
                        let wake_c = rt.wake.clone();
                        tokio::spawn(async move {
                            state_c.lock().unwrap().last_doctor_summary =
                                Some("正在检测物理出口、真实 NAT 与引导节点...".to_string());
                            (wake_c)(GuiWake::StateChanged);
                            let summary = match run_network_doctor(&peers).await {
                                Ok(rep) => {
                                    let nic = rep
                                        .selected_physical_nic
                                        .as_ref()
                                        .map(|n| format!("{} ({})", n.name, n.ipv4))
                                        .unwrap_or_else(|| "未识别".to_string());
                                    let nat = rep
                                        .stun_report
                                        .as_ref()
                                        .map(|s| format!("{:?}", s.nat_type))
                                        .unwrap_or_else(|| "未知".to_string());
                                    let ok_nodes = rep
                                        .bootstrap_nodes
                                        .iter()
                                        .filter(|n| n.reachable)
                                        .count();
                                    let min_rtt = rep
                                        .bootstrap_nodes
                                        .iter()
                                        .filter_map(|n| n.rtt_ms)
                                        .fold(f64::INFINITY, f64::min);
                                    let rtt_str = if min_rtt.is_finite() {
                                        format!("{min_rtt:.1}ms")
                                    } else {
                                        "-".to_string()
                                    };
                                    format!(
                                        "物理出口: {nic}  |  真实 NAT: {nat}  |  引导节点: {ok_nodes} 可用 (最快 {rtt_str})"
                                    )
                                }
                                Err(e) => format!("网络诊断失败: {e:#}"),
                            };
                            state_c.lock().unwrap().last_doctor_summary = Some(summary);
                            (wake_c)(GuiWake::StateChanged);
                        });
                    }
                    EngineCommand::ConnectPeer {
                        target_name,
                        target_ip,
                        view_only,
                        access_password,
                    } => {
                        rt.handle_connect_peer(
                            target_name,
                            target_ip,
                            view_only,
                            access_password,
                        )
                        .await;
                    }
                    EngineCommand::StartAssistance => rt.start_assistance(false),
                    EngineCommand::StartLanPairing => rt.start_assistance(true),
                    EngineCommand::AllowAssistance => {
                        if matches!(
                            rt.state.lock().unwrap().share_status,
                            ShareStatus::Request { .. }
                        ) {
                            if let Some(active) = &rt.active_share {
                                let _ = active.allow.try_send(());
                            }
                        }
                    }
                    EngineCommand::StopAssistance => rt.stop_assistance().await,
                    EngineCommand::ConnectAssistance(code) => rt.connect_assistance(code).await,
                    EngineCommand::SetViewOnly(vo) => {
                        if let SessionStatus::Connected(info) =
                            &mut rt.state.lock().unwrap().session_status
                        {
                            info.view_only = vo;
                        }
                        if let Ok(guard) = rt.clipboard_sync.lock() {
                            if let Some(cb) = guard.as_ref() {
                                cb.set_outbound_enabled(!vo);
                            }
                        }
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::SetColorMode(mode) => {
                        if let Some(sess) = &rt.active_session {
                            let _ = sess.ctrl_tx.try_send(ControlMsg::SetColorMode(mode));
                        }
                        let mut active_mesh_ip = None;
                        if let SessionStatus::Connected(info) =
                            &mut rt.state.lock().unwrap().session_status
                        {
                            info.color_mode = mode;
                            info.codec_label = match mode {
                                ColorMode::BuildToLossless444 => "H.264 硬解 + 4:4:4".to_string(),
                                ColorMode::Yuv444 => "BGRA 4:4:4 无损".to_string(),
                                ColorMode::Yuv420 => "H.264 极速 4:2:0".to_string(),
                            };
                            if !info.assisted {
                                active_mesh_ip = Some(info.host_ip.clone());
                            }
                        }
                        if let Some(ip) = active_mesh_ip {
                            rt.config.default_color_mode = Some(mode);
                            if let Some(p) = rt.config.find_saved_peer_mut(&ip) {
                                p.color_mode = Some(mode);
                            }
                            let _ = rt.config.save();
                            rt.config.sync_to_service_config_if_present();
                            rt.state.lock().unwrap().config = rt.config.clone();
                        }
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::SetStreamQuality { display_id, bitrate_mbps, max_fps } => {
                        let Some(session) = &rt.active_session else {
                            continue;
                        };
                        let mut state = rt.state.lock().unwrap();
                        let SessionStatus::Connected(info) = &mut state.session_status else {
                            continue;
                        };
                        let Some(qualities) = &mut info.stream_qualities else {
                            continue;
                        };
                        if display_id != 1 && !info.display_streams.get(&display_id).is_some_and(|s| s.frames.is_ok()) {
                            continue;
                        }
                        let current = qualities.get(&display_id).copied().unwrap_or_default();
                        let quality = StreamQuality {
                            bitrate_mbps: bitrate_mbps.unwrap_or(current.bitrate_mbps),
                            max_fps: max_fps.unwrap_or(current.max_fps),
                        };
                        let message = ControlMsg::SetStreamQuality { display_id, quality };
                        if quality == current || !quality.is_supported()
                            || session.ctrl_tx.try_send(message).is_err() {
                            continue;
                        }

                        qualities.insert(display_id, quality);
                        let peer_ip = (!info.assisted).then(|| info.host_ip.clone());
                        drop(state);
                        if let Some(peer) = peer_ip
                            .as_deref()
                            .and_then(|ip| rt.config.find_saved_peer_mut(ip))
                        {
                            peer.stream_qualities.insert(display_id, quality);
                            let save_result = rt.config.save();
                            rt.state.lock().unwrap().config = rt.config.clone();
                            if let Err(error) = save_result {
                                rt.set_toast(format!("保存串流设置失败: {error:#}"), true);
                                continue;
                            }
                        }
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::SetRemoteDisplayOpen { display_id, request_id } => {
                        if let Some(sess) = &rt.active_session {
                            let _ = sess.display_tx.send((display_id, request_id));
                        }
                    }
                    EngineCommand::SetRemoteDisplayConfig {
                        width,
                        height,
                        scale_percent,
                        restore_on_disconnect,
                        drag_wireframe,
                    } => {
                        if let Some(sess) = &rt.active_session {
                            let _ = sess.ctrl_tx.try_send(ControlMsg::SetDisplayConfig {
                                width,
                                height,
                                scale_percent,
                                restore_on_disconnect,
                                drag_wireframe,
                            });
                        }
                        if restore_on_disconnect.is_some() || drag_wireframe.is_some() {
                            let mesh_ip = match &rt.state.lock().unwrap().session_status {
                                SessionStatus::Connected(info) if !info.assisted => {
                                    Some(info.host_ip.clone())
                                }
                                _ => None,
                            };
                            if let Some(ip) = mesh_ip {
                                if let Some(p) = rt.config.find_saved_peer_mut(&ip) {
                                    if let Some(r) = restore_on_disconnect {
                                        p.restore_display_on_disconnect = Some(r);
                                    }
                                    if let Some(w) = drag_wireframe {
                                        p.drag_wireframe = Some(w);
                                    }
                                    let _ = rt.config.save();
                                    rt.config.sync_to_service_config_if_present();
                                    rt.state.lock().unwrap().config = rt.config.clone();
                                }
                            }
                        }
                    }
                    EngineCommand::RestoreRemoteDisplay => {
                        if let Some(sess) = &rt.active_session {
                            let _ = sess.ctrl_tx.try_send(ControlMsg::RestoreOriginalDisplay);
                        }
                    }
                    EngineCommand::VirtualDisplayCommand(action) => {
                        if let Some(sess) = &rt.active_session {
                            let supports_v15 = matches!(
                                &rt.state.lock().unwrap().session_status,
                                SessionStatus::Connected(info) if info.supports_secondary_resolution
                            );
                            let wire_action = match action {
                                VirtualDisplayAction::AddExtendedDisplayWithSize { .. }
                                    if !supports_v15 =>
                                {
                                    VirtualDisplayAction::AddExtendedDisplay
                                }
                                other => other,
                            };
                            let _ = sess
                                .ctrl_tx
                                .try_send(ControlMsg::VirtualDisplayCommand(wire_action));
                        }
                    }
                    EngineCommand::SetAutoExclusiveVirtualDisplay {
                        enabled,
                        width,
                        height,
                    } => {
                        let peer_info = {
                            let mut st = rt.state.lock().unwrap();
                            if let SessionStatus::Connected(info) = &mut st.session_status {
                                if !info.assisted && !info.view_only {
                                    info.auto_exclusive_virtual_display = enabled;
                                    let should_enable_now = enabled
                                        && info.virtual_display_state.as_ref().is_some_and(|v| {
                                            v.supported
                                                && v.driver_ready
                                                && !v.driver_installing
                                                && (v.mode == VirtualDisplayMode::Off
                                                    || (v.mode == VirtualDisplayMode::AutoFallback
                                                        && width
                                                            .zip(height)
                                                            .is_some_and(|sz| sz != info.desktop_size)))
                                        });
                                    Some((
                                        info.host_ip.clone(),
                                        info.host_name.clone(),
                                        info.host_os,
                                        should_enable_now,
                                    ))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        };
                        if let Some((ip, host_name, host_os, should_enable_now)) = peer_info {
                            let os_hint = match host_os {
                                PlatformOs::Windows => "Windows",
                                PlatformOs::MacOs => "macOS",
                                PlatformOs::Linux => "Linux",
                                _ => "Other",
                            };
                            if rt.config.find_saved_peer_mut(&ip).is_none() {
                                rt.config.upsert_saved_peer(&host_name, &ip, os_hint, None);
                            }
                            if let Some(p) = rt.config.find_saved_peer_mut(&ip) {
                                p.auto_exclusive_virtual_display = Some(enabled);
                                let _ = rt.config.save();
                                rt.config.sync_to_service_config_if_present();
                                rt.state.lock().unwrap().config = rt.config.clone();
                            }
                            rt.notify(GuiWake::StateChanged);
                            if should_enable_now {
                                if let Some(sess) = &rt.active_session {
                                    let _ = sess.ctrl_tx.try_send(
                                        ControlMsg::VirtualDisplayCommand(
                                            VirtualDisplayAction::EnableExclusive { width, height },
                                        ),
                                    );
                                }
                            }
                        }
                    }
                    EngineCommand::SetSecondaryDisplayResolution {
                        display_id,
                        width,
                        height,
                    } => {
                        if let Some(sess) = &rt.active_session {
                            let supports_v15 = matches!(
                                &rt.state.lock().unwrap().session_status,
                                SessionStatus::Connected(info) if info.supports_secondary_resolution
                            );
                            if supports_v15 && display_id >= 2 {
                                let _ = sess.ctrl_tx.try_send(ControlMsg::SetMonitorResolution {
                                    display_id,
                                    width,
                                    height,
                                });
                            }
                        }
                    }
                    EngineCommand::SendSecureAttentionSequence => {
                        if let Some(sess) = &rt.active_session {
                            let _ = sess
                                .ctrl_tx
                                .try_send(ControlMsg::SendSecureAttentionSequence);
                        }
                    }
                    EngineCommand::SetRemotePrivacyConfig {
                        privacy_curtain,
                        auto_lock_on_disconnect,
                    } => {
                        if let Some(sess) = &rt.active_session {
                            let _ = sess.ctrl_tx.try_send(ControlMsg::SetPrivacyConfig {
                                privacy_curtain,
                                auto_lock_on_disconnect,
                            });
                        }
                        let mesh_ip = match &rt.state.lock().unwrap().session_status {
                            SessionStatus::Connected(info) if !info.assisted => {
                                Some(info.host_ip.clone())
                            }
                            _ => None,
                        };
                        if let Some(ip) = mesh_ip {
                            if let Some(p) = rt.config.find_saved_peer_mut(&ip) {
                                if let Some(c) = privacy_curtain {
                                    p.privacy_curtain = Some(c);
                                }
                                if let Some(l) = auto_lock_on_disconnect {
                                    p.auto_lock_on_disconnect = Some(l);
                                }
                                let _ = rt.config.save();
                                rt.config.sync_to_service_config_if_present();
                                rt.state.lock().unwrap().config = rt.config.clone();
                            }
                        }
                    }
                    EngineCommand::RememberSessionUiPrefs {
                        host_ip,
                        scale_mode,
                        capture_hotkeys,
                    } => {
                        let mut changed = false;
                        if let Some(sm) = scale_mode {
                            if rt.config.default_scale_mode != sm {
                                rt.config.default_scale_mode = sm;
                                changed = true;
                            }
                            if let Some(p) = rt.config.find_saved_peer_mut(&host_ip) {
                                if p.scale_mode != Some(sm) {
                                    p.scale_mode = Some(sm);
                                    changed = true;
                                }
                            }
                        }
                        if let Some(hk) = capture_hotkeys {
                            if rt.config.default_capture_hotkeys != hk {
                                rt.config.default_capture_hotkeys = hk;
                                changed = true;
                            }
                            if let Some(p) = rt.config.find_saved_peer_mut(&host_ip) {
                                if p.capture_hotkeys != Some(hk) {
                                    p.capture_hotkeys = Some(hk);
                                    changed = true;
                                }
                            }
                        }
                        if changed {
                            let _ = rt.config.save();
                            rt.config.sync_to_service_config_if_present();
                            rt.state.lock().unwrap().config = rt.config.clone();
                            rt.notify(GuiWake::StateChanged);
                        }
                    }
                    EngineCommand::LockAndDisconnectRemote => {
                        if let Some(sess) = &rt.active_session {
                            let _ = sess.ctrl_tx.try_send(ControlMsg::EndSessionAndLockNow);
                            let cmd_tx_c = cmd_tx.clone();
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(320)).await;
                                let _ = cmd_tx_c.send(EngineCommand::CancelOrDisconnect);
                            });
                            rt.set_toast("已通知远端锁定系统屏幕并结束远控", false);
                        }
                    }
                    EngineCommand::InstallWindowsService => {
                        // 先释放本进程可能占用的被控监听端口；安装器会按平台安全提权（UAC / osascript / pkexec），
                        // 仅短暂提权 CLI 助手，GUI 始终以普通用户运行。
                        rt.stop_host().await;
                        let cfg_clone = rt.config.clone();
                        let res = tokio::task::spawn_blocking(move || {
                            win_service::install_and_start_service(&cfg_clone)
                        })
                        .await;
                        match res {
                            Ok(Ok(())) => {
                                rt.synced_user_creds_to_svc = true;
                                rt.set_toast(
                                    format!(
                                        "{}已安装并启动！虚拟组网现由系统后台服务自动守护",
                                        win_service::platform_service_label()
                                    ),
                                    false,
                                );
                            }
                            Ok(Err(e)) => {
                                rt.set_toast(format!("安装系统服务失败: {e:#}"), true);
                            }
                            Err(e) => {
                                rt.set_toast(format!("安装系统服务任务异常: {e}"), true);
                            }
                        }
                        rt.reconcile_background_services().await;
                    }
                    EngineCommand::UninstallWindowsService => {
                        rt.cancel_or_disconnect_session().await;
                        rt.stop_host().await;
                        let res =
                            tokio::task::spawn_blocking(win_service::uninstall_service).await;
                        match res {
                            Ok(Ok(())) => {
                                rt.synced_user_creds_to_svc = false;
                                rt.set_toast(
                                    format!("{}已停止并卸载", win_service::platform_service_label()),
                                    false,
                                );
                            }
                            Ok(Err(e)) => {
                                rt.set_toast(format!("卸载系统服务失败: {e:#}"), true);
                            }
                            Err(e) => {
                                rt.set_toast(format!("卸载系统服务任务异常: {e}"), true);
                            }
                        }
                        rt.reconcile_background_services().await;
                    }
                    EngineCommand::SetAutostart(enabled) => {
                        match crate::autostart::set_enabled(enabled) {
                            Ok(()) => {
                                let actual = crate::autostart::is_enabled();
                                rt.state.lock().unwrap().autostart_enabled = actual;
                                rt.set_toast(
                                    if actual {
                                        "已开启开机自动启动（登录系统后静默驻留托盘）"
                                    } else {
                                        "已关闭开机自动启动"
                                    },
                                    false,
                                );
                            }
                            Err(e) => {
                                rt.state.lock().unwrap().autostart_enabled =
                                    crate::autostart::is_enabled();
                                rt.set_toast(format!("设置开机自动启动失败: {e:#}"), true);
                            }
                        }
                    }
                    EngineCommand::InstallVirtualDisplayDriver => {
                        let already_busy = rt.state.lock().unwrap().vdd_busy;
                        if !already_busy {
                            {
                                let mut st = rt.state.lock().unwrap();
                                st.vdd_busy = true;
                                st.toast = Some((
                                    "正在下载验签并安装 Parsec 虚拟显示器驱动（如弹出 UAC 请点「是」）...".to_string(),
                                    false,
                                ));
                            }
                            rt.notify(GuiWake::StateChanged);
                            let st_c = rt.state.clone();
                            let wake_c = rt.wake.clone();
                            tokio::spawn(async move {
                                let res = crate::vdd_installer::install_driver().await;
                                let latest = win_vdd::query_driver_status();
                                {
                                    let mut st = st_c.lock().unwrap();
                                    st.vdd_busy = false;
                                    st.vdd_status = latest;
                                    match res {
                                        Ok(minor) => {
                                            st.toast = Some((
                                                format!(
                                                    "Parsec 虚拟显示器驱动 (v0.{minor}) 已就绪！关显示器或无显示器时将自动启用虚拟屏"
                                                ),
                                                false,
                                            ));
                                        }
                                        Err(e) => {
                                            st.toast = Some((
                                                format!("安装虚拟显示器驱动失败: {e:#}"),
                                                true,
                                            ));
                                        }
                                    }
                                }
                                (wake_c)(GuiWake::StateChanged);
                            });
                        }
                    }
                    EngineCommand::UninstallVirtualDisplayDriver => {
                        let already_busy = rt.state.lock().unwrap().vdd_busy;
                        if !already_busy {
                            {
                                let mut st = rt.state.lock().unwrap();
                                st.vdd_busy = true;
                            }
                            rt.notify(GuiWake::StateChanged);
                            let st_c = rt.state.clone();
                            let wake_c = rt.wake.clone();
                            tokio::spawn(async move {
                                let res = crate::vdd_installer::uninstall_driver().await;
                                let latest = win_vdd::query_driver_status();
                                {
                                    let mut st = st_c.lock().unwrap();
                                    st.vdd_busy = false;
                                    st.vdd_status = latest;
                                    match res {
                                        Ok(()) => {
                                            st.toast = Some((
                                                "已卸载 Parsec 虚拟显示器驱动".to_string(),
                                                false,
                                            ));
                                        }
                                        Err(e) => {
                                            st.toast = Some((
                                                format!("卸载虚拟显示器驱动失败: {e:#}"),
                                                true,
                                            ));
                                        }
                                    }
                                }
                                (wake_c)(GuiWake::StateChanged);
                            });
                        }
                    }
                    EngineCommand::CheckForUpdates { manual } => {
                        let busy = matches!(
                            rt.state.lock().unwrap().update_status,
                            UpdateStatus::Checking
                                | UpdateStatus::Downloading { .. }
                                | UpdateStatus::Installing { .. }
                        );
                        if busy {
                            continue;
                        }
                        let Some(repo) = updater::effective_github_repo(&rt.config.update_repo)
                        else {
                            if manual {
                                rt.set_toast(
                                    "尚未配置 GitHub 更新仓库，请先在「设置 -> 软件自动更新」填写 用户名/仓库名",
                                    true,
                                );
                            }
                            continue;
                        };
                        let mirror = rt.config.update_mirror_prefix.clone();
                        let state_c = rt.state.clone();
                        let wake_c = rt.wake.clone();
                        state_c.lock().unwrap().update_status = UpdateStatus::Checking;
                        (wake_c)(GuiWake::StateChanged);

                        tokio::spawn(async move {
                            match updater::check_for_updates(&repo, &mirror).await {
                                Ok(Some(upd)) => {
                                    let ver = upd.version.clone();
                                    let mut st = state_c.lock().unwrap();
                                    st.update_status = UpdateStatus::Available(upd);
                                    if manual {
                                        st.toast = Some((
                                            format!("发现新版本 v{ver}，点击即可一键下载并更新"),
                                            false,
                                        ));
                                    }
                                    drop(st);
                                    (wake_c)(GuiWake::StateChanged);
                                }
                                Ok(None) => {
                                    let mut st = state_c.lock().unwrap();
                                    st.update_status = UpdateStatus::UpToDate {
                                        checked_version: updater::CURRENT_VERSION.to_string(),
                                    };
                                    if manual {
                                        st.toast = Some((
                                            format!("当前已是最新版本 v{}", updater::CURRENT_VERSION),
                                            false,
                                        ));
                                    }
                                    drop(st);
                                    (wake_c)(GuiWake::StateChanged);
                                }
                                Err(e) => {
                                    if manual {
                                        let msg = format!("检查更新失败: {e:#}");
                                        let mut st = state_c.lock().unwrap();
                                        st.update_status = UpdateStatus::Error(msg.clone());
                                        st.toast = Some((msg, true));
                                    } else {
                                        tracing::debug!("后台静默检查更新跳过: {e:#}");
                                        state_c.lock().unwrap().update_status = UpdateStatus::Idle;
                                    }
                                    (wake_c)(GuiWake::StateChanged);
                                }
                            }
                        });
                    }
                    EngineCommand::InstallAvailableUpdate => {
                        let available = match rt.state.lock().unwrap().update_status.clone() {
                            UpdateStatus::Available(upd) => Some(upd),
                            _ => None,
                        };
                        let Some(upd) = available else {
                            continue;
                        };
                        // 仅当存在已建立且运行中的远控桌面会话时提醒先断开，避免热替换中途直接关窗丢操作；
                        // 若历史会话早已自然结束、或仅停留在未建连的拨号/密码框阶段，则自动清理后直接更新。
                        if matches!(
                            rt.state.lock().unwrap().share_status,
                            ShareStatus::Connecting | ShareStatus::Active
                        ) {
                            rt.set_toast("请先结束共享再安装更新", true);
                            continue;
                        }
                        rt.stop_assistance().await;
                        if rt.has_live_connected_session() {
                            rt.set_toast("请先断开当前远控会话后再执行更新安装", true);
                            continue;
                        }
                        if rt.active_session.is_some()
                            || !matches!(rt.state.lock().unwrap().session_status, SessionStatus::Idle)
                        {
                            rt.cancel_or_disconnect_session().await;
                            rt.state.lock().unwrap().session_status = SessionStatus::Idle;
                        }
                        let mirror = rt.config.update_mirror_prefix.clone();
                        let state_c = rt.state.clone();
                        let wake_c = rt.wake.clone();
                        let ver = upd.version.clone();
                        let total = upd.asset.size;
                        {
                            let mut st = state_c.lock().unwrap();
                            st.update_status = UpdateStatus::Downloading {
                                version: ver.clone(),
                                downloaded: 0,
                                total,
                            };
                        }
                        (wake_c)(GuiWake::StateChanged);

                        tokio::spawn(async move {
                            let last_ui_tick = Arc::new(Mutex::new(
                                Instant::now() - Duration::from_secs(1),
                            ));
                            let prog_state = state_c.clone();
                            let prog_wake = wake_c.clone();
                            let prog_ver = ver.clone();
                            let prog_tick = last_ui_tick.clone();

                            let stage_res = updater::download_and_stage_update(
                                &upd,
                                &mirror,
                                move |downloaded, total| {
                                    let mut last = prog_tick.lock().unwrap();
                                    if downloaded >= total
                                        || last.elapsed() >= Duration::from_millis(90)
                                    {
                                        *last = Instant::now();
                                        drop(last);
                                        prog_state.lock().unwrap().update_status =
                                            UpdateStatus::Downloading {
                                                version: prog_ver.clone(),
                                                downloaded,
                                                total,
                                            };
                                        (prog_wake)(GuiWake::StateChanged);
                                    }
                                },
                            )
                            .await;

                            match stage_res {
                                Ok(staged) => {
                                    state_c.lock().unwrap().update_status =
                                        UpdateStatus::Installing {
                                            version: ver.clone(),
                                            stage: "校验通过，正在启动原子更新并重启...".to_string(),
                                        };
                                    (wake_c)(GuiWake::StateChanged);

                                    let restart_svc =
                                        win_service::query_service_state().is_installed();
                                    let elevated = is_process_elevated();
                                    let launch_res = tokio::task::spawn_blocking(move || {
                                        updater::launch_apply_update_helper(
                                            &staged,
                                            restart_svc,
                                            true,
                                            elevated,
                                        )
                                    })
                                    .await;

                                    match launch_res {
                                        Ok(Ok(())) => {
                                            let mut st = state_c.lock().unwrap();
                                            st.exit_for_update = true;
                                            drop(st);
                                            (wake_c)(GuiWake::StateChanged);
                                        }
                                        Ok(Err(e)) => {
                                            let msg = format!("启动更新安装器失败: {e:#}");
                                            let mut st = state_c.lock().unwrap();
                                            st.update_status = UpdateStatus::Available(upd);
                                            st.toast = Some((msg, true));
                                            drop(st);
                                            (wake_c)(GuiWake::StateChanged);
                                        }
                                        Err(e) => {
                                            let msg = format!("更新任务异常: {e}");
                                            let mut st = state_c.lock().unwrap();
                                            st.update_status = UpdateStatus::Available(upd);
                                            st.toast = Some((msg, true));
                                            drop(st);
                                            (wake_c)(GuiWake::StateChanged);
                                        }
                                    }
                                }
                                Err(e) => {
                                    let msg = format!("下载或校验更新失败: {e:#}");
                                    let mut st = state_c.lock().unwrap();
                                    st.update_status = UpdateStatus::Available(upd);
                                    st.toast = Some((msg, true));
                                    drop(st);
                                    (wake_c)(GuiWake::StateChanged);
                                }
                            }
                        });
                    }
                    EngineCommand::CancelOrDisconnect => {
                        rt.cancel_or_disconnect_session().await;
                    }
                    EngineCommand::DismissPasswordPrompt => {
                        rt.reap_finished_session();
                        rt.state.lock().unwrap().session_status = SessionStatus::Idle;
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::DismissToast => {
                        rt.state.lock().unwrap().toast = None;
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::RemoveSavedPeer(ip) => {
                        rt.config.saved_peers.retain(|p| p.virtual_ipv4 != ip);
                        let _ = rt.config.save();
                        {
                            let mut st = rt.state.lock().unwrap();
                            st.config = rt.config.clone();
                            st.peers.retain(|p| p.online || p.virtual_ipv4 != ip);
                        }
                        rt.notify(GuiWake::StateChanged);
                    }
                    EngineCommand::PinMeshPeerFingerprint {
                        virtual_ipv4,
                        fingerprint,
                    } => {
                        if let Some(peer) = rt.config.find_saved_peer_mut(&virtual_ipv4) {
                            if peer.cert_fingerprint.as_deref() != Some(fingerprint.as_str()) {
                                peer.cert_fingerprint = Some(fingerprint);
                                let _ = rt.config.save();
                                rt.state.lock().unwrap().config = rt.config.clone();
                            }
                        }
                    }
                    EngineCommand::Shutdown => {
                        rt.stop_assistance().await;
                        rt.cancel_or_disconnect_session().await;
                        rt.stop_host().await;
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[test]
    fn legacy_version_retry_preserves_older_desktop_protocols() {
        let mut welcome = HostWelcome {
            accepted: false,
            reason: None,
            host_name: String::new(),
            host_os: PlatformOs::current(),
            display_width: 0,
            display_height: 0,
            active_color_mode: ColorMode::BuildToLossless444,
        };
        for version in [10, 11, 12, 13, 14, 15] {
            welcome.reason = Some(format!(
                "桌面协议版本不匹配 (主控端=v{DESKTOP_PROTOCOL_VERSION}, 被控端=v{version}，请同步升级两端程序)"
            ));
            let expected = (version < DESKTOP_PROTOCOL_VERSION).then_some(version);
            assert_eq!(legacy_host_version(&welcome), expected);
        }
        welcome.reason = Some("私人网络凭证不匹配".into());
        assert_eq!(legacy_host_version(&welcome), None);
    }

    #[tokio::test]
    async fn saved_stream_qualities_are_sent_on_reconnect() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.json");
        let mut config = AppConfig::default();
        let peer_ip = "10.126.126.2";
        let other_ip = "10.126.126.3";
        config.upsert_saved_peer("dual-display", peer_ip, "Windows", None);
        config.upsert_saved_peer("other", other_ip, "macOS", None);
        let primary = StreamQuality {
            bitrate_mbps: 14,
            max_fps: 60,
        };
        let secondary = StreamQuality {
            bitrate_mbps: 4,
            max_fps: 15,
        };
        let peer = config.find_saved_peer_mut(peer_ip).unwrap();
        let unsupported = StreamQuality {
            max_fps: 255,
            ..primary
        };
        peer.stream_qualities = HashMap::from([
            (1, primary),
            (2, secondary),
            (3, unsupported),
            (MAX_ADDITIONAL_DISPLAYS as u32 + 2, primary),
        ]);
        config.save_to(&path)?;

        let reloaded = AppConfig::try_load_from(&path).unwrap();
        let (mut tx, mut rx) = tokio::io::duplex(1024);
        let qualities = restore_stream_qualities(
            &mut tx,
            STREAM_QUALITY_DESKTOP_PROTOCOL_VERSION,
            reloaded.find_saved_peer(peer_ip),
        )
        .await?;
        drop(tx);

        let expected = HashMap::from([(1, primary), (2, secondary)]);
        assert_eq!(qualities.as_ref(), Some(&expected));
        let mut sent = HashMap::new();
        for _ in 0..expected.len() {
            match read_framed_msg(&mut rx).await? {
                ControlMsg::SetStreamQuality { display_id, quality } => {
                    sent.insert(display_id, quality);
                }
                message => panic!("unexpected control message: {message:?}"),
            }
        }
        assert_eq!(sent, expected);
        let mut remaining = Vec::new();
        rx.read_to_end(&mut remaining).await?;
        assert!(remaining.is_empty());

        // The other device has an older config entry without any quality fields.
        let (mut tx, mut rx) = tokio::io::duplex(1024);
        assert_eq!(
            restore_stream_qualities(
                &mut tx,
                STREAM_QUALITY_DESKTOP_PROTOCOL_VERSION,
                reloaded.find_saved_peer(other_ip),
            )
            .await?,
            Some(HashMap::new())
        );
        assert_eq!(
            restore_stream_qualities(
                &mut tx,
                MULTI_MONITOR_DESKTOP_PROTOCOL_VERSION,
                reloaded.find_saved_peer(peer_ip),
            )
            .await?,
            None
        );
        drop(tx);
        rx.read_to_end(&mut remaining).await?;
        assert!(remaining.is_empty());
        Ok(())
    }

    fn dummy_runtime() -> EngineRuntime {
        let cfg = AppConfig::default();
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        EngineRuntime {
            state: Arc::new(Mutex::new(EngineUiSnapshot::new(cfg.clone()))),
            config: cfg,
            cmd_tx,
            frames: Arc::new(Mutex::new(FrameBufferState::default())),
            input_tx: Arc::new(RwLock::new(None)),
            clipboard_sync: Arc::new(Mutex::new(None)),
            wake: Arc::new(|_| {}),
            running_host: None,
            active_share: None,
            active_session: None,
            latest_peer_modes: Arc::new(Mutex::new(HashMap::new())),
            last_host_bind_attempt: Instant::now(),
            synced_user_creds_to_svc: false,
        }
    }

    fn connected_info() -> ConnectedSessionInfo {
        ConnectedSessionInfo {
            host_name: "peer".to_string(),
            host_ip: "10.126.126.2".to_string(),
            host_os: PlatformOs::Windows,
            desktop_size: (1920, 1080),
            view_only: false,
            assisted: false,
            color_mode: ColorMode::BuildToLossless444,
            codec_label: "H.264 硬解 + 4:4:4".to_string(),
            rtt_ms: 5.0,
            fps: 60.0,
            mbps: 8.0,
            link_mode: LinkMode::P2pDirect,
            telemetry: NetworkTelemetry::default(),
            display_state: None,
            privacy_state: None,
            virtual_display_state: None,
            auto_exclusive_virtual_display: false,
            supports_secondary_resolution: true,
            monitors: Vec::new(),
            display_streams: HashMap::new(),
            stream_qualities: None,
            remote_cursor: ResolvedCursor::Standard(StandardCursor::Default),
            clipboard_transfer: None,
            file_transfer: None,
        }
    }

    #[tokio::test]
    async fn reopening_a_display_waits_for_the_host_to_close_the_previous_stream() -> Result<()> {
        timeout(Duration::from_secs(10), async {
            let server =
                my_remote_net::quic_transport::QuicHostServer::bind("127.0.0.1:0".parse()?)?;
            let addr = server.local_addr();
            let client = QuicViewerClient::new_pinned(server.certificate_fingerprint())?;
            let host = tokio::spawn(async move {
                let conn = server
                    .accept()
                    .await
                    .ok_or_else(|| anyhow!("listener closed"))?
                    .await?;
                for visit in 0..2 {
                    let (mut tx, mut rx) = conn.accept_bi().await?;
                    assert_eq!(read_framed_msg::<_, u32>(&mut rx).await?, 2);
                    write_framed_msg(&mut tx, &Ok::<_, String>((320u32, 180u32))).await?;
                    assert!(rx.read(&mut [0u8; 1]).await?.is_none());
                    if visit == 0 {
                        // Emulate a host that releases the display only just before sending FIN.
                        assert!(timeout(Duration::from_millis(75), conn.accept_bi())
                            .await
                            .is_err());
                    }
                    tx.finish()?;
                }
                Ok::<_, anyhow::Error>(())
            });
            let conn = client.connect(addr).await?;
            let mut info = connected_info();
            info.monitors.push(RemoteMonitor {
                id: 2,
                width: 320,
                height: 180,
            });
            let state = dummy_runtime().state;
            state.lock().unwrap().session_status = SessionStatus::Connected(info);
            let (requests, request_rx) = mpsc::unbounded_channel();
            let (events, mut events_rx) = mpsc::unbounded_channel();
            let notify = Arc::new(move |event| {
                let _ = events.send(event);
            });
            let driver = tokio::spawn(drive_display_windows(
                conn,
                request_rx,
                state.clone(),
                notify,
            ));
            for ticket in [1, 2] {
                requests.send((2, Some(ticket)))?;
                while events_rx.recv().await.is_some() {
                    let snapshot = state.lock().unwrap();
                    let SessionStatus::Connected(info) = &snapshot.session_status else {
                        panic!("session ended while switching displays");
                    };
                    if let Some(stream) = info
                        .display_streams
                        .get(&2)
                        .filter(|s| s.request_id == ticket)
                    {
                        assert!(stream.frames.is_ok());
                        break;
                    }
                }
                requests.send((2, None))?;
            }
            host.await??;
            drop(requests);
            driver.await?;
            Ok(())
        })
        .await?
    }

    #[tokio::test]
    async fn finished_or_non_connected_session_never_blocks_update() {
        let mut rt = dummy_runtime();

        // 1. 模拟历史远控任务因对端断开/拨号超时/密码提示已自然结束
        let (cancel_tx, _cancel_rx) = watch::channel(false);
        let (ctrl_tx, _ctrl_rx) = mpsc::channel(4);
        let finished_task = tokio::spawn(async {});
        tokio::task::yield_now().await;
        assert!(finished_task.is_finished());

        rt.active_session = Some(ActiveSessionTask {
            cancel_tx,
            ctrl_tx,
            display_tx: mpsc::unbounded_channel().0,
            task: finished_task,
        });
        assert!(!rt.has_live_connected_session());
        assert!(rt.active_session.is_none());

        // 2. 即使后台拨号任务仍在运行，只要尚未进入 Connected 状态也不应误报“正在远控”
        let (cancel_tx2, mut cancel_rx2) = watch::channel(false);
        let (ctrl_tx2, _ctrl_rx2) = mpsc::channel(4);
        let pending_task = tokio::spawn(async move {
            let _ = cancel_rx2.changed().await;
        });
        rt.active_session = Some(ActiveSessionTask {
            cancel_tx: cancel_tx2,
            ctrl_tx: ctrl_tx2,
            display_tx: mpsc::unbounded_channel().0,
            task: pending_task,
        });
        rt.state.lock().unwrap().session_status = SessionStatus::Connecting {
            target_name: "peer".to_string(),
            target_ip: "10.126.126.2".to_string(),
            assisted: false,
            stage: "dialing".to_string(),
        };
        assert!(!rt.has_live_connected_session());

        // 3. 真正处于 Connected 且任务存活时，正确拦截提醒先断开
        rt.state.lock().unwrap().session_status = SessionStatus::Connected(connected_info());
        assert!(rt.has_live_connected_session());

        rt.cancel_or_disconnect_session().await;
        assert!(!rt.has_live_connected_session());
    }
}
