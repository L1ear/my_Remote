//! 本地持久化配置、设备记忆与同私人网络免密/短密码鉴权令牌派生

use anyhow::{Context, Result};
use my_remote_common::atomic_file::{
    read_to_string_atomic, write_atomic_preserving_acl, AtomicWriteOptions,
};
use my_remote_proto::{ColorMode, LinkMode, StreamQuality};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const NEED_PASSWORD_MARKER: &str = "NEED_PASSWORD";

static ACTIVE_HOST_CONFIG_PATH: OnceLock<PathBuf> = OnceLock::new();
static LAST_GOOD_CONFIGS: OnceLock<Mutex<HashMap<PathBuf, AppConfig>>> = OnceLock::new();

fn last_good_cache() -> &'static Mutex<HashMap<PathBuf, AppConfig>> {
    LAST_GOOD_CONFIGS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn cache_last_good_config(path: &Path, cfg: &AppConfig) {
    if let Ok(mut map) = last_good_cache().lock() {
        map.insert(path.to_path_buf(), cfg.clone());
    }
}

fn get_cached_last_good_config(path: &Path) -> Option<AppConfig> {
    last_good_cache()
        .lock()
        .ok()
        .and_then(|map| map.get(path).cloned())
}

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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SavedPeer {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub alias: String,
    pub hostname: String,
    pub virtual_ipv4: String,
    pub os_hint: String,
    pub last_rtt_ms: Option<f64>,
    /// 记忆对该设备最近使用的本地画面缩放模式
    #[serde(default)]
    pub scale_mode: Option<ScaleMode>,
    /// 记忆对该设备最近使用的串流画质模式（极速 4:4:4 / 纯无损 4:4:4 / 极速视频 4:2:0）
    #[serde(default)]
    pub color_mode: Option<ColorMode>,
    /// 按远端屏幕编号记忆串流目标码率和采集帧率上限
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub stream_qualities: HashMap<u32, StreamQuality>,
    /// 记忆对该设备最近使用的全局热键透传状态
    #[serde(default)]
    pub capture_hotkeys: Option<bool>,
    /// 记忆上次控制该设备时设置的「隐私屏保」开关偏好（重连自动同步恢复）
    #[serde(default)]
    pub privacy_curtain: Option<bool>,
    /// 记忆上次控制该设备时设置的「断开连接自动锁屏」开关偏好（重连自动同步恢复）
    #[serde(default)]
    pub auto_lock_on_disconnect: Option<bool>,
    /// 记忆上次控制该设备时设置的「断开连接自动恢复原显示设置」偏好
    #[serde(default)]
    pub restore_display_on_disconnect: Option<bool>,
    /// 记忆上次控制该设备时设置的「拖窗仅显示线框」偏好
    #[serde(default)]
    pub drag_wireframe: Option<bool>,
    /// 记忆对该设备是否开启「连接时自动启用虚拟屏适配本机分辨率」偏好
    #[serde(default)]
    pub auto_exclusive_virtual_display: Option<bool>,
    /// 私人网络设备持久 TLS 身份证书指纹（首次通过私人网络 CA 校验后自动钉扎，防止后续 IP 复用或中间人伪造）
    #[serde(default)]
    pub cert_fingerprint: Option<String>,
    /// 记忆对该设备是否开启远端系统扬声器声音（默认开启）
    #[serde(default)]
    pub remote_speaker_enabled: Option<bool>,
    /// 记忆对该设备是否开启「被控端本机静音」
    #[serde(default)]
    pub mute_host_speaker: Option<bool>,
    /// 记忆对该设备的本地扬声器播放音量 (0..=100)
    #[serde(default)]
    pub remote_speaker_volume: Option<u8>,
}

fn default_true() -> bool {
    true
}

pub fn display_label(raw: &str) -> String {
    raw.trim().chars().filter(|c| !c.is_control()).take(32).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub device_name: String,
    pub network_name: String,
    pub network_secret: String,
    /// 为空则由 EasyTier DHCP 自动分配；也可填固定网段如 "10.126.126.2/24"
    pub virtual_ipv4: String,
    pub bootstrap_peers: Vec<String>,
    /// 手动常驻局域网组网开关（关闭时仅在需要远控或允许被控时以 lazy_p2p 轻量待机）
    pub always_on_mesh: bool,
    /// 允许同网设备连入控制本机（开启后会保活 1 条轻量信令并监听 21180，空闲 0 打洞）
    pub allow_incoming: bool,
    /// Allow authenticated desktop clients to browse and transfer local files.
    #[serde(default)]
    pub allow_file_transfer: bool,
    /// 允许同私人网络已通过鉴权的设备在设备列表中查看本机桌面缩略图预览（默认 true）
    #[serde(default = "default_true")]
    pub allow_desktop_preview: bool,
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
    /// 主控端默认串流画质偏好（在会话顶栏切换后自动记忆）
    #[serde(default)]
    pub default_color_mode: Option<ColorMode>,
    /// 主控端默认全局热键透传偏好（默认 true，在会话顶栏切换后自动记忆）
    #[serde(default = "default_true")]
    pub default_capture_hotkeys: bool,
    /// Windows 被控端检测到物理显示器关闭/无显示器时自动挂载 Parsec 虚拟屏防止黑屏（默认 true）
    #[serde(default = "default_true")]
    pub auto_virtual_display: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            device_name: String::new(),
            network_name: String::new(),
            network_secret: String::new(),
            virtual_ipv4: String::new(),
            bootstrap_peers: vec!["tcp://dreamlife.indevs.in:11010".to_string()],
            always_on_mesh: false,
            allow_incoming: true,
            allow_file_transfer: false,
            allow_desktop_preview: true,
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
            default_color_mode: None,
            default_capture_hotkeys: true,
            auto_virtual_display: true,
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

    pub fn mobile_relay_endpoint(&self) -> &str {
        let published = option_env!("LUCIDESK_MOBILE_RELAY_URL").unwrap_or_default().trim();
        if published.is_empty() {
            self.assistance_endpoint()
        } else {
            published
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

    pub fn service_update_ipc_path() -> PathBuf {
        Self::service_data_dir().join("service_update_ipc.json")
    }

    pub fn service_update_staging_root() -> PathBuf {
        Self::service_data_dir().join("update_staging")
    }

    /// 严格区分「文件不存在 (`Ok(None)`)」与「I/O 失败或 JSON 损坏 (`Err`)」。
    pub fn try_load_from_detailed(path: &Path) -> Result<Option<Self>> {
        let Some(text) = read_to_string_atomic(path)? else {
            return Ok(None);
        };
        let parsed = serde_json::from_str::<Self>(&text)
            .with_context(|| format!("解析配置 JSON 失败: {}", path.display()))?;
        cache_last_good_config(path, &parsed);
        Ok(Some(parsed))
    }

    pub fn try_load_from(path: &Path) -> Option<Self> {
        match Self::try_load_from_detailed(path) {
            Ok(Some(cfg)) => Some(cfg),
            Ok(None) => None,
            Err(e) => {
                tracing::warn!("读取或解析配置文件失败，拒绝使用损坏数据 ({}): {e:#}", path.display());
                None
            }
        }
    }

    /// 供守护服务主循环使用的抗损坏加载器：
    /// - 正常读取时刷新 `last_good`；
    /// - 文件确实不存在时清空 `last_good` 并返回默认空配置；
    /// - 若文件解析失败或遇到瞬态读取异常，**保留上一次有效配置并打告警日志，绝不回退为空默认配置杀死运行中的远控会话！**
    pub fn load_or_keep(path: &Path, last_good: &mut Option<Self>) -> Self {
        match Self::try_load_from_detailed(path) {
            Ok(Some(cfg)) => {
                *last_good = Some(cfg.clone());
                cfg
            }
            Ok(None) => {
                *last_good = None;
                Self::default()
            }
            Err(e) => {
                if let Some(prev) = last_good.as_ref().cloned().or_else(|| get_cached_last_good_config(path)) {
                    tracing::warn!(
                        "配置文件读取/解析异常 ({})，继续保留上一次有效配置防止误杀远控会话: {e:#}",
                        path.display()
                    );
                    *last_good = Some(prev.clone());
                    prev
                } else {
                    tracing::warn!(
                        "配置文件读取/解析异常且尚无历史有效缓存 ({}): {e:#}",
                        path.display()
                    );
                    Self::default()
                }
            }
        }
    }

    pub fn load_from(path: &Path) -> Self {
        match Self::try_load_from_detailed(path) {
            Ok(Some(cfg)) => cfg,
            Ok(None) => Self::default(),
            Err(e) => {
                if let Some(prev) = get_cached_last_good_config(path) {
                    tracing::warn!(
                        "配置文件读取/解析异常 ({})，回退至上次有效缓存而非空默认配置: {e:#}",
                        path.display()
                    );
                    prev
                } else {
                    tracing::warn!(
                        "配置文件读取/解析异常 ({})，暂无有效缓存可用: {e:#}",
                        path.display()
                    );
                    Self::default()
                }
            }
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        let json = serde_json::to_string_pretty(self)?;
        write_atomic_preserving_acl(path, json.as_bytes(), AtomicWriteOptions::config_private())?;
        cache_last_good_config(path, self);
        Ok(())
    }

    pub fn load() -> Self {
        let user_path = Self::config_path();
        let svc_path = Self::service_config_path();
        let mut cfg = Self::load_from(&user_path);

        // 若后台系统服务配置（如 Windows ProgramData\my_Remote\config.json）可读且在被控会话期间更新了
        // 隐私屏保或断连自动锁屏默认值（mtime 新于用户配置），启动时自动合并回用户配置，防止后续保存将其冲掉！
        if svc_path != user_path && svc_path.is_file() {
            let Some(svc_cfg) = Self::try_load_from(&svc_path) else {
                return cfg;
            };
            if !user_path.is_file() && svc_cfg.has_network_credentials() {
                let _ = svc_cfg.save_to(&user_path);
                return svc_cfg;
            }
            let svc_mtime = std::fs::metadata(&svc_path).and_then(|m| m.modified()).ok();
            let usr_mtime = std::fs::metadata(&user_path).and_then(|m| m.modified()).ok();
            if let (Some(sm), Some(um)) = (svc_mtime, usr_mtime) {
                if sm > um {
                    let mut changed = false;
                    if cfg.privacy_mode_default != svc_cfg.privacy_mode_default {
                        cfg.privacy_mode_default = svc_cfg.privacy_mode_default;
                        changed = true;
                    }
                    if cfg.auto_lock_on_disconnect != svc_cfg.auto_lock_on_disconnect {
                        cfg.auto_lock_on_disconnect = svc_cfg.auto_lock_on_disconnect;
                        changed = true;
                    }
                    if !cfg.has_network_credentials() && svc_cfg.has_network_credentials() {
                        cfg.network_name = svc_cfg.network_name;
                        cfg.network_secret = svc_cfg.network_secret;
                        changed = true;
                    }
                    if changed {
                        let _ = cfg.save_to(&user_path);
                    }
                }
            }
        }
        cfg
    }

    /// 供被控端新会话动态读取最新隐私与锁屏默认策略（服务助手进程优先读取共享服务配置，支持免重启热生效）
    pub fn load_effective_for_host() -> Self {
        if let Some(p) = ACTIVE_HOST_CONFIG_PATH.get() {
            return Self::load_from(p);
        }
        let svc_path = Self::service_config_path();
        let usr_path = Self::config_path();
        if svc_path.is_file() {
            let svc_mtime = std::fs::metadata(&svc_path).and_then(|m| m.modified()).ok();
            let usr_mtime = std::fs::metadata(&usr_path).and_then(|m| m.modified()).ok();
            if usr_mtime.is_none_or(|um| svc_mtime.is_some_and(|sm| sm >= um)) {
                return Self::load_from(&svc_path);
            }
        }
        Self::load()
    }

    /// 被控端在远控会话内收到主控切换「隐私屏保 / 断连自动锁屏」时立即持久化到本机配置，下次被控自动记住
    pub fn persist_host_privacy_prefs(
        privacy_curtain: Option<bool>,
        auto_lock_on_disconnect: Option<bool>,
    ) {
        if privacy_curtain.is_none() && auto_lock_on_disconnect.is_none() {
            return;
        }
        let mut target_paths: Vec<PathBuf> = Vec::new();
        if let Some(active) = ACTIVE_HOST_CONFIG_PATH.get() {
            target_paths.push(active.clone());
        }
        let svc_path = Self::service_config_path();
        if svc_path.is_file() && !target_paths.iter().any(|p| p == &svc_path) {
            target_paths.push(svc_path);
        }
        let usr_path = Self::config_path();
        if (usr_path.is_file() || target_paths.is_empty())
            && !target_paths.iter().any(|p| p == &usr_path)
        {
            target_paths.push(usr_path);
        }
        for path in target_paths {
            let mut cfg = match Self::try_load_from_detailed(&path) {
                Ok(Some(c)) => c,
                Ok(None) => Self::default(),
                Err(e) => {
                    tracing::warn!(
                        "跳过写入隐私偏好：现有配置文件读取/解析失败，拒绝以默认空配置覆盖 ({}): {e:#}",
                        path.display()
                    );
                    continue;
                }
            };
            let mut dirty = false;
            if let Some(curtain) = privacy_curtain {
                if cfg.privacy_mode_default != curtain {
                    cfg.privacy_mode_default = curtain;
                    dirty = true;
                }
            }
            if let Some(lock) = auto_lock_on_disconnect {
                if cfg.auto_lock_on_disconnect != lock {
                    cfg.auto_lock_on_disconnect = lock;
                    dirty = true;
                }
            }
            if dirty {
                let _ = cfg.save_to(&path);
            }
        }
    }

    #[allow(dead_code)]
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

    pub fn find_saved_peer(&self, virtual_ipv4: &str) -> Option<&SavedPeer> {
        if virtual_ipv4.is_empty() {
            return None;
        }
        self.saved_peers
            .iter()
            .find(|p| p.virtual_ipv4 == virtual_ipv4)
    }

    pub fn find_saved_peer_mut(&mut self, virtual_ipv4: &str) -> Option<&mut SavedPeer> {
        if virtual_ipv4.is_empty() {
            return None;
        }
        self.saved_peers
            .iter_mut()
            .find(|p| p.virtual_ipv4 == virtual_ipv4)
    }

    /// 插入或更新记忆节点；若新增节点或设备身份字段（主机名 / 系统类型 / 证书指纹）变更则返回 `true`。
    pub fn upsert_saved_peer(
        &mut self,
        hostname: &str,
        virtual_ipv4: &str,
        os_hint: &str,
        rtt_ms: Option<f64>,
    ) -> bool {
        if virtual_ipv4.is_empty() {
            return false;
        }
        if let Some(existing) = self
            .saved_peers
            .iter_mut()
            .find(|p| p.virtual_ipv4 == virtual_ipv4)
        {
            let mut identity_changed = false;
            let hostname_is_real = !hostname.is_empty() && hostname != virtual_ipv4;
            let existing_hostname_is_real =
                !existing.hostname.is_empty() && existing.hostname != virtual_ipv4;
            // A mesh display name is editable and OS hints are inferred from it.
            // Only the explicit certificate-change flow can replace a trusted pin.
            if (hostname_is_real || (!hostname.is_empty() && !existing_hostname_is_real))
                && existing.hostname != hostname
            {
                existing.hostname = hostname.to_string();
                identity_changed = true;
            }
            if !os_hint.is_empty()
                && (hostname_is_real || existing.os_hint.is_empty())
                && existing.os_hint != os_hint
            {
                existing.os_hint = os_hint.to_string();
                identity_changed = true;
            }
            if rtt_ms.is_some() {
                existing.last_rtt_ms = rtt_ms;
            }
            identity_changed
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
                ..SavedPeer::default()
            });
            true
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
        let text = read_to_string_atomic(&AppConfig::service_status_path()).ok()??;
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
        if let Ok(json) = serde_json::to_string(self) {
            if let Err(e) =
                write_atomic_preserving_acl(&path, json.as_bytes(), AtomicWriteOptions::status_public())
            {
                tracing::debug!("原子写入 service_status.json 失败: {e:#}");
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
        let text = read_to_string_atomic(&AppConfig::service_worker_status_path()).ok()??;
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_config_keeps_last_good_instead_of_wiping_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");

        let mut valid = AppConfig::default();
        valid.network_name = "team-prod".to_string();
        valid.network_secret = "top-secret-42".to_string();
        valid.allow_incoming = true;
        valid.save_to(&path).unwrap();

        let mut last_good: Option<AppConfig> = None;
        let first = AppConfig::load_or_keep(&path, &mut last_good);
        assert!(first.has_network_credentials());
        assert_eq!(first.network_name, "team-prod");

        // 模拟磁盘半写或外部损坏：绝不能回退到 AppConfig::default()（凭据为空）！
        std::fs::write(&path, r#"{"network_name": "truncated"#).unwrap();
        let kept = AppConfig::load_or_keep(&path, &mut last_good);
        assert!(kept.has_network_credentials());
        assert_eq!(kept.network_name, "team-prod");
        assert_eq!(kept.network_secret, "top-secret-42");

        // 即便直接调用 load_from，也命中该路径的历史有效缓存
        let kept_direct = AppConfig::load_from(&path);
        assert!(kept_direct.has_network_credentials());
        assert_eq!(kept_direct.network_name, "team-prod");

        // 恢复合法配置后立即可热重载最新值
        valid.network_name = "team-prod-v2".to_string();
        valid.save_to(&path).unwrap();
        let reloaded = AppConfig::load_or_keep(&path, &mut last_good);
        assert_eq!(reloaded.network_name, "team-prod-v2");

        // 明确删除文件时才返回默认配置
        std::fs::remove_file(&path).unwrap();
        let after_delete = AppConfig::load_or_keep(&path, &mut last_good);
        assert!(!after_delete.has_network_credentials());
    }

    #[test]
    fn concurrent_app_config_save_and_load_never_drops_credentials() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        let path = Arc::new(dir.path().join("config.json"));
        let mut base = AppConfig::default();
        base.network_name = "concurrent-net".to_string();
        base.network_secret = "concurrent-sec".to_string();
        base.save_to(&path).unwrap();

        let done = Arc::new(AtomicBool::new(false));
        let p_w = path.clone();
        let writer = std::thread::spawn(move || {
            for i in 0..50u16 {
                let mut c = base.clone();
                c.desktop_port = 21180 + (i % 10);
                c.save_to(&p_w).expect("atomic AppConfig::save_to failed");
            }
        });

        let p_r = path.clone();
        let done_r = done.clone();
        let reader = std::thread::spawn(move || {
            let mut last_good = None;
            let mut count = 0usize;
            while !done_r.load(Ordering::Acquire) {
                let c = AppConfig::load_or_keep(&p_r, &mut last_good);
                assert!(
                    c.has_network_credentials(),
                    "credentials disappeared during concurrent save_to!"
                );
                assert_eq!(c.network_name, "concurrent-net");
                count += 1;
            }
            assert!(count > 0);
        });

        writer.join().unwrap();
        done.store(true, Ordering::Release);
        reader.join().unwrap();
    }

    #[test]
    fn aliases_survive_rediscovery_and_do_not_change_broadcast_name() {
        let mut cfg = AppConfig::default();
        assert_eq!(display_label("  A\nB  "), "AB");
        assert_eq!(display_label(&"设".repeat(40)).chars().count(), 32);
        cfg.upsert_saved_peer("toony", "10.0.0.1", "", None);
        cfg.upsert_saved_peer("toony", "10.0.0.2", "", None);
        cfg.saved_peers[0].alias = "工作站".to_owned();
        cfg.upsert_saved_peer("new", "10.0.0.1", "", None);
        let s = serde_json::to_string(&cfg).unwrap();
        let copy: AppConfig = serde_json::from_str(&s).unwrap();
        assert_eq!(copy.saved_peers[0].alias, "工作站");
        assert_eq!(copy.saved_peers[0].hostname, "new");
        assert!(copy.saved_peers[1].alias.is_empty());
        assert!(copy.device_name.is_empty());
    }

    #[test]
    fn renames_and_raw_ip_connections_keep_the_peer_pin()
    {
        let mut cfg = AppConfig::default();
        assert!(cfg.upsert_saved_peer("qws-MacBook-Air.local", "10.126.126.1", "macOS", Some(2.0)));
        cfg.find_saved_peer_mut("10.126.126.1")
            .unwrap()
            .cert_fingerprint = Some("aaaa".repeat(16));

        // 仅 RTT 波动时不清空指纹，也不算身份变更
        assert!(!cfg.upsert_saved_peer("qws-MacBook-Air.local", "10.126.126.1", "macOS", Some(3.5)));
        assert_eq!(
            cfg.find_saved_peer("10.126.126.1")
                .unwrap()
                .cert_fingerprint
                .as_deref(),
            Some("aaaa".repeat(16).as_str())
        );

        // 用户直接输入裸 IP 发起快捷连接时，不覆盖已有真实主机名/系统，也不清空指纹
        assert!(!cfg.upsert_saved_peer("10.126.126.1", "10.126.126.1", "Windows", None));
        let peer = cfg.find_saved_peer("10.126.126.1").unwrap();
        assert_eq!(peer.hostname, "qws-MacBook-Air.local");
        assert_eq!(peer.os_hint, "macOS");
        assert_eq!(
            peer.cert_fingerprint.as_deref(),
            Some("aaaa".repeat(16).as_str())
        );

        // Unverified mesh metadata cannot clear a trusted fingerprint.
        assert!(cfg.upsert_saved_peer("CHINAMI-9UTFHL8", "10.126.126.1", "Windows", Some(1.5)));
        let swapped = cfg.find_saved_peer("10.126.126.1").unwrap();
        assert_eq!(swapped.hostname, "CHINAMI-9UTFHL8");
        assert_eq!(swapped.os_hint, "Windows");
        assert_eq!(swapped.cert_fingerprint.as_deref(), Some("aaaa".repeat(16).as_str()));
    }
}
