//! 跨平台原生桌面 GUI（egui + wgpu + winit，Windows DX12 / macOS Metal / Linux Vulkan）
//!
//! 模块拆分：
//! - `theme`: 分层暗色色板、字体族（常规/粗体/等宽）与全局 egui Visuals
//! - `icons`: 纯 Painter 矢量图标库与品牌 Logo / 信号强度柱
//! - `widgets`: 自绘按钮、动画胶囊开关、分段控件、状态徽章、聚焦发光输入框与进度环
//! - `sidebar`: 左侧 248px 导航栏与底部「本机节点」状态控制卡片
//! - `hub`: 我的设备工作台、网络摘要芯片、诊断横幅、快捷直连栏与 Parsec × UU 设备卡片网格
//! - `settings`: 网络与安全设置页（结构化卡片 + 分段控件 + 底部固定保存栏）
//! - `modals`: 3 阶段 P2P 连接管线弹窗与固定短密码验证弹窗
//! - `hud`: 远控桌面悬浮控制胶囊（自由拖拽、双形态、智能自动淡化、实时性能统计与延迟曲线）

mod chrome;
mod hub;
mod hud;
mod icons;
mod modals;
mod settings;
mod sidebar;
mod state;
mod theme;
mod widgets;
#[cfg(test)]
mod snapshot_test;

use crate::config::ScaleMode;
use crate::engine::{
    spawn_engine, EngineCommand, EngineHandle, EngineUiSnapshot, GuiWake,
    SessionStatus,
};
use crate::tray::{acquire_single_instance_or_wake, SystemTrayHandle, TrayAction};
use crate::viewer::renderer;
use crate::win_kbd_hook::{HookLocalAction, WinKeyboardHook};
use anyhow::Result;
use egui::{Frame, Margin};
use my_remote_proto::{InputEvent, MouseButton};
use state::{NavTab, UiLocalState, WindowCmd};
use std::sync::Arc;
use std::time::{Duration, Instant};
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Event, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ControlFlow, EventLoopBuilder};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{Fullscreen, Icon as WinitIcon, WindowBuilder};

const APP_ICON_128_RGBA: &[u8] = include_bytes!("../../assets/icon_128.rgba");

pub fn is_light_theme() -> bool {
    theme::is_light()
}

fn load_window_icon() -> Option<WinitIcon> {
    WinitIcon::from_rgba(APP_ICON_128_RGBA.to_vec(), 128, 128).ok()
}

#[cfg(windows)]
fn apply_win11_window_chrome(window: &winit::window::Window, light: bool) {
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
    const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWCP_ROUND: u32 = 2;
    let dark_val: i32 = if light { 0 } else { 1 };
    let corner_val: u32 = DWMWCP_ROUND;
    // COLORREF = 0x00BBGGRR: 深色 #1F293B -> 0x003B291F, 浅色 #C7D2E2 -> 0x00E2D2C7
    let border_colorref: u32 = if light { 0x00E2_D2C7 } else { 0x003B_291F };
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

#[cfg(not(windows))]
fn apply_win11_window_chrome(_window: &winit::window::Window, _light: bool) {}

#[cfg(windows)]
fn window_native_hwnd(window: &winit::window::Window) -> isize {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    window
        .window_handle()
        .ok()
        .and_then(|h| match h.as_raw() {
            RawWindowHandle::Win32(win32) => Some(win32.hwnd.get() as isize),
            _ => None,
        })
        .unwrap_or(0)
}

#[cfg(not(windows))]
fn window_native_hwnd(_window: &winit::window::Window) -> isize {
    0
}

const APP_TITLE: &str = "Lucidesk 澄屏 · 跨平台 4:4:4 P2P 远程桌面";

fn session_top_inset_px(window: &winit::window::Window, is_connected: bool) -> u32 {
    if is_connected && window.fullscreen().is_none() {
        (chrome::SESSION_BAR_H * window.scale_factor() as f32).round() as u32
    } else {
        0
    }
}

fn remote_viewport_size(window: &winit::window::Window, is_connected: bool) -> PhysicalSize<u32> {
    let sz = window.inner_size();
    let inset = session_top_inset_px(window, is_connected);
    PhysicalSize::new(sz.width, sz.height.saturating_sub(inset).max(1))
}

fn map_window_cursor_to_remote(
    cursor_px: (f64, f64),
    window: &winit::window::Window,
    desktop: (u32, u32),
    scale_mode: ScaleMode,
    pan_origin: [i32; 2],
) -> Option<(i32, i32)> {
    let inset = session_top_inset_px(window, true) as f64;
    if cursor_px.1 < inset {
        return None;
    }
    renderer::map_window_px_to_remote(
        (cursor_px.0, cursor_px.1 - inset),
        remote_viewport_size(window, true),
        desktop,
        scale_mode,
        pan_origin,
    )
}

pub fn run_gui(rt: tokio::runtime::Handle, start_minimized: bool) -> Result<()> {
    // Windows 单实例保护：若后台托盘已存在运行中的 GUI 实例，则直接唤醒它并优雅退出当前进程
    let mut single_instance_guard = match acquire_single_instance_or_wake() {
        Some(guard) => Some(guard),
        None => return Ok(()),
    };
    let event_loop = EventLoopBuilder::<GuiWake>::with_user_event().build()?;

    let initial_logical = LogicalSize::new(1180.0, 740.0);
    let mut wb = WindowBuilder::new()
        .with_title(APP_TITLE)
        .with_inner_size(initial_logical)
        .with_min_inner_size(LogicalSize::new(880.0, 560.0));
    // 一体化标题栏：去掉系统原生标题栏，由 gui::chrome 自绘（macOS 保留原生红黄绿按钮）
    #[cfg(windows)]
    {
        use winit::platform::windows::WindowBuilderExtWindows;
        wb = wb.with_decorations(false).with_undecorated_shadow(true);
    }
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::WindowBuilderExtMacOS;
        wb = wb
            .with_titlebar_transparent(true)
            .with_fullsize_content_view(true)
            .with_title_hidden(true);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        wb = wb.with_decorations(false);
    }
    if let Some(icon) = load_window_icon() {
        wb = wb.with_window_icon(Some(icon));
    }
    if start_minimized && cfg!(windows) {
        wb = wb.with_visible(false);
    }

    if let Some(monitor) = event_loop.primary_monitor() {
        let sf = monitor.scale_factor();
        let phys_w = (initial_logical.width * sf).round() as u32;
        let phys_h = (initial_logical.height * sf).round() as u32;
        let ms = monitor.size();
        let clamped_w = phys_w.min(((ms.width as f64) * 0.88) as u32).max(800);
        let clamped_h = phys_h.min(((ms.height as f64) * 0.86) as u32).max(520);
        let pos = monitor.position();
        let cx = pos.x + ((ms.width.saturating_sub(clamped_w)) / 2) as i32;
        let cy = pos.y + ((ms.height.saturating_sub(clamped_h)) / 2) as i32;
        wb = wb
            .with_inner_size(PhysicalSize::new(clamped_w, clamped_h))
            .with_position(PhysicalPosition::new(cx, cy));
    }

    let window = Arc::new(wb.build(&event_loop)?);
    let mut renderer = rt.block_on(renderer::Renderer::new_shell(window.clone()))?;

    let egui_ctx = egui::Context::default();
    theme::configure_fonts(&egui_ctx);
    theme::configure_theme(&egui_ctx);

    let mut egui_state = egui_winit::State::new(
        egui_ctx.clone(),
        egui::ViewportId::ROOT,
        &window,
        Some(window.scale_factor() as f32),
        None,
    );

    let proxy = std::sync::Mutex::new(event_loop.create_proxy());
    let wake_fn: Arc<dyn Fn(GuiWake) + Send + Sync> = Arc::new(move |ev| {
        if let Ok(p) = proxy.lock() {
            let _ = p.send_event(ev);
        }
    });
    let engine = spawn_engine(&rt, wake_fn.clone());

    // Windows 低级键盘钩子：远控聚焦且开启热键透传时拦截 F1~F12 / Win+* / Alt+Tab 直达远端，不被本机 Snipaste/系统截胡
    let hook_input_slot = engine.input_tx.clone();
    let hook_send_input: Arc<dyn Fn(InputEvent) + Send + Sync> = Arc::new(move |ev| {
        if let Ok(guard) = hook_input_slot.try_lock() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.try_send(ev);
            }
        }
    });
    let hook_wake = wake_fn.clone();
    let hook_local_action: Arc<dyn Fn(HookLocalAction) + Send + Sync> = Arc::new(move |act| {
        let wake = match act {
            HookLocalAction::ToggleFullscreen => GuiWake::ToggleFullscreen,
            HookLocalAction::CycleScaleMode => GuiWake::CycleScaleMode,
            HookLocalAction::ToggleHotkeyCapture => GuiWake::ToggleHotkeyCapture,
            HookLocalAction::TogglePanMode => GuiWake::TogglePanMode,
        };
        (hook_wake)(wake);
    });
    let kbd_hook = WinKeyboardHook::start(
        window_native_hwnd(&window),
        hook_send_input,
        hook_local_action,
    );

    let initial_cfg = engine.snapshot().config;
    let tray_wake = wake_fn.clone();
    let tray_handle = SystemTrayHandle::start(
        initial_cfg.allow_incoming,
        Arc::new(move |action| {
            let ev = match action {
                TrayAction::ShowWindow => GuiWake::ShowWindow,
                TrayAction::ToggleAllowIncoming => GuiWake::TrayToggleAllowIncoming,
                TrayAction::QuitApp => GuiWake::QuitApp,
            };
            (tray_wake)(ev);
        }),
    );

    let mut window_visible = !(start_minimized && tray_handle.is_some());
    if start_minimized && tray_handle.is_none() {
        window.set_visible(true);
    }

    let mut ui_state = UiLocalState::new(&initial_cfg);
    ui_state.focused = window_visible && window.has_focus();
    ui_state.system_dark = !matches!(window.theme(), Some(winit::window::Theme::Light));
    let mut applied_window_theme = ui_state.theme_mode;
    let mut applied_effective_light = ui_state.effective_light();
    let sync_window_theme = |w: &winit::window::Window, mode: state::ThemeMode, light: bool| {
        let target = match mode {
            state::ThemeMode::Dark => Some(winit::window::Theme::Dark),
            state::ThemeMode::Light => Some(winit::window::Theme::Light),
            state::ThemeMode::System => None,
        };
        w.set_theme(target);
        apply_win11_window_chrome(w, light);
    };
    sync_window_theme(&window, applied_window_theme, applied_effective_light);
    theme::apply_appearance(
        &egui_ctx,
        if ui_state.effective_light() {
            theme::ThemeKind::Light
        } else {
            theme::ThemeKind::Dark
        },
        ui_state.accent,
    );
    let mut modifiers = ModifiersState::empty();
    renderer.set_scale_mode(ui_state.scale_mode);

    let mut last_title_update = Instant::now();
    let mut next_repaint: Option<Instant> = None;

    event_loop.run(move |event, target| {
        // 关闭窗口（系统关闭事件与自绘标题栏关闭按钮共用）：按设置最小化到托盘或退出
        macro_rules! handle_close {
            () => {{
                if let Some(hook) = &kbd_hook {
                    hook.set_active(false);
                }
                engine.send_input(InputEvent::ReleaseAll);
                let snap = engine.snapshot();
                if tray_handle.is_some() && snap.config.close_to_tray {
                    if !matches!(snap.session_status, SessionStatus::Idle) {
                        engine.send(EngineCommand::CancelOrDisconnect);
                    }
                    if window.fullscreen().is_some() {
                        window.set_fullscreen(None);
                    }
                    window.set_visible(false);
                    window_visible = false;
                    ui_state.focused = false;
                    ui_state.middle_dragging = false;
                    ui_state.hud.dragging = false;
                    next_repaint = None;
                } else {
                    let _ = single_instance_guard.take();
                    engine.send(EngineCommand::Shutdown);
                    target.exit();
                }
            }};
        }
        let idle_deadline = Instant::now()
            + Duration::from_millis(if window_visible { 250 } else { 1500 });
        let wait_until = next_repaint
            .map(|t| t.min(idle_deadline))
            .unwrap_or(idle_deadline);
        target.set_control_flow(ControlFlow::WaitUntil(wait_until));

        match event {
            Event::UserEvent(GuiWake::StateChanged | GuiWake::VideoFrame) => {
                let snap = engine.snapshot();
                if let Some(tray) = &tray_handle {
                    tray.set_allow_incoming(snap.config.allow_incoming);
                }
                if snap.exit_for_update {
                    if let Some(hook) = &kbd_hook {
                        hook.set_active(false);
                    }
                    let _ = single_instance_guard.take();
                    engine.send(EngineCommand::Shutdown);
                    target.exit();
                    return;
                }
                if window_visible {
                    window.request_redraw();
                }
            }
            Event::UserEvent(GuiWake::ShowWindow) => {
                window_visible = true;
                window.set_visible(true);
                window.set_minimized(false);
                window.focus_window();
                ui_state.focused = true;
                window.request_redraw();
            }
            Event::UserEvent(GuiWake::TrayToggleAllowIncoming) => {
                let cur = engine.snapshot().config.allow_incoming;
                let next = !cur;
                if let Some(tray) = &tray_handle {
                    tray.set_allow_incoming(next);
                }
                engine.send(EngineCommand::ToggleAllowIncoming(next));
                if window_visible {
                    window.request_redraw();
                }
            }
            Event::UserEvent(GuiWake::QuitApp) => {
                if let Some(hook) = &kbd_hook {
                    hook.set_active(false);
                }
                engine.send_input(InputEvent::ReleaseAll);
                let _ = single_instance_guard.take();
                engine.send(EngineCommand::Shutdown);
                target.exit();
            }
            Event::UserEvent(GuiWake::ToggleFullscreen) => {
                if window.fullscreen().is_some() {
                    window.set_fullscreen(None);
                } else {
                    window.set_fullscreen(Some(Fullscreen::Borderless(None)));
                }
                engine.send_input(InputEvent::ReleaseAll);
                window.request_redraw();
            }
            Event::UserEvent(GuiWake::CycleScaleMode) => {
                let snap = engine.snapshot();
                if let SessionStatus::Connected(info) = &snap.session_status {
                    ui_state.scale_mode = match ui_state.scale_mode {
                        ScaleMode::Fit => ScaleMode::OneToOne,
                        ScaleMode::OneToOne => ScaleMode::Stretch,
                        ScaleMode::Stretch | ScaleMode::CustomPercent(_) => ScaleMode::Fit,
                    };
                    if !renderer::can_pan_viewport(
                        remote_viewport_size(&window, true),
                        info.desktop_size,
                        ui_state.scale_mode,
                    ) {
                        ui_state.pan_mode = false;
                    }
                    renderer::clamp_pan_origin(
                        &mut ui_state.pan_origin,
                        info.desktop_size,
                        remote_viewport_size(&window, true),
                        ui_state.scale_mode,
                    );
                    renderer.set_scale_mode(ui_state.scale_mode);
                    renderer.pan(
                        ui_state.pan_origin[0] as u32,
                        ui_state.pan_origin[1] as u32,
                    );
                    window.request_redraw();
                }
            }
            Event::UserEvent(GuiWake::ToggleHotkeyCapture) => {
                ui_state.capture_hotkeys = !ui_state.capture_hotkeys;
                if let Some(hook) = &kbd_hook {
                    let snap = engine.snapshot();
                    let active = window_visible
                        && matches!(
                            &snap.session_status,
                            SessionStatus::Connected(info) if !info.view_only
                        )
                        && ui_state.focused
                        && !ui_state.pan_mode
                        && ui_state.capture_hotkeys
                        && !egui_ctx.wants_keyboard_input();
                    hook.set_active(active);
                }
                window.request_redraw();
            }
            Event::UserEvent(GuiWake::TogglePanMode) => {
                let snap = engine.snapshot();
                if let SessionStatus::Connected(info) = &snap.session_status {
                    if renderer::can_pan_viewport(
                        remote_viewport_size(&window, true),
                        info.desktop_size,
                        ui_state.scale_mode,
                    ) {
                        ui_state.pan_mode = !ui_state.pan_mode;
                        engine.send_input(InputEvent::ReleaseAll);
                        if let Some(hook) = &kbd_hook {
                            let active = window_visible
                                && !info.view_only
                                && ui_state.focused
                                && !ui_state.pan_mode
                                && ui_state.capture_hotkeys
                                && !egui_ctx.wants_keyboard_input();
                            hook.set_active(active);
                        }
                        window.request_redraw();
                    }
                }
            }
            Event::WindowEvent { event, .. } => {
                // 先让 egui 处理界面交互（按钮、输入框、悬浮控制胶囊与统计浮层）
                let egui_resp = egui_state.on_window_event(&window, &event);
                if egui_resp.repaint && window_visible {
                    window.request_redraw();
                }

                match event {
                    WindowEvent::CloseRequested => {
                        handle_close!();
                    }
                    WindowEvent::ThemeChanged(t) => {
                        ui_state.system_dark = t == winit::window::Theme::Dark;
                        window.request_redraw();
                    }
                    WindowEvent::ModifiersChanged(m) => {
                        modifiers = m.state();
                    }
                    WindowEvent::Focused(f) => {
                        ui_state.focused = f;
                        if !f {
                            if let Some(hook) = &kbd_hook {
                                hook.set_active(false);
                            }
                            ui_state.middle_dragging = false;
                            ui_state.hud.dragging = false;
                            engine.send_input(InputEvent::ReleaseAll);
                        } else {
                            let snap = engine.snapshot();
                            if let SessionStatus::Connected(info) = &snap.session_status {
                                engine.sync_clipboard_now();
                                if let Some(hook) = &kbd_hook {
                                    hook.set_active(
                                        !info.view_only
                                            && !ui_state.pan_mode
                                            && ui_state.capture_hotkeys
                                            && !egui_ctx.wants_keyboard_input(),
                                    );
                                }
                            }
                        }
                    }
                    WindowEvent::Resized(size) => {
                        renderer.resize(size);
                        let snap = engine.snapshot();
                        if let SessionStatus::Connected(info) = &snap.session_status {
                            renderer::clamp_pan_origin(
                                &mut ui_state.pan_origin,
                                info.desktop_size,
                                remote_viewport_size(&window, true),
                                ui_state.scale_mode,
                            );
                            renderer.pan(
                                ui_state.pan_origin[0] as u32,
                                ui_state.pan_origin[1] as u32,
                            );
                        }
                        window.request_redraw();
                    }
                    WindowEvent::ScaleFactorChanged { .. } => {
                        renderer.resize(window.inner_size());
                        window.request_redraw();
                    }
                    WindowEvent::RedrawRequested => {
                        let snap = engine.snapshot();
                        if snap.exit_for_update {
                            if let Some(hook) = &kbd_hook {
                                hook.set_active(false);
                            }
                            let _ = single_instance_guard.take();
                            engine.send(EngineCommand::Shutdown);
                            target.exit();
                            return;
                        }
                        if !window_visible {
                            return;
                        }
                        let is_connected =
                            matches!(snap.session_status, SessionStatus::Connected(_));

                        if !matches!(snap.session_status, SessionStatus::NeedPassword { .. }) {
                            ui_state.password_focused_once = false;
                            ui_state.show_modal_password = false;
                        }

                        // 检测连接/断开状态转换（全程保持一体化无边框窗口，窗口化远控顶部呈现 36px 自绘状态条）
                        if is_connected && !ui_state.was_connected {
                            ui_state.was_connected = true;
                            ui_state.scale_mode = snap.config.default_scale_mode;
                            ui_state.pan_mode = false;
                            ui_state.pan_origin = [0, 0];
                            ui_state.hud.reset_for_session();
                            ui_state.password_input.clear();
                            ui_state.password_focused_once = false;
                            renderer.set_scale_mode(ui_state.scale_mode);
                            renderer.pan(0, 0);
                        } else if !is_connected && ui_state.was_connected {
                            ui_state.was_connected = false;
                            ui_state.pan_mode = false;
                            ui_state.middle_dragging = false;
                            ui_state.hud.dragging = false;
                            ui_state.custom_cursor_tex = None;
                            renderer.clear_desktop();
                            renderer.set_top_inset_px(0);
                            if window.fullscreen().is_some() {
                                window.set_fullscreen(None);
                            }
                            window.set_title(APP_TITLE);
                        }
                        renderer.set_top_inset_px(session_top_inset_px(&window, is_connected));

                        // 若处于远控连接中，按 NV12 硬件视频层 + 4:4:4 多脏区无损层增量上传 GPU
                        if is_connected {
                            let mut fb = engine.frames.lock().unwrap();
                            if fb.desktop_size.0 > 0 && fb.desktop_size.1 > 0 {
                                if fb.generation != ui_state.synced_generation {
                                    if renderer.set_desktop_size(fb.desktop_size).is_ok() {
                                        ui_state.synced_generation = fb.generation;
                                        renderer::clamp_pan_origin(
                                            &mut ui_state.pan_origin,
                                            fb.desktop_size,
                                            remote_viewport_size(&window, true),
                                            ui_state.scale_mode,
                                        );
                                        renderer.pan(
                                            ui_state.pan_origin[0] as u32,
                                            ui_state.pan_origin[1] as u32,
                                        );
                                    }
                                }
                                let pending_nv12 = fb.pending_nv12.take();
                                let pending_rects = if fb.pending_lossless_rects.is_empty() {
                                    Vec::new()
                                } else {
                                    std::mem::take(&mut fb.pending_lossless_rects)
                                };
                                if let Some((nv12, hints)) = pending_nv12 {
                                    renderer.upload_nv12(&nv12, &hints);
                                }
                                if !pending_rects.is_empty() {
                                    let bgra = fb.decoder.framebuffer_bgra();
                                    if !bgra.is_empty() {
                                        renderer.upload_lossless_rects(bgra, &pending_rects);
                                    }
                                }
                            }
                        }

                        // 更新窗口标题（每秒最多刷新一次）
                        if let SessionStatus::Connected(info) = &snap.session_status {
                            if last_title_update.elapsed() >= Duration::from_secs(1) {
                                last_title_update = Instant::now();
                                let mode_str = ui_state.scale_mode.short_label();
                                window.set_title(&format!(
                                    "{} ({}) · {}×{} {} · {:.1}ms · {:.0} FPS · {:.2} Mbps",
                                    info.host_name,
                                    info.host_ip,
                                    info.desktop_size.0,
                                    info.desktop_size.1,
                                    mode_str,
                                    info.rtt_ms,
                                    info.fps,
                                    info.mbps
                                ));
                            }
                        }

                        // 运行 egui 布局（主工作台或远控悬浮控制胶囊）
                        let raw_input = egui_state.take_egui_input(&window);
                        let is_fullscreen = window.fullscreen().is_some();
                        let local_monitor_px = window
                            .current_monitor()
                            .or_else(|| window.primary_monitor())
                            .map(|m| (m.size().width, m.size().height));
                        let prev_scale_mode = ui_state.scale_mode;
                        ui_state.window_maximized = window.is_maximized();
                        theme::apply_appearance(
                            &egui_ctx,
                            if ui_state.effective_light() {
                                theme::ThemeKind::Light
                            } else {
                                theme::ThemeKind::Dark
                            },
                            ui_state.accent,
                        );
                        let viewport_px = remote_viewport_size(&window, is_connected);
                        let full_output = egui_ctx.run(raw_input, |ctx| {
                            render_ui(
                                ctx,
                                &snap,
                                &mut ui_state,
                                &engine,
                                is_fullscreen,
                                local_monitor_px,
                                viewport_px,
                            );
                        });
                        egui_state.handle_platform_output(
                            &window,
                            full_output.platform_output.clone(),
                        );

                        // 根据 egui 动画需求调度精准重绘（确保开关/滑块/进度环/悬浮窗淡入淡出顺滑无卡顿）
                        let repaint_delay = full_output
                            .viewport_output
                            .get(&egui::ViewportId::ROOT)
                            .map(|v| v.repaint_delay)
                            .unwrap_or(Duration::MAX);
                        if repaint_delay.is_zero() {
                            next_repaint = None;
                            window.request_redraw();
                        } else if repaint_delay < Duration::from_secs(2) {
                            next_repaint = Some(Instant::now() + repaint_delay);
                        } else {
                            next_repaint = None;
                        }

                        // 应用 UI 触发的窗口/渲染动作
                        let cur_light = ui_state.effective_light();
                        if ui_state.theme_mode != applied_window_theme
                            || cur_light != applied_effective_light
                        {
                            applied_window_theme = ui_state.theme_mode;
                            applied_effective_light = cur_light;
                            sync_window_theme(
                                &window,
                                applied_window_theme,
                                applied_effective_light,
                            );
                        }
                        if let Some(cmd) = ui_state.window_cmd.take() {
                            match cmd {
                                WindowCmd::Drag => {
                                    // 仅在窗口聚焦时触发（防止 Linux X11 未聚焦下永久夺取输入）
                                    if ui_state.focused {
                                        let _ = window.drag_window();
                                        // Win32 模态拖拽循环会吞掉 WM_LBUTTONUP，补发抬起事件防 egui 误判左键常按
                                        #[cfg(windows)]
                                        {
                                            let pos = egui_ctx
                                                .pointer_latest_pos()
                                                .unwrap_or(egui::Pos2::ZERO);
                                            egui_state.egui_input_mut().events.push(
                                                egui::Event::PointerButton {
                                                    pos,
                                                    button: egui::PointerButton::Primary,
                                                    pressed: false,
                                                    modifiers: egui::Modifiers::NONE,
                                                },
                                            );
                                            window.request_redraw();
                                        }
                                    }
                                }
                                WindowCmd::Resize(dir) => {
                                    if ui_state.focused {
                                        let _ = window.drag_resize_window(dir);
                                        #[cfg(windows)]
                                        {
                                            let pos = egui_ctx
                                                .pointer_latest_pos()
                                                .unwrap_or(egui::Pos2::ZERO);
                                            egui_state.egui_input_mut().events.push(
                                                egui::Event::PointerButton {
                                                    pos,
                                                    button: egui::PointerButton::Primary,
                                                    pressed: false,
                                                    modifiers: egui::Modifiers::NONE,
                                                },
                                            );
                                            window.request_redraw();
                                        }
                                    }
                                }
                                WindowCmd::Minimize => window.set_minimized(true),
                                WindowCmd::ToggleMaximize => {
                                    window.set_maximized(!window.is_maximized());
                                }
                                WindowCmd::Close => {
                                    handle_close!();
                                    return;
                                }
                            }
                        }
                        renderer.set_scale_mode(ui_state.scale_mode);
                        if ui_state.scale_mode != prev_scale_mode {
                            if let SessionStatus::Connected(info) = &snap.session_status {
                                let vp = remote_viewport_size(&window, true);
                                renderer::clamp_pan_origin(
                                    &mut ui_state.pan_origin,
                                    info.desktop_size,
                                    vp,
                                    ui_state.scale_mode,
                                );
                                renderer.pan(
                                    ui_state.pan_origin[0] as u32,
                                    ui_state.pan_origin[1] as u32,
                                );
                                if !renderer::can_pan_viewport(
                                    vp,
                                    info.desktop_size,
                                    ui_state.scale_mode,
                                ) {
                                    ui_state.pan_mode = false;
                                }
                            }
                        }
                        if ui_state.request_toggle_fullscreen {
                            ui_state.request_toggle_fullscreen = false;
                            if window.fullscreen().is_some() {
                                window.set_fullscreen(None);
                            } else {
                                window.set_fullscreen(Some(Fullscreen::Borderless(None)));
                            }
                            engine.send_input(InputEvent::ReleaseAll);
                        }
                        if ui_state.request_exit_fullscreen {
                            ui_state.request_exit_fullscreen = false;
                            if window.fullscreen().is_some() {
                                window.set_fullscreen(None);
                            }
                        }

                        // 同步 Windows 低级键盘钩子激活状态（确保只读/平移/隐藏托盘/关闭热键透传/断连时立即放行本机按键）
                        if let Some(hook) = &kbd_hook {
                            let (hook_active, can_pan) = match &snap.session_status {
                                SessionStatus::Connected(info) => (
                                    window_visible
                                        && !info.view_only
                                        && ui_state.focused
                                        && !ui_state.pan_mode
                                        && ui_state.capture_hotkeys
                                        && !egui_ctx.wants_keyboard_input(),
                                    renderer::can_pan_viewport(
                                        remote_viewport_size(&window, true),
                                        info.desktop_size,
                                        ui_state.scale_mode,
                                    ),
                                ),
                                _ => (false, false),
                            };
                            hook.set_can_pan(can_pan);
                            hook.set_active(hook_active);
                        }

                        let ppp = full_output.pixels_per_point;
                        if let Ok(false) =
                            renderer.render_with_egui(is_connected, &egui_ctx, full_output, ppp)
                        {
                            window.request_redraw();
                        }
                    }
                    WindowEvent::KeyboardInput {
                        event,
                        is_synthetic: false,
                        ..
                    } => {
                        let snap = engine.snapshot();
                        if let SessionStatus::Connected(info) = &snap.session_status {
                            if !ui_state.focused || egui_ctx.wants_keyboard_input() {
                                return;
                            }
                            let pressed = event.state == ElementState::Pressed;
                            let ctrl_alt = modifiers.control_key() && modifiers.alt_key();

                            // 热键透传开启时：普通 F1~F12（含 F10/F11）全部直达远端，本地全屏/缩放/开关改用 Ctrl+Alt+F11/F10/Pause；
                            // 热键透传关闭时：保留直接按 F11 全屏、F10 切换缩放。
                            if ctrl_alt && event.physical_key == PhysicalKey::Code(KeyCode::Pause) {
                                if pressed && !event.repeat {
                                    ui_state.capture_hotkeys = !ui_state.capture_hotkeys;
                                    engine.send_input(InputEvent::ReleaseAll);
                                    window.request_redraw();
                                }
                                return;
                            }
                            if event.physical_key == PhysicalKey::Code(KeyCode::F11)
                                && (!ui_state.capture_hotkeys || ctrl_alt)
                            {
                                if pressed && !event.repeat {
                                    if window.fullscreen().is_some() {
                                        window.set_fullscreen(None);
                                    } else {
                                        window.set_fullscreen(Some(Fullscreen::Borderless(None)));
                                    }
                                    engine.send_input(InputEvent::ReleaseAll);
                                }
                                return;
                            }
                            if event.physical_key == PhysicalKey::Code(KeyCode::F10)
                                && (!ui_state.capture_hotkeys || ctrl_alt)
                            {
                                if pressed && !event.repeat {
                                    ui_state.scale_mode = match ui_state.scale_mode {
                                        ScaleMode::Fit => ScaleMode::OneToOne,
                                        ScaleMode::OneToOne => ScaleMode::Stretch,
                                        ScaleMode::Stretch | ScaleMode::CustomPercent(_) => {
                                            ScaleMode::Fit
                                        }
                                    };
                                    if !renderer::can_pan_viewport(
                                        remote_viewport_size(&window, true),
                                        info.desktop_size,
                                        ui_state.scale_mode,
                                    ) {
                                        ui_state.pan_mode = false;
                                    }
                                    renderer::clamp_pan_origin(
                                        &mut ui_state.pan_origin,
                                        info.desktop_size,
                                        remote_viewport_size(&window, true),
                                        ui_state.scale_mode,
                                    );
                                    renderer.set_scale_mode(ui_state.scale_mode);
                                    renderer.pan(
                                        ui_state.pan_origin[0] as u32,
                                        ui_state.pan_origin[1] as u32,
                                    );
                                    window.request_redraw();
                                }
                                return;
                            }
                            if event.physical_key == PhysicalKey::Code(KeyCode::ScrollLock)
                                && renderer::can_pan_viewport(
                                    remote_viewport_size(&window, true),
                                    info.desktop_size,
                                    ui_state.scale_mode,
                                )
                            {
                                if pressed && !event.repeat {
                                    ui_state.pan_mode = !ui_state.pan_mode;
                                    engine.send_input(InputEvent::ReleaseAll);
                                    window.request_redraw();
                                }
                                return;
                            }
                            if ui_state.pan_mode {
                                if pressed {
                                    match event.physical_key {
                                        PhysicalKey::Code(KeyCode::ArrowLeft) => {
                                            ui_state.pan_origin[0] -= 128
                                        }
                                        PhysicalKey::Code(KeyCode::ArrowRight) => {
                                            ui_state.pan_origin[0] += 128
                                        }
                                        PhysicalKey::Code(KeyCode::ArrowUp) => {
                                            ui_state.pan_origin[1] -= 128
                                        }
                                        PhysicalKey::Code(KeyCode::ArrowDown) => {
                                            ui_state.pan_origin[1] += 128
                                        }
                                        _ => return,
                                    }
                                    renderer::clamp_pan_origin(
                                        &mut ui_state.pan_origin,
                                        info.desktop_size,
                                        remote_viewport_size(&window, true),
                                        ui_state.scale_mode,
                                    );
                                    renderer.pan(
                                        ui_state.pan_origin[0] as u32,
                                        ui_state.pan_origin[1] as u32,
                                    );
                                    window.request_redraw();
                                }
                                return;
                            }
                            if !info.view_only {
                                if let Some(key) =
                                    crate::keyboard::physical_key_to_logical(event.physical_key)
                                {
                                    engine.send_input(InputEvent::Key { key, pressed });
                                }
                            }
                        }
                    }
                    WindowEvent::CursorLeft { .. } => {
                        ui_state.pointer_px = None;
                        ui_state.middle_dragging = false;
                        if ui_state.custom_cursor_tex.is_some() {
                            window.request_redraw();
                        }
                    }
                    WindowEvent::CursorMoved { position, .. } => {
                        let cur = (position.x, position.y);
                        let prev = ui_state.pointer_px;
                        ui_state.pointer_px = Some(cur);

                        let snap = engine.snapshot();
                        if let SessionStatus::Connected(info) = &snap.session_status {
                            // 正在拖拽悬浮控制条时绝对不穿透到远端
                            if ui_state.hud.dragging {
                                return;
                            }

                            // 1:1 或自由放大模式下支持按住鼠标中键平滑拖拽画布
                            if ui_state.middle_dragging && ui_state.scale_mode.supports_pan() {
                                if let Some(last) = ui_state.last_drag_pos.or(prev) {
                                    let dx = (last.0 - cur.0).round() as i32;
                                    let dy = (last.1 - cur.1).round() as i32;
                                    ui_state.pan_origin[0] += dx;
                                    ui_state.pan_origin[1] += dy;
                                    renderer::clamp_pan_origin(
                                        &mut ui_state.pan_origin,
                                        info.desktop_size,
                                        remote_viewport_size(&window, true),
                                        ui_state.scale_mode,
                                    );
                                    renderer.pan(
                                        ui_state.pan_origin[0] as u32,
                                        ui_state.pan_origin[1] as u32,
                                    );
                                    ui_state.last_drag_pos = Some(cur);
                                    window.request_redraw();
                                }
                                return;
                            }

                            // 自定义 RGBA 光标叠加层需要跟随本机鼠标实时重绘，保持 0ms 本地跟手度
                            if matches!(
                                info.remote_cursor,
                                my_remote_media::cursor_capture::ResolvedCursor::Custom(_)
                            ) {
                                window.request_redraw();
                            }

                            if ui_state.focused
                                && !info.view_only
                                && !ui_state.pan_mode
                                && !egui_ctx.is_pointer_over_area()
                                && !egui_ctx.wants_pointer_input()
                            {
                                if let Some((x, y)) = map_window_cursor_to_remote(
                                    cur,
                                    &window,
                                    info.desktop_size,
                                    ui_state.scale_mode,
                                    ui_state.pan_origin,
                                ) {
                                    engine.send_input(InputEvent::MouseMoveAbs { x, y });
                                }
                            }
                        }
                    }
                    WindowEvent::MouseInput { state, button, .. } => {
                        let snap = engine.snapshot();
                        if let SessionStatus::Connected(info) = &snap.session_status {
                            let pressed = state == ElementState::Pressed;
                            // 悬浮控制条与统计浮层上的点击绝对不穿透到远端桌面
                            if egui_ctx.is_pointer_over_area()
                                || egui_ctx.wants_pointer_input()
                                || ui_state.hud.dragging
                            {
                                if !pressed {
                                    ui_state.middle_dragging = false;
                                }
                                return;
                            }

                            // 1:1 或自由放大且开启平移模式时，按住中键直接拖拽画面
                            if button == winit::event::MouseButton::Middle
                                && ui_state.scale_mode.supports_pan()
                                && ui_state.pan_mode
                            {
                                ui_state.middle_dragging = pressed;
                                ui_state.last_drag_pos =
                                    if pressed { ui_state.pointer_px } else { None };
                                return;
                            }

                            if !ui_state.focused || info.view_only || ui_state.pan_mode {
                                return;
                            }
                            if pressed {
                                let Some(pt) = ui_state.pointer_px else {
                                    return;
                                };
                                let Some((x, y)) = map_window_cursor_to_remote(
                                    pt,
                                    &window,
                                    info.desktop_size,
                                    ui_state.scale_mode,
                                    ui_state.pan_origin,
                                ) else {
                                    return;
                                };
                                engine.send_input(InputEvent::MouseMoveAbs { x, y });
                            }
                            use winit::event::MouseButton as B;
                            let btn = match button {
                                B::Left => MouseButton::Left,
                                B::Right => MouseButton::Right,
                                B::Middle => MouseButton::Middle,
                                B::Back => MouseButton::Back,
                                B::Forward => MouseButton::Forward,
                                _ => return,
                            };
                            engine.send_input(InputEvent::MouseButton {
                                button: btn,
                                pressed,
                            });
                        }
                    }
                    WindowEvent::MouseWheel { delta, .. } => {
                        let snap = engine.snapshot();
                        if let SessionStatus::Connected(info) = &snap.session_status {
                            if !ui_state.focused
                                || info.view_only
                                || ui_state.pan_mode
                                || ui_state.hud.dragging
                                || egui_ctx.is_pointer_over_area()
                                || egui_ctx.wants_pointer_input()
                            {
                                return;
                            }
                            if let Some(pt) = ui_state.pointer_px {
                                if let Some((x, y)) = map_window_cursor_to_remote(
                                    pt,
                                    &window,
                                    info.desktop_size,
                                    ui_state.scale_mode,
                                    ui_state.pan_origin,
                                ) {
                                    engine.send_input(InputEvent::MouseMoveAbs { x, y });
                                    let (dx, dy) = match delta {
                                        MouseScrollDelta::LineDelta(x, y) => {
                                            (x as f64 * 120.0, y as f64 * 120.0)
                                        }
                                        MouseScrollDelta::PixelDelta(p) => (p.x * 3.0, p.y * 3.0),
                                    };
                                    engine.send_input(InputEvent::MouseWheel {
                                        dx: -dx.round() as i32,
                                        dy: dy.round() as i32,
                                    });
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::AboutToWait => {
                if !window_visible {
                    return;
                }
                let due = next_repaint
                    .map(|t| Instant::now() >= t)
                    .unwrap_or(false);
                if due {
                    next_repaint = None;
                    window.request_redraw();
                    return;
                }
                let snap = engine.snapshot();
                if matches!(snap.session_status, SessionStatus::Connecting { .. }) {
                    window.request_redraw();
                }
            }
            _ => {}
        }
    })?;

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn render_ui(
    ctx: &egui::Context,
    snap: &EngineUiSnapshot,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
    is_fullscreen: bool,
    local_monitor_px: Option<(u32, u32)>,
    window_px: PhysicalSize<u32>,
) {
    if let SessionStatus::Connected(info) = &snap.session_status {
        chrome::render_session_bar(ctx, info, ui_state, is_fullscreen);
        let can_pan = renderer::can_pan_viewport(window_px, info.desktop_size, ui_state.scale_mode);
        hud::render_remote_hud(
            ctx,
            info,
            ui_state,
            engine,
            is_fullscreen,
            local_monitor_px,
            can_pan,
        );
        chrome::resize_edges(ctx, ui_state, is_fullscreen, true);
        return;
    }

    // ── 主窗口工作台布局（一体化标题栏：侧栏贯通顶部 + 页头与窗口按钮同行） ──
    sidebar::render_sidebar(ctx, snap, ui_state, engine);

    egui::CentralPanel::default()
        .frame(
            Frame::none()
                .fill(theme::CANVAS())
                .inner_margin(Margin {
                    left: 28.0,
                    right: 28.0,
                    top: 0.0,
                    bottom: 22.0,
                }),
        )
        .show(ctx, |ui| {
            // 页头所在的 52px 标题行即窗口拖拽区（按钮等控件后登记，优先响应点击）
            let max = ui.max_rect();
            let drag_rect = egui::Rect::from_min_max(
                egui::pos2(max.left() - 28.0, max.top()),
                egui::pos2(max.right() + 28.0, max.top() + chrome::TITLEBAR_H),
            );
            chrome::drag_region(ui, drag_rect, "central", ui_state);

            match ui_state.tab {
                NavTab::Devices => hub::render_devices_tab(ui, snap, ui_state, engine),
                NavTab::Settings => settings::render_settings_tab(ui, snap, ui_state, engine),
            }
        });

    // ── Toast：底部居中浮层（不再挤占一体化标题行） ──
    if let Some((msg, is_err)) = &snap.toast {
        let screen = ctx.screen_rect();
        let content_w = (screen.width() - theme::SIDEBAR_WIDTH - 52.0).clamp(280.0, 560.0);
        let cx = theme::SIDEBAR_WIDTH + (screen.width() - theme::SIDEBAR_WIDTH) * 0.5;
        egui::Area::new(egui::Id::new("toast_overlay"))
            .order(egui::Order::Foreground)
            .anchor(
                egui::Align2::CENTER_BOTTOM,
                egui::vec2(cx - screen.center().x, -18.0),
            )
            .show(ctx, |ui| {
                ui.set_width(content_w);
                hub::render_toast(ui, msg, *is_err, engine);
            });
    }


    // ── 3 阶段连接管线弹窗 ──
    if let SessionStatus::Connecting {
        target_name,
        target_ip,
        stage,
    } = &snap.session_status
    {
        modals::render_connecting_modal(ctx, target_name, target_ip, stage, engine);
    }

    // ── 可选 6~8 位固定访问密码弹窗 ──
    if let SessionStatus::NeedPassword {
        target_name,
        target_ip,
        view_only,
        error,
    } = &snap.session_status
    {
        modals::render_password_modal(
            ctx,
            target_name,
            target_ip,
            *view_only,
            error.as_deref(),
            ui_state,
            engine,
        );
    }

    // 窗口按钮最后绘制，保证始终位于遮罩与弹窗之上；边缘缩放热区在其后判定，永不劫持按钮点击
    chrome::window_controls(ctx, ui_state);
    chrome::resize_edges(ctx, ui_state, is_fullscreen, false);
}
