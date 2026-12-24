//! 统一后台引擎子系统 (`engine/`)
//!
//! 职责拆分：
//! - `mod.rs`：公共类型（`SessionId`、`SessionHandles`、`EngineHandle`、`EngineCommand`、`EngineUiSnapshot`、`PendingConnectStatus`、`ViewerAudioUiState`）；
//! - `runtime.rs`：`EngineRuntime` 非阻塞主事件循环、多设备并发会话调度与 `TaskTracker` 后台任务生命周期监管；
//! - `host_svc.rs`：系统服务状态轮询、外部网卡检测与本地被控服务端生命周期（含本机主动踢出远控）；
//! - `viewer_session.rs`：QUIC Happy-Eyeballs 竞速拨号、抢占接管、多副屏、远程双向音频与硬件解码管线；
//! - `audio_client.rs`：主控端双向远程音频流（扬声器播放 + 本地麦克风采集上行）；
//! - `peer_store.rs`：权威配置补丁 (`WebConfigDraft`)、设备偏好记忆与离线/在线节点合并；
//! - `preview.rs`：壁纸预览拉取与独立主机断开控制通道；
//! - `updater_svc.rs`：受 `TaskTracker` 监管的自动更新检查与原子热替换编排。

mod audio_client;
mod host_svc;
mod linux_unlock;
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
use my_remote_media::audio::{
    enumerate_capture_devices, enumerate_playback_devices, probe_host_audio_capabilities,
};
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

pub use preview::{DesktopPreviewUpdate, PreviewHub};
#[cfg(test)]
pub(crate) use viewer_session::{compute_packet_loss_pct, smooth_jitter_ms};

/// 单条远控会话唯一标识（支持同时连接多台不同主机）
pub type SessionId = u64;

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
    VideoFrame {
        session_id: SessionId,
        display_id: Option<u32>,
    },
    WebIpc,
    FileTransferUpdated,
    OpenFileTransfer(SessionId),
    FocusSessionWindow(SessionId),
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
    pub fn channel(
        move_capacity: usize,
    ) -> (
        Self,
        mpsc::Receiver<InputEvent>,
        mpsc::UnboundedReceiver<InputEvent>,
    ) {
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

    #[cfg(test)]
    #[inline]
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    #[inline]
    pub fn can_send_input(&self) -> bool {
        self.connected.load(Ordering::Acquire) && !self.view_only.load(Ordering::Acquire)
    }
}

/// 单条远控会话的高频热路径句柄集（每台已连主机独立持有，零跨会话争用）
pub struct SessionHandles {
    pub frames: Arc<Mutex<FrameBufferState>>,
    pub input_tx: Arc<RwLock<Option<InputSender>>>,
    pub input_gate: Arc<InputGateState>,
    pub clipboard_sync: Arc<Mutex<Option<Arc<crate::clipboard::ClipboardSyncHandle>>>>,
}

impl SessionHandles {
    pub fn new() -> Self {
        Self {
            frames: Arc::new(Mutex::new(FrameBufferState::default())),
            input_tx: Arc::new(RwLock::new(None)),
            input_gate: Arc::new(InputGateState::new()),
            clipboard_sync: Arc::new(Mutex::new(None)),
        }
    }

    #[inline]
    pub fn can_send_input(&self) -> bool {
        self.input_gate.can_send_input()
    }

    pub fn send_input(&self, ev: InputEvent) {
        if let Some(tx) = read_unpoisoned(&self.input_tx).as_ref() {
            tx.send(ev);
        }
    }

    pub fn sync_clipboard_now(&self) {
        if let Some(cb) = lock_unpoisoned(&self.clipboard_sync).as_ref() {
            cb.trigger_immediate_sync();
        }
    }
}

impl Default for SessionHandles {
    fn default() -> Self {
        Self::new()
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

/// 主控端本地音频会话状态（与被控端 `RemoteAudioState` 配合呈现 UU 风格远程音频面板）
#[derive(Debug, Clone)]
pub struct ViewerAudioUiState {
    pub local_speaker_muted: bool,
    pub speaker_volume: u8,
    pub output_device_id: Option<String>,
    pub mic_enabled: bool,
    pub mic_muted: bool,
    pub mic_gain: u8,
    pub input_device_id: Option<String>,
    pub speaker_level: f32,
    pub mic_level: f32,
}

impl Default for ViewerAudioUiState {
    fn default() -> Self {
        Self {
            local_speaker_muted: false,
            speaker_volume: 100,
            output_device_id: None,
            mic_enabled: false,
            mic_muted: false,
            mic_gain: 100,
            input_device_id: None,
            speaker_level: 0.0,
            mic_level: 0.0,
        }
    }
}

/// 结构化建连阶段枚举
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
    pub session_id: SessionId,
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
    pub audio_state: Option<RemoteAudioState>,
    pub local_audio: ViewerAudioUiState,
    pub supports_audio: bool,
    pub auto_exclusive_virtual_display: bool,
    pub supports_secondary_resolution: bool,
    pub monitors: Vec<RemoteMonitor>,
    pub display_streams: HashMap<u32, RemoteDisplayStream>,
    pub stream_qualities: Option<HashMap<u32, StreamQuality>>,
    pub remote_cursor: ResolvedCursor,
    pub clipboard_transfer: Option<crate::clipboard::ClipboardTransferProgress>,
    pub file_transfer: Option<crate::file_transfer::Client>,
}

/// 正在拨号 / 待验证 / 冲突抢占的前置连接状态（独立于已连会话列表，允许已连多台主机的同时继续连下一台）
#[derive(Debug, Clone)]
pub enum PendingConnectStatus {
    Connecting {
        session_id: SessionId,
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
        force_takeover: bool,
        error: Option<String>,
    },
    CertChanged {
        target_name: String,
        target_ip: String,
        view_only: bool,
    },
    /// 目标主机当前已被另一台设备远控，供用户选择「断开并接管」或「仅断开对方」
    HostBusy {
        target_name: String,
        target_ip: String,
        view_only: bool,
        occupied_by: String,
        access_password: Option<String>,
    },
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
    pub virtual_mic_ready: bool,
    pub virtual_mic_device_name: Option<String>,
    pub virtual_mic_busy: bool,
    pub local_audio_outputs: Vec<AudioDeviceInfo>,
    pub local_audio_inputs: Vec<AudioDeviceInfo>,
    pub mesh_status: MeshStatus,
    pub host_status: HostServiceStatus,
    pub share_status: ShareStatus,
    pub mobile: crate::mobile_remote::MobileSnapshot,
    pub peers: Vec<PeerCardModel>,
    /// 所有同时连接中的远控会话（每台主机对应独立原生远控窗口）
    pub sessions: Vec<ConnectedSessionInfo>,
    /// 当前正在发起的连接/验证/接管确认状态
    pub pending_connect: Option<PendingConnectStatus>,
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
        let host_audio = probe_host_audio_capabilities();
        let local_audio_outputs = enumerate_playback_devices();
        let local_audio_inputs = enumerate_capture_devices();
        Self {
            config,
            is_elevated: is_process_elevated(),
            has_embedded_easytier: cfg!(feature = "embedded-easytier"),
            win_service_state: service::query_service_state(),
            autostart_enabled: crate::autostart::is_enabled(),
            vdd_status: win_vdd::query_driver_status(),
            vdd_busy: false,
            virtual_mic_ready: host_audio.virtual_mic_ready,
            virtual_mic_device_name: host_audio.virtual_mic_device_name,
            virtual_mic_busy: false,
            local_audio_outputs,
            local_audio_inputs,
            mesh_status: MeshStatus::Stopped,
            host_status: HostServiceStatus::Off,
            share_status: ShareStatus::Idle,
            mobile: Default::default(),
            peers,
            sessions: Vec::new(),
            pending_connect: None,
            toast: None,
            last_doctor_summary: None,
            update_status: UpdateStatus::Idle,
            exit_for_update: false,
        }
    }

    pub fn session(&self, id: SessionId) -> Option<&ConnectedSessionInfo> {
        self.sessions.iter().find(|s| s.session_id == id)
    }

    pub fn session_mut(&mut self, id: SessionId) -> Option<&mut ConnectedSessionInfo> {
        self.sessions.iter_mut().find(|s| s.session_id == id)
    }

    pub fn session_by_ip(&self, ip: &str) -> Option<&ConnectedSessionInfo> {
        self.sessions
            .iter()
            .find(|s| !s.assisted && s.host_ip == ip)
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
        force_takeover: bool,
    },
    /// 仅断开占用目标主机的另一台主控端（不发起自身远控）
    DisconnectRemoteController {
        target_name: String,
        target_ip: String,
        access_password: Option<String>,
    },
    /// 在本机（被控端）主动断开当前正在控制本机的远端设备
    DisconnectLocalIncoming,
    StartAssistance,
    StartLanPairing,
    StartMobilePairing,
    ApproveMobile,
    CancelMobile,
    RevokeMobile { id: String },
    StartLanExtendedDisplay,
    AllowAssistance,
    StopAssistance,
    ConnectAssistance(String),
    SetViewOnly {
        session_id: SessionId,
        view_only: bool,
    },
    SetColorMode {
        session_id: SessionId,
        mode: ColorMode,
    },
    SetStreamQuality {
        session_id: SessionId,
        display_id: u32,
        bitrate_mbps: Option<u8>,
        max_fps: Option<u8>,
    },
    SetRemoteDisplayOpen {
        session_id: SessionId,
        display_id: u32,
        request_id: Option<u64>,
    },
    SetRemoteDisplayConfig {
        session_id: SessionId,
        width: Option<u32>,
        height: Option<u32>,
        scale_percent: Option<u32>,
        restore_on_disconnect: Option<bool>,
        drag_wireframe: Option<bool>,
    },
    RestoreRemoteDisplay(SessionId),
    VirtualDisplayCommand {
        session_id: SessionId,
        action: VirtualDisplayAction,
    },
    SetAutoExclusiveVirtualDisplay {
        session_id: SessionId,
        enabled: bool,
        width: Option<u32>,
        height: Option<u32>,
    },
    SetSecondaryDisplayResolution {
        session_id: SessionId,
        display_id: u32,
        width: u32,
        height: u32,
    },
    SendSecureAttentionSequence(SessionId),
    SetRemotePrivacyConfig {
        session_id: SessionId,
        privacy_curtain: Option<bool>,
        auto_lock_on_disconnect: Option<bool>,
    },
    SetSessionAudio {
        session_id: SessionId,
        remote_speaker_enabled: Option<bool>,
        mute_host_speaker: Option<bool>,
        local_speaker_muted: Option<bool>,
        speaker_volume: Option<u8>,
        local_output_device_id: Option<Option<String>>,
        mic_enabled: Option<bool>,
        mic_muted: Option<bool>,
        mic_gain: Option<u8>,
        local_input_device_id: Option<Option<String>>,
        host_mic_device_id: Option<Option<String>>,
    },
    InstallHostVirtualMic(SessionId),
    InstallLocalVirtualMic,
    RefreshLocalAudioDevices,
    RememberSessionUiPrefs {
        host_ip: String,
        scale_mode: Option<ScaleMode>,
        capture_hotkeys: Option<bool>,
    },
    LockAndDisconnectRemote(SessionId),
    /// [内部] 带会话代际号的条件断开（防 320ms 锁屏宽限计时器误杀新建立的会话）
    CancelSessionIfMatch(SessionId),
    DisconnectSession(SessionId),
    DisconnectAllSessions,
    CancelPendingConnect,
    InstallWindowsService,
    UninstallWindowsService,
    SetAutostart(bool),
    InstallVirtualDisplayDriver,
    UninstallVirtualDisplayDriver,
    CheckForUpdates { manual: bool },
    InstallAvailableUpdate,
    DismissPasswordPrompt,
    DismissHostBusy,
    TrustPeerAndReconnect {
        target_name: String,
        target_ip: String,
        view_only: bool,
    },
    DismissCertChanged,
    DismissToast,
    RemoveSavedPeer(String),
    RenamePeer(String, String),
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
    pub session_handles: Arc<RwLock<HashMap<SessionId, Arc<SessionHandles>>>>,
    focused_session: Arc<RwLock<Option<(SessionId, Arc<SessionHandles>)>>>,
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

    pub fn handles_for(&self, session_id: SessionId) -> Option<Arc<SessionHandles>> {
        read_unpoisoned(&self.session_handles)
            .get(&session_id)
            .cloned()
    }

    /// 切换当前聚焦的远控会话（供 Windows 低级键盘钩子精准路由热键，同时避免多会话剪贴板相互回声）
    pub fn set_focused_session(&self, session_id: Option<SessionId>) {
        let next = session_id.and_then(|id| self.handles_for(id).map(|h| (id, h)));
        *write_unpoisoned(&self.focused_session) = next;
    }

    /// 零锁、零快照克隆判定指定会话是否可写入键鼠输入
    #[inline]
    pub fn can_send_input_for(&self, session_id: SessionId) -> bool {
        read_unpoisoned(&self.session_handles)
            .get(&session_id)
            .is_some_and(|h| h.can_send_input())
    }

    pub fn send_input(&self, session_id: SessionId, ev: InputEvent) {
        if let Some(h) = read_unpoisoned(&self.session_handles).get(&session_id) {
            h.send_input(ev);
        }
    }

    /// 构造专供 Windows 低级键盘钩子热路径使用的无阻塞转发闭包（仅 `try_read` 绝不阻塞回调线程）
    pub fn focused_input_callback(&self) -> Arc<dyn Fn(InputEvent) + Send + Sync> {
        let slot = self.focused_session.clone();
        Arc::new(move |ev| {
            if let Ok(guard) = slot.try_read() {
                if let Some((_, h)) = guard.as_ref() {
                    if let Ok(tx_guard) = h.input_tx.try_read() {
                        if let Some(tx) = tx_guard.as_ref() {
                            tx.send(ev);
                        }
                    }
                }
            }
        })
    }

    pub fn sync_clipboard_for(&self, session_id: SessionId) {
        if let Some(h) = read_unpoisoned(&self.session_handles).get(&session_id) {
            h.sync_clipboard_now();
        }
    }

    /// 发送 `Shutdown` 并限时等待后台引擎完成全部会话/被控端优雅收尾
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
        let mut map = HashMap::new();
        for info in &snap.sessions {
            let h = Arc::new(SessionHandles::new());
            h.input_gate.set_connected(info.view_only);
            map.insert(info.session_id, h);
        }
        let first_focus = snap
            .sessions
            .first()
            .and_then(|s| map.get(&s.session_id).map(|h| (s.session_id, Arc::clone(h))));
        Self {
            cmd_tx,
            state: Arc::new(Mutex::new(snap)),
            session_handles: Arc::new(RwLock::new(map)),
            focused_session: Arc::new(RwLock::new(first_focus)),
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
    let session_handles: Arc<RwLock<HashMap<SessionId, Arc<SessionHandles>>>> =
        Arc::new(RwLock::new(HashMap::new()));
    let focused_session: Arc<RwLock<Option<(SessionId, Arc<SessionHandles>)>>> =
        Arc::new(RwLock::new(None));
    let shutdown_done = Arc::new((Mutex::new(false), Condvar::new()));
    let previews = Arc::new(PreviewHub::default());
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();

    let handle = EngineHandle {
        cmd_tx: cmd_tx.clone(),
        state: state.clone(),
        session_handles: session_handles.clone(),
        focused_session: focused_session.clone(),
        previews: previews.clone(),
        shutdown_done: shutdown_done.clone(),
    };

    rt.spawn(runtime::engine_loop(
        config,
        cmd_rx,
        cmd_tx,
        state,
        session_handles,
        focused_session,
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
