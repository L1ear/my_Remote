//! 前端界面局部状态：外观偏好持久化（`ui_prefs.json`）、远控悬浮 HUD 状态与远控输入控制状态

use super::theme::AccentPreset;
use crate::config::{AppConfig, ScaleMode};
use egui::{Pos2, Vec2};
use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

/// 界面主题偏好：深色 / 浅色 / 跟随系统
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}

pub const DEFAULT_NET_OVERLAY_OPACITY_PCT: u8 = 50;
pub const MIN_NET_OVERLAY_OPACITY_PCT: u8 = 20;
pub const MAX_NET_OVERLAY_OPACITY_PCT: u8 = 80;

fn default_net_overlay_opacity_pct() -> u8 {
    DEFAULT_NET_OVERLAY_OPACITY_PCT
}

/// 纯界面偏好（与网络/被控配置解耦，单独存放在 `config.json` 同目录的 `ui_prefs.json`）
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UiPrefs {
    #[serde(default)]
    pub theme_mode: ThemeMode,
    #[serde(default)]
    pub accent: AccentPreset,
    /// UU 远程同款：是否在远控窗口右下角纯叠加显示极简网络状态 OSD（鼠标完全穿透）
    #[serde(default)]
    pub show_net_overlay: bool,
    /// 右下角网络状态 OSD 样式：false = 单行分段玻璃胶囊（默认），true = 双行紧凑卡片（带延迟曲线）
    #[serde(default)]
    pub net_overlay_compact_card: bool,
    /// 右下角网络状态 OSD 底衬不透明度百分比（20..=80，默认 50%）
    #[serde(default = "default_net_overlay_opacity_pct")]
    pub net_overlay_opacity_pct: u8,
    /// UU 远程同款：全屏模式下自动隐藏主悬浮窗（鼠标贴近顶边边缘丝滑呼出）
    #[serde(default)]
    pub auto_hide_hud_fullscreen: bool,
    /// 固定主悬浮窗亮度（不随鼠标移开自动淡化）
    #[serde(default)]
    pub pin_hud: bool,
    /// 新建远控会话时默认以收起态贴边悬浮胶囊/悬浮球进入
    #[serde(default)]
    pub start_hud_collapsed: bool,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            theme_mode: ThemeMode::default(),
            accent: AccentPreset::default(),
            show_net_overlay: false,
            net_overlay_compact_card: false,
            net_overlay_opacity_pct: DEFAULT_NET_OVERLAY_OPACITY_PCT,
            auto_hide_hud_fullscreen: false,
            pin_hud: false,
            start_hud_collapsed: false,
        }
    }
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

    pub fn save_hud_prefs(
        show_net_overlay: bool,
        net_overlay_compact_card: bool,
        net_overlay_opacity_pct: u8,
        auto_hide_hud_fullscreen: bool,
        pin_hud: bool,
        start_hud_collapsed: bool,
    ) {
        let clamped_pct =
            net_overlay_opacity_pct.clamp(MIN_NET_OVERLAY_OPACITY_PCT, MAX_NET_OVERLAY_OPACITY_PCT);
        let mut prefs = Self::load();
        if prefs.show_net_overlay == show_net_overlay
            && prefs.net_overlay_compact_card == net_overlay_compact_card
            && prefs.net_overlay_opacity_pct == clamped_pct
            && prefs.auto_hide_hud_fullscreen == auto_hide_hud_fullscreen
            && prefs.pin_hud == pin_hud
            && prefs.start_hud_collapsed == start_hud_collapsed
        {
            return;
        }
        prefs.show_net_overlay = show_net_overlay;
        prefs.net_overlay_compact_card = net_overlay_compact_card;
        prefs.net_overlay_opacity_pct = clamped_pct;
        prefs.auto_hide_hud_fullscreen = auto_hide_hud_fullscreen;
        prefs.pin_hud = pin_hud;
        prefs.start_hud_collapsed = start_hud_collapsed;
        prefs.save();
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
            let mut prefs = UiPrefs::load();
            prefs.theme_mode = self.theme_mode;
            prefs.accent = self.accent;
            prefs.save();
        }
    }

    pub fn set_accent(&mut self, accent: AccentPreset) {
        if self.accent != accent {
            self.accent = accent;
            let mut prefs = UiPrefs::load();
            prefs.theme_mode = self.theme_mode;
            prefs.accent = self.accent;
            prefs.save();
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

/// 悬浮控制窗边缘吸附停靠方位（仿 UU 远程：贴顶超薄胶囊 / 贴左右侧悬浮球 / 自由悬浮）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HudDockEdge {
    #[default]
    Top,
    Left,
    Right,
    Floating,
}

/// 远控悬浮控制胶囊与常驻网络状态浮窗状态
pub struct HudState {
    /// true = 展开控制条；false = 收起为贴边超薄胶囊 / 悬浮球
    pub expanded: bool,
    /// true = 固定高亮不自动淡出；false = 鼠标移开后平滑淡化
    pub pinned: bool,
    /// 是否展开实时性能统计浮层
    pub show_stats: bool,
    /// 是否展开「分辨率与缩放」综合浮层面板
    pub show_display: bool,
    /// 是否展开「远端隐私与自动锁屏」安全浮层面板
    pub show_privacy: bool,
    /// 是否展开「更多与工具」浮层面板（释键 / CAD / 只读 / 悬浮窗偏好）
    pub show_more: bool,
    /// 是否在画面右下角纯叠加显示极简网络与性能状态 OSD（鼠标完全穿透）
    pub show_net_overlay: bool,
    /// 右下角网络状态 OSD 样式：false = 单行分段玻璃胶囊（默认），true = 双行紧凑卡片（带延迟曲线）
    pub net_overlay_compact_card: bool,
    /// 右下角网络状态 OSD 底衬不透明度百分比（20..=80，默认 50%）
    pub net_overlay_opacity_pct: u8,
    /// UU 远程同款：全屏时自动隐藏主悬浮窗（仅保留顶部极细呼吸条，鼠标贴顶即呼出）
    pub auto_hide_fullscreen: bool,
    /// 新建会话默认收起悬浮窗
    pub start_collapsed: bool,
    /// 当前边缘停靠方位（影响收起态形态与边缘吸附）
    pub dock_edge: HudDockEdge,
    /// 用户拖拽后的自定义左上角逻辑坐标；None 表示吸附顶部居中
    pub pos: Option<Pos2>,
    /// 最近一帧测量的悬浮条尺寸，用于视口边界钳制
    pub last_size: Vec2,
    /// 是否正在拖拽主悬浮窗
    pub dragging: bool,
    /// 延迟曲线历史样本（最多 40 点，500ms 采样 -> 20 秒滑窗）
    pub rtt_history: VecDeque<f32>,
    /// 实时码率历史样本（Mbps，最多 40 点）
    pub mbps_history: VecDeque<f32>,
    /// 实时丢包率历史样本（%，最多 40 点）
    pub loss_history: VecDeque<f32>,
    /// 帧解码耗时历史样本（ms frm，最多 40 点）
    pub decode_history: VecDeque<f32>,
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
            show_more: false,
            show_net_overlay: false,
            net_overlay_compact_card: false,
            net_overlay_opacity_pct: DEFAULT_NET_OVERLAY_OPACITY_PCT,
            auto_hide_fullscreen: false,
            start_collapsed: false,
            dock_edge: HudDockEdge::Top,
            pos: None,
            last_size: Vec2::new(560.0, 42.0),
            dragging: false,
            rtt_history: VecDeque::with_capacity(40),
            mbps_history: VecDeque::with_capacity(40),
            loss_history: VecDeque::with_capacity(40),
            decode_history: VecDeque::with_capacity(40),
            last_sample: None,
            release_flash_until: -10.0,
        }
    }
}

impl HudState {
    pub fn apply_prefs(&mut self, prefs: &UiPrefs) {
        self.show_net_overlay = prefs.show_net_overlay;
        self.net_overlay_compact_card = prefs.net_overlay_compact_card;
        self.net_overlay_opacity_pct = prefs
            .net_overlay_opacity_pct
            .clamp(MIN_NET_OVERLAY_OPACITY_PCT, MAX_NET_OVERLAY_OPACITY_PCT);
        self.auto_hide_fullscreen = prefs.auto_hide_hud_fullscreen;
        self.pinned = prefs.pin_hud;
        self.start_collapsed = prefs.start_hud_collapsed;
        self.expanded = !prefs.start_hud_collapsed;
    }

    pub fn persist_prefs(&self) {
        UiPrefs::save_hud_prefs(
            self.show_net_overlay,
            self.net_overlay_compact_card,
            self.net_overlay_opacity_pct,
            self.auto_hide_fullscreen,
            self.pinned,
            self.start_collapsed,
        );
    }

    pub fn close_all_popovers(&mut self) {
        self.show_stats = false;
        self.show_display = false;
        self.show_privacy = false;
        self.show_more = false;
    }

    pub fn any_popover_open(&self) -> bool {
        self.show_stats || self.show_display || self.show_privacy || self.show_more
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn reset_for_session(&mut self) {
        self.expanded = !self.start_collapsed;
        self.close_all_popovers();
        self.dock_edge = HudDockEdge::Top;
        self.pos = None;
        self.dragging = false;
        self.rtt_history.clear();
        self.mbps_history.clear();
        self.loss_history.clear();
        self.decode_history.clear();
        self.last_sample = None;
        self.release_flash_until = -10.0;
    }

    pub fn record_telemetry(&mut self, rtt_ms: f64, mbps: f64, loss_pct: f64, decode_ms: f64) {
        let should_push = self
            .last_sample
            .map(|t| t.elapsed() >= Duration::from_millis(500))
            .unwrap_or(true);
        if should_push {
            self.last_sample = Some(Instant::now());
            Self::push_ring(&mut self.rtt_history, (rtt_ms as f32).max(0.0));
            Self::push_ring(&mut self.mbps_history, (mbps as f32).max(0.0));
            Self::push_ring(&mut self.loss_history, (loss_pct as f32).clamp(0.0, 100.0));
            Self::push_ring(&mut self.decode_history, (decode_ms as f32).max(0.0));
        }
    }

    fn push_ring(ring: &mut VecDeque<f32>, val: f32) {
        if ring.len() >= 40 {
            ring.pop_front();
        }
        ring.push_back(val);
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
    /// 本次会话是否已完成「连接时自动启用虚拟屏适配本机分辨率」的一次性检测/触发
    pub auto_vdd_triggered: bool,
    pub pan_mode: bool,
    pub pan_origin: [i32; 2],
    pub middle_dragging: bool,
    pub last_drag_pos: Option<(f64, f64)>,
    pub pointer_px: Option<(f64, f64)>,
    pub focused: bool,
    /// 当前缓存的远端自定义光标 GPU 纹理（按 64-bit 内容哈希复用，断开会话时释放）
    pub custom_cursor_tex: Option<(u64, egui::TextureHandle)>,
    pub request_toggle_fullscreen: bool,
    pub request_disconnect: bool,
    pub request_lock_and_disconnect: bool,
    pub request_open_file_transfer: bool,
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
    /// 远控会话内悬浮提示气泡（消息、是否告警、创建时间）
    pub session_toast: Option<(String, bool, Instant)>,
    /// 已同步到悬浮提示气泡的最新远端显示/虚拟屏通知（避免重复弹出）
    pub last_seen_display_notice: Option<String>,
    pub last_seen_vdd_notice: Option<String>,
    /// 最近一次弹出的告警类虚拟屏提示及其时间（抑制 `Some -> None -> Some` 短时抖动重复弹窗）
    pub last_warning_toast_shown: Option<(String, Instant)>,
    /// 本次会话内被用户手动关闭的告警提示集合（避免点 `×` 后因状态抖动再次弹回）
    pub dismissed_warning_toasts: HashSet<String>,
    /// 缓存当前所在本机显示器的最优远控匹配分辨率：`(native_display_id, backing_px, resolved_px)`
    pub cached_local_monitor_px: Option<(u32, (u32, u32), (u32, u32))>,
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
        hud.apply_prefs(&UiPrefs::load());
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
            auto_vdd_triggered: false,
            pan_mode: false,
            pan_origin: [0, 0],
            middle_dragging: false,
            last_drag_pos: None,
            pointer_px: None,
            focused: true,
            custom_cursor_tex: None,
            request_toggle_fullscreen: false,
            request_disconnect: false,
            request_lock_and_disconnect: false,
            request_open_file_transfer: false,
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
            session_toast: None,
            last_seen_display_notice: None,
            last_seen_vdd_notice: None,
            last_warning_toast_shown: None,
            dismissed_warning_toasts: HashSet::new(),
            cached_local_monitor_px: None,
        }
    }

    /// 推送一条远控会话内悬浮提示气泡（如不支持分辨率自动切虚拟屏、锁屏暂存适配等）
    pub fn push_session_toast(&mut self, msg: impl Into<String>, is_warning: bool) {
        let msg = msg.into();
        if msg.trim().is_empty() {
            return;
        }
        let now = Instant::now();
        if is_warning {
            self.last_warning_toast_shown = Some((msg.clone(), now));
        }
        self.session_toast = Some((msg, is_warning, now));
    }

    /// 手动关闭当前会话悬浮提示气泡；若为告警提示，则在本会话内抑制同文案反复弹回
    pub fn dismiss_session_toast(&mut self) {
        if let Some((msg, is_warning, _)) = self.session_toast.take() {
            if is_warning {
                self.dismissed_warning_toasts.insert(msg);
            }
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
