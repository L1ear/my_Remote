//! 本地持久化配置、设备记忆与同私人网络免密/短密码鉴权令牌派生

use anyhow::Result;
use my_remote_proto::LinkMode;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub const NEED_PASSWORD_MARKER: &str = "NEED_PASSWORD";

static ACTIVE_HOST_CONFIG_PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScaleMode {
    /// 自适应等比缩放（默认，完整显示远端画面，保留比例）
    Fit,
    /// 铺满窗口（拉伸占满整个查看窗口，无黑边）
    Stretch,
    /// 1:1 原始物理像素（写代码极致无损锐利，超屏可平移）
    OneToOne,
    /// 自由缩放倍率（百分比 25%~300%，居中显示，超屏可中键拖拽/方向键平移）
    CustomPercent(u16),
}

impl ScaleMode {
    pub fn short_label(self) -> String {
        match self {
            ScaleMode::Fit => "自适应".to_string(),
            ScaleMode::Stretch => "铺满".to_string(),
            ScaleMode::OneToOne => "1:1".to_string(),
            ScaleMode::CustomPercent(pct) => format!("{}%", pct.clamp(25, 300)),
        }
    }

    pub fn supports_pan(self) -> bool {
        matches!(self, ScaleMode::OneToOne | ScaleMode::CustomPercent(_))
    }
}

impl Default for ScaleMode {
    fn default() -> Self {
        Self::Fit
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedPeer {
    pub hostname: String,
    pub virtual_ipv4: String,
    pub os_hint: String,
    pub last_rtt_ms: Option<f64>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub network_name: String,
    pub network_secret: String,
    /// 为空则由 EasyTier DHCP 自动分配；也可填固定网段如 "10.126.126.2/24"
    pub virtual_ipv4: String,
    pub bootstrap_peers: Vec<String>,
    /// 手动常驻局域网组网开关（关闭时仅在需要远控或允许被控时以 lazy_p2p 轻量待机）
    pub always_on_mesh: bool,
    /// 允许同网设备连入控制本机（开启后会保活 1 条轻量信令并监听 21180，空闲 0 打洞）
    pub allow_incoming: bool,
    /// false = 同私人网络默认免密一键直连；true = 需额外输入 6~8 位固定访问密码
    pub require_access_password: bool,
    pub access_password: String,
    pub desktop_port: u16,
    #[serde(default)]
    pub assistance_server: String,
    pub default_scale_mode: ScaleMode,
    pub saved_peers: Vec<SavedPeer>,
    /// 启动时自动在后台检查 GitHub Releases 新版本（静默零打扰）
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
    /// 自定义 GitHub 更新仓库（格式 `owner/repo`；留空时自动使用编译期注入的 GitHub 仓库）
    #[serde(default)]
    pub update_repo: String,
    /// 可选国内下载加速镜像前缀（如 `https://gh-proxy.com/`；留空时直连 GitHub）
    #[serde(default)]
    pub update_mirror_prefix: String,
    /// 点击窗口右上角关闭按钮时最小化隐藏到系统托盘（默认 true，保持后台待机常驻）
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    /// 被控时默认开启「隐私屏保」（远控建立后隐藏本机所有物理屏幕画面并拦截现场误触，默认 false）
    #[serde(default)]
    pub privacy_mode_default: bool,
    /// 远控会话结束（含主动断开、主控崩溃或网络超时）后自动锁定本机系统桌面（默认 false）
    #[serde(default)]
    pub auto_lock_on_disconnect: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            network_name: String::new(),
            network_secret: String::new(),
            virtual_ipv4: String::new(),
            bootstrap_peers: vec!["tcp://dreamlife.indevs.in:11010".to_string()],
            always_on_mesh: false,
            allow_incoming: true,
            require_access_password: false,
            access_password: String::new(),
            desktop_port: my_remote_net::quic_transport::DEFAULT_QUIC_PORT,
            assistance_server: String::new(),
            default_scale_mode: ScaleMode::Fit,
            saved_peers: Vec::new(),
            auto_check_updates: true,
            update_repo: String::new(),
            update_mirror_prefix: String::new(),
            close_to_tray: true,
            privacy_mode_default: false,
            auto_lock_on_disconnect: false,
        }
    }
}

impl AppConfig {
    pub fn assistance_endpoint(&self) -> &str {
        let configured = self.assistance_server.trim();
        if configured.is_empty() {
            option_env!("LUCIDESK_ASSISTANCE_URL").unwrap_or_default()
        } else {
            configured
        }
    }

    pub fn has_network_credentials(&self) -> bool {
        !self.network_name.trim().is_empty() && !self.network_secret.trim().is_empty()
    }

    pub fn config_path() -> PathBuf {
        #[cfg(windows)]
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        #[cfg(target_os = "macos")]
        let base = std::env::var_os("HOME")
            .map(|h| PathBuf::from(h).join("Library/Application Support"))
            .unwrap_or_else(|| PathBuf::from("."));
        #[cfg(all(unix, not(target_os = "macos")))]
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(|| PathBuf::from("."));

        base.join("my_Remote").join("config.json")
    }

    /// 机器级共享目录：
    /// - Windows: `%ProgramData%\my_Remote`（LocalSystem 服务与桌面 GUI 共享）
    /// - macOS: `/Library/Application Support/my_Remote`（LaunchDaemon 与用户 GUI 共享）
    /// - Linux: `/etc/my_Remote`（systemd 守护服务与桌面 GUI 共享）
    pub fn service_data_dir() -> PathBuf {
        #[cfg(windows)]
        let base = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        #[cfg(target_os = "macos")]
        let base = PathBuf::from("/Library/Application Support");
        #[cfg(all(unix, not(target_os = "macos")))]
        let base = PathBuf::from("/etc");
        base.join("my_Remote")
    }

    pub fn service_config_path() -> PathBuf {
        Self::service_data_dir().join("config.json")
    }

    pub fn service_status_path() -> PathBuf {
        Self::service_data_dir().join("service_status.json")
    }

    pub fn service_worker_status_path() -> PathBuf {
        Self::service_data_dir().join("worker_status.json")
    }

    pub fn service_log_path() -> PathBuf {
        Self::service_data_dir().join("service.log")
    }

    pub fn load_from(path: &Path) -> Self {
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(cfg) = serde_json::from_str::<Self>(&text) {
                return cfg;
            }
        }
        Self::default()
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.exists() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let json = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        // 若父目录为 root/SYSTEM 只读目录但目标 config.json 已授权当前用户可写，
        // 创建 .tmp 会失败，此时自动回退为直接覆写目标文件，保证普通用户 GUI 也能无缝同步服务配置。
        match std::fs::write(&tmp, &json) {
            Ok(()) => {
                if std::fs::rename(&tmp, path).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                    std::fs::write(path, json)?;
                }
            }
            Err(_) => {
                std::fs::write(path, json)?;
            }
        }
        Ok(())
    }

    pub fn load() -> Self {
        Self::load_from(&Self::config_path())
    }

    /// 供被控端新会话动态读取最新隐私与锁屏默认策略（服务助手进程优先读取共享服务配置，支持免重启热生效）
    pub fn load_effective_for_host() -> Self {
        if let Some(p) = ACTIVE_HOST_CONFIG_PATH.get() {
            return Self::load_from(p);
        }
        Self::load()
    }

    pub fn set_active_host_config_path(path: PathBuf) {
        let _ = ACTIVE_HOST_CONFIG_PATH.set(path);
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::config_path())
    }

    /// 若机器级系统服务配置文件已存在，静默将最新配置同步过去，供后台服务 2 秒内热重载
    pub fn sync_to_service_config_if_present(&self) {
        let svc_path = Self::service_config_path();
        if svc_path.exists() {
            let _ = self.save_to(&svc_path);
        }
    }

    pub fn upsert_saved_peer(
        &mut self,
        hostname: &str,
        virtual_ipv4: &str,
        os_hint: &str,
        rtt_ms: Option<f64>,
    ) {
        if virtual_ipv4.is_empty() {
            return;
        }
        if let Some(existing) = self
            .saved_peers
            .iter_mut()
            .find(|p| p.virtual_ipv4 == virtual_ipv4)
        {
            if !hostname.is_empty() {
                existing.hostname = hostname.to_string();
            }
            if !os_hint.is_empty() {
                existing.os_hint = os_hint.to_string();
            }
            if rtt_ms.is_some() {
                existing.last_rtt_ms = rtt_ms;
            }
        } else {
            self.saved_peers.push(SavedPeer {
                hostname: if hostname.is_empty() {
                    virtual_ipv4.to_string()
                } else {
                    hostname.to_string()
                },
                virtual_ipv4: virtual_ipv4.to_string(),
                os_hint: os_hint.to_string(),
                last_rtt_ms: rtt_ms,
            });
        }
    }
}

/// 派生同私人网络鉴权令牌（共用网络名 + 密钥，叠加可选 6~8 位固定访问密码）
pub fn derive_mesh_auth_token(
    network_name: &str,
    network_secret: &str,
    access_password: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"my-remote-mesh-auth-v1:");
    hasher.update(network_name.trim().as_bytes());
    hasher.update(b":");
    hasher.update(network_secret.trim().as_bytes());
    hasher.update(b":");
    hasher.update(access_password.trim().as_bytes());
    format!("{:x}", hasher.finalize())
}

pub fn local_hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| format!("{:?}-Host", my_remote_proto::PlatformOs::current()))
}

/// 根据主机名启发式识别对端系统（用于设备卡片图标展示）
pub fn guess_os_from_hostname(hostname: &str) -> &'static str {
    let lower = hostname.to_lowercase();
    if lower.contains("mac") || lower.contains("imac") || lower.contains("mbp") {
        "macOS"
    } else if lower.contains("ubuntu")
        || lower.contains("debian")
        || lower.contains("arch")
        || lower.contains("linux")
    {
        "Linux"
    } else {
        "Windows"
    }
}

/// 系统服务同步给桌面 GUI 的单个在线节点快照
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServicePeerSnapshot {
    pub hostname: String,
    pub virtual_ipv4: String,
    pub os_hint: String,
    pub link_mode: LinkMode,
    pub rtt_ms: Option<f64>,
    #[serde(default)]
    pub nat_type: String,
    #[serde(default)]
    pub protos: Vec<String>,
}

/// Windows Session 0 系统服务定期写入 %ProgramData%\my_Remote\service_status.json 的实时状态，
/// 供普通桌面 GUI 零冲突展示本机虚拟 IP、NAT 类型、在线设备列表与当前被控状态。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServiceLiveStatus {
    pub updated_unix_secs: u64,
    pub virtual_ipv4: Option<String>,
    pub nat_type: String,
    pub my_hostname: String,
    pub lazy_p2p: bool,
    pub allow_incoming: bool,
    pub require_access_password: bool,
    pub host_addr: Option<String>,
    pub active_console_session: Option<u32>,
    pub peers: Vec<ServicePeerSnapshot>,
    pub last_error: Option<String>,
}

impl ServiceLiveStatus {
    pub fn load_fresh(max_age_secs: u64) -> Option<Self> {
        let text = std::fs::read_to_string(AppConfig::service_status_path()).ok()?;
        let parsed: Self = serde_json::from_str(&text).ok()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if now.saturating_sub(parsed.updated_unix_secs) <= max_age_secs {
            Some(parsed)
        } else {
            None
        }
    }

    pub fn save(&self) {
        let path = AppConfig::service_status_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string(self) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, &json).is_ok() && std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
                let _ = std::fs::write(&path, json);
            }
        }
    }
}

/// Session-N SYSTEM 被控助手实时写入的当前被控会话状态
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkerLiveStatus {
    pub updated_unix_secs: u64,
    pub listening_addr: Option<String>,
    pub under_control_client: Option<String>,
    pub under_control_peer: Option<String>,
    pub last_error: Option<String>,
}

impl WorkerLiveStatus {
    pub fn load_fresh(max_age_secs: u64) -> Option<Self> {
        let text = std::fs::read_to_string(AppConfig::service_worker_status_path()).ok()?;
        let parsed: Self = serde_json::from_str(&text).ok()?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if now.saturating_sub(parsed.updated_unix_secs) <= max_age_secs {
            Some(parsed)
        } else {
            None
        }
    }

    pub fn save(&self) {
        let path = AppConfig::service_worker_status_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string(self) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, &json).is_ok() && std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
                let _ = std::fs::write(&path, json);
            }
        }
    }
}
