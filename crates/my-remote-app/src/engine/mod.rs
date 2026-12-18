//! 统一后台引擎子系统 (`engine/`)
//!
//! 职责拆分：
//! - `mod.rs`：公共类型（`EngineHandle`、`EngineCommand`、`EngineUiSnapshot`、`InputSender`、`InputGateState`、`ConnectStage`）与无毒锁工具；
//! - `runtime.rs`：`EngineRuntime` 非阻塞主事件循环与 `TaskTracker` 后台任务生命周期监管；
//! - `host_svc.rs`：系统服务状态轮询（卸载至 `spawn_blocking`）、外部网卡检测与本地被控服务端生命周期；
//! - `viewer_session.rs`：QUIC Happy-Eyeballs 竞速拨号、受监管控制流、高可靠输入流、多副屏与硬件解码管线；
//! - `peer_store.rs`：权威配置补丁 (`WebConfigDraft`)、设备偏好记忆与离线/在线节点合并；
//! - `updater_svc.rs`：受 `TaskTracker` 监管的自动更新检查与原子热替换编排。

mod host_svc;
mod peer_store;
mod preview;
mod runtime;
mod updater_svc;
mod viewer_session;

use crate::assistance::ShareStatus;
use crate::config::{AppConfig, ScaleMode};
use crate::gui::ipc::WebConfigDraft;
use crate::service::{self, WindowsServiceState};
use crate::updater::UpdateStatus;
use my_remote_media::cursor_capture::ResolvedCursor;
use my_remote_media::tile_codec::Tile444Decoder;
use my_remote_media::video_codec::Nv12Frame;
use my_remote_media::win_vdd::{self, VirtualDisplayDriverStatus};
use my_remote_net::nic_filter::enumerate_nics;
use my_remote_proto::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{
    Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
};
use std::time::Duration;
use tokio::sync::mpsc;

#[cfg(test)]
pub(crate) use viewer_session::{compute_packet_loss_pct, smooth_jitter_ms};
pub use preview::{DesktopPreviewUpdate, PreviewHub};

#[inline]
pub(crate) fn lock_unpoisoned<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[inline]
pub(crate) fn read_unpoisoned<T>(rw: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    rw.read().unwrap_or_else(|e| e.into_inner())
}

#[inline]
pub(crate) fn write_unpoisoned<T>(rw: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    rw.write().unwrap_or_else(|e| e.into_inner())
}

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
    /// 桌面缩略图预览结果已入发件箱，待 GUI 线程推送给 Hub WebView
    DesktopPreview,
}

/// 高可靠双车道输入发送器：
/// - 高频绝对光标移动走有界通道（允许丢弃中间陈旧坐标，绝不阻塞 UI / 低级键盘钩子线程）；
/// - 键盘按下/抬起、鼠标点击/释放、滚轮与 `ReleaseAll` 走无界可靠通道，**永不静默丢包卡键**。
#[derive(Debug, Clone)]
pub struct InputSender {
    move_tx: mpsc::Sender<InputEvent>,
    reliable_tx: mpsc::UnboundedSender<InputEvent>,
}

impl InputSender {
    pub fn channel(move_capacity: usize) -> (Self, mpsc::Receiver<InputEvent>, mpsc::UnboundedReceiver<InputEvent>) {
        let (move_tx, move_rx) = mpsc::channel(move_capacity);
        let (reliable_tx, reliable_rx) = mpsc::unbounded_channel();
        (
            Self {
                move_tx,
                reliable_tx,
            },
            move_rx,
            reliable_rx,
        )
    }

    pub fn send(&self, ev: InputEvent) {
        if ev.is_absolute_move() {
            let _ = self.move_tx.try_send(ev);
        } else {
            let _ = self.reliable_tx.send(ev);
        }
    }
}

/// 无锁原子输入门控快照（供 500–1000Hz `CursorMoved` / 键鼠事件热路径零锁、零快照克隆读取）
#[derive(Debug, Default)]
pub struct InputGateState {
    connected: AtomicBool,
    view_only: AtomicBool,
}

impl InputGateState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_disconnected(&self) {
        self.connected.store(false, Ordering::Release);
        self.view_only.store(false, Ordering::Release);
    }

    pub fn set_connected(&self, view_only: bool) {
        self.view_only.store(view_only, Ordering::Release);
        self.connected.store(true, Ordering::Release);
    }

    pub fn set_view_only(&self, view_only: bool) {
        self.view_only.store(view_only, Ordering::Release);
    }

    #[inline]
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    #[inline]
    pub fn can_send_input(&self) -> bool {
        self.connected.load(Ordering::Acquire) && !self.view_only.load(Ordering::Acquire)
    }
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
    pub jitter_ms: f64,
    pub loss_rate_pct: f64,
    pub decode_ms: f64,
    pub rx_total_mbps: f64,
    pub tx_kbps: f64,
    pub total_rx_bytes: u64,
    pub total_tx_bytes: u64,
    pub cwnd_kb: u32,
    pub mtu: u16,
    pub congestion_delta: u64,
    pub session_secs: u64,
    pub host_loss_reported: bool,
}

/// 结构化建连阶段枚举（彻底消除 `gui/ipc.rs` 对中文提示文案做子串猜测）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectStage {
    #[default]
    PreparingMesh,
    WaitingServiceIp,
    PunchingP2p,
    DirectHandshake,
    NegotiatingSession,
    AssistanceWaiting,
    AssistanceConnecting,
}

impl ConnectStage {
    /// 映射到前端三段式建连进度条索引（0 = 组网/匹配，1 = P2P 打洞/通道建连，2 = 握手与画面协商）
    pub fn pipeline_step(self) -> u8 {
        match self {
            Self::PreparingMesh | Self::WaitingServiceIp | Self::AssistanceWaiting => 0,
            Self::PunchingP2p | Self::AssistanceConnecting => 1,
            Self::DirectHandshake | Self::NegotiatingSession => 2,
        }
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
    pub telemetry: NetworkTelemetry,
    pub display_state: Option<RemoteDisplayState>,
    pub privacy_state: Option<RemotePrivacyState>,
    pub virtual_display_state: Option<RemoteVirtualDisplayState>,
    pub auto_exclusive_virtual_display: bool,
    pub supports_secondary_resolution: bool,
    pub monitors: Vec<RemoteMonitor>,
    pub display_streams: HashMap<u32, RemoteDisplayStream>,
    pub stream_qualities: Option<HashMap<u32, StreamQuality>>,
    pub remote_cursor: ResolvedCursor,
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
        stage_kind: ConnectStage,
        assisted: bool,
    },
    NeedPassword {
        target_name: String,
        target_ip: String,
        view_only: bool,
        error: Option<String>,
    },
    CertChanged {
        target_name: String,
        target_ip: String,
        view_only: bool,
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
    pub mobile: crate::mobile_remote::MobileSnapshot,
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
            win_service_state: service::query_service_state(),
            autostart_enabled: crate::autostart::is_enabled(),
            vdd_status: win_vdd::query_driver_status(),
            vdd_busy: false,
            mesh_status: MeshStatus::Stopped,
            host_status: HostServiceStatus::Off,
            share_status: ShareStatus::Idle,
            mobile: Default::default(),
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
    /// 引擎侧权威应用设置页草稿（在 `EngineRuntime` 内部原子合并，彻底杜绝前端 RMW 覆盖 `saved_peers`）
    ApplyConfigDraft {
        draft: WebConfigDraft,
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
    StartMobilePairing,
    ApproveMobile,
    CancelMobile,
    RevokeMobile { id: String },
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
    SetRemoteDisplayConfig {
        width: Option<u32>,
        height: Option<u32>,
        scale_percent: Option<u32>,
        restore_on_disconnect: Option<bool>,
        drag_wireframe: Option<bool>,
    },
    RestoreRemoteDisplay,
    VirtualDisplayCommand(VirtualDisplayAction),
    SetAutoExclusiveVirtualDisplay {
        enabled: bool,
        width: Option<u32>,
        height: Option<u32>,
    },
    SetSecondaryDisplayResolution {
        display_id: u32,
        width: u32,
        height: u32,
    },
    SendSecureAttentionSequence,
    SetRemotePrivacyConfig {
        privacy_curtain: Option<bool>,
        auto_lock_on_disconnect: Option<bool>,
    },
    RememberSessionUiPrefs {
        host_ip: String,
        scale_mode: Option<ScaleMode>,
        capture_hotkeys: Option<bool>,
    },
    LockAndDisconnectRemote,
    /// [内部] 带会话代际号的条件断开（防 320ms 锁屏宽限计时器误杀新建立的会话）
    CancelSessionIfMatch(u64),
    InstallWindowsService,
    UninstallWindowsService,
    SetAutostart(bool),
    InstallVirtualDisplayDriver,
    UninstallVirtualDisplayDriver,
    CheckForUpdates { manual: bool },
    InstallAvailableUpdate,
    CancelOrDisconnect,
    DismissPasswordPrompt,
    TrustPeerAndReconnect {
        target_name: String,
        target_ip: String,
        view_only: bool,
    },
    DismissCertChanged,
    DismissToast,
    RemoveSavedPeer(String),
    /// 拉取指定在线设备的桌面缩略图预览（同一 IP 在途期间自动去重）
    RequestDesktopPreview { target_ip: String },
    /// [内部] 私人网络首次通过 CA 校验后持久钉扎目标设备的 TLS 身份证书指纹
    PinMeshPeerFingerprint {
        virtual_ipv4: String,
        fingerprint: String,
    },
    /// [内部] 后台系统服务安装/卸载完成后回写状态并触发一次重同步
    ServiceOpFinished {
        installed_ok: Option<bool>,
        toast: (String, bool),
    },
    Shutdown,
}

/// 前端 GUI 持有的引擎控制句柄
pub struct EngineHandle {
    pub cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    pub state: Arc<Mutex<EngineUiSnapshot>>,
    pub frames: Arc<Mutex<FrameBufferState>>,
    pub input_tx: Arc<RwLock<Option<InputSender>>>,
    pub input_gate: Arc<InputGateState>,
    pub clipboard_sync: Arc<Mutex<Option<Arc<crate::clipboard::ClipboardSyncHandle>>>>,
    pub previews: Arc<PreviewHub>,
    shutdown_done: Arc<(Mutex<bool>, Condvar)>,
}

impl EngineHandle {
    pub fn send(&self, cmd: EngineCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn snapshot(&self) -> EngineUiSnapshot {
        lock_unpoisoned(&self.state).clone()
    }

    /// 零锁、零克隆判定当前是否处于可写入键鼠输入的已连会话状态（专供 500–1000Hz `CursorMoved` 热路径）
    #[inline]
    pub fn can_send_input_fast(&self) -> bool {
        self.input_gate.can_send_input()
    }

    /// 零锁判定当前是否已建立远控连接
    #[inline]
    pub fn is_connected_fast(&self) -> bool {
        self.input_gate.is_connected()
    }

    pub fn send_input(&self, ev: InputEvent) {
        let guard = read_unpoisoned(&self.input_tx);
        if let Some(tx) = guard.as_ref() {
            tx.send(ev);
        }
    }

    pub fn sync_clipboard_now(&self) {
        let guard = lock_unpoisoned(&self.clipboard_sync);
        if let Some(cb) = guard.as_ref() {
            cb.trigger_immediate_sync();
        }
    }

    /// 发送 `Shutdown` 并限时等待后台引擎完成会话/被控端优雅收尾（防止 `main()` 直接丢弃 Tokio Runtime 造成硬切）
    pub fn shutdown_and_wait(&self, max_wait: Duration) {
        let _ = self.cmd_tx.send(EngineCommand::Shutdown);
        let (lock, cvar) = &*self.shutdown_done;
        let mut done = lock_unpoisoned(lock);
        let deadline = std::time::Instant::now() + max_wait;
        while !*done {
            let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
                break;
            };
            let (guard, res) = cvar
                .wait_timeout(done, rem)
                .unwrap_or_else(|e| e.into_inner());
            done = guard;
            if res.timed_out() {
                break;
            }
        }
    }

    #[cfg(test)]
    pub fn for_test(snap: EngineUiSnapshot) -> Self {
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        let gate = Arc::new(InputGateState::new());
        if let SessionStatus::Connected(info) = &snap.session_status {
            gate.set_connected(info.view_only);
        }
        Self {
            cmd_tx,
            state: Arc::new(Mutex::new(snap)),
            frames: Arc::new(Mutex::new(FrameBufferState::default())),
            input_tx: Arc::new(RwLock::new(None)),
            input_gate: gate,
            clipboard_sync: Arc::new(Mutex::new(None)),
            previews: Arc::new(PreviewHub::default()),
            shutdown_done: Arc::new((Mutex::new(true), Condvar::new())),
        }
    }
}

/// 在已有的 Tokio Runtime 中启动统一后台引擎并返回前端句柄
pub fn spawn_engine(
    rt: &tokio::runtime::Handle,
    wake_fn: Arc<dyn Fn(GuiWake) + Send + Sync>,
) -> EngineHandle {
    let config = AppConfig::load();
    let state = Arc::new(Mutex::new(EngineUiSnapshot::new(config.clone())));
    let frames = Arc::new(Mutex::new(FrameBufferState::default()));
    let input_tx: Arc<RwLock<Option<InputSender>>> = Arc::new(RwLock::new(None));
    let input_gate = Arc::new(InputGateState::new());
    let clipboard_sync: Arc<Mutex<Option<Arc<crate::clipboard::ClipboardSyncHandle>>>> =
        Arc::new(Mutex::new(None));
    let shutdown_done = Arc::new((Mutex::new(false), Condvar::new()));
    let previews = Arc::new(PreviewHub::default());
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();

    let handle = EngineHandle {
        cmd_tx: cmd_tx.clone(),
        state: state.clone(),
        frames: frames.clone(),
        input_tx: input_tx.clone(),
        input_gate: input_gate.clone(),
        clipboard_sync: clipboard_sync.clone(),
        previews: previews.clone(),
        shutdown_done: shutdown_done.clone(),
    };

    rt.spawn(runtime::engine_loop(
        config,
        cmd_rx,
        cmd_tx,
        state,
        frames,
        input_tx,
        input_gate,
        clipboard_sync,
        previews,
        shutdown_done,
        wake_fn,
    ));

    handle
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
