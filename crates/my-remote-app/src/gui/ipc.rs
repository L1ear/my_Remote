//! 主工作台 WebView 与 Rust 原生引擎之间的轻量双向 JSON IPC 契约。
//!
//! - **JS -> Rust (`WebIpcCommand`)**：通过 `window.ipc.postMessage(JSON.stringify(cmd))` 发送，
//!   由 `wry` IPC 回调推入无锁队列并唤醒 `winit` 主线程统一执行；
//! - **Rust -> JS (`HubUiPayload`)**：仅在首次 `Ready`、引擎状态变化、窗口最大化/系统主题变化时，
//!   序列化为精简 JSON 经 `webview.evaluate_script` 推送给前端。

use super::state::ThemeMode;
use super::theme::AccentPreset;
use crate::config::{local_hostname, AppConfig, ScaleMode};
use crate::engine::{
    EngineUiSnapshot, HostServiceStatus, MeshStatus, PeerCardModel, PendingConnectStatus,
};
use crate::updater::{self, UpdateStatus};
use crate::service::{self, WindowsServiceState};
use my_remote_media::win_vdd::VirtualDisplayDriverStatus;
use my_remote_proto::{LinkMode, DESKTOP_PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};
use winit::window::ResizeDirection;

/// 前端通过 `window.ipc.postMessage` 发往 Rust 主事件循环的命令
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum WebIpcCommand {
    /// WebView DOM 初始化完毕，请求首帧全量状态推送
    Ready,
    /// 一体化顶栏左键按下触发系统原生窗口拖拽
    WindowDrag,
    /// 无边框窗口边缘/四角左键按下触发系统原生缩放
    WindowResize { dir: String },
    /// 最小化主窗口
    WindowMinimize,
    /// 切换最大化 / 还原主窗口
    WindowToggleMaximize,
    /// 关闭主窗口（按配置隐藏到托盘或退出程序）
    WindowClose,
    /// 切换界面主题（立即持久化 `ui_prefs.json` 并同步双窗口）
    SetThemeMode { mode: String },
    /// 切换强调色（立即持久化 `ui_prefs.json` 并同步双窗口）
    SetAccent { accent: String },
    /// 切换远控右下角网络状态 OSD 开关或样式（single / card）
    SetNetOverlayPrefs {
        #[serde(default)]
        show: Option<bool>,
        #[serde(default)]
        style: Option<String>,
    },
    /// 复制文本到系统剪贴板
    CopyText { text: String },
    /// 唤起并聚焦指定远控会话窗口（未指定时聚焦首个已连会话）
    FocusSessionWindow {
        #[serde(default)]
        session_id: Option<u64>,
    },
    OpenFileTransfer {
        #[serde(default)]
        session_id: Option<u64>,
    },
    FileTransfer { request: super::file_transfer::Command },
    /// 开关「允许被控」
    ToggleAllowIncoming { enabled: bool },
    /// 开关「后台常驻组网」
    ToggleAlwaysOnMesh { enabled: bool },
    /// 执行网络诊断
    RunQuickDoctor,
    /// 发起远控连接（或提交固定访问密码重试，或勾选强制接管断开原主控端）
    ConnectPeer {
        target_name: String,
        target_ip: String,
        view_only: bool,
        #[serde(default)]
        access_password: Option<String>,
        #[serde(default)]
        force_takeover: bool,
    },
    /// 仅断开正在远控目标主机的其他设备（不建立自身远控连接）
    DisconnectRemoteController {
        target_name: String,
        target_ip: String,
        #[serde(default)]
        access_password: Option<String>,
    },
    /// 在本机主动断开当前连入控制本机的远端设备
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
    ConnectAssistance { code: String },
    /// 断开指定的已连远控会话
    DisconnectSession { session_id: u64 },
    /// 断开所有已连远控会话
    DisconnectAllSessions,
    /// 取消正在拨号中的前置连接（不影响其他已连窗口）
    CancelPendingConnect,
    /// 关闭密码验证弹窗
    DismissPasswordPrompt,
    /// 关闭目标主机被占用（抢占/断开）确认弹窗
    DismissHostBusy,
    /// 确认信任变更后的目标设备证书并立即重新连接
    TrustPeerAndReconnect {
        target_name: String,
        target_ip: String,
        view_only: bool,
    },
    /// 取消设备证书变更确认弹窗
    DismissCertChanged,
    /// 关闭底部 Toast 提示
    DismissToast,
    /// 从记忆列表中移除离线设备
    RenamePeer { virtual_ipv4: String, alias: String },
    RemoveSavedPeer { virtual_ipv4: String },
    /// 拉取选中在线设备的桌面缩略图预览
    RequestDesktopPreview { target_ip: String },
    /// 保存设置页配置草稿并立即应用到引擎与系统服务
    SaveConfig {
        draft: WebConfigDraft,
        #[serde(default)]
        silent: bool,
    },
    /// 安装/修复并启动跨平台系统守护服务
    InstallService {
        #[serde(default)]
        draft: Option<WebConfigDraft>,
    },
    /// 停止并卸载跨平台系统守护服务
    UninstallService,
    /// 开关桌面端开机自动启动（静默进托盘）
    SetAutostart { enabled: bool },
    /// 一键下载验签并安装 Windows 虚拟显示器驱动
    InstallVirtualDisplayDriver,
    /// 卸载 Windows 虚拟显示器驱动
    UninstallVirtualDisplayDriver,
    /// 一键安装本机虚拟麦克风驱动（Windows VB-Cable）
    InstallVirtualMicDriver,
    /// 手动检查 GitHub Releases 更新
    CheckForUpdates {
        #[serde(default)]
        draft: Option<WebConfigDraft>,
    },
    /// 下载验签并热替换安装当前新版本
    InstallAvailableUpdate,
    /// 请求或跳转 macOS 被控所需系统隐私权限（屏幕录制 / 辅助功能 / 重置旧签名残留）
    RequestMacosPermission { kind: String },
}

#[derive(Debug, Clone, Deserialize)]
pub struct WebConfigDraft {
    #[serde(default)]
    pub device_name: Option<String>,
    #[serde(default)]
    pub assistance_server: String,
    pub network_name: String,
    pub network_secret: String,
    pub virtual_ipv4: String,
    pub bootstrap_peers_text: String,
    pub require_access_password: bool,
    #[serde(default)]
    pub allow_file_transfer: bool,
    #[serde(default = "default_true_ipc")]
    pub allow_desktop_preview: bool,
    pub access_password: String,
    pub desktop_port: u16,
    pub default_scale_mode: String,
    pub auto_check_updates: bool,
    pub update_repo: String,
    pub update_mirror_prefix: String,
    pub close_to_tray: bool,
    #[serde(default)]
    pub privacy_mode_default: bool,
    #[serde(default)]
    pub auto_lock_on_disconnect: bool,
    #[serde(default = "default_true_ipc")]
    pub auto_virtual_display: bool,
}

fn default_true_ipc() -> bool {
    true
}

impl WebConfigDraft {
    pub fn apply_into(&self, base: &AppConfig) -> AppConfig {
        let mut out = base.clone();
        if let Some(name) = &self.device_name {
            out.device_name = crate::config::display_label(name);
        }
        out.network_name = self.network_name.trim().to_string();
        out.network_secret = self.network_secret.trim().to_string();
        out.virtual_ipv4 = self.virtual_ipv4.trim().to_string();
        out.bootstrap_peers = self
            .bootstrap_peers_text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .collect();
        if out.bootstrap_peers.is_empty() {
            out.bootstrap_peers
                .push("tcp://dreamlife.indevs.in:11010".to_string());
        }
        out.require_access_password = self.require_access_password;
        out.allow_file_transfer = self.allow_file_transfer;
        out.allow_desktop_preview = self.allow_desktop_preview;
        out.access_password = self.access_password.trim().to_string();
        out.assistance_server = self.assistance_server.trim().to_string();
        if self.desktop_port > 0 {
            out.desktop_port = self.desktop_port;
        }
        out.default_scale_mode = parse_scale_mode(&self.default_scale_mode, base.default_scale_mode);
        out.auto_check_updates = self.auto_check_updates;
        out.update_repo = self.update_repo.trim().to_string();
        out.update_mirror_prefix = self.update_mirror_prefix.trim().to_string();
        out.close_to_tray = self.close_to_tray;
        out.privacy_mode_default = self.privacy_mode_default;
        out.auto_lock_on_disconnect = self.auto_lock_on_disconnect;
        out.auto_virtual_display = self.auto_virtual_display;
        out
    }
}

pub fn parse_resize_direction(s: &str) -> Option<ResizeDirection> {
    match s {
        "n" | "North" => Some(ResizeDirection::North),
        "s" | "South" => Some(ResizeDirection::South),
        "e" | "East" => Some(ResizeDirection::East),
        "w" | "West" => Some(ResizeDirection::West),
        "nw" | "NorthWest" => Some(ResizeDirection::NorthWest),
        "ne" | "NorthEast" => Some(ResizeDirection::NorthEast),
        "sw" | "SouthWest" => Some(ResizeDirection::SouthWest),
        "se" | "SouthEast" => Some(ResizeDirection::SouthEast),
        _ => None,
    }
}

pub fn parse_theme_mode(s: &str) -> Option<ThemeMode> {
    match s {
        "dark" => Some(ThemeMode::Dark),
        "light" => Some(ThemeMode::Light),
        "system" => Some(ThemeMode::System),
        _ => None,
    }
}

pub fn theme_mode_key(mode: ThemeMode) -> &'static str {
    match mode {
        ThemeMode::Dark => "dark",
        ThemeMode::Light => "light",
        ThemeMode::System => "system",
    }
}

pub fn parse_accent(s: &str) -> Option<AccentPreset> {
    match s {
        "blue" => Some(AccentPreset::Blue),
        "cyan" => Some(AccentPreset::Cyan),
        "purple" => Some(AccentPreset::Purple),
        "pink" => Some(AccentPreset::Pink),
        "green" => Some(AccentPreset::Green),
        "amber" | "orange" => Some(AccentPreset::Amber),
        "graphite" => Some(AccentPreset::Graphite),
        _ => None,
    }
}

pub fn accent_key(accent: AccentPreset) -> &'static str {
    match accent {
        AccentPreset::Blue => "blue",
        AccentPreset::Cyan => "cyan",
        AccentPreset::Purple => "purple",
        AccentPreset::Pink => "pink",
        AccentPreset::Green => "green",
        AccentPreset::Amber => "amber",
        AccentPreset::Graphite => "graphite",
    }
}

fn scale_mode_key(mode: ScaleMode) -> String {
    match mode {
        ScaleMode::Fit => "fit".to_string(),
        ScaleMode::Stretch => "stretch".to_string(),
        ScaleMode::OneToOne => "1:1".to_string(),
        ScaleMode::CustomPercent(pct) => format!("custom:{pct}"),
    }
}

fn parse_scale_mode(s: &str, fallback: ScaleMode) -> ScaleMode {
    match s {
        "fit" => ScaleMode::Fit,
        "stretch" => ScaleMode::Stretch,
        "1:1" | "one_to_one" => ScaleMode::OneToOne,
        other => {
            if let Some(rest) = other.strip_prefix("custom:") {
                if let Ok(pct) = rest.parse::<u16>() {
                    return ScaleMode::CustomPercent(pct.clamp(25, 300));
                }
            }
            fallback
        }
    }
}

// ───────────────────────────── Rust -> JS 状态快照载荷 ─────────────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct HubUiPayload {
    pub platform: &'static str,
    pub version: &'static str,
    pub protocol_version: u16,
    pub window_maximized: bool,
    pub theme_mode: &'static str,
    pub effective_theme: &'static str,
    pub accent: &'static str,
    pub show_net_overlay: bool,
    pub net_overlay_style: &'static str,
    pub has_tray: bool,
    pub autostart_enabled: bool,
    pub virtual_display: VirtualDisplayInfoDto,
    pub virtual_mic: VirtualMicInfoDto,
    pub local_node: LocalNodeDto,
    pub summary: NetworkSummaryDto,
    pub config: ConfigDto,
    pub service: ServiceInfoDto,
    pub update: UpdateInfoDto,
    pub peers: Vec<PeerDto>,
    pub sessions: Vec<ConnectedSessionDto>,
    pub pending_connect: Option<PendingConnectDto>,
    pub share: crate::assistance::ShareStatus,
    pub mobile: crate::mobile_remote::MobileSnapshot,
    pub doctor_summary: Option<String>,
    pub toast: Option<ToastDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub macos_permissions: Option<MacOsPermissionsDto>,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone, Serialize)]
pub struct MacOsPermissionsDto {
    pub screen_recording: bool,
    pub accessibility: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct LocalNodeDto {
    pub hostname: String,
    pub os_kind: &'static str,
    pub status_badge: String,
    pub status_tone: &'static str,
    pub pulse: bool,
    pub ip_display: String,
    pub copyable_ip: Option<String>,
    pub under_control_by: Option<String>,
    pub host_error: Option<String>,
    pub allow_incoming: bool,
    pub always_on_mesh: bool,
    pub service_action_kind: Option<&'static str>,
    pub service_action_label: Option<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct NetworkSummaryDto {
    pub ip_chip_kind: &'static str,
    pub ip_chip_key: &'static str,
    pub ip_chip_val: String,
    pub ip_chip_tone: &'static str,
    pub ip_copyable: bool,
    pub nat_label: Option<String>,
    pub nat_tone: &'static str,
    pub auth_label: &'static str,
    pub auth_tone: &'static str,
    pub default_scale_label: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConfigDto {
    pub assistance_server: String,
    pub assistance_endpoint: String,
    pub has_credentials: bool,
    pub device_name: String,
    pub network_name: String,
    pub network_secret: String,
    pub virtual_ipv4: String,
    pub bootstrap_peers_text: String,
    pub require_access_password: bool,
    pub allow_file_transfer: bool,
    pub allow_desktop_preview: bool,
    pub access_password: String,
    pub desktop_port: u16,
    pub default_scale_mode: String,
    pub auto_check_updates: bool,
    pub update_repo: String,
    pub update_mirror_prefix: String,
    pub close_to_tray: bool,
    pub privacy_mode_default: bool,
    pub auto_lock_on_disconnect: bool,
    pub auto_virtual_display: bool,
    pub config_path: String,
    pub default_repo_hint: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceInfoDto {
    pub supported: bool,
    pub state: &'static str,
    pub active: bool,
    pub installed: bool,
    pub badge_text: &'static str,
    pub badge_tone: &'static str,
    pub platform_label: &'static str,
    pub service_config_path: String,
    pub service_log_path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct VirtualDisplayInfoDto {
    pub supported: bool,
    pub ready: bool,
    pub busy: bool,
    pub badge_text: String,
    pub badge_tone: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct VirtualMicInfoDto {
    pub ready: bool,
    pub busy: bool,
    pub device_name: Option<String>,
    pub badge_text: String,
    pub badge_tone: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateInfoDto {
    pub state: &'static str,
    pub badge_text: String,
    pub badge_tone: &'static str,
    pub has_pubkey: bool,
    pub platform_key: &'static str,
    pub available_version: Option<String>,
    pub notes: Option<String>,
    pub signature_enforced: bool,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub stage: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PeerDto {
    pub alias: String,
    pub hostname: String,
    pub virtual_ipv4: String,
    pub os_kind: &'static str,
    pub os_label: &'static str,
    pub online: bool,
    pub link_label: String,
    pub link_tone: &'static str,
    pub signal_bars: u8,
    pub nat_label: String,
    pub proto_meta: String,
    /// 若本机当前已连接到该设备，返回对应 `session_id`
    pub connected_session_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConnectedSessionDto {
    pub session_id: u64,
    pub host_name: String,
    pub host_ip: String,
    pub width: u32,
    pub height: u32,
    pub rtt_ms: f64,
    pub fps: f64,
    pub view_only: bool,
    pub assisted: bool,
    pub file_transfer_available: bool,
    pub audio_active: bool,
    pub mic_active: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PendingConnectDto {
    Connecting {
        target_name: String,
        target_ip: String,
        stage: String,
        active_step: u8,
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
    HostBusy {
        target_name: String,
        target_ip: String,
        view_only: bool,
        occupied_by: String,
        has_password: bool,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct ToastDto {
    pub message: String,
    pub is_error: bool,
}

fn current_platform_str() -> &'static str {
    #[cfg(windows)]
    {
        "win"
    }
    #[cfg(target_os = "macos")]
    {
        "mac"
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "linux"
    }
}

fn os_kind_and_label(os_hint: &str) -> (&'static str, &'static str) {
    let lower = os_hint.to_lowercase();
    if lower.contains("mac") || lower.contains("darwin") || lower.contains("ios") {
        ("apple", "macOS")
    } else if lower.contains("linux")
        || lower.contains("ubuntu")
        || lower.contains("debian")
        || lower.contains("fedora")
        || lower.contains("arch")
    {
        ("linux", "Linux")
    } else if lower.contains("win") {
        ("win", "Windows")
    } else {
        ("monitor", "Desktop")
    }
}

fn compact_nat_label(nat: &str) -> String {
    let lower = nat.to_lowercase();
    if nat.is_empty() || nat == "-" {
        String::new()
    } else if lower.contains("fullcone") || lower.contains("full cone") {
        "FullCone".to_string()
    } else if lower.contains("port") {
        "PortRestr".to_string()
    } else if lower.contains("restricted") {
        "Restricted".to_string()
    } else if lower.contains("sym") {
        "Symmetric".to_string()
    } else if lower.contains("open") {
        "OpenNAT".to_string()
    } else {
        nat.chars().take(12).collect()
    }
}

fn rtt_bars(rtt_ms: Option<f64>) -> u8 {
    match rtt_ms {
        Some(r) if r < 15.0 => 4,
        Some(r) if r < 45.0 => 3,
        Some(r) if r < 100.0 => 2,
        Some(_) => 1,
        None => 3,
    }
}

pub fn build_hub_payload(
    snap: &EngineUiSnapshot,
    theme_mode: ThemeMode,
    effective_light: bool,
    accent: AccentPreset,
    window_maximized: bool,
    has_tray: bool,
) -> HubUiPayload {
    let local_os_raw = format!("{:?}", my_remote_proto::PlatformOs::current());
    let (local_os_kind, _) = os_kind_and_label(&local_os_raw);

    let (status_badge, status_tone, pulse, ip_display, copyable_ip) = match &snap.mesh_status {
        MeshStatus::Stopped => (
            "按需待机".to_string(),
            "muted",
            false,
            "空闲待机 · 连时唤醒".to_string(),
            None,
        ),
        MeshStatus::NeedsAdmin => (
            "服务未启".to_string(),
            "amber",
            false,
            "系统守护服务未运行".to_string(),
            None,
        ),
        MeshStatus::Starting(s) => ("启动中".to_string(), "accent", true, s.clone(), None),
        MeshStatus::ExternalActive { virtual_ipv4 } => (
            "外部组网".to_string(),
            "cyan",
            false,
            virtual_ipv4.clone(),
            Some(virtual_ipv4.clone()),
        ),
        MeshStatus::Running {
            virtual_ipv4,
            lazy_p2p,
            ..
        } => {
            let mode = if snap.win_service_state.is_active() {
                "服务守护"
            } else if *lazy_p2p {
                "P2P 就绪"
            } else {
                "常驻组网"
            };
            let txt = virtual_ipv4
                .clone()
                .unwrap_or_else(|| "分配虚拟 IP 中...".to_string());
            (mode.to_string(), "green", false, txt, virtual_ipv4.clone())
        }
        MeshStatus::Error(e) => (
            "异常".to_string(),
            "red",
            false,
            format!("错误: {e}"),
            None,
        ),
    };

    let host_name = match &snap.mesh_status {
        MeshStatus::Running { my_hostname, .. } if !my_hostname.is_empty() => my_hostname.clone(),
        _ => local_hostname(),
    };

    let (under_control_by, host_error) = match &snap.host_status {
        HostServiceStatus::UnderControl { client_name, .. }
        | HostServiceStatus::SystemServiceManaged {
            under_control_client: Some(client_name),
            ..
        } => (Some(client_name.clone()), None),
        HostServiceStatus::Error(e) => (None, Some(e.clone())),
        _ => (None, None),
    };

    let (service_action_kind, service_action_label) = if !snap.win_service_state.is_active()
        && !matches!(snap.mesh_status, MeshStatus::ExternalActive { .. })
    {
        if snap.win_service_state.is_installed() {
            (Some("amber"), Some("启动系统守护服务"))
        } else {
            (Some("amber"), Some("安装并启动系统服务"))
        }
    } else if snap.config.has_network_credentials() && matches!(snap.mesh_status, MeshStatus::Error(_))
    {
        (Some("sec"), Some("重启系统服务"))
    } else {
        (None, None)
    };

    let (ip_chip_kind, ip_chip_key, ip_chip_val, ip_chip_tone, ip_copyable, nat_label, nat_tone) =
        match &snap.mesh_status {
            MeshStatus::Running {
                virtual_ipv4,
                nat_type,
                ..
            } => {
                let nat_c = compact_nat_label(nat_type);
                let n_tone = if nat_type.to_lowercase().contains("sym") {
                    "amber"
                } else {
                    "cyan"
                };
                let nat_opt = if nat_c.is_empty() { None } else { Some(nat_c) };
                if let Some(ip) = virtual_ipv4 {
                    ("network", "本机 IP", ip.clone(), "text", true, nat_opt, n_tone)
                } else {
                    (
                        "clock",
                        "本机 IP",
                        "分配中...".to_string(),
                        "accent",
                        false,
                        nat_opt,
                        n_tone,
                    )
                }
            }
            MeshStatus::ExternalActive { virtual_ipv4 } => (
                "network",
                "外部 IP",
                virtual_ipv4.clone(),
                "text",
                true,
                None,
                "cyan",
            ),
            MeshStatus::NeedsAdmin => (
                "shield",
                "系统服务",
                "未运行".to_string(),
                "amber",
                false,
                None,
                "cyan",
            ),
            MeshStatus::Starting(s) => (
                "zap",
                "组网状态",
                s.clone(),
                "accent",
                false,
                None,
                "cyan",
            ),
            MeshStatus::Error(_) => (
                "alert",
                "组网状态",
                "初始化异常".to_string(),
                "red",
                false,
                None,
                "cyan",
            ),
            MeshStatus::Stopped => (
                "network",
                "组网模式",
                "按需待机".to_string(),
                "text2",
                false,
                None,
                "cyan",
            ),
        };

    let (auth_label, auth_tone) = if snap.config.require_access_password {
        ("固定短密码", "amber")
    } else {
        ("同网免密", "text")
    };

    let (svc_state_str, svc_badge_txt, svc_badge_tone) = match snap.win_service_state {
        WindowsServiceState::Running => (
            "running",
            service::platform_service_short_badge(),
            "green",
        ),
        WindowsServiceState::Starting => ("starting", "启动中...", "accent"),
        WindowsServiceState::Stopping => ("stopping", "停止中...", "amber"),
        WindowsServiceState::Stopped => ("stopped", "已安装未运行", "amber"),
        WindowsServiceState::NotInstalled => ("not_installed", "未安装服务", "red"),
        WindowsServiceState::Unsupported => ("unsupported", "不支持", "muted"),
    };

    let virtual_display = if snap.vdd_busy {
        VirtualDisplayInfoDto {
            supported: snap.vdd_status != VirtualDisplayDriverStatus::Unsupported,
            ready: snap.vdd_status.is_ready(),
            busy: true,
            badge_text: "处理中...".to_string(),
            badge_tone: "accent",
        }
    } else {
        match snap.vdd_status {
            VirtualDisplayDriverStatus::Unsupported => VirtualDisplayInfoDto {
                supported: false,
                ready: false,
                busy: false,
                badge_text: "仅 Windows".to_string(),
                badge_tone: "muted",
            },
            VirtualDisplayDriverStatus::NotInstalled => VirtualDisplayInfoDto {
                supported: true,
                ready: false,
                busy: false,
                badge_text: "未安装".to_string(),
                badge_tone: "amber",
            },
            VirtualDisplayDriverStatus::Ready { minor_version } => VirtualDisplayInfoDto {
                supported: true,
                ready: true,
                busy: false,
                badge_text: format!("已就绪 (v0.{minor_version})"),
                badge_tone: "green",
            },
        }
    };

    let has_pubkey = updater::embedded_signing_pubkey().is_some();
    let update = match &snap.update_status {
        UpdateStatus::Idle => UpdateInfoDto {
            state: "idle",
            badge_text: format!(
                "v{} · 协议 v{}",
                updater::CURRENT_VERSION,
                DESKTOP_PROTOCOL_VERSION
            ),
            badge_tone: "text2",
            has_pubkey,
            platform_key: updater::current_platform_key(),
            available_version: None,
            notes: None,
            signature_enforced: false,
            downloaded_bytes: 0,
            total_bytes: 0,
            stage: None,
            error: None,
        },
        UpdateStatus::Checking => UpdateInfoDto {
            state: "checking",
            badge_text: "正在检查...".to_string(),
            badge_tone: "accent",
            has_pubkey,
            platform_key: updater::current_platform_key(),
            available_version: None,
            notes: None,
            signature_enforced: false,
            downloaded_bytes: 0,
            total_bytes: 0,
            stage: None,
            error: None,
        },
        UpdateStatus::UpToDate { checked_version } => UpdateInfoDto {
            state: "up_to_date",
            badge_text: format!("已是最新 v{checked_version}"),
            badge_tone: "green",
            has_pubkey,
            platform_key: updater::current_platform_key(),
            available_version: None,
            notes: None,
            signature_enforced: false,
            downloaded_bytes: 0,
            total_bytes: 0,
            stage: None,
            error: None,
        },
        UpdateStatus::Available(u) => UpdateInfoDto {
            state: "available",
            badge_text: format!("可升级 v{}", u.version),
            badge_tone: "cyan",
            has_pubkey,
            platform_key: updater::current_platform_key(),
            available_version: Some(u.version.clone()),
            notes: Some(u.notes.clone()),
            signature_enforced: u.signature_enforced,
            downloaded_bytes: 0,
            total_bytes: 0,
            stage: None,
            error: None,
        },
        UpdateStatus::Downloading {
            version,
            downloaded,
            total,
        } => {
            let pct = if *total > 0 {
                (*downloaded as f64 / *total as f64 * 100.0).clamp(0.0, 100.0)
            } else {
                0.0
            };
            UpdateInfoDto {
                state: "downloading",
                badge_text: format!("下载中 {pct:.0}%"),
                badge_tone: "accent",
                has_pubkey,
                platform_key: updater::current_platform_key(),
                available_version: Some(version.clone()),
                notes: None,
                signature_enforced: false,
                downloaded_bytes: *downloaded,
                total_bytes: *total,
                stage: None,
                error: None,
            }
        }
        UpdateStatus::Installing { version, stage } => UpdateInfoDto {
            state: "installing",
            badge_text: "正在安装...".to_string(),
            badge_tone: "green",
            has_pubkey,
            platform_key: updater::current_platform_key(),
            available_version: Some(version.clone()),
            notes: None,
            signature_enforced: false,
            downloaded_bytes: 0,
            total_bytes: 0,
            stage: Some(stage.clone()),
            error: None,
        },
        UpdateStatus::Error(err) => UpdateInfoDto {
            state: "error",
            badge_text: "检查/更新失败".to_string(),
            badge_tone: "red",
            has_pubkey,
            platform_key: updater::current_platform_key(),
            available_version: None,
            notes: None,
            signature_enforced: false,
            downloaded_bytes: 0,
            total_bytes: 0,
            stage: None,
            error: Some(err.clone()),
        },
    };

    let virtual_mic = if snap.virtual_mic_busy {
        VirtualMicInfoDto {
            ready: snap.virtual_mic_ready,
            busy: true,
            device_name: snap.virtual_mic_device_name.clone(),
            badge_text: "安装中...".to_string(),
            badge_tone: "accent",
        }
    } else if snap.virtual_mic_ready {
        VirtualMicInfoDto {
            ready: true,
            busy: false,
            device_name: snap.virtual_mic_device_name.clone(),
            badge_text: "已就绪".to_string(),
            badge_tone: "green",
        }
    } else {
        VirtualMicInfoDto {
            ready: false,
            busy: false,
            device_name: None,
            badge_text: "未安装".to_string(),
            badge_tone: "amber",
        }
    };

    let peers = snap
        .peers
        .iter()
        .map(|p| {
            let connected_session_id = snap.session_by_ip(&p.virtual_ipv4).map(|s| s.session_id);
            let mut dto = peer_to_dto(p, connected_session_id);
            if let Some(saved) = snap.config.find_saved_peer(&p.virtual_ipv4) {
                dto.alias.clone_from(&saved.alias);
            }
            dto
        })
        .collect();

    let sessions: Vec<ConnectedSessionDto> = snap
        .sessions
        .iter()
        .map(|info| ConnectedSessionDto {
            session_id: info.session_id,
            host_name: info.host_name.clone(),
            host_ip: info.host_ip.clone(),
            width: info.desktop_size.0,
            height: info.desktop_size.1,
            rtt_ms: info.rtt_ms,
            fps: info.fps,
            view_only: info.view_only,
            assisted: info.assisted,
            file_transfer_available: !info.view_only && info.file_transfer.is_some(),
            audio_active: info.supports_audio
                && !info.local_audio.local_speaker_muted
                && info.audio_state.as_ref().is_none_or(|a| a.speaker_streaming),
            mic_active: info.local_audio.mic_enabled && !info.local_audio.mic_muted,
        })
        .collect();

    let pending_connect = snap.pending_connect.as_ref().map(|p| match p {
        PendingConnectStatus::Connecting {
            target_name,
            target_ip,
            stage,
            stage_kind,
            assisted,
            ..
        } => PendingConnectDto::Connecting {
            target_name: target_name.clone(),
            target_ip: target_ip.clone(),
            stage: stage.clone(),
            active_step: stage_kind.pipeline_step(),
            assisted: *assisted,
        },
        PendingConnectStatus::NeedPassword {
            target_name,
            target_ip,
            view_only,
            force_takeover,
            error,
        } => PendingConnectDto::NeedPassword {
            target_name: target_name.clone(),
            target_ip: target_ip.clone(),
            view_only: *view_only,
            force_takeover: *force_takeover,
            error: error.clone(),
        },
        PendingConnectStatus::CertChanged {
            target_name,
            target_ip,
            view_only,
        } => PendingConnectDto::CertChanged {
            target_name: target_name.clone(),
            target_ip: target_ip.clone(),
            view_only: *view_only,
        },
        PendingConnectStatus::HostBusy {
            target_name,
            target_ip,
            view_only,
            occupied_by,
            access_password,
        } => PendingConnectDto::HostBusy {
            target_name: target_name.clone(),
            target_ip: target_ip.clone(),
            view_only: *view_only,
            occupied_by: occupied_by.clone(),
            has_password: access_password.is_some(),
        },
    });

    let default_repo_hint = updater::BUILD_GITHUB_REPO
        .filter(|s| !s.trim().is_empty())
        .or(Some(updater::DEFAULT_GITHUB_REPO))
        .map(|r| format!("留空默认：{r}"))
        .unwrap_or_else(|| "例如 owner/my_Remote".to_string());

    HubUiPayload {
        platform: current_platform_str(),
        version: updater::CURRENT_VERSION,
        protocol_version: DESKTOP_PROTOCOL_VERSION,
        window_maximized,
        theme_mode: theme_mode_key(theme_mode),
        effective_theme: if effective_light { "light" } else { "dark" },
        accent: accent_key(accent),
        show_net_overlay: false,
        net_overlay_style: "single",
        has_tray,
        autostart_enabled: snap.autostart_enabled,
        virtual_display,
        virtual_mic,
        share: snap.share_status.clone(),
        mobile: snap.mobile.clone(),
        local_node: LocalNodeDto {
            hostname: host_name,
            os_kind: local_os_kind,
            status_badge,
            status_tone,
            pulse,
            ip_display,
            copyable_ip,
            under_control_by,
            host_error,
            allow_incoming: snap.config.allow_incoming,
            always_on_mesh: snap.config.always_on_mesh,
            service_action_kind,
            service_action_label,
        },
        summary: NetworkSummaryDto {
            ip_chip_kind,
            ip_chip_key,
            ip_chip_val,
            ip_chip_tone,
            ip_copyable,
            nat_label,
            nat_tone,
            auth_label,
            auth_tone,
            default_scale_label: snap.config.default_scale_mode.short_label(),
        },
        config: ConfigDto {
            assistance_server: snap.config.assistance_server.clone(),
            assistance_endpoint: snap.config.assistance_endpoint().to_owned(),
            has_credentials: snap.config.has_network_credentials(),
            device_name: snap.config.device_name.clone(),
            network_name: snap.config.network_name.clone(),
            network_secret: snap.config.network_secret.clone(),
            virtual_ipv4: snap.config.virtual_ipv4.clone(),
            bootstrap_peers_text: snap.config.bootstrap_peers.join("\n"),
            require_access_password: snap.config.require_access_password,
            allow_file_transfer: snap.config.allow_file_transfer,
            allow_desktop_preview: snap.config.allow_desktop_preview,
            access_password: snap.config.access_password.clone(),
            desktop_port: snap.config.desktop_port,
            default_scale_mode: scale_mode_key(snap.config.default_scale_mode),
            auto_check_updates: snap.config.auto_check_updates,
            update_repo: snap.config.update_repo.clone(),
            update_mirror_prefix: snap.config.update_mirror_prefix.clone(),
            close_to_tray: snap.config.close_to_tray,
            privacy_mode_default: snap.config.privacy_mode_default,
            auto_lock_on_disconnect: snap.config.auto_lock_on_disconnect,
            auto_virtual_display: snap.config.auto_virtual_display,
            config_path: AppConfig::config_path().display().to_string(),
            default_repo_hint,
        },
        service: ServiceInfoDto {
            supported: snap.win_service_state != WindowsServiceState::Unsupported,
            state: svc_state_str,
            active: snap.win_service_state.is_active(),
            installed: snap.win_service_state.is_installed(),
            badge_text: svc_badge_txt,
            badge_tone: svc_badge_tone,
            platform_label: service::platform_service_label(),
            service_config_path: AppConfig::service_config_path().display().to_string(),
            service_log_path: AppConfig::service_log_path().display().to_string(),
        },
        update,
        peers,
        sessions,
        pending_connect,
        doctor_summary: snap.last_doctor_summary.clone(),
        toast: snap.toast.as_ref().map(|(m, e)| ToastDto {
            message: m.clone(),
            is_error: *e,
        }),
        macos_permissions: query_macos_permissions(),
    }
}

fn query_macos_permissions() -> Option<MacOsPermissionsDto> {
    #[cfg(target_os = "macos")]
    {
        Some(MacOsPermissionsDto {
            screen_recording: my_remote_media::macos_capture::has_screen_capture_access(),
            accessibility: my_remote_input::macos::is_accessibility_trusted(),
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

fn peer_to_dto(peer: &PeerCardModel, connected_session_id: Option<u64>) -> PeerDto {
    let (os_kind, os_label) = os_kind_and_label(&peer.os_hint);
    let rtt = peer
        .rtt_ms
        .map(|r| {
            if r >= 10.0 && (r - r.round()).abs() < 0.05 {
                format!(" {:.0}ms", r)
            } else {
                format!(" {:.1}ms", r)
            }
        })
        .unwrap_or_default();
    let bars = rtt_bars(peer.rtt_ms);
    let (link_tone, signal_bars, link_label) = if !peer.online {
        ("muted", 0, "离线记忆".to_string())
    } else {
        match &peer.link_mode {
            Some(LinkMode::LanDirect) => ("cyan", bars, format!("局域网{rtt}")),
            Some(LinkMode::P2pDirect) => ("green", bars, format!("P2P{rtt}")),
            Some(LinkMode::MeshRelay { .. }) | Some(LinkMode::CloudRelay { .. }) => {
                ("amber", bars.min(2), format!("中继{rtt}"))
            }
            _ => ("accent", bars, format!("在线就绪{rtt}")),
        }
    };
    let proto_meta = if !peer.protos.is_empty() {
        let joined = peer
            .protos
            .iter()
            .take(2)
            .map(|s| s.to_uppercase())
            .collect::<Vec<_>>()
            .join("/");
        format!("4:4:4 · {joined}")
    } else {
        "4:4:4 · QUIC".to_string()
    };
    PeerDto {
        alias: String::new(),
        hostname: peer.hostname.clone(),
        virtual_ipv4: peer.virtual_ipv4.clone(),
        os_kind,
        os_label,
        online: peer.online,
        link_label,
        link_tone,
        signal_bars,
        nat_label: compact_nat_label(&peer.nat_type),
        proto_meta,
        connected_session_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_macos_permission_ipc_command() {
        let cmd: WebIpcCommand = serde_json::from_str(
            r#"{"cmd":"request_macos_permission","kind":"accessibility"}"#,
        )
        .expect("valid request_macos_permission json");
        match cmd {
            WebIpcCommand::RequestMacosPermission { kind } => {
                assert_eq!(kind, "accessibility");
            }
            other => panic!("unexpected variant: {other:?}"),
        }
    }

    #[test]
    fn deserializes_cert_changed_ipc_commands() {
        let trust: WebIpcCommand = serde_json::from_str(
            r#"{"cmd":"trust_peer_and_reconnect","target_name":"qws-MacBook-Air.local","target_ip":"10.126.126.1","view_only":false}"#,
        )
        .expect("valid trust_peer_and_reconnect json");
        match trust {
            WebIpcCommand::TrustPeerAndReconnect {
                target_name,
                target_ip,
                view_only,
            } => {
                assert_eq!(target_name, "qws-MacBook-Air.local");
                assert_eq!(target_ip, "10.126.126.1");
                assert!(!view_only);
            }
            other => panic!("unexpected variant: {other:?}"),
        }

        let dismiss: WebIpcCommand =
            serde_json::from_str(r#"{"cmd":"dismiss_cert_changed"}"#).expect("valid dismiss json");
        assert!(matches!(dismiss, WebIpcCommand::DismissCertChanged));
    }

    #[test]
    fn desktop_preview_ipc_and_config_round_trip() {
        let cmd: WebIpcCommand = serde_json::from_str(
            r#"{"cmd":"request_desktop_preview","target_ip":"10.126.126.7"}"#,
        )
        .expect("valid request_desktop_preview json");
        assert!(matches!(
            cmd,
            WebIpcCommand::RequestDesktopPreview { ref target_ip } if target_ip == "10.126.126.7"
        ));

        let snap = EngineUiSnapshot::new(AppConfig::default());
        let payload = build_hub_payload(&snap, ThemeMode::Dark, false, AccentPreset::Blue, false, false);
        let json = serde_json::to_value(&payload).expect("payload serializes");
        assert_eq!(json["config"]["allow_desktop_preview"], serde_json::Value::Bool(true));
    }
}
