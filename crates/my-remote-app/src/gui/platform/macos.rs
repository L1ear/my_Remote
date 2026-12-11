//! macOS 平台 GUI 适配实现（透明标题栏、原生显示器 ID、屏幕录制/辅助功能权限引导）。

use crate::engine::GuiWake;
use crate::gui::webview_hub::WebViewHub;
use winit::event_loop::{EventLoop, EventLoopBuilder};
use winit::monitor::MonitorHandle;
use winit::platform::macos::{MonitorHandleExtMacOS, WindowBuilderExtMacOS};
use winit::window::{Icon as WinitIcon, Window, WindowBuilder};

pub(super) fn init_gui_env() {}

pub(super) fn configure_event_loop_builder(_builder: &mut EventLoopBuilder<GuiWake>) {}

pub(super) fn configure_event_loop_post_build(_event_loop: &EventLoop<GuiWake>) {}

pub(super) fn pump_events() {}

pub(super) fn configure_frameless_window(
    mut wb: WindowBuilder,
    icon: Option<WinitIcon>,
) -> WindowBuilder {
    wb = wb
        .with_titlebar_transparent(true)
        .with_fullsize_content_view(true)
        .with_title_hidden(true);
    if let Some(icon) = icon {
        wb = wb.with_window_icon(Some(icon));
    }
    wb
}

pub(super) fn apply_window_chrome_with_state(
    _window: &Window,
    _light: bool,
    _edge_to_edge: bool,
) {
}

pub(super) fn window_native_hwnd(_window: &Window) -> isize {
    0
}

pub(super) fn foreground_native_hwnd() -> isize {
    0
}

pub(super) fn is_window_foreground(window: &Window) -> bool {
    window.has_focus()
}

pub(super) fn is_primary_mouse_down() -> bool {
    true
}

pub(super) fn monitor_native_display_id(monitor: &MonitorHandle) -> u32 {
    monitor.native_id()
}

pub(super) fn prepare_enter_fullscreen(_window: &Window, _restore_maximized_on_exit: &mut bool) {}

pub(super) fn finish_exit_fullscreen(_window: &Window, _restore_maximized_on_exit: &mut bool) {}

pub(super) fn post_drag_or_resize_cleanup(
    _window: &Window,
    _egui_ctx: &egui::Context,
    _egui_state: &mut egui_winit::State,
) {
}

pub(super) fn on_toggle_allow_incoming(enabled: bool) {
    if enabled {
        if !my_remote_media::macos_capture::has_screen_capture_access() {
            let _ = my_remote_media::macos_capture::request_screen_capture_access();
        } else {
            let _ = my_remote_input::macos::prompt_accessibility_if_needed();
        }
    }
}

pub(super) fn handle_macos_permission_request(kind: &str) -> bool {
    match kind {
        "screen_recording" => {
            if !my_remote_media::macos_capture::request_screen_capture_access() {
                my_remote_media::macos_capture::open_screen_capture_settings();
            }
        }
        "accessibility" => {
            if !my_remote_input::macos::request_accessibility_prompt() {
                my_remote_input::macos::open_accessibility_settings();
            }
        }
        "reset_accessibility" => {
            my_remote_input::macos::reset_stale_accessibility_tcc();
            if !my_remote_input::macos::request_accessibility_prompt() {
                my_remote_input::macos::open_accessibility_settings();
            }
        }
        _ => {}
    }
    true
}

pub(super) fn allow_unfocused_hub_drag() -> bool {
    true
}

pub(super) fn start_minimized_hides_initial_window() -> bool {
    false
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
    false
}

pub(super) fn on_hub_scale_factor_changed(
    webview_hub: &WebViewHub,
    hub_window: &Window,
    _wake: &dyn Fn(GuiWake),
) {
    webview_hub.sync_bounds(hub_window);
}

pub(super) fn on_hub_focused(focused: bool, hub_visible: bool, webview_hub: &WebViewHub) -> bool {
    if focused && hub_visible {
        webview_hub.focus();
        true
    } else {
        false
    }
}
