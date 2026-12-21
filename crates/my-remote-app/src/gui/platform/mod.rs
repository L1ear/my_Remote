//! 跨平台窗口外观、DWM/macOS/Linux GTK 事件循环适配与原生窗口句柄查询抽象层。

#[cfg(windows)]
mod windows;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(all(unix, not(target_os = "macos")))]
mod linux;

#[cfg(windows)]
use self::windows as imp;
#[cfg(target_os = "macos")]
use self::macos as imp;
#[cfg(all(unix, not(target_os = "macos")))]
use self::linux as imp;

use super::state::ThemeMode;
use super::webview_hub::WebViewHub;
use crate::engine::GuiWake;
use winit::event_loop::{EventLoop, EventLoopBuilder};
use winit::monitor::MonitorHandle;
use winit::window::{Icon as WinitIcon, Window, WindowBuilder};

#[cfg(any(windows, test))]
pub(crate) const DWMWCP_DONOTROUND: u32 = 1;
#[cfg(any(windows, test))]
pub(crate) const DWMWCP_ROUND: u32 = 2;
#[cfg(any(windows, test))]
pub(crate) const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
#[cfg(any(windows, test))]
pub(crate) const WIN11_BORDER_LIGHT_COLORREF: u32 = 0x00E2_D2C7;
#[cfg(any(windows, test))]
pub(crate) const WIN11_BORDER_DARK_COLORREF: u32 = 0x003B_291F;

/// 计算 Win11 DWM 标题栏暗色、圆角与边框色属性。
///
/// 全屏或最大化贴边显示时必须显式关闭圆角（`DWMWCP_DONOTROUND`）与边框色
/// （`DWMWA_COLOR_NONE`），否则 Windows 11 DWM 会继续保留显式设置的 1px 亮/白边与圆角裁切。
#[cfg(any(windows, test))]
pub(crate) fn win11_window_chrome_attrs(light: bool, edge_to_edge: bool) -> (i32, u32, u32) {
    let dark_val: i32 = if light { 0 } else { 1 };
    if edge_to_edge {
        (dark_val, DWMWCP_DONOTROUND, DWMWA_COLOR_NONE)
    } else {
        // COLORREF = 0x00BBGGRR: 深色 #1F293B -> 0x003B291F, 浅色 #C7D2E2 -> 0x00E2D2C7
        let border_colorref = if light {
            WIN11_BORDER_LIGHT_COLORREF
        } else {
            WIN11_BORDER_DARK_COLORREF
        };
        (dark_val, DWMWCP_ROUND, border_colorref)
    }
}

pub(crate) fn init_gui_env() {
    imp::init_gui_env();
}

pub(crate) fn configure_event_loop_builder(builder: &mut EventLoopBuilder<GuiWake>) {
    imp::configure_event_loop_builder(builder);
}

pub(crate) fn configure_event_loop_post_build(event_loop: &EventLoop<GuiWake>) {
    imp::configure_event_loop_post_build(event_loop);
}

pub(crate) fn pump_events() {
    imp::pump_events();
}

pub(crate) fn configure_frameless_window(
    wb: WindowBuilder,
    icon: Option<WinitIcon>,
) -> WindowBuilder {
    imp::configure_frameless_window(wb, icon)
}

pub(crate) fn apply_window_chrome_with_state(window: &Window, light: bool, edge_to_edge: bool) {
    imp::apply_window_chrome_with_state(window, light, edge_to_edge);
}

/// 判断是否可安全调用 `winit::window::Window::is_maximized()`。
///
/// `winit 0.29` 在 macOS 的 `WinitWindow::is_zoomed()` 中存在已知缺陷：
/// 当窗口缺少 `NSTitledWindowMask`（`!decorated`）或 `NSResizableWindowMask`（`!resizable`）时，
/// `is_zoomed()` 会临时两次调用 `-[NSWindow setStyleMask:]` 切换为可缩放样式再还原，
/// 每次都会重建 `NSThemeFrame` 标题栏、重置 `firstResponder` 并再次派发 `WindowEvent::Resized`，
/// 在固定尺寸主工作台窗口上会与 `Resized` 回调形成 100% CPU 死循环与高速 AppKit 内存泄漏。
pub(crate) fn can_query_winit_is_maximized(
    resizable: bool,
    decorated: bool,
    fullscreen: bool,
    is_macos: bool,
) -> bool {
    if !resizable || fullscreen {
        return false;
    }
    if is_macos && !decorated {
        return false;
    }
    true
}

/// 安全查询窗口是否处于最大化状态（固定尺寸/全屏或 macOS 无标题栏窗口直接返回 `false`，避免触发 `winit 0.29` 的 `setStyleMask:` 死循环）。
pub(crate) fn is_window_maximized(window: &Window) -> bool {
    if !can_query_winit_is_maximized(
        window.is_resizable(),
        window.is_decorated(),
        window.fullscreen().is_some(),
        cfg!(target_os = "macos"),
    ) {
        return false;
    }
    window.is_maximized()
}

pub(crate) fn apply_window_chrome(window: &Window, light: bool) {
    let edge_to_edge = window.fullscreen().is_some() || is_window_maximized(window);
    apply_window_chrome_with_state(window, light, edge_to_edge);
}

pub(crate) fn sync_window_theme(window: &Window, mode: ThemeMode, effective_light: bool) {
    let target = match mode {
        ThemeMode::Dark => Some(winit::window::Theme::Dark),
        ThemeMode::Light => Some(winit::window::Theme::Light),
        ThemeMode::System => None,
    };
    window.set_theme(target);
    apply_window_chrome(window, effective_light);
}

pub(crate) fn window_native_hwnd(window: &Window) -> isize {
    imp::window_native_hwnd(window)
}

#[allow(dead_code)]
pub(crate) fn foreground_native_hwnd() -> isize {
    imp::foreground_native_hwnd()
}

pub(crate) fn is_window_foreground(window: &Window) -> bool {
    imp::is_window_foreground(window)
}

pub(crate) fn is_primary_mouse_down() -> bool {
    imp::is_primary_mouse_down()
}

pub(crate) fn monitor_native_display_id(monitor: &MonitorHandle) -> u32 {
    imp::monitor_native_display_id(monitor)
}

pub(crate) fn prepare_enter_fullscreen(window: &Window, restore_maximized_on_exit: &mut bool) {
    imp::prepare_enter_fullscreen(window, restore_maximized_on_exit);
}

pub(crate) fn finish_exit_fullscreen(window: &Window, restore_maximized_on_exit: &mut bool) {
    imp::finish_exit_fullscreen(window, restore_maximized_on_exit);
}

pub(crate) fn post_drag_or_resize_cleanup(
    window: &Window,
    egui_ctx: &egui::Context,
    egui_state: &mut egui_winit::State,
) {
    imp::post_drag_or_resize_cleanup(window, egui_ctx, egui_state);
}

pub(crate) fn on_toggle_allow_incoming(enabled: bool) {
    imp::on_toggle_allow_incoming(enabled);
}

/// 处理前端发来的 macOS 权限引导请求；返回是否需要刷新 Hub 状态快照。
pub(crate) fn handle_macos_permission_request(kind: &str) -> bool {
    imp::handle_macos_permission_request(kind)
}

pub(crate) fn allow_unfocused_hub_drag() -> bool {
    imp::allow_unfocused_hub_drag()
}

pub(crate) fn start_minimized_hides_initial_window() -> bool {
    imp::start_minimized_hides_initial_window()
}

pub(crate) fn hub_poll_interval_ms(hub_visible: bool, has_sessions: bool) -> u64 {
    imp::hub_poll_interval_ms(hub_visible, has_sessions)
}

pub(crate) fn should_sync_scale_hint_on_move() -> bool {
    imp::should_sync_scale_hint_on_move()
}

pub(crate) fn on_hub_scale_factor_changed(
    webview_hub: &WebViewHub,
    hub_window: &Window,
    wake: &dyn Fn(GuiWake),
) {
    imp::on_hub_scale_factor_changed(webview_hub, hub_window, wake);
}

pub(crate) fn on_hub_focused(focused: bool, hub_visible: bool, webview_hub: &WebViewHub) -> bool {
    imp::on_hub_focused(focused, hub_visible, webview_hub)
}

#[cfg(test)]
mod tests {
    use super::can_query_winit_is_maximized;

    #[test]
    fn skips_winit_is_maximized_for_fixed_size_hub_window_on_all_platforms() {
        for is_macos in [true, false] {
            assert!(!can_query_winit_is_maximized(false, true, false, is_macos));
            assert!(!can_query_winit_is_maximized(false, false, false, is_macos));
        }
    }

    #[test]
    fn skips_winit_is_maximized_in_fullscreen_or_macos_borderless() {
        assert!(!can_query_winit_is_maximized(true, true, true, true));
        assert!(!can_query_winit_is_maximized(true, false, true, false));
        // macOS 无标题栏窗口同样会触发 winit 0.29 is_zoomed() 的临时 setStyleMask:
        assert!(!can_query_winit_is_maximized(true, false, false, true));
    }

    #[test]
    fn allows_winit_is_maximized_for_resizable_session_windows() {
        // macOS 远控窗口为透明标题栏（decorated=true）+ 可缩放（resizable=true）
        assert!(can_query_winit_is_maximized(true, true, false, true));
        // Windows / Linux 远控窗口为无边框（decorated=false）+ 可缩放（resizable=true）
        assert!(can_query_winit_is_maximized(true, false, false, false));
    }
}
