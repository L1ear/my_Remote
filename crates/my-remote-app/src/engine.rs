//! 统一后台引擎：集成 EasyTier 组网、自动被控桌面服务、同网免密/短密码鉴权与一键按需串流

use crate::config::{
    derive_mesh_auth_token, guess_os_from_hostname, local_hostname, AppConfig, ServiceLiveStatus,
    WorkerLiveStatus, NEED_PASSWORD_MARKER,
};
use crate::desktop::{
    run_host_server, HostAuthPolicy, HostStatusEvent, WRONG_PASSWORD_MARKER,
};
use crate::updater::{self, UpdateStatus};
use crate::win_service::{self, WindowsServiceState};
use anyhow::{anyhow, ensure, Result};
use my_remote_media::cursor_capture::{RemoteCursorCache, ResolvedCursor};
use my_remote_media::tile_codec::{
    decode_batch_packet_with_cache, decode_packet_tiles_parallel, Tile444Cache, Tile444Decoder,
};
use my_remote_media::video_codec::{create_video_decoder, Nv12Frame, VideoDecoder};
#[cfg(feature = "embedded-easytier")]
use my_remote_net::bootstrap_pool::BootstrapNodeStatus;
#[cfg(feature = "embedded-easytier")]
use my_remote_net::mesh::{render_hardened_easytier_toml, MeshLaunchOptions, MeshRuntimeSnapshot};
use my_remote_net::nic_filter::enumerate_nics;
use my_remote_net::quic_transport::{QuicConnection, QuicViewerClient};
use my_remote_net::run_network_doctor;
use my_remote_proto::*;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;

#[cfg(feature = "embedded-easytier")]
use my_remote_net::mesh::embedded::EmbeddedEasyTierMesh;

/// 发送给 winit 主事件循环的轻量唤醒事件
#[derive(Debug, Clone, Copy)]
pub enum GuiWake {
    StateChanged,
    VideoFrame,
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
    pub period_bytes: u64,
    pub period_frames: u64,
    pub total_frames: u64,
    pub generation: u64,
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

    pub fn is_active(&self) -> bool {
        matches!(
            self,
            MeshStatus::ExternalActive { .. } | MeshStatus::Running { .. }
        )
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
pub struct ConnectedSessionInfo {
    pub host_name: String,
    pub host_ip: String,
    pub host_os: PlatformOs,
    pub desktop_size: (u32, u32),
    pub view_only: bool,
    pub color_mode: ColorMode,
    pub codec_label: String,
    pub rtt_ms: f64,
    pub fps: f64,
    pub mbps: f64,
    pub link_mode: LinkMode,
    /// 远端主显示器实时分辨率列表与系统 DPI 缩放状态（由被控端控制流推送）
    pub display_state: Option<RemoteDisplayState>,
    /// 远端实时鼠标光标形态（标准矢量光标 / 自定义 RGBA 位图 / 隐藏）
    pub remote_cursor: ResolvedCursor,
}

#[derive(Debug, Clone)]
pub enum SessionStatus {
    Idle,
    Connecting {
        target_name: String,
        target_ip: String,
        stage: String,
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
    pub mesh_status: MeshStatus,
    pub host_status: HostServiceStatus,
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
            mesh_status: MeshStatus::Stopped,
            host_status: HostServiceStatus::Off,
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
    SaveConfig(AppConfig),
    ToggleAlwaysOnMesh(bool),
    ToggleAllowIncoming(bool),
    StartMeshNow,
    StopMeshNow,
    RunQuickDoctor,
    ConnectPeer {
        target_name: String,
        target_ip: String,
        view_only: bool,
        access_password: Option<String>,
    },
    SetViewOnly(bool),
    SetColorMode(ColorMode),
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
    /// 发送 Windows 原生 Ctrl+Alt+Del 安全注意序列 (SAS，用于锁屏/登录页解锁)
    SendSecureAttentionSequence,
    /// 安装并启动 Windows LocalSystem 系统服务（支持锁屏解锁 / UAC 弹窗 / 开机无人值守）
    InstallWindowsService,
    /// 停止并卸载 Windows LocalSystem 系统服务（恢复绿色便携桌面模式）
    UninstallWindowsService,
    /// 从 GitHub Releases 检查是否存在新版本（manual=false 时后台静默不弹错）
    CheckForUpdates { manual: bool },
    /// 下载、验签并原子热替换安装当前检测到的新版本（含系统服务自动重启）
    InstallAvailableUpdate,
    CancelOrDisconnect,
    DismissPasswordPrompt,
    DismissToast,
    RemoveSavedPeer(String),
    Shutdown,
}

/// 前端 GUI 持有的引擎控制句柄
pub struct EngineHandle {
    pub cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    pub state: Arc<Mutex<EngineUiSnapshot>>,
    pub frames: Arc<Mutex<FrameBufferState>>,
    pub input_tx: Arc<Mutex<Option<mpsc::Sender<InputEvent>>>>,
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
        let guard = self.input_tx.lock().unwrap();
        if let Some(tx) = guard.as_ref() {
            let _ = tx.try_send(ev);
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

#[cfg(not(windows))]
pub fn is_process_elevated() -> bool {
    true
}

/// Windows 平台一键触发 UAC 以管理员身份重新启动自身
#[cfg(windows)]
pub fn relaunch_as_admin() -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::{w, PCWSTR};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let exe = std::env::current_exe()?;
    let exe_w: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let dir_w: Option<Vec<u16>> = exe
        .parent()
        .map(|p| p.as_os_str().encode_wide().chain(Some(0)).collect());

    let h = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            PCWSTR(exe_w.as_ptr()),
            PCWSTR::null(),
            dir_w
                .as_ref()
                .map(|v| PCWSTR(v.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            SW_SHOWNORMAL,
        )
    };
    ensure!(h.0 as isize > 32, "管理员提权被取消或失败 (code={:?})", h.0);
    Ok(())
}

#[cfg(not(windows))]
pub fn relaunch_as_admin() -> Result<()> {
    Ok(())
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
    task: JoinHandle<()>,
    started_temp_mesh: bool,
}

#[cfg(feature = "embedded-easytier")]
struct EmbeddedMeshSlot {
    mesh: Arc<EmbeddedEasyTierMesh>,
    lazy_p2p: bool,
    temporary_for_session: bool,
    network_key: String,
}

#[cfg(not(feature = "embedded-easytier"))]
struct EmbeddedMeshSlot {
    _unused: (),
}

/// 在已有的 Tokio Runtime 中启动统一后台引擎并返回前端句柄
pub fn spawn_engine(
    rt: &tokio::runtime::Handle,
    wake_fn: Arc<dyn Fn(GuiWake) + Send + Sync>,
) -> EngineHandle {
    let config = AppConfig::load();
    let state = Arc::new(Mutex::new(EngineUiSnapshot::new(config.clone())));
    let frames = Arc::new(Mutex::new(FrameBufferState::default()));
    let input_tx: Arc<Mutex<Option<mpsc::Sender<InputEvent>>>> = Arc::new(Mutex::new(None));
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

struct EngineRuntime {
    config: AppConfig,
    state: Arc<Mutex<EngineUiSnapshot>>,
    frames: Arc<Mutex<FrameBufferState>>,
    input_tx: Arc<Mutex<Option<mpsc::Sender<InputEvent>>>>,
    clipboard_sync: Arc<Mutex<Option<Arc<crate::clipboard::ClipboardSyncHandle>>>>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
    embedded_mesh: Option<EmbeddedMeshSlot>,
    running_host: Option<RunningHost>,
    active_session: Option<ActiveSessionTask>,
    latest_peer_modes: Arc<Mutex<HashMap<String, LinkMode>>>,
    last_host_bind_attempt: Instant,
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

    fn config_network_key(cfg: &AppConfig) -> String {
        format!(
            "{}|{}|{}|{}",
            cfg.network_name.trim(),
            cfg.network_secret.trim(),
            cfg.virtual_ipv4.trim(),
            cfg.bootstrap_peers.join(",")
        )
    }

    fn auth_fingerprint(cfg: &AppConfig) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            cfg.network_name.trim(),
            cfg.network_secret.trim(),
            cfg.require_access_password,
            cfg.access_password.trim(),
            cfg.desktop_port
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

    async fn stop_embedded_mesh(&mut self) {
        #[cfg(feature = "embedded-easytier")]
        {
            if self.embedded_mesh.take().is_some() {
                // 等待 Wintun 虚拟网卡优雅释放
                tokio::time::sleep(Duration::from_millis(350)).await;
            }
        }
        if let Some(ext_ip) = detect_external_easytier_ip() {
            self.state.lock().unwrap().mesh_status =
                MeshStatus::ExternalActive { virtual_ipv4: ext_ip };
        } else {
            self.state.lock().unwrap().mesh_status = MeshStatus::Stopped;
        }
        self.notify(GuiWake::StateChanged);
    }

    async fn ensure_mesh_started(
        &mut self,
        lazy_p2p: bool,
        temporary_for_session: bool,
    ) -> Result<()> {
        // 1. 若已有外部 EasyTier 网卡运行，直接复用（避免双 Wintun 冲突）
        #[cfg(feature = "embedded-easytier")]
        let has_own = self.embedded_mesh.is_some();
        #[cfg(not(feature = "embedded-easytier"))]
        let has_own = false;

        if !has_own {
            if let Some(ext_ip) = detect_external_easytier_ip() {
                self.state.lock().unwrap().mesh_status = MeshStatus::ExternalActive {
                    virtual_ipv4: ext_ip,
                };
                self.notify(GuiWake::StateChanged);
                return Ok(());
            }
        }

        #[cfg(not(feature = "embedded-easytier"))]
        {
            let _ = (lazy_p2p, temporary_for_session);
            return Err(anyhow!("当前构建未包含内嵌 EasyTier 引擎"));
        }

        #[cfg(feature = "embedded-easytier")]
        {
            if !self.config.has_network_credentials() {
                return Err(anyhow!("请先在「网络配置」中填写私人网络名称和密钥"));
            }

            if !is_process_elevated() {
                self.state.lock().unwrap().mesh_status = MeshStatus::NeedsAdmin;
                self.notify(GuiWake::StateChanged);
                return Err(anyhow!(
                    "启动内置虚拟组网需要管理员权限，请点击左下角「管理员重启」按钮"
                ));
            }

            let want_key = Self::config_network_key(&self.config);
            if let Some(slot) = &mut self.embedded_mesh {
                if slot.network_key == want_key && slot.lazy_p2p == lazy_p2p && slot.mesh.is_running() {
                    if !temporary_for_session {
                        slot.temporary_for_session = false;
                    }
                    return Ok(());
                }
            }

            // 需要重建组网实例
            self.stop_host().await;
            self.stop_embedded_mesh().await;

            self.state.lock().unwrap().mesh_status =
                MeshStatus::Starting("正在探测物理网卡与优选引导节点...".to_string());
            self.notify(GuiWake::StateChanged);

            let peers_cfg = if self.config.bootstrap_peers.is_empty() {
                vec!["tcp://dreamlife.indevs.in:11010".to_string()]
            } else {
                self.config.bootstrap_peers.clone()
            };

            let report = run_network_doctor(&peers_cfg).await.ok();
            let mut healthy_nodes: Vec<BootstrapNodeStatus> = report
                .as_ref()
                .map(|r| r.bootstrap_nodes.clone())
                .unwrap_or_default();

            // 兜底：若探测全部超时，依然把原始引导 URI 交给 EasyTier 尝试
            if !healthy_nodes.iter().any(|n| n.reachable) {
                healthy_nodes = peers_cfg
                    .iter()
                    .map(|uri| BootstrapNodeStatus {
                        original_uri: uri.clone(),
                        resolved_uri: Some(uri.clone()),
                        reachable: true,
                        rtt_ms: None,
                        error: None,
                    })
                    .collect();
            }

            let ipv4_opt = {
                let s = self.config.virtual_ipv4.trim();
                if s.is_empty() {
                    None
                } else if s.contains('/') {
                    Some(s.to_string())
                } else {
                    Some(format!("{s}/24"))
                }
            };

            let opts = MeshLaunchOptions {
                instance_name: "my_remote_gui".to_string(),
                network_name: self.config.network_name.trim().to_string(),
                network_secret: self.config.network_secret.trim().to_string(),
                ipv4_opt,
                p2p_only: false,
                lazy_p2p,
                private_mode: true,
                bind_physical_device: true,
                no_tun: false,
            };
            let toml = render_hardened_easytier_toml(&opts, &healthy_nodes);

            let mesh = match EmbeddedEasyTierMesh::start_from_toml(&toml) {
                Ok(m) => Arc::new(m),
                Err(e) => {
                    let msg = format!("{e:#}");
                    self.state.lock().unwrap().mesh_status = MeshStatus::Error(msg.clone());
                    self.notify(GuiWake::StateChanged);
                    return Err(anyhow!(msg));
                }
            };

            self.embedded_mesh = Some(EmbeddedMeshSlot {
                mesh,
                lazy_p2p,
                temporary_for_session,
                network_key: want_key,
            });

            self.state.lock().unwrap().mesh_status = MeshStatus::Running {
                virtual_ipv4: None,
                my_hostname: local_hostname(),
                nat_type: "探测中...".to_string(),
                public_ips: Vec::new(),
                lazy_p2p,
                temporary_for_session,
            };
            self.notify(GuiWake::StateChanged);
            Ok(())
        }
    }

    async fn reconcile_background_services(&mut self) {
        // 0. 检测 Windows LocalSystem 系统服务状态：若服务正在运行，则由服务独占 Wintun 组网与被控端口，
        //    GUI 仅负责零冲突同步展示实时状态与在线设备列表，绝不重复抢占网卡与端口！
        let svc_state = win_service::query_service_state();
        {
            let mut st = self.state.lock().unwrap();
            if st.win_service_state != svc_state {
                st.win_service_state = svc_state;
            }
        }
        if svc_state.is_active() {
            if self.running_host.is_some() {
                self.stop_host().await;
            }
            if self.embedded_mesh.is_some() {
                self.stop_embedded_mesh().await;
            }
            self.apply_windows_service_live_status();
            return;
        }

        // 1. 检测外部组网（仅在未运行内嵌实例时）
        let has_own = self.embedded_mesh.is_some();
        if !has_own {
            if let Some(ext_ip) = detect_external_easytier_ip() {
                let mut st = self.state.lock().unwrap();
                let need_update = !matches!(
                    &st.mesh_status,
                    MeshStatus::ExternalActive { virtual_ipv4 } if virtual_ipv4 == &ext_ip
                );
                if need_update {
                    st.mesh_status = MeshStatus::ExternalActive {
                        virtual_ipv4: ext_ip,
                    };
                    drop(st);
                    self.notify(GuiWake::StateChanged);
                }
            } else {
                // 没有外部组网，看配置是否要求后台启动内嵌组网
                let should_bg_mesh = self.config.has_network_credentials()
                    && (self.config.always_on_mesh || self.config.allow_incoming);
                if should_bg_mesh {
                    let lazy_p2p = !self.config.always_on_mesh;
                    let cur_status = self.state.lock().unwrap().mesh_status.clone();
                    if matches!(cur_status, MeshStatus::Stopped) {
                        if let Err(e) = self.ensure_mesh_started(lazy_p2p, false).await {
                            tracing::debug!("自动拉起后台组网暂未就绪: {e:#}");
                        }
                    }
                } else {
                    let mut st = self.state.lock().unwrap();
                    if matches!(st.mesh_status, MeshStatus::ExternalActive { .. }) {
                        st.mesh_status = MeshStatus::Stopped;
                        drop(st);
                        self.notify(GuiWake::StateChanged);
                    }
                }
            }
        }

        // 2. 若正在运行内嵌 EasyTier，刷新实时快照与在线设备列表
        #[cfg(feature = "embedded-easytier")]
        if let Some(slot) = &self.embedded_mesh {
            let mesh = slot.mesh.clone();
            let lazy_p2p = slot.lazy_p2p;
            let temporary_for_session = slot.temporary_for_session;
            if let Ok(snap) = mesh.snapshot().await {
                self.apply_mesh_snapshot(snap, lazy_p2p, temporary_for_session);
            }
        }

        // 3. 协调集成被控服务 (desktop-host)
        self.reconcile_host_service().await;
    }

    fn is_connecting(&self) -> bool {
        matches!(
            self.state.lock().unwrap().session_status,
            SessionStatus::Connecting { .. }
        )
    }

    /// 连接建立期间以 200ms 轻量刷新对端链路模式，确保 P2P 打洞成功瞬间触发 QUIC 快速竞速重探
    async fn refresh_peer_modes_fast(&mut self) {
        if win_service::query_service_state().is_active() {
            self.apply_windows_service_live_status();
            return;
        }
        #[cfg(feature = "embedded-easytier")]
        if let Some(slot) = &self.embedded_mesh {
            let mesh = slot.mesh.clone();
            let lazy_p2p = slot.lazy_p2p;
            let temporary_for_session = slot.temporary_for_session;
            if let Ok(snap) = mesh.snapshot().await {
                self.apply_mesh_snapshot(snap, lazy_p2p, temporary_for_session);
            }
        }
    }

    fn apply_windows_service_live_status(&mut self) {
        let live = ServiceLiveStatus::load_fresh(12);
        let worker = WorkerLiveStatus::load_fresh(12);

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
                        nat_type: "-".to_string(),
                        protos: Vec::new(),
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

            let fallback_ip = svc
                .virtual_ipv4
                .clone()
                .or_else(detect_external_easytier_ip);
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
                st.host_status = if svc.allow_incoming {
                    HostServiceStatus::SystemServiceManaged {
                        addr: host_addr,
                        under_control_client,
                    }
                } else {
                    HostServiceStatus::Off
                };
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
            st.host_status = HostServiceStatus::SystemServiceManaged {
                addr: None,
                under_control_client: None,
            };
        }
        self.notify(GuiWake::StateChanged);
    }

    #[cfg(feature = "embedded-easytier")]
    fn apply_mesh_snapshot(
        &mut self,
        snap: MeshRuntimeSnapshot,
        lazy_p2p: bool,
        temporary_for_session: bool,
    ) {
        let mut config_dirty = false;
        let mut mode_map = HashMap::new();
        let mut online_ips = HashMap::new();

        for p in &snap.peers {
            if p.is_public_server {
                continue;
            }
            let Some(ip) = p.virtual_ipv4.clone() else {
                continue;
            };
            if snap.my_virtual_ipv4.as_deref() == Some(ip.as_str()) {
                continue;
            }
            let os_hint = guess_os_from_hostname(&p.hostname).to_string();
            mode_map.insert(ip.clone(), p.link_mode.clone());
            online_ips.insert(
                ip.clone(),
                PeerCardModel {
                    hostname: if p.hostname.is_empty() {
                        ip.clone()
                    } else {
                        p.hostname.clone()
                    },
                    virtual_ipv4: ip.clone(),
                    os_hint: os_hint.clone(),
                    online: true,
                    link_mode: Some(p.link_mode.clone()),
                    rtt_ms: p.rtt_ms,
                    nat_type: p.nat_type.clone(),
                    protos: p.protos.clone(),
                },
            );

            let prev_len = self.config.saved_peers.len();
            self.config
                .upsert_saved_peer(&p.hostname, &ip, &os_hint, p.rtt_ms);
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
                    && snap.my_virtual_ipv4.as_deref() != Some(sp.virtual_ipv4.as_str())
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

        {
            let mut st = self.state.lock().unwrap();
            st.config = self.config.clone();
            st.mesh_status = if let Some(err) = snap.error_msg {
                MeshStatus::Error(err)
            } else {
                MeshStatus::Running {
                    virtual_ipv4: snap.my_virtual_ipv4,
                    my_hostname: if snap.my_hostname.is_empty() {
                        local_hostname()
                    } else {
                        snap.my_hostname
                    },
                    nat_type: snap.my_nat_type,
                    public_ips: snap.my_public_ips,
                    lazy_p2p,
                    temporary_for_session,
                }
            };
            st.peers = merged;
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
                    HostStatusEvent::ClientDisconnected { .. } => {
                        st.host_status = HostServiceStatus::Listening {
                            addr: want_addr.to_string(),
                            require_password,
                        };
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
        cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    ) {
        // 先中断旧连接（若有）
        self.cancel_or_disconnect_session().await;

        let target_ip_clean = target_ip.trim().to_string();
        let Ok(parsed_ip) = target_ip_clean.parse::<IpAddr>() else {
            self.set_toast(format!("无效的目标 IP 地址: {target_ip_clean}"), true);
            return;
        };

        if !self.config.has_network_credentials() {
            self.set_toast("请先在「网络配置与安全」填写私人网络名称与密钥", true);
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
            };
        }
        self.notify(GuiWake::StateChanged);

        // 若尚未组网，自动以按需打洞 (lazy_p2p=true) 启动组网！
        let mut started_temp_mesh = false;
        let mesh_was_active = self.state.lock().unwrap().mesh_status.is_active();
        if !mesh_was_active {
            if let Err(e) = self.ensure_mesh_started(true, true).await {
                self.state.lock().unwrap().session_status = SessionStatus::Idle;
                self.set_toast(format!("{e:#}"), true);
                return;
            }
            started_temp_mesh = true;
        }

        // 若刚启动内嵌组网，等待获取本机虚拟 IP（最长 12 秒）
        #[cfg(feature = "embedded-easytier")]
        if let Some(slot) = &self.embedded_mesh {
            let mesh = slot.mesh.clone();
            let lazy_p2p = slot.lazy_p2p;
            let temp = slot.temporary_for_session;
            if self.current_mesh_ip().is_none() {
                self.state.lock().unwrap().session_status = SessionStatus::Connecting {
                    target_name: target_name.clone(),
                    target_ip: target_ip_clean.clone(),
                    stage: "正在加入私人网络并分配虚拟 IP...".to_string(),
                };
                self.notify(GuiWake::StateChanged);

                let wait_start = Instant::now();
                let mut got_ip_at: Option<Instant> = None;
                while wait_start.elapsed() < Duration::from_secs(12) {
                    if let Ok(snap) = mesh.snapshot().await {
                        let peer_seen = snap
                            .peers
                            .iter()
                            .any(|p| p.virtual_ipv4.as_deref() == Some(target_ip_clean.as_str()));
                        let has_my_ip = snap.my_virtual_ipv4.is_some();
                        self.apply_mesh_snapshot(snap, lazy_p2p, temp);
                        if has_my_ip {
                            let t0 = *got_ip_at.get_or_insert_with(Instant::now);
                            if peer_seen || t0.elapsed() >= Duration::from_secs(2) {
                                break;
                            }
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(120)).await;
                }
            }
        }

        // 抢跑预打洞：立即向目标虚拟 IP 丢弃端口 (UDP/9) 发 1 字节探测包，
        // 在 lazy_p2p 模式下以 0ms 延迟瞬间触发内核 Patch 11a（控制面精准单点唤醒）与 Patch 11b（短窗 OSPF 兜底）！
        fire_udp_wake_probe(parsed_ip);

        let target_addr = SocketAddr::new(parsed_ip, self.config.desktop_port);
        let auth_token = derive_mesh_auth_token(
            &self.config.network_name,
            &self.config.network_secret,
            access_password.as_deref().unwrap_or(""),
        );
        let password_supplied = access_password.is_some();

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let (ctrl_cmd_tx, ctrl_cmd_rx) = mpsc::channel::<ControlMsg>(32);
        let state = self.state.clone();
        let frames = self.frames.clone();
        let input_slot = self.input_tx.clone();
        let clipboard_slot = self.clipboard_sync.clone();
        let wake = self.wake.clone();
        let peer_modes = self.latest_peer_modes.clone();

        // 记忆该设备，便于下次离线也能一键拉起连接
        self.config.upsert_saved_peer(
            &target_name,
            &target_ip_clean,
            guess_os_from_hostname(&target_name),
            None,
        );
        let _ = self.config.save();

        let ctrl_cmd_tx_for_task = ctrl_cmd_tx.clone();
        let task = tokio::spawn(async move {
            let outcome = run_viewer_session_task(
                target_name.clone(),
                target_ip_clean.clone(),
                target_addr,
                auth_token,
                password_supplied,
                view_only,
                cancel_rx,
                ctrl_cmd_tx_for_task,
                ctrl_cmd_rx,
                state.clone(),
                frames,
                input_slot.clone(),
                clipboard_slot.clone(),
                wake.clone(),
                peer_modes,
            )
            .await;

            // 清理输入与剪贴板同步句柄（先移出锁再 Drop，避免在持锁期间 join 后台线程）
            *input_slot.lock().unwrap() = None;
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

            if started_temp_mesh {
                // 通知主循环检查是否回收按需临时组网
                let _ = cmd_tx.send(EngineCommand::CancelOrDisconnect);
            }
        });

        self.active_session = Some(ActiveSessionTask {
            cancel_tx,
            ctrl_tx: ctrl_cmd_tx,
            task,
            started_temp_mesh,
        });
    }

    async fn cancel_or_disconnect_session(&mut self) {
        let mut should_cleanup_temp_mesh = false;
        if let Some(sess) = self.active_session.take() {
            should_cleanup_temp_mesh = sess.started_temp_mesh;
            let _ = sess.cancel_tx.send(true);
            let _ = timeout(Duration::from_secs(2), sess.task).await;
        }
        *self.input_tx.lock().unwrap() = None;
        let old_clip = self.clipboard_sync.lock().unwrap().take();
        drop(old_clip);
        {
            let mut st = self.state.lock().unwrap();
            if !matches!(st.session_status, SessionStatus::NeedPassword { .. }) {
                st.session_status = SessionStatus::Idle;
            }
        }
        self.notify(GuiWake::StateChanged);

        // 若是纯按需连接拉起的临时组网（且用户既没开常驻组网也没开允许被控），断开后自动收回
        if should_cleanup_temp_mesh && !self.config.always_on_mesh && !self.config.allow_incoming {
            #[cfg(feature = "embedded-easytier")]
            let is_temp = self
                .embedded_mesh
                .as_ref()
                .map(|m| m.temporary_for_session)
                .unwrap_or(false);
            #[cfg(not(feature = "embedded-easytier"))]
            let is_temp = false;

            if is_temp {
                self.stop_embedded_mesh().await;
            }
        }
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
    auth_token: String,
    password_supplied: bool,
    view_only: bool,
    mut cancel_rx: watch::Receiver<bool>,
    ctrl_cmd_tx: mpsc::Sender<ControlMsg>,
    mut ctrl_cmd_rx: mpsc::Receiver<ControlMsg>,
    state: Arc<Mutex<EngineUiSnapshot>>,
    frames: Arc<Mutex<FrameBufferState>>,
    input_slot: Arc<Mutex<Option<mpsc::Sender<InputEvent>>>>,
    clipboard_slot: Arc<Mutex<Option<Arc<crate::clipboard::ClipboardSyncHandle>>>>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
    peer_modes: Arc<Mutex<HashMap<String, LinkMode>>>,
) -> Result<SessionEnd> {
    let set_stage = |stage: &str| {
        state.lock().unwrap().session_status = SessionStatus::Connecting {
            target_name: target_name.clone(),
            target_ip: target_ip.clone(),
            stage: stage.to_string(),
        };
        (wake)(GuiWake::StateChanged);
    };

    let initially_direct = {
        let map = peer_modes.lock().unwrap();
        is_direct_link_mode(map.get(&target_ip))
    };
    if initially_direct {
        set_stage("P2P 直连已就绪，正在建立加密会话...");
    } else {
        set_stage("正在通过控制面唤醒对端并建立 P2P 直连...");
    }
    let client = Arc::new(QuicViewerClient::new()?);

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

    let conn = connected_conn.ok_or_else(|| {
        last_err.unwrap_or_else(|| anyhow!("无法连接到 {}", target_addr))
    })?;

    set_stage("正在完成同网安全握手与 60fps 硬件流 + 4:4:4 协商...");
    let (mut ctrl_tx, mut ctrl_rx) = conn.open_bi().await?;
    let hello = ClientHello {
        protocol_version: DESKTOP_PROTOCOL_VERSION,
        client_name: local_hostname(),
        client_os: PlatformOs::current(),
        auth_token,
        preferred_color_mode: ColorMode::BuildToLossless444,
        preferred_keymap: KeymapProfile::Native,
    };
    write_framed_msg(&mut ctrl_tx, &hello).await?;

    let welcome: HostWelcome =
        timeout(Duration::from_secs(10), read_framed_msg_limited(&mut ctrl_rx, 4096)).await??;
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
    ensure!(
        desktop.0 > 0
            && desktop.1 > 0
            && desktop.0.max(desktop.1) <= 8192
            && u64::from(desktop.0) * u64::from(desktop.1) <= 16_777_216,
        "不支持的远端桌面分辨率 {}×{}",
        desktop.0,
        desktop.1
    );

    // 重置帧缓冲准备接收首帧
    {
        let mut fb = frames.lock().unwrap();
        fb.decoder = Tile444Decoder::new();
        fb.desktop_size = desktop;
        fb.pending_lossless_rects.clear();
        fb.pending_nv12 = None;
        fb.period_bytes = 0;
        fb.period_frames = 0;
        fb.total_frames = 0;
        fb.generation = fb.generation.wrapping_add(1);
    }

    let (in_tx, mut in_rx) = mpsc::channel::<InputEvent>(512);
    *input_slot.lock().unwrap() = Some(in_tx);

    // 双向文本剪贴板同步（主控端非只读连接时首次立即将本机现有剪贴板推给远端；只读模式禁止出站覆盖远端）
    let clipboard_sync = Arc::new(crate::clipboard::ClipboardSyncHandle::start(
        ctrl_cmd_tx.clone(),
        !view_only,
        !view_only,
        "viewer",
    ));
    let prev_clip = clipboard_slot
        .lock()
        .unwrap()
        .replace(clipboard_sync.clone());
    drop(prev_clip);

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
            color_mode: welcome.active_color_mode,
            codec_label: init_codec_label,
            rtt_ms: conn.rtt().as_secs_f64() * 1000.0,
            fps: 0.0,
            mbps: 0.0,
            link_mode: initial_mode,
            display_state: None,
            remote_cursor: ResolvedCursor::default(),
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

    // 控制流接收任务（实时接收远端显示器状态、剪贴板文本与实时鼠标光标形态）
    let ctrl_rx_state = state.clone();
    let ctrl_rx_wake = wake.clone();
    let clip_for_recv = clipboard_sync.clone();
    let ctrl_recv_task = tokio::spawn(async move {
        let mut cursor_cache = RemoteCursorCache::new();
        loop {
            match read_framed_msg_limited::<_, ControlMsg>(
                &mut ctrl_rx,
                crate::clipboard::CONTROL_MSG_MAX_BYTES,
            )
            .await
            {
                Ok(ControlMsg::DisplayState(ds)) => {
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
                    clip_for_recv.apply_remote_text(text);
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
    let input_task = tokio::spawn(async move {
        const MOUSE_MOVE_HOVER_INTERVAL: Duration = Duration::from_millis(8);
        const MOUSE_MOVE_DRAG_INTERVAL: Duration = Duration::from_millis(16);
        let mut stream = in_conn.open_uni().await?;
        let _ = stream.set_priority(10);
        let mut pending_move: Option<(i32, i32)> = None;
        let mut last_sent_move: Option<(i32, i32)> = None;
        let mut left_down = false;
        let mut last_move_sent_at = Instant::now() - MOUSE_MOVE_DRAG_INTERVAL;

        loop {
            let move_interval = if left_down {
                MOUSE_MOVE_DRAG_INTERVAL
            } else {
                MOUSE_MOVE_HOVER_INTERVAL
            };
            let next_ev = if let Some((px, py)) = pending_move {
                let due = tokio::time::Instant::from_std(last_move_sent_at + move_interval);
                tokio::select! {
                    biased;
                    maybe_ev = in_rx.recv() => maybe_ev,
                    _ = tokio::time::sleep_until(due) => {
                        pending_move = None;
                        if last_sent_move != Some((px, py)) {
                            write_framed_msg(&mut stream, &InputEvent::MouseMoveAbs { x: px, y: py }).await?;
                            last_sent_move = Some((px, py));
                            last_move_sent_at = Instant::now();
                        }
                        continue;
                    }
                }
            } else {
                in_rx.recv().await
            };

            let Some(ev) = next_ev else {
                if let Some((px, py)) = pending_move.take() {
                    if last_sent_move != Some((px, py)) {
                        let _ = write_framed_msg(
                            &mut stream,
                            &InputEvent::MouseMoveAbs { x: px, y: py },
                        )
                        .await;
                    }
                }
                break;
            };

            match ev {
                InputEvent::MouseMoveAbs { x, y } => {
                    if pending_move.is_none()
                        && last_sent_move != Some((x, y))
                        && last_move_sent_at.elapsed() >= move_interval
                    {
                        write_framed_msg(&mut stream, &InputEvent::MouseMoveAbs { x, y }).await?;
                        last_sent_move = Some((x, y));
                        last_move_sent_at = Instant::now();
                    } else if last_sent_move != Some((x, y)) {
                        pending_move = Some((x, y));
                    }
                }
                other => {
                    match &other {
                        InputEvent::MouseButton {
                            button: my_remote_proto::MouseButton::Left,
                            pressed,
                        } => left_down = *pressed,
                        InputEvent::ReleaseAll => left_down = false,
                        _ => {}
                    }
                    if let Some((px, py)) = pending_move.take() {
                        if last_sent_move != Some((px, py)) {
                            write_framed_msg(
                                &mut stream,
                                &InputEvent::MouseMoveAbs { x: px, y: py },
                            )
                            .await?;
                            last_sent_move = Some((px, py));
                            last_move_sent_at = Instant::now();
                        }
                    }
                    write_framed_msg(&mut stream, &other).await?;
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    });

    // 视频接收与无锁解码任务（网络读取 -> 专用线程无锁硬解/多核 4:4:4 解码 -> <0.1ms 锁内交付渲染）
    let vid_conn = conn.clone();
    let vid_frames = frames.clone();
    let vid_state = state.clone();
    let vid_wake = wake.clone();
    let video_task = tokio::spawn(async move {
        let mut stream = vid_conn.accept_uni().await?;
        let (pkt_tx, mut pkt_rx) = mpsc::channel::<VideoFramePacket>(6);

        let dec_frames = vid_frames.clone();
        let dec_state = vid_state.clone();
        let dec_wake = vid_wake.clone();
        let dec_ctrl_tx = ctrl_cmd_tx.clone();
        let decode_worker = tokio::task::spawn_blocking(move || -> Result<()> {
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
                    let _ = dec_ctrl_tx.try_send(ControlMsg::QueryDisplayState);
                }

                match packet.codec {
                    FrameCodec::H264AnnexB => {
                        let Some(primary) = packet.tiles.first() else {
                            continue;
                        };
                        let enc_w = primary.rect.width;
                        let enc_h = primary.rect.height;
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

                        // 完全在锁外执行 H.264 解码！
                        let dec = h264_decoder.as_mut().unwrap();
                        dec.configure_dimensions(enc_w, enc_h)?;
                        if let Some(nv12) = dec.decode(&primary.data, packet.timestamp_us)? {
                            let mut switched = false;
                            let mut fb = dec_frames.lock().unwrap();
                            if pending_res_switch {
                                fb.decoder = Tile444Decoder::new();
                                fb.desktop_size = pkt_dims;
                                fb.pending_lossless_rects.clear();
                                fb.pending_nv12 = None;
                                fb.generation = fb.generation.wrapping_add(1);
                                pending_res_switch = false;
                                switched = true;
                            }
                            let wake_needed = switched
                                || (fb.pending_nv12.is_none()
                                    && fb.pending_lossless_rects.is_empty());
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
                            fb.total_frames += 1;
                            drop(fb);
                            if switched {
                                if let SessionStatus::Connected(info) =
                                    &mut dec_state.lock().unwrap().session_status
                                {
                                    info.desktop_size = pkt_dims;
                                }
                                (dec_wake)(GuiWake::StateChanged);
                            } else if wake_needed {
                                (dec_wake)(GuiWake::VideoFrame);
                            }
                        } else {
                            let mut fb = dec_frames.lock().unwrap();
                            fb.period_bytes += pkt_bytes;
                        }
                    }
                    FrameCodec::Lossless444BatchZstd => {
                        // 完全在锁外执行共享字典单次 Zstd 解压 + 8192-LRU 零拷贝缓存命中！
                        let (decoded_tiles, _stats) =
                            decode_batch_packet_with_cache(&packet, &mut tile_cache)?;
                        let mut switched = false;
                        let mut fb = dec_frames.lock().unwrap();
                        if pending_res_switch && !decoded_tiles.is_empty() {
                            fb.decoder = Tile444Decoder::new();
                            fb.desktop_size = pkt_dims;
                            fb.pending_lossless_rects.clear();
                            fb.pending_nv12 = None;
                            fb.generation = fb.generation.wrapping_add(1);
                            pending_res_switch = false;
                            switched = true;
                        }
                        let wake_needed = switched
                            || (fb.pending_nv12.is_none()
                                && fb.pending_lossless_rects.is_empty());
                        fb.decoder
                            .blit_decoded_tiles(pkt_dims.0, pkt_dims.1, &decoded_tiles)?;
                        for tile in &decoded_tiles {
                            fb.pending_lossless_rects.push(tile.rect);
                        }
                        fb.period_bytes += pkt_bytes;
                        fb.period_frames += 1;
                        fb.total_frames += 1;
                        drop(fb);
                        if switched {
                            if let SessionStatus::Connected(info) =
                                &mut dec_state.lock().unwrap().session_status
                            {
                                info.desktop_size = pkt_dims;
                            }
                            (dec_wake)(GuiWake::StateChanged);
                        } else if wake_needed && !decoded_tiles.is_empty() {
                            (dec_wake)(GuiWake::VideoFrame);
                        }
                    }
                    FrameCodec::Lossless444TileZstd => {
                        // 完全在锁外执行 rayon 多核并行 + TLS 复用 Zstd 解码（兼容旧包格式）
                        let decoded_tiles = decode_packet_tiles_parallel(&packet)?;
                        let mut switched = false;
                        let mut fb = dec_frames.lock().unwrap();
                        if pending_res_switch && !decoded_tiles.is_empty() {
                            fb.decoder = Tile444Decoder::new();
                            fb.desktop_size = pkt_dims;
                            fb.pending_lossless_rects.clear();
                            fb.pending_nv12 = None;
                            fb.generation = fb.generation.wrapping_add(1);
                            pending_res_switch = false;
                            switched = true;
                        }
                        let wake_needed = switched
                            || (fb.pending_nv12.is_none()
                                && fb.pending_lossless_rects.is_empty());
                        fb.decoder
                            .blit_decoded_tiles(pkt_dims.0, pkt_dims.1, &decoded_tiles)?;
                        for tile in &decoded_tiles {
                            fb.pending_lossless_rects.push(tile.rect);
                        }
                        fb.period_bytes += pkt_bytes;
                        fb.period_frames += 1;
                        fb.total_frames += 1;
                        drop(fb);
                        if switched {
                            if let SessionStatus::Connected(info) =
                                &mut dec_state.lock().unwrap().session_status
                            {
                                info.desktop_size = pkt_dims;
                            }
                            (dec_wake)(GuiWake::StateChanged);
                        } else if wake_needed && !decoded_tiles.is_empty() {
                            (dec_wake)(GuiWake::VideoFrame);
                        }
                    }
                    other => {
                        return Err(anyhow!("暂不支持的视频编码格式: {:?}", other));
                    }
                }
            }
            Ok(())
        });

        while let Ok(packet) = read_framed_msg::<_, VideoFramePacket>(&mut stream).await {
            if pkt_tx.send(packet).await.is_err() {
                break;
            }
        }
        drop(pkt_tx);
        decode_worker.await??;
        Ok::<(), anyhow::Error>(())
    });

    // 每秒遥测更新任务（RTT / FPS / Mbps / P2P 状态）
    let stat_conn = conn.clone();
    let stat_frames = frames.clone();
    let stat_state = state.clone();
    let stat_wake = wake.clone();
    let stat_ip = target_ip.clone();
    let stat_modes = peer_modes.clone();
    let stats_task = tokio::spawn(async move {
        let mut tick = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let secs = tick.elapsed().as_secs_f64().max(0.1);
            tick = Instant::now();
            let (bytes, pf) = {
                let mut fb = stat_frames.lock().unwrap();
                let b = std::mem::take(&mut fb.period_bytes);
                let f = std::mem::take(&mut fb.period_frames);
                (b, f)
            };
            let rtt_ms = stat_conn.rtt().as_secs_f64() * 1000.0;
            let fps = pf as f64 / secs;
            let mbps = (bytes as f64 * 8.0) / secs / 1_000_000.0;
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
                } else {
                    break;
                }
            }
            (stat_wake)(GuiWake::StateChanged);
        }
    });

    let result: Result<SessionEnd> = tokio::select! {
        _ = cancel_rx.changed() => Ok(SessionEnd::ClosedByUser),
        res = video_task => match res {
            Ok(Ok(())) => Ok(SessionEnd::ClosedByUser),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(anyhow!("视频解码任务异常: {e}")),
        },
        res = input_task => match res {
            Ok(Ok(())) => Ok(SessionEnd::ClosedByUser),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(anyhow!("键鼠发送任务异常: {e}")),
        },
        reason = conn.closed() => Err(anyhow!("{reason}")),
    };

    conn.close(0u32.into(), b"session ended");
    let old_clip = clipboard_slot.lock().unwrap().take();
    ctrl_task.abort();
    ctrl_recv_task.abort();
    stats_task.abort();
    drop(old_clip);
    drop(clipboard_sync);
    result
}

#[allow(clippy::too_many_arguments)]
async fn engine_loop(
    config: AppConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<EngineCommand>,
    cmd_tx: mpsc::UnboundedSender<EngineCommand>,
    state: Arc<Mutex<EngineUiSnapshot>>,
    frames: Arc<Mutex<FrameBufferState>>,
    input_tx: Arc<Mutex<Option<mpsc::Sender<InputEvent>>>>,
    clipboard_sync: Arc<Mutex<Option<Arc<crate::clipboard::ClipboardSyncHandle>>>>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
) {
    let mut rt = EngineRuntime {
        config,
        state,
        frames,
        input_tx,
        clipboard_sync,
        wake,
        embedded_mesh: None,
        running_host: None,
        active_session: None,
        latest_peer_modes: Arc::new(Mutex::new(HashMap::new())),
        last_host_bind_attempt: Instant::now() - Duration::from_secs(10),
    };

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
                    EngineCommand::SaveConfig(new_cfg) => {
                        let net_changed = EngineRuntime::config_network_key(&rt.config)
                            != EngineRuntime::config_network_key(&new_cfg);
                        rt.config = new_cfg;
                        if let Err(e) = rt.config.save() {
                            rt.set_toast(format!("保存配置失败: {e:#}"), true);
                        } else {
                            rt.config.sync_to_service_config_if_present();
                            rt.state.lock().unwrap().config = rt.config.clone();
                            rt.set_toast("配置已保存并生效", false);
                        }
                        if net_changed && rt.embedded_mesh.is_some() {
                            rt.stop_host().await;
                            rt.stop_embedded_mesh().await;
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
                                    "已同步系统服务切为常驻组网模式"
                                } else {
                                    "已同步系统服务切回按需打洞待机模式"
                                },
                                false,
                            );
                        } else if enabled {
                            if let Err(e) = rt.ensure_mesh_started(false, false).await {
                                rt.set_toast(format!("{e:#}"), true);
                            } else {
                                rt.set_toast("已开启常驻组网（自动维持 P2P 隧道）", false);
                            }
                        } else if !rt.config.allow_incoming && rt.active_session.is_none() {
                            rt.stop_embedded_mesh().await;
                            rt.set_toast("已切回按需组网（空闲零打洞）", false);
                        } else if rt.embedded_mesh.is_some() {
                            // 切换到 lazy_p2p=true 轻量待机
                            if let Err(e) = rt.ensure_mesh_started(true, false).await {
                                rt.set_toast(format!("{e:#}"), true);
                            } else {
                                rt.set_toast("已切回按需打洞待机模式", false);
                            }
                        }
                        rt.reconcile_background_services().await;
                    }
                    EngineCommand::ToggleAllowIncoming(enabled) => {
                        rt.config.allow_incoming = enabled;
                        let _ = rt.config.save();
                        rt.config.sync_to_service_config_if_present();
                        rt.state.lock().unwrap().config = rt.config.clone();
                        if win_service::query_service_state().is_active() {
                            rt.set_toast(
                                if enabled {
                                    "已同步系统服务开启允许被控（支持锁屏/UAC）"
                                } else {
                                    "已同步系统服务暂停被控监听"
                                },
                                false,
                            );
                        } else if !enabled {
                            rt.stop_host().await;
                            if !rt.config.always_on_mesh && rt.active_session.is_none() {
                                rt.stop_embedded_mesh().await;
                            }
                            rt.set_toast("已关闭被控监听", false);
                        } else {
                            rt.reconcile_background_services().await;
                            rt.set_toast("已开启允许被控", false);
                        }
                    }
                    EngineCommand::StartMeshNow => {
                        let lazy = !rt.config.always_on_mesh;
                        if let Err(e) = rt.ensure_mesh_started(lazy, false).await {
                            rt.set_toast(format!("{e:#}"), true);
                        } else {
                            rt.reconcile_background_services().await;
                        }
                    }
                    EngineCommand::StopMeshNow => {
                        rt.cancel_or_disconnect_session().await;
                        rt.stop_host().await;
                        rt.stop_embedded_mesh().await;
                        rt.set_toast("组网服务已停止", false);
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
                            cmd_tx.clone(),
                        )
                        .await;
                    }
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
                        if let SessionStatus::Connected(info) =
                            &mut rt.state.lock().unwrap().session_status
                        {
                            info.color_mode = mode;
                            info.codec_label = match mode {
                                ColorMode::BuildToLossless444 => "H.264 硬解 + 4:4:4".to_string(),
                                ColorMode::Yuv444 => "BGRA 4:4:4 无损".to_string(),
                                ColorMode::Yuv420 => "H.264 极速 4:2:0".to_string(),
                            };
                        }
                        rt.notify(GuiWake::StateChanged);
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
                    }
                    EngineCommand::RestoreRemoteDisplay => {
                        if let Some(sess) = &rt.active_session {
                            let _ = sess.ctrl_tx.try_send(ControlMsg::RestoreOriginalDisplay);
                        }
                    }
                    EngineCommand::SendSecureAttentionSequence => {
                        if let Some(sess) = &rt.active_session {
                            let _ = sess
                                .ctrl_tx
                                .try_send(ControlMsg::SendSecureAttentionSequence);
                        }
                    }
                    EngineCommand::InstallWindowsService => {
                        if !rt.config.has_network_credentials() {
                            rt.set_toast(
                                "请先填写并保存「私人网络名称」与「网络密钥」，再安装 Windows 系统服务",
                                true,
                            );
                        } else if !is_process_elevated() {
                            rt.set_toast(
                                "安装系统服务需要管理员权限，请先点击左下角「管理员重启」",
                                true,
                            );
                        } else {
                            // 先释放本进程的桌面监听与 Wintun 虚拟网卡，避免与新启动的 SYSTEM 服务冲突
                            rt.stop_host().await;
                            rt.stop_embedded_mesh().await;
                            let cfg_clone = rt.config.clone();
                            let res = tokio::task::spawn_blocking(move || {
                                win_service::install_and_start_service(&cfg_clone)
                            })
                            .await;
                            match res {
                                Ok(Ok(())) => {
                                    rt.set_toast(
                                        "Windows 系统服务已安装并启动！现已支持锁屏解锁、UAC 控制与开机无人值守直连",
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
                    }
                    EngineCommand::UninstallWindowsService => {
                        if !is_process_elevated() {
                            rt.set_toast(
                                "卸载系统服务需要管理员权限，请先点击左下角「管理员重启」",
                                true,
                            );
                        } else {
                            let res = tokio::task::spawn_blocking(win_service::uninstall_service)
                                .await;
                            match res {
                                Ok(Ok(())) => {
                                    rt.set_toast(
                                        "Windows 系统服务已停止并卸载，已恢复绿色便携模式",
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
                        // 正在远控会话中先提醒断开，避免热替换中途直接关窗丢操作
                        if rt.active_session.is_some() {
                            rt.set_toast("请先断开当前远控会话后再执行更新安装", true);
                            continue;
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
                                Ok(staging_dir) => {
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
                                            &staging_dir,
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
                    EngineCommand::Shutdown => {
                        rt.cancel_or_disconnect_session().await;
                        rt.stop_host().await;
                        rt.stop_embedded_mesh().await;
                        break;
                    }
                }
            }
        }
    }
}
