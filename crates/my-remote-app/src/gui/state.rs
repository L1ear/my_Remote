//! 前端界面局部状态：外观偏好持久化（`ui_prefs.json`）、远控悬浮 HUD 状态与远控输入控制状态

use super::theme::AccentPreset;
use crate::config::{AppConfig, ScaleMode};
use egui::{Pos2, Vec2};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// 界面主题偏好：深色 / 浅色 / 跟随系统
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}

/// 纯界面偏好（与网络/被控配置解耦，单独存放在 `config.json` 同目录的 `ui_prefs.json`）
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

/// 主工作台与远控窗口共享的外观偏好状态
#[derive(Debug, Clone, Copy)]
pub struct AppearanceState {
    pub theme_mode: ThemeMode,
    pub accent: AccentPreset,
    pub system_dark: bool,
}

impl AppearanceState {
    pub fn load_with_system_dark(system_dark: bool) -> Self {
        let prefs = UiPrefs::load();
        Self {
            theme_mode: prefs.theme_mode,
            accent: prefs.accent,
            system_dark,
        }
    }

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

/// 远控窗口自绘状态顶栏触发的窗口操作（由事件循环在本帧末尾执行）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowCmd {
    Drag,
    Minimize,
    ToggleMaximize,
    Close,
    Resize(winit::window::ResizeDirection),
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
    /// 是否展开「远端隐私与自动锁屏」安全浮层面板
    pub show_privacy: bool,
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
            show_privacy: false,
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
        self.show_privacy = false;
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

/// 独立远控桌面窗口的局部交互与叠加层状态
pub struct UiLocalState {
    pub remote_monitor_id: Option<u32>,
    pub(super) display_tabs: Option<super::display_tabs::DisplayTabs>,
    pub(super) display_tab_action: Option<super::display_tabs::DisplayTabAction>,
    pub hud: HudState,
    pub scale_mode: ScaleMode,
    /// 远控聚焦时是否接管全局快捷键（F1~F12 / Win / Alt+Tab 直达远端；本地全屏/缩放改用 Ctrl+Alt+F11/F10）
    pub capture_hotkeys: bool,
    pub persisted_scale_mode: ScaleMode,
    pub persisted_capture_hotkeys: bool,
    pub pan_mode: bool,
    pub pan_origin: [i32; 2],
    pub middle_dragging: bool,
    pub last_drag_pos: Option<(f64, f64)>,
    pub pointer_px: Option<(f64, f64)>,
    pub focused: bool,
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
    /// Windows 低级键盘钩子实时诊断状态（用于 HUD 工具提示与故障可见化）
    pub win_hook_installed: bool,
    pub win_hook_intercepted: u64,
    pub win_hook_leaked: u64,
    pub win_hook_error: Option<String>,
}

impl UiLocalState {
    /// The session HUD can hold widget focus while the native viewer still owns
    /// system shortcut capture.
    pub fn captures_system_hotkeys(&self, view_only: bool) -> bool {
        self.focused && self.capture_hotkeys && !self.pan_mode && !view_only
    }

    pub fn new_session(
        cfg: &AppConfig,
        peer_ip: Option<&str>,
        appearance: AppearanceState,
    ) -> Self {
        let mut hud = HudState::default();
        hud.reset_for_session();
        let peer = peer_ip.and_then(|ip| cfg.find_saved_peer(ip));
        let scale_mode = peer
            .and_then(|p| p.scale_mode)
            .unwrap_or(cfg.default_scale_mode);
        let capture_hotkeys = peer
            .and_then(|p| p.capture_hotkeys)
            .unwrap_or(cfg.default_capture_hotkeys);
        Self {
            hud,
            scale_mode,
            capture_hotkeys,
            persisted_scale_mode: scale_mode,
            persisted_capture_hotkeys: capture_hotkeys,
            pan_mode: false,
            pan_origin: [0, 0],
            middle_dragging: false,
            last_drag_pos: None,
            pointer_px: None,
            focused: true,
            custom_cursor_tex: None,
            request_toggle_fullscreen: false,
            request_exit_fullscreen: false,
            theme_mode: appearance.theme_mode,
            accent: appearance.accent,
            system_dark: appearance.system_dark,
            window_cmd: None,
            remote_monitor_id: None,
            display_tabs: Some(super::display_tabs::DisplayTabs::default()),
            display_tab_action: None,
            window_maximized: false,
            win_hook_installed: true,
            win_hook_intercepted: 0,
            win_hook_leaked: 0,
            win_hook_error: None,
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
}
