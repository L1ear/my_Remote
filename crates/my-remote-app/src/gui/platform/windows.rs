//! Windows 平台 GUI 适配实现（Win11 DWM 边角属性、Raw Input 禁用、HWND 与全屏无边框阴影修正）。

use super::win11_window_chrome_attrs;
use crate::engine::GuiWake;
use crate::gui::webview_hub::WebViewHub;
use winit::event_loop::{DeviceEvents, EventLoop, EventLoopBuilder};
use winit::monitor::MonitorHandle;
use winit::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{Icon as WinitIcon, Window, WindowBuilder};

const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
const DWMWA_BORDER_COLOR: u32 = 34;

pub(super) fn init_gui_env() {}

pub(super) fn configure_event_loop_builder(_builder: &mut EventLoopBuilder<GuiWake>) {}

pub(super) fn configure_event_loop_post_build(event_loop: &EventLoop<GuiWake>) {
    // 本程序仅处理窗口事件、不消费 DeviceEvent；显式取消 winit 默认注册的键盘/鼠标 Raw Input，
    // 避免 Windows 下 Raw Input 注册与 WH_KEYBOARD_LL 全局热键钩子产生兼容性干扰。
    event_loop.listen_device_events(DeviceEvents::Never);
}

pub(super) fn pump_events() {}

pub(super) fn configure_frameless_window(
    mut wb: WindowBuilder,
    icon: Option<WinitIcon>,
) -> WindowBuilder {
    wb = wb.with_decorations(false).with_undecorated_shadow(true);
    if let Some(icon) = icon {
        wb = wb
            .with_taskbar_icon(Some(icon.clone()))
            .with_window_icon(Some(icon));
    }
    wb
}

pub(super) fn apply_window_chrome_with_state(window: &Window, light: bool, edge_to_edge: bool) {
    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            dw_attribute: u32,
            pv_attribute: *const core::ffi::c_void,
            cb_attribute: u32,
        ) -> i32;
    }
    let hwnd = window_native_hwnd(window);
    if hwnd == 0 {
        return;
    }
    let (dark_val, corner_val, border_colorref) = win11_window_chrome_attrs(light, edge_to_edge);
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark_val as *const i32).cast(),
            4,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner_val as *const u32).cast(),
            4,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&border_colorref as *const u32).cast(),
            4,
        );
    }
}

pub(super) fn window_native_hwnd(window: &Window) -> isize {
    window
        .window_handle()
        .ok()
        .and_then(|h| match h.as_raw() {
            RawWindowHandle::Win32(win32) => Some(win32.hwnd.get() as isize),
            _ => None,
        })
        .unwrap_or(0)
}

pub(super) fn foreground_native_hwnd() -> isize {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    unsafe { GetForegroundWindow().0 as isize }
}

pub(super) fn is_window_foreground(window: &Window) -> bool {
    let hwnd = window_native_hwnd(window);
    hwnd != 0 && foreground_native_hwnd() == hwnd
}

pub(super) fn is_primary_mouse_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SWAPBUTTON};
    unsafe {
        let swapped = GetSystemMetrics(SM_SWAPBUTTON) != 0;
        let vk = if swapped { VK_RBUTTON.0 } else { VK_LBUTTON.0 };
        (GetAsyncKeyState(i32::from(vk)) as u16 & 0x8000) != 0
    }
}

pub(super) fn monitor_native_display_id(_monitor: &MonitorHandle) -> u32 {
    0
}

pub(super) fn prepare_enter_fullscreen(window: &Window, restore_maximized_on_exit: &mut bool) {
    *restore_maximized_on_exit = super::is_window_maximized(window);
    if *restore_maximized_on_exit {
        // winit 0.29 在最大化状态下直接进全屏时 WM_NCCALCSIZE 仍会把客户区截断为 rcWork；
        // 先退出最大化再基于原显示器进入全屏，确保全屏客户区严丝合缝覆盖整块屏幕。
        window.set_maximized(false);
    }
    // 关闭无边框阴影，阻止 winit 0.29 的 WM_NCCALCSIZE 把全屏客户区上下偏 1px 露出顶部白线。
    window.set_undecorated_shadow(false);
}

pub(super) fn finish_exit_fullscreen(window: &Window, restore_maximized_on_exit: &mut bool) {
    window.set_undecorated_shadow(true);
    if std::mem::take(restore_maximized_on_exit) {
        window.set_maximized(true);
    }
}

pub(super) fn post_drag_or_resize_cleanup(
    window: &Window,
    egui_ctx: &egui::Context,
    egui_state: &mut egui_winit::State,
) {
    let pos = egui_ctx.pointer_latest_pos().unwrap_or(egui::Pos2::ZERO);
    egui_state
        .egui_input_mut()
        .events
        .push(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
    window.request_redraw();
}

pub(super) fn on_toggle_allow_incoming(_enabled: bool) {}

pub(super) fn handle_macos_permission_request(_kind: &str) -> bool {
    false
}

pub(super) fn allow_unfocused_hub_drag() -> bool {
    true
}

pub(super) fn start_minimized_hides_initial_window() -> bool {
    true
}

pub(super) fn hub_poll_interval_ms(hub_visible: bool, has_sessions: bool) -> u64 {
    if has_sessions {
        250
    } else if hub_visible {
        500
    } else {
        1500
    }
}

pub(super) fn should_sync_scale_hint_on_move() -> bool {
    true
}

pub(super) fn on_hub_scale_factor_changed(
    _webview_hub: &WebViewHub,
    _hub_window: &Window,
    wake: &dyn Fn(GuiWake),
) {
    wake(GuiWake::SyncHubDpi);
}

pub(super) fn on_hub_focused(
    _focused: bool,
    _hub_visible: bool,
    _webview_hub: &WebViewHub,
) -> bool {
    false
}
