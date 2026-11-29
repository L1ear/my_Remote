//! 前端界面局部状态：导航页、设置草稿、悬浮 HUD 状态与输入控制状态

use super::theme::AccentPreset;
use crate::config::{AppConfig, ScaleMode};
use egui::{Pos2, Vec2};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavTab {
    Devices,
    Settings,
}

/// 设置页 6 分类子标签（与 ui_preview.html 一致）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    Network,
    Security,
    Display,
    Service,
    Updates,
    Appearance,
}

/// 界面主题偏好：深色 / 浅色 / 跟随系统
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}

/// 纯界面偏好（与网络/被控配置解耦，单独存放在 config.json 同目录的 ui_prefs.json）
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct UiPrefs {
    #[serde(default)]
    pub theme_mode: ThemeMode,
    #[serde(default)]
    pub accent: AccentPreset,
}

impl UiPrefs {
    fn path() -> std::path::PathBuf {
        AppConfig::config_path().with_file_name("ui_prefs.json")
    }

    pub fn load() -> Self {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }
}

/// 自绘标题栏触发的窗口操作（由事件循环在本帧末尾执行）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowCmd {
    Drag,
    Minimize,
    ToggleMaximize,
    Close,
    Resize(winit::window::ResizeDirection),
}

pub struct SettingsDraft {
    pub network_name: String,
    pub network_secret: String,
    pub show_secret: bool,
    pub virtual_ipv4: String,
    pub bootstrap_peers_text: String,
    pub require_access_password: bool,
    pub access_password: String,
    pub show_access_password: bool,
    pub desktop_port_text: String,
    pub default_scale_mode: ScaleMode,
    pub auto_check_updates: bool,
    pub update_repo: String,
    pub update_mirror_prefix: String,
    pub close_to_tray: bool,
    pub dirty: bool,
}

impl SettingsDraft {
    pub fn from_config(cfg: &AppConfig) -> Self {
        Self {
            network_name: cfg.network_name.clone(),
            network_secret: cfg.network_secret.clone(),
            show_secret: false,
            virtual_ipv4: cfg.virtual_ipv4.clone(),
            bootstrap_peers_text: cfg.bootstrap_peers.join("\n"),
            require_access_password: cfg.require_access_password,
            access_password: cfg.access_password.clone(),
            show_access_password: false,
            desktop_port_text: cfg.desktop_port.to_string(),
            default_scale_mode: cfg.default_scale_mode,
            auto_check_updates: cfg.auto_check_updates,
            update_repo: cfg.update_repo.clone(),
            update_mirror_prefix: cfg.update_mirror_prefix.clone(),
            close_to_tray: cfg.close_to_tray,
            dirty: false,
        }
    }

    pub fn apply_into(&self, base: &AppConfig) -> AppConfig {
        let mut out = base.clone();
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
        out.access_password = self.access_password.trim().to_string();
        if let Ok(port) = self.desktop_port_text.trim().parse::<u16>() {
            if port > 0 {
                out.desktop_port = port;
            }
        }
        out.default_scale_mode = self.default_scale_mode;
        out.auto_check_updates = self.auto_check_updates;
        out.update_repo = self.update_repo.trim().to_string();
        out.update_mirror_prefix = self.update_mirror_prefix.trim().to_string();
        out.close_to_tray = self.close_to_tray;
        out
    }

    pub fn port_valid(&self) -> bool {
        self.desktop_port_text
            .trim()
            .parse::<u16>()
            .map(|p| p > 0)
            .unwrap_or(false)
    }
}

/// 远控悬浮控制胶囊状态
pub struct HudState {
    /// true = 展开控制条；false = 极简胶囊标签
    pub expanded: bool,
    /// true = 固定高亮不自动淡出；false = 鼠标移开后平滑淡化
    pub pinned: bool,
    /// 是否展开实时性能统计浮层
    pub show_stats: bool,
    /// 是否展开「分辨率与缩放」综合浮层面板
    pub show_display: bool,
    /// 用户拖拽后的自定义左上角逻辑坐标；None 表示吸附顶部居中
    pub pos: Option<Pos2>,
    /// 最近一帧测量的悬浮条尺寸，用于视口边界钳制
    pub last_size: Vec2,
    /// 是否正在拖拽悬浮条
    pub dragging: bool,
    /// 延迟曲线历史样本（最多 32 点）
    pub rtt_history: VecDeque<f32>,
    last_sample: Option<Instant>,
    /// 点击「释放按键」后的反馈高亮截止时间戳（egui input time）
    pub release_flash_until: f64,
}

impl Default for HudState {
    fn default() -> Self {
        Self {
            expanded: true,
            pinned: false,
            show_stats: false,
            show_display: false,
            pos: None,
            last_size: Vec2::new(600.0, 40.0),
            dragging: false,
            rtt_history: VecDeque::with_capacity(32),
            last_sample: None,
            release_flash_until: -10.0,
        }
    }
}

impl HudState {
    pub fn reset_for_session(&mut self) {
        self.expanded = true;
        self.show_stats = false;
        self.show_display = false;
        self.pos = None;
        self.dragging = false;
        self.rtt_history.clear();
        self.last_sample = None;
        self.release_flash_until = -10.0;
    }

    pub fn record_rtt(&mut self, rtt_ms: f64) {
        let should_push = self
            .last_sample
            .map(|t| t.elapsed() >= Duration::from_millis(500))
            .unwrap_or(true);
        if should_push {
            self.last_sample = Some(Instant::now());
            if self.rtt_history.len() >= 32 {
                self.rtt_history.pop_front();
            }
            self.rtt_history.push_back((rtt_ms as f32).max(0.0));
        }
    }
}

pub struct UiLocalState {
    pub tab: NavTab,
    pub settings_tab: SettingsTab,
    pub draft: SettingsDraft,
    pub manual_ip: String,
    pub device_search: String,
    pub focus_search_req: bool,
    pub password_input: String,
    pub show_modal_password: bool,
    pub password_focused_once: bool,
    pub dismissed_doctor: Option<String>,
    pub dismissed_update_version: Option<String>,
    pub hud: HudState,
    pub scale_mode: ScaleMode,
    /// 远控聚焦时是否接管全局快捷键（F1~F12 / Win / Alt+Tab 直达远端；本地全屏/缩放改用 Ctrl+Alt+F11/F10）
    pub capture_hotkeys: bool,
    pub pan_mode: bool,
    pub pan_origin: [i32; 2],
    pub middle_dragging: bool,
    pub last_drag_pos: Option<(f64, f64)>,
    pub pointer_px: Option<(f64, f64)>,
    pub focused: bool,
    pub was_connected: bool,
    pub synced_generation: u64,
    /// 当前缓存的远端自定义光标 GPU 纹理（按 64-bit 内容哈希复用，断开会话时释放）
    pub custom_cursor_tex: Option<(u64, egui::TextureHandle)>,
    pub request_toggle_fullscreen: bool,
    pub request_exit_fullscreen: bool,
    /// 主题偏好、强调色与当前系统是否为深色（跟随系统时使用）
    pub theme_mode: ThemeMode,
    pub accent: AccentPreset,
    pub system_dark: bool,
    /// 自绘标题栏：本帧请求的窗口操作、窗口是否最大化
    pub window_cmd: Option<WindowCmd>,
    pub window_maximized: bool,
}

impl UiLocalState {
    pub fn new(cfg: &AppConfig) -> Self {
        let prefs = UiPrefs::load();
        Self {
            tab: NavTab::Devices,
            settings_tab: SettingsTab::Network,
            draft: SettingsDraft::from_config(cfg),
            manual_ip: String::new(),
            device_search: String::new(),
            focus_search_req: false,
            password_input: String::new(),
            show_modal_password: false,
            password_focused_once: false,
            dismissed_doctor: None,
            dismissed_update_version: None,
            hud: HudState::default(),
            scale_mode: cfg.default_scale_mode,
            capture_hotkeys: true,
            pan_mode: false,
            pan_origin: [0, 0],
            middle_dragging: false,
            last_drag_pos: None,
            pointer_px: None,
            focused: true,
            was_connected: false,
            synced_generation: 0,
            custom_cursor_tex: None,
            request_toggle_fullscreen: false,
            request_exit_fullscreen: false,
            theme_mode: prefs.theme_mode,
            accent: prefs.accent,
            system_dark: true,
            window_cmd: None,
            window_maximized: false,
        }
    }

    /// 当前实际生效的主题
    pub fn effective_light(&self) -> bool {
        match self.theme_mode {
            ThemeMode::Dark => false,
            ThemeMode::Light => true,
            ThemeMode::System => !self.system_dark,
        }
    }

    pub fn set_theme_mode(&mut self, mode: ThemeMode) {
        if self.theme_mode != mode {
            self.theme_mode = mode;
            UiPrefs {
                theme_mode: self.theme_mode,
                accent: self.accent,
            }
            .save();
        }
    }

    pub fn set_accent(&mut self, accent: AccentPreset) {
        if self.accent != accent {
            self.accent = accent;
            UiPrefs {
                theme_mode: self.theme_mode,
                accent: self.accent,
            }
            .save();
        }
    }
}
