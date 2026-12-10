//! 跨平台混合架构桌面 GUI（路线 2）：
//! - **主工作台窗口 (`hub_window`)**：`winit` 无边框/透明标题栏窗口 + `wry` 系统原生 WebView
//!   （Windows Edge WebView2 / macOS WKWebView / Linux WebKitGTK），提供 ClearType/CoreText/FreeType
//!   亚像素锐利排版与 1:1 设计稿交互，通过轻量 JSON IPC 直连 `EngineHandle`；
//! - **远控桌面窗口**：在同一窗口用标签切换远端显示器，副屏也可独立开窗
//!   （DX12 / Metal / Vulkan 零拷贝混合管线 + 36px `.sbar` 状态顶栏 + `egui` 悬浮控制胶囊 HUD +
//!   Windows 低级键盘钩子动态跟随），与主工作台窗口互不抢占层级、零性能折损。

mod chrome;
#[cfg(windows)]
mod display_tab_drag;
mod display_tabs;
mod file_transfer;
mod hud;
mod icons;
pub(crate) mod ipc;
#[cfg(windows)]
mod remote_drag;
mod state;
mod theme;
#[cfg(test)]
mod snapshot_test;
mod webview_hub;
mod widgets;

use crate::config::ScaleMode;
use crate::engine::{
    spawn_engine, ConnectedSessionInfo, EngineCommand, EngineHandle, EngineUiSnapshot,
    FrameBufferState, GuiWake, SessionStatus,
};
use crate::tray::{acquire_single_instance_or_wake, SystemTrayHandle, TrayAction};
use crate::viewer::renderer;
use crate::win_kbd_hook::{HookLocalAction, WinKeyboardHook};
use anyhow::Result;
use display_tabs::{DisplayTabAction, TabPlacement, PRIMARY_DISPLAY};
use ipc::WebIpcCommand;
use my_remote_proto::{InputEvent, MouseButton, VirtualDisplayAction, VirtualDisplayMode};
use state::{AppearanceState, ThemeMode, UiLocalState, WindowCmd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use webview_hub::WebViewHub;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Event, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ControlFlow, EventLoopBuilder, EventLoopWindowTarget};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::monitor::MonitorHandle;
use winit::window::{Fullscreen, Icon as WinitIcon, Window, WindowBuilder, WindowId};

const APP_ICON_128_RGBA: &[u8] = include_bytes!("../../assets/icon_128.rgba");
const APP_TITLE: &str = "Lucidesk 澄屏 · 跨平台 4:4:4 P2P 远程桌面";

pub fn is_light_theme() -> bool {
    theme::is_light()
}

/// 查询当前远控窗口所在显示器的最优本机适配分辨率（带缓存，避免每帧触发系统显示枚举）：
/// - macOS 外接 2K 屏开 5K HiDPI 时，自动解析为真实物理面板像素 `2560×1440`；
/// - MacBook 内置 Retina 屏及 Windows / Linux 保持当前物理/Retina 像素。
fn resolve_session_local_monitor_px(
    window: &Window,
    cache: &mut Option<(u32, (u32, u32), (u32, u32))>,
) -> Option<(u32, u32)> {
    let monitor = window
        .current_monitor()
        .or_else(|| window.primary_monitor())?;
    let backing_px = (monitor.size().width, monitor.size().height);
    #[cfg(target_os = "macos")]
    let display_id = {
        use winit::platform::macos::MonitorHandleExtMacOS;
        monitor.native_id()
    };
    #[cfg(not(target_os = "macos"))]
    let display_id = 0u32;

    if let Some((cid, cback, cresolved)) = *cache {
        if cid == display_id && cback == backing_px {
            return Some(cresolved);
        }
    }
    let resolved =
        my_remote_media::display_control::resolve_local_monitor_remote_px(display_id, backing_px);
    *cache = Some((display_id, backing_px, resolved));
    Some(resolved)
}

/// 纯逻辑判定：连入远端设备且收到虚拟显示器状态后，是否应自动启用/适配高分虚拟屏并匹配主控端当前显示器物理像素分辨率：
/// 1. 若用户为该设备开启了「连接自动仅用虚拟屏」：物理屏在线 (`Off`) 时自动切入独占高分虚拟屏；
/// 2. 若远端无实体屏/物理关屏触发了无头自动虚拟屏 (`AutoFallback`，Parsec VDD 出厂默认 1080p)：
///    即使未勾选「连接自动仅用虚拟屏」，只要分辨率与主控端不一致也自动适配至主控端分辨率，避免停留在 1080p。
pub(crate) fn should_trigger_auto_exclusive_vdd(
    already_triggered: bool,
    is_primary_window: bool,
    info: &ConnectedSessionInfo,
    local_monitor_px: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    if already_triggered || !is_primary_window || info.assisted || info.view_only {
        return None;
    }
    let (mw, mh) = local_monitor_px?;
    if !(800..=7680).contains(&mw) || !(600..=4320).contains(&mh) {
        return None;
    }
    let vdd = info.virtual_display_state.as_ref()?;
    if !vdd.supported || !vdd.driver_ready || vdd.driver_installing {
        return None;
    }
    match vdd.mode {
        VirtualDisplayMode::Off if info.auto_exclusive_virtual_display => Some((mw, mh)),
        VirtualDisplayMode::AutoFallback if info.desktop_size != (mw, mh) => Some((mw, mh)),
        _ => None,
    }
}

fn load_window_icon() -> Option<WinitIcon> {
    WinitIcon::from_rgba(APP_ICON_128_RGBA.to_vec(), 128, 128).ok()
}

fn configure_frameless_window(mut wb: WindowBuilder) -> WindowBuilder {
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
        #[cfg(windows)]
        {
            use winit::platform::windows::WindowBuilderExtWindows;
            wb = wb.with_taskbar_icon(Some(icon.clone()));
        }
        wb = wb.with_window_icon(Some(icon));
    }
    wb
}

#[cfg(windows)]
const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;
#[cfg(windows)]
const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
#[cfg(windows)]
const DWMWA_BORDER_COLOR: u32 = 34;
#[cfg(any(windows, test))]
const DWMWCP_DONOTROUND: u32 = 1;
#[cfg(any(windows, test))]
const DWMWCP_ROUND: u32 = 2;
#[cfg(any(windows, test))]
const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
#[cfg(any(windows, test))]
const WIN11_BORDER_LIGHT_COLORREF: u32 = 0x00E2_D2C7;
#[cfg(any(windows, test))]
const WIN11_BORDER_DARK_COLORREF: u32 = 0x003B_291F;

/// 计算 Win11 DWM 标题栏暗色、圆角与边框色属性。
///
/// 全屏或最大化贴边显示时必须显式关闭圆角（`DWMWCP_DONOTROUND`）与边框色
/// （`DWMWA_COLOR_NONE`），否则 Windows 11 DWM 会继续保留显式设置的 1px 亮/白边与圆角裁切。
#[cfg(any(windows, test))]
fn win11_window_chrome_attrs(light: bool, edge_to_edge: bool) -> (i32, u32, u32) {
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

#[cfg(windows)]
fn apply_win11_window_chrome_with_state(window: &Window, light: bool, edge_to_edge: bool) {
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

#[cfg(not(windows))]
fn apply_win11_window_chrome_with_state(_window: &Window, _light: bool, _edge_to_edge: bool) {}

fn apply_win11_window_chrome(window: &Window, light: bool) {
    let edge_to_edge = window.fullscreen().is_some() || window.is_maximized();
    apply_win11_window_chrome_with_state(window, light, edge_to_edge);
}

fn sync_window_theme(window: &Window, mode: ThemeMode, effective_light: bool) {
    let target = match mode {
        ThemeMode::Dark => Some(winit::window::Theme::Dark),
        ThemeMode::Light => Some(winit::window::Theme::Light),
        ThemeMode::System => None,
    };
    window.set_theme(target);
    apply_win11_window_chrome(window, effective_light);
}

#[cfg(windows)]
fn window_native_hwnd(window: &Window) -> isize {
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
fn window_native_hwnd(_window: &Window) -> isize {
    0
}

#[cfg(windows)]
fn foreground_native_hwnd() -> isize {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    unsafe { GetForegroundWindow().0 as isize }
}

#[cfg(not(windows))]
fn foreground_native_hwnd() -> isize {
    0
}

#[cfg(windows)]
fn is_window_foreground(window: &Window) -> bool {
    let hwnd = window_native_hwnd(window);
    hwnd != 0 && foreground_native_hwnd() == hwnd
}

#[cfg(not(windows))]
fn is_window_foreground(window: &Window) -> bool {
    window.has_focus()
}

#[cfg(windows)]
fn is_primary_mouse_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SWAPBUTTON};
    unsafe {
        let swapped = GetSystemMetrics(SM_SWAPBUTTON) != 0;
        let vk = if swapped { VK_RBUTTON.0 } else { VK_LBUTTON.0 };
        (GetAsyncKeyState(i32::from(vk)) as u16 & 0x8000) != 0
    }
}

#[cfg(not(windows))]
fn is_primary_mouse_down() -> bool {
    true
}

fn session_top_inset_px(window: &Window, is_connected: bool) -> u32 {
    if is_connected && window.fullscreen().is_none() {
        (chrome::SESSION_BAR_H * window.scale_factor() as f32).round() as u32
    } else {
        0
    }
}

fn remote_viewport_size(window: &Window) -> PhysicalSize<u32> {
    let sz = window.inner_size();
    let inset = session_top_inset_px(window, true);
    PhysicalSize::new(sz.width, sz.height.saturating_sub(inset).max(1))
}

fn map_window_cursor_to_remote(
    cursor_px: (f64, f64),
    window: &Window,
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
        remote_viewport_size(window),
        desktop,
        scale_mode,
        pan_origin,
    )
}

fn monitor_contains(monitor: &MonitorHandle, point: PhysicalPosition<i32>) -> bool {
    let origin = monitor.position();
    let size = monitor.size();
    let x = i64::from(point.x) - i64::from(origin.x);
    let y = i64::from(point.y) - i64::from(origin.y);
    (0..i64::from(size.width)).contains(&x) && (0..i64::from(size.height)).contains(&y)
}

fn clamp_window_origin(
    wanted: PhysicalPosition<i32>,
    origin: PhysicalPosition<i32>,
    area: PhysicalSize<u32>,
    size: PhysicalSize<u32>,
) -> PhysicalPosition<i32> {
    let max_x = origin
        .x
        .saturating_add(area.width.saturating_sub(size.width) as i32);
    let max_y = origin
        .y
        .saturating_add(area.height.saturating_sub(size.height) as i32);
    PhysicalPosition::new(
        wanted.x.clamp(origin.x, max_x),
        wanted.y.clamp(origin.y, max_y),
    )
}

/// 独立原生 `wgpu + egui` 远控桌面会话窗口实例
struct ActiveSessionWindow {
    window: Arc<Window>,
    detached_display_id: Option<u32>,
    frames: Option<Arc<Mutex<FrameBufferState>>>,
    renderer: renderer::Renderer,
    primary_layer: renderer::DesktopLayer,
    waiting_for_present: bool,
    egui_ctx: egui::Context,
    egui_state: egui_winit::State,
    ui_state: UiLocalState,
    modifiers: ModifiersState,
    last_title_update: Instant,
    next_repaint: Option<Instant>,
    #[cfg(windows)]
    tab_drag: display_tab_drag::TabDrag,
    #[cfg(windows)]
    restore_maximized_on_exit: bool,
}

impl ActiveSessionWindow {
    fn set_fullscreen(&mut self, fullscreen: bool) {
        let currently_fullscreen = self.window.fullscreen().is_some();
        if currently_fullscreen == fullscreen {
            if fullscreen {
                apply_win11_window_chrome_with_state(
                    &self.window,
                    self.ui_state.effective_light(),
                    true,
                );
            }
            return;
        }
        if fullscreen {
            let target_monitor = self.window.current_monitor();
            #[cfg(windows)]
            {
                use winit::platform::windows::WindowExtWindows;
                self.restore_maximized_on_exit = self.window.is_maximized();
                if self.restore_maximized_on_exit {
                    // winit 0.29 在最大化状态下直接进全屏时 WM_NCCALCSIZE 仍会把客户区截断为 rcWork；
                    // 先退出最大化再基于原显示器进入全屏，确保全屏客户区严丝合缝覆盖整块屏幕。
                    self.window.set_maximized(false);
                }
                // 关闭无边框阴影，阻止 winit 0.29 的 WM_NCCALCSIZE 把全屏客户区上下偏 1px 露出顶部白线。
                self.window.set_undecorated_shadow(false);
            }
            self.window
                .set_fullscreen(Some(Fullscreen::Borderless(target_monitor)));
            apply_win11_window_chrome_with_state(
                &self.window,
                self.ui_state.effective_light(),
                true,
            );
        } else {
            self.window.set_fullscreen(None);
            #[cfg(windows)]
            {
                use winit::platform::windows::WindowExtWindows;
                self.window.set_undecorated_shadow(true);
                if std::mem::take(&mut self.restore_maximized_on_exit) {
                    self.window.set_maximized(true);
                }
            }
            apply_win11_window_chrome(&self.window, self.ui_state.effective_light());
        }
        self.renderer
            .set_top_inset_px(session_top_inset_px(&self.window, true));
        self.window.request_redraw();
    }

    fn toggle_fullscreen(&mut self) {
        let next = self.window.fullscreen().is_none();
        self.set_fullscreen(next);
    }
    fn desktop_size(&self) -> (u32, u32) {
        self.frames
            .as_ref()
            .map_or((0, 0), |frames| frames.lock().unwrap().desktop_size)
    }

    fn can_send_input(&self) -> bool {
        !self.waiting_for_present
            && (self.ui_state.remote_monitor_id.is_none() || self.renderer.has_frame_content())
    }

    fn show_tab(&mut self, id: Option<u32>, frames: Option<Arc<Mutex<FrameBufferState>>>) {
        let old_id = self.ui_state.remote_monitor_id;
        if old_id == id
            && match (&self.frames, &frames) {
                (Some(old), Some(new)) => Arc::ptr_eq(old, new),
                (None, None) => true,
                _ => false,
            }
        {
            return;
        }
        if old_id.is_none() != id.is_none() {
            self.renderer.swap_desktop(&mut self.primary_layer);
            if id.is_none() {
                self.primary_layer = renderer::DesktopLayer::default();
            }
        } else {
            self.renderer.clear_desktop();
        }
        self.frames = frames;
        self.waiting_for_present = true;
        self.ui_state.remote_monitor_id = id;
        self.ui_state.pan_origin = [0, 0];
        self.ui_state.pan_mode = false;
        self.ui_state.middle_dragging = false;
        self.ui_state.last_drag_pos = None;
        self.renderer.pan(0, 0);
    }

    fn upload_pending_video(&mut self, primary_frames: &Mutex<FrameBufferState>) {
        if self.ui_state.remote_monitor_id.is_some()
            && self
                .ui_state
                .display_tabs
                .as_ref()
                .is_some_and(|tabs| !tabs.is_detached(PRIMARY_DISPLAY))
        {
            // Keep the primary layer current while its tab is hidden, including static 4:4:4 tiles.
            let mut primary = primary_frames.lock().unwrap();
            if primary.pending_nv12.is_some() || !primary.pending_lossless_rects.is_empty() {
                self.renderer.swap_desktop(&mut self.primary_layer);
                upload_pending_frame(&mut self.renderer, &mut primary, true);
                self.renderer.swap_desktop(&mut self.primary_layer);
            }
        }
        if let Some(frames) = &self.frames {
            let mut frames = frames.lock().unwrap();
            if upload_pending_frame(
                &mut self.renderer,
                &mut frames,
                self.ui_state.remote_monitor_id.is_none(),
            ) {
                renderer::clamp_pan_origin(
                    &mut self.ui_state.pan_origin,
                    frames.desktop_size,
                    remote_viewport_size(&self.window),
                    self.ui_state.scale_mode,
                );
                self.renderer.pan(
                    self.ui_state.pan_origin[0] as u32,
                    self.ui_state.pan_origin[1] as u32,
                );
            }
        }
    }

    fn move_event(&self, x: i32, y: i32) -> InputEvent {
        match self.ui_state.remote_monitor_id {
            Some(display_id) => InputEvent::MouseMoveOnDisplay { display_id, x, y },
            None => InputEvent::MouseMoveAbs { x, y },
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create(
        target: &EventLoopWindowTarget<GuiWake>,
        rt: &tokio::runtime::Handle,
        anchor_window: &Window,
        snap: &EngineUiSnapshot,
        info: &ConnectedSessionInfo,
        appearance: AppearanceState,
        display_id: Option<u32>,
        placement: Option<TabPlacement>,
        frames: Option<Arc<Mutex<FrameBufferState>>>,
    ) -> Result<Self> {
        let desktop_size = frames.as_ref().map_or_else(
            || {
                info.monitors
                    .iter()
                    .find(|monitor| Some(monitor.id) == display_id)
                    .map_or(info.desktop_size, |monitor| (monitor.width, monitor.height))
            },
            |frames| frames.lock().unwrap().desktop_size,
        );
        let anchor = anchor_window
            .current_monitor()
            .or_else(|| target.primary_monitor());
        let monitor = placement
            .and_then(|placement| {
                target
                    .available_monitors()
                    .find(|monitor| monitor_contains(monitor, placement.point))
            })
            .or_else(|| {
                display_id.and_then(|id| {
                    target
                        .available_monitors()
                        .filter(|m| {
                            anchor
                                .as_ref()
                                .is_none_or(|anchor| anchor.position() != m.position())
                        })
                        .nth(id.saturating_sub(2) as usize)
                })
            })
            .or(anchor);
        let sf = monitor.as_ref().map(|m| m.scale_factor()).unwrap_or(1.0);
        let bar_px = (chrome::SESSION_BAR_H as f64 * sf).round() as u32;
        let work_area = monitor.as_ref().map(|monitor| {
            #[cfg(windows)]
            if display_id.is_some() {
                if let Some(area) = display_tab_drag::work_area(monitor.position()) {
                    return area;
                }
            }
            (monitor.position(), monitor.size())
        });
        let avail_mon_px =
            work_area.map(|(_, size)| (size.width, size.height.saturating_sub(bar_px)));
        let comfort = crate::viewer::compute_comfortable_window_size(avail_mon_px, desktop_size);
        let win_w = comfort.width;
        let win_h = comfort.height.saturating_add(bar_px);

        let title = match display_id {
            Some(id) => format!(
                "{} ({}) · 屏幕 {id} · Lucidesk 澄屏",
                info.host_name, info.host_ip
            ),
            None => format!("{} ({}) · Lucidesk 澄屏", info.host_name, info.host_ip),
        };
        let mut wb = configure_frameless_window(
            WindowBuilder::new()
                .with_title(&title)
                .with_min_inner_size(LogicalSize::new(640.0, 420.0))
                .with_inner_size(PhysicalSize::new(win_w, win_h)),
        );

        if let Some((origin, area)) = work_area {
            let stagger = placement.is_some_and(|p| p.stagger);
            let min_w = if display_id.is_some() && cfg!(windows) {
                (640.0 * sf) as u32
            } else {
                640
            };
            let min_h = if display_id.is_some() && cfg!(windows) {
                (420.0 * sf) as u32
            } else {
                420
            };
            let mut size = PhysicalSize::new(
                win_w
                    .min((f64::from(area.width) * 0.92) as u32)
                    .max(min_w)
                    .min(area.width),
                win_h
                    .min((f64::from(area.height) * 0.90) as u32)
                    .max(min_h)
                    .min(area.height),
            );
            let center = PhysicalPosition::new(
                origin.x + (area.width.saturating_sub(size.width) / 2) as i32,
                origin.y + (area.height.saturating_sub(size.height) / 2) as i32,
            );
            let wanted = if let Some(origin) = placement.and_then(|p| p.origin_at_scale(sf)) {
                origin
            } else if stagger {
                let anchor = anchor_window.outer_position().unwrap_or(center);
                let gap = (f64::from(chrome::SESSION_BAR_H) * sf).ceil() as i32;
                size.height = size.height.min(area.height.saturating_sub(gap as u32));
                let bottom = origin.y + area.height.saturating_sub(size.height) as i32;
                let below = anchor.y.saturating_add(gap);
                let y = if below <= bottom {
                    below
                } else {
                    anchor.y.saturating_sub(gap)
                };
                PhysicalPosition::new(anchor.x.saturating_add(gap / 2), y)
            } else {
                center
            };
            let position = clamp_window_origin(wanted, origin, area, size);
            wb = wb.with_inner_size(size).with_position(position);
        }

        let window = Arc::new(wb.build(target)?);
        sync_window_theme(&window, appearance.theme_mode, appearance.effective_light());

        let mut renderer = rt.block_on(renderer::Renderer::new_shell(window.clone()))?;
        let egui_ctx = egui::Context::default();
        // 远控会话窗口不含任何文本输入框，禁用 egui 内置 Ctrl+加减号/0 缩放，防止拦截远端快捷键
        egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
        theme::configure_fonts(&egui_ctx);
        theme::configure_theme(&egui_ctx);
        theme::apply_appearance(
            &egui_ctx,
            if appearance.effective_light() {
                theme::ThemeKind::Light
            } else {
                theme::ThemeKind::Dark
            },
            appearance.accent,
        );

        let egui_state = egui_winit::State::new(
            egui_ctx.clone(),
            egui::ViewportId::ROOT,
            &window,
            Some(window.scale_factor() as f32),
            None,
        );

        let peer_ip = (!info.assisted).then_some(info.host_ip.as_str());
        let mut ui_state = UiLocalState::new_session(&snap.config, peer_ip, appearance);
        ui_state.remote_monitor_id = display_id.filter(|id| *id != PRIMARY_DISPLAY);
        if display_id.is_some() {
            ui_state.display_tabs = None;
        }
        renderer.set_scale_mode(ui_state.scale_mode);
        renderer.set_top_inset_px(session_top_inset_px(&window, true));
        renderer.pan(0, 0);

        window.focus_window();
        window.request_redraw();

        Ok(Self {
            window,
            detached_display_id: display_id,
            frames,
            renderer,
            primary_layer: renderer::DesktopLayer::default(),
            waiting_for_present: display_id.is_some(),
            egui_ctx,
            egui_state,
            ui_state,
            modifiers: ModifiersState::empty(),
            last_title_update: Instant::now() - Duration::from_secs(2),
            next_repaint: None,
            #[cfg(windows)]
            tab_drag: display_tab_drag::TabDrag::default(),
            #[cfg(windows)]
            restore_maximized_on_exit: false,
        })
    }
}

fn upload_pending_frame(
    renderer: &mut renderer::Renderer,
    frames: &mut FrameBufferState,
    primary: bool,
) -> bool {
    if frames.desktop_size.0 == 0 || frames.desktop_size.1 == 0 {
        return false;
    }
    let Ok(resized) = renderer.sync_desktop_size(frames.desktop_size, frames.generation) else {
        return false;
    };
    let bgra = frames.decoder.framebuffer_bgra();
    // A new window has its own GPU textures. Restore the primary even when the host is idle.
    if resized {
        if let Some(replay) = &frames.primary_replay {
            renderer.restore_frame(replay.nv12.as_ref(), bgra, &replay.tile_mask);
        }
    }
    let pending_video = frames.pending_nv12.take();
    if let Some((nv12, hints)) = &pending_video {
        renderer.upload_nv12(nv12, hints);
    }
    let pending_rects = std::mem::take(&mut frames.pending_lossless_rects);
    if !pending_rects.is_empty() && !bgra.is_empty() {
        renderer.upload_lossless_rects(bgra, &pending_rects);
    }
    if primary && (pending_video.is_some() || !pending_rects.is_empty()) {
        let replay = frames.primary_replay.get_or_insert_with(Default::default);
        if let Some((nv12, _)) = pending_video {
            replay.nv12 = Some(nv12);
        }
        replay.tile_mask.clear();
        replay
            .tile_mask
            .extend_from_slice(renderer.lossless_tile_mask());
    }
    resized
}

struct HybridGuiController {
    hub_window: Arc<Window>,
    webview_hub: WebViewHub,
    hub_visible: bool,
    hub_focused: bool,
    hub_maximized: bool,
    appearance: AppearanceState,
    file_window: Option<file_transfer::FileTransferWindow>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
    session_windows: Vec<ActiveSessionWindow>,
    focused_session: Option<WindowId>,
    #[cfg(windows)]
    remote_drag_origin: Option<WindowId>,
    engine: EngineHandle,
    rt: tokio::runtime::Handle,
    tray_handle: Option<SystemTrayHandle>,
    hook_send_input: Arc<dyn Fn(InputEvent) + Send + Sync>,
    hook_local_action: Arc<dyn Fn(HookLocalAction) + Send + Sync>,
    kbd_hook: Option<WinKeyboardHook>,
    last_seen_hook_callbacks: u64,
    last_hook_reinstall: Option<Instant>,
    last_hook_error: Option<String>,
    should_exit: bool,
}

impl HybridGuiController {
    fn sync_hub_state(&mut self, snap: &EngineUiSnapshot, force: bool) {
        if !self.hub_visible && !force {
            return;
        }
        let mut payload = ipc::build_hub_payload(
            snap,
            self.appearance.theme_mode,
            self.appearance.effective_light(),
            self.appearance.accent,
            self.hub_maximized,
            self.tray_handle.is_some(),
        );
        let prefs = state::UiPrefs::load();
        payload.show_net_overlay = prefs.show_net_overlay;
        payload.net_overlay_style = if prefs.net_overlay_compact_card {
            "card"
        } else {
            "single"
        };
        self.webview_hub.push_state(&payload, force);
    }

    fn apply_appearance_everywhere(&mut self) {
        let light = self.appearance.effective_light();
        let kind = if light {
            theme::ThemeKind::Light
        } else {
            theme::ThemeKind::Dark
        };
        theme::sync_global_appearance(kind, self.appearance.accent);
        sync_window_theme(&self.hub_window, self.appearance.theme_mode, light);
        self.webview_hub.set_background_light(light);
        if let Some(transfer) = &self.file_window {
            transfer.apply_theme(self.appearance);
        }
        for sess in &mut self.session_windows {
            sess.ui_state.theme_mode = self.appearance.theme_mode;
            sess.ui_state.accent = self.appearance.accent;
            sess.ui_state.system_dark = self.appearance.system_dark;
            sync_window_theme(&sess.window, self.appearance.theme_mode, light);
            theme::apply_appearance(&sess.egui_ctx, kind, self.appearance.accent);
            sess.window.request_redraw();
        }
    }

    fn show_hub_window(&mut self) {
        self.hub_visible = true;
        self.hub_window.set_visible(true);
        self.hub_window.set_minimized(false);
        self.webview_hub.set_visible(true);
        self.webview_hub.sync_window_metrics(&self.hub_window);
        self.hub_window.focus_window();
        self.webview_hub.focus();
        self.hub_focused = true;
        let snap = self.engine.snapshot();
        self.sync_hub_state(&snap, true);
    }

    fn focused_window(&mut self) -> Option<&mut ActiveSessionWindow> {
        let id = self.focused_session?;
        self.session_windows
            .iter_mut()
            .find(|sess| sess.window.id() == id)
    }

    fn ensure_kbd_hook_started(&mut self, force_reinstall: bool) {
        if !cfg!(windows) {
            return;
        }
        if !force_reinstall && self.kbd_hook.is_some() {
            return;
        }
        if let Some(last) = self.last_hook_reinstall {
            if last.elapsed() < Duration::from_secs(2) {
                return;
            }
        }
        self.last_hook_reinstall = Some(Instant::now());
        if force_reinstall {
            self.kbd_hook = None;
        }
        match WinKeyboardHook::start(
            0,
            self.hook_send_input.clone(),
            self.hook_local_action.clone(),
        ) {
            Ok(hook) => {
                self.last_seen_hook_callbacks = hook.callback_count();
                self.last_hook_error = None;
                self.kbd_hook = Some(hook);
            }
            Err(err) => {
                self.last_seen_hook_callbacks = 0;
                self.last_hook_error = Some(err);
                self.kbd_hook = None;
            }
        }
    }

    fn sync_session_focus_and_hook(
        &mut self,
        window_id: WindowId,
        info: &ConnectedSessionInfo,
        request_close_session: bool,
    ) {
        if !request_close_session {
            self.ensure_kbd_hook_started(false);
        }
        let Some(idx) = self
            .session_windows
            .iter()
            .position(|s| s.window.id() == window_id)
        else {
            return;
        };

        let hook_installed = !cfg!(windows)
            || self.kbd_hook.as_ref().is_some_and(|hook| hook.is_alive());
        let hook_intercepted = self
            .kbd_hook
            .as_ref()
            .map_or(0, |hook| hook.telemetry().intercepted_count);
        {
            let ui = &mut self.session_windows[idx].ui_state;
            ui.win_hook_installed = hook_installed;
            ui.win_hook_intercepted = hook_intercepted;
            ui.win_hook_error = self.last_hook_error.clone();
        }

        let os_focused = !request_close_session
            && (is_window_foreground(&self.session_windows[idx].window)
                || self.session_windows[idx].window.has_focus());

        let mut newly_focused = false;
        if os_focused {
            if self.focused_session != Some(window_id) {
                newly_focused = true;
                self.focused_session = Some(window_id);
                for (i, sess) in self.session_windows.iter_mut().enumerate() {
                    sess.ui_state.focused = i == idx;
                }
                self.engine.send_input(InputEvent::ReleaseAll);
                self.engine.sync_clipboard_now();
            } else {
                self.session_windows[idx].ui_state.focused = true;
            }
        }

        if self.focused_session == Some(window_id) {
            let sess = &self.session_windows[idx];
            let can_pan = renderer::can_pan_viewport(
                remote_viewport_size(&sess.window),
                sess.desktop_size(),
                sess.ui_state.scale_mode,
            );
            let hook_active = !request_close_session
                && sess.can_send_input()
                && sess.ui_state.captures_system_hotkeys(info.view_only);
            #[cfg(windows)]
            let hook_active = hook_active
                && !sess.tab_drag.active()
                && !display_tabs::is_menu_open(&sess.egui_ctx);
            if let Some(hook) = &self.kbd_hook {
                hook.set_target_hwnd(window_native_hwnd(&sess.window));
                hook.set_can_pan(can_pan);
                hook.set_active(hook_active);
                if newly_focused && hook_active {
                    hook.promote_to_front();
                }
            }
        }
    }

    fn sync_focused_session_hook(&mut self) {
        let Some(window_id) = self.focused_session.or_else(|| {
            self.session_windows
                .iter()
                .find(|s| is_window_foreground(&s.window) || s.window.has_focus())
                .map(|s| s.window.id())
        }) else {
            return;
        };
        let snap = self.engine.snapshot();
        if let SessionStatus::Connected(info) = &snap.session_status {
            self.sync_session_focus_and_hook(window_id, info, false);
        }
    }

    fn release_session_focus(&mut self) {
        self.focused_session = None;
        #[cfg(windows)]
        {
            self.remote_drag_origin = None;
        }
        if let Some(hook) = &self.kbd_hook {
            hook.set_active(false);
            hook.set_target_hwnd(0);
        }
        self.engine.send_input(InputEvent::ReleaseAll);
    }

    fn drop_session_windows(&mut self, notify_engine_disconnect: bool) {
        if !self.session_windows.is_empty() {
            self.release_session_focus();
            // 直接释放会话窗口（先销毁 wgpu::Surface，再由 NSWindow::close / DestroyWindow 干净关闭）：
            // 绝不在销毁前调用 set_fullscreen(false) 触发 macOS 退出全屏缩小动画中途关窗导致的窗口缩小/黑屏残留异常！
            self.session_windows.clear();
        }
        // 无远控会话时卸载全局低级键盘钩子，避免托盘长期闲置期间触发 Windows LowLevelHooksTimeout 被静默摘除
        self.kbd_hook = None;
        self.last_seen_hook_callbacks = 0;
        self.last_hook_reinstall = None;
        self.last_hook_error = None;
        if notify_engine_disconnect {
            self.engine.send(EngineCommand::CancelOrDisconnect);
        }
    }

    fn shutdown_all(&mut self) {
        self.file_window = None;
        self.drop_session_windows(false);
        self.engine.send(EngineCommand::Shutdown);
        self.should_exit = true;
    }

    fn handle_hub_close(&mut self) {
        self.engine.send(EngineCommand::StopAssistance);
        let snap = self.engine.snapshot();
        if self.tray_handle.is_some() && snap.config.close_to_tray {
            // 关闭主工作台到系统托盘：仅取消尚未建立的握手/密码弹窗，绝不断开已建立的独立远控桌面窗口！
            if matches!(
                snap.session_status,
                SessionStatus::Connecting { .. } | SessionStatus::NeedPassword { .. }
            ) {
                self.engine.send(EngineCommand::CancelOrDisconnect);
            }
            self.hub_window.set_visible(false);
            self.webview_hub.set_visible(false);
            self.hub_visible = false;
            self.hub_focused = false;
        } else {
            self.shutdown_all();
        }
    }

    fn close_session_window(&mut self, window_id: WindowId, hide_tab: bool) {
        let Some(index) = self
            .session_windows
            .iter()
            .position(|s| s.window.id() == window_id)
        else {
            return;
        };
        if self.session_windows.len() == 1 {
            self.drop_session_windows(true);
            return;
        }
        if self.focused_session == Some(window_id) {
            self.release_session_focus();
        }
        let mut closed = self.session_windows.remove(index);
        // 直接释放窗口，不调用 set_fullscreen(false) 避免 macOS 退出全屏动画中途关窗导致的黑屏残留
        let main = &mut self.session_windows[0];
        if let Some(id) = closed.detached_display_id {
            if let Some(tabs) = main.ui_state.display_tabs.as_mut() {
                #[cfg(windows)]
                if let Some(monitor) = closed.window.current_monitor() {
                    tabs.last_monitor.insert(id, monitor);
                }
                tabs.close_detached(id, &self.engine);
                if hide_tab {
                    tabs.hide(id);
                }
            }
        } else if let Some(mut tabs) = closed.ui_state.display_tabs.take() {
            let closed_id = tabs.selected_id();
            let id = main
                .detached_display_id
                .take()
                .expect("remaining display window");
            tabs.promote(id, &self.engine);
            #[cfg(windows)]
            if let Some(monitor) = closed.window.current_monitor() {
                tabs.last_monitor.insert(closed_id, monitor);
            }
            if hide_tab {
                tabs.hide(closed_id);
            }
            main.ui_state.display_tabs = Some(tabs);
            main.last_title_update = Instant::now() - Duration::from_secs(2);
        }
        main.window.request_redraw();
    }

    fn reconcile_session_lifecycle(
        &mut self,
        target: &EventLoopWindowTarget<GuiWake>,
        snap: &EngineUiSnapshot,
    ) {
        let file_client = match &snap.session_status {
            SessionStatus::Connected(info) if !info.view_only => info.file_transfer.as_ref(),
            _ => None,
        };
        if self.file_window.as_ref().is_some_and(|window| {
            file_client.is_none_or(|client| !window.client.same_session(client))
        }) {
            self.file_window = None;
        }
        let SessionStatus::Connected(info) = &snap.session_status else {
            if !self.session_windows.is_empty() {
                self.drop_session_windows(false);
                if !self.hub_visible && snap.toast.is_some() {
                    self.show_hub_window();
                }
            }
            return;
        };

        if let Some(main) = self.session_windows.first_mut() {
            if let Some(tabs) = main.ui_state.display_tabs.as_mut() {
                let removed: Vec<_> = tabs
                    .detached
                    .iter()
                    .filter_map(|display| {
                        let request = display.request?;
                        let exists = info.monitors.iter().any(|m| m.id == request.id);
                        let failed = request.stream(info).is_some_and(|s| s.frames.is_err());
                        (!exists || failed).then_some(request.id)
                    })
                    .collect();
                for id in removed {
                    tabs.close_detached(id, &self.engine);
                }
                let selected = tabs.selected_id();
                if selected != PRIMARY_DISPLAY && !info.monitors.iter().any(|m| m.id == selected) {
                    let fallback = tabs.alternate_tab(selected, info).unwrap_or(PRIMARY_DISPLAY);
                    if tabs.is_detached(fallback) {
                        tabs.close_detached(fallback, &self.engine);
                    }
                    tabs.select(fallback, &self.engine);
                }
            }
        }
        let detached: Vec<_> = self
            .session_windows
            .first()
            .and_then(|main| main.ui_state.display_tabs.as_ref())
            .into_iter()
            .flat_map(|tabs| &tabs.detached)
            .filter_map(|display| {
                let frames = match display.request {
                    Some(request) => request
                        .stream(info)
                        .and_then(|stream| stream.frames.as_ref().ok().cloned()),
                    None => Some(self.engine.frames.clone()),
                };
                (cfg!(windows) || frames.is_some()).then_some((
                    display.id,
                    display.placement,
                    frames,
                ))
            })
            .collect();
        self.session_windows.retain_mut(|sess| {
            let Some(id) = sess.detached_display_id else {
                return true;
            };
            let Some((_, _, frames)) = detached.iter().find(|(display_id, _, _)| id == *display_id)
            else {
                return false;
            };
            sess.show_tab((id != PRIMARY_DISPLAY).then_some(id), frames.clone());
            true
        });
        if self
            .focused_session
            .is_some_and(|id| !self.session_windows.iter().any(|s| s.window.id() == id))
        {
            self.release_session_focus();
        }
        if self.session_windows.is_empty() {
            match ActiveSessionWindow::create(
                target,
                &self.rt,
                &self.hub_window,
                snap,
                info,
                self.appearance,
                None,
                None,
                Some(self.engine.frames.clone()),
            ) {
                Ok(sess) => {
                    let new_id = sess.window.id();
                    self.engine.sync_clipboard_now();
                    self.session_windows.push(sess);
                    self.sync_session_focus_and_hook(new_id, info, false);
                }
                Err(err) => {
                    tracing::error!("创建独立远控渲染窗口失败: {err:#}");
                    self.engine.send(EngineCommand::CancelOrDisconnect);
                    return;
                }
            }
        }
        for (id, placement, frames) in detached {
            if self
                .session_windows
                .iter()
                .any(|sess| sess.detached_display_id == Some(id))
            {
                continue;
            }
            #[cfg(windows)]
            let placement = placement.or_else(|| self.menu_display_placement(target, id));
            match ActiveSessionWindow::create(
                target,
                &self.rt,
                &self.session_windows[0].window,
                snap,
                info,
                self.appearance,
                Some(id),
                placement,
                frames,
            ) {
                Ok(sess) => {
                    let new_id = sess.window.id();
                    self.session_windows.push(sess);
                    self.sync_session_focus_and_hook(new_id, info, false);
                }
                Err(err) => {
                    tracing::error!("无法创建屏幕 {id} 的窗口: {err:#}");
                    if let Some(tabs) = self.session_windows[0].ui_state.display_tabs.as_mut() {
                        tabs.placement_failed(id, &self.engine);
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    fn menu_display_placement(
        &self,
        target: &EventLoopWindowTarget<GuiWake>,
        id: u32,
    ) -> Option<TabPlacement> {
        let main = self.session_windows.first()?;
        let requested = main.ui_state.display_tabs.as_ref()?.last_monitor.get(&id);
        let occupied: Vec<_> = self
            .session_windows
            .iter()
            .filter_map(|session| session.window.current_monitor())
            .collect();
        let available: Vec<_> = target
            .available_monitors()
            .filter(|monitor| !occupied.contains(monitor))
            .collect();
        let available_monitor = requested
            .filter(|monitor| available.contains(monitor))
            .or_else(|| available.first());
        let (monitor, stagger) = if let Some(monitor) = available_monitor {
            (monitor.clone(), false)
        } else {
            (
                main.window
                    .current_monitor()
                    .or_else(|| target.primary_monitor())?,
                true,
            )
        };
        Some(TabPlacement {
            point: monitor.position(),
            grab_offset: None,
            stagger,
        })
    }

    fn apply_display_tab_action(&mut self, action: DisplayTabAction) {
        let snap = self.engine.snapshot();
        let SessionStatus::Connected(info) = &snap.session_status else {
            return;
        };
        let id = match action {
            DisplayTabAction::Select(id)
            | DisplayTabAction::Close(id)
            | DisplayTabAction::Detach { id, .. } => id,
            #[cfg(windows)]
            DisplayTabAction::Drop { id, .. } => id,
        };
        if info.assisted || (id != PRIMARY_DISPLAY && !info.monitors.iter().any(|m| m.id == id)) {
            return;
        }
        if let Some(sess) = self
            .session_windows
            .iter()
            .find(|s| s.detached_display_id == Some(id))
        {
            if matches!(action, DisplayTabAction::Close(_)) {
                self.close_session_window(sess.window.id(), true);
            } else {
                sess.window.set_minimized(false);
                sess.window.focus_window();
            }
            return;
        }
        let has_other_window = self.session_windows.len() > 1;
        let Some(main) = self.session_windows.first_mut() else {
            return;
        };
        let Some(tabs) = main.ui_state.display_tabs.as_mut() else {
            return;
        };
        if tabs.is_detached(id) {
            if matches!(action, DisplayTabAction::Close(_)) {
                tabs.close_detached(id, &self.engine);
                tabs.hide(id);
                main.window.request_redraw();
            }
            return;
        }
        let previous = tabs.selected_id();
        let (detach, placement) = match action {
            #[cfg(windows)]
            DisplayTabAction::Drop { placement, .. } => (true, Some(placement)),
            DisplayTabAction::Detach { drop, .. } => {
                let placement = drop.and_then(|point| {
                    let origin = main.window.inner_position().ok()?;
                    Some(TabPlacement {
                        point: PhysicalPosition::new(
                            origin.x.saturating_add(point.x),
                            origin.y.saturating_add(point.y),
                        ),
                        grab_offset: None,
                        stagger: false,
                    })
                });
                (true, placement)
            }
            _ => (false, None),
        };
        if detach {
            let fallback = if id == previous {
                let Some(fallback) = tabs.alternate_tab(id, info) else {
                    return;
                };
                Some(fallback)
            } else {
                None
            };
            tabs.detach(id, placement, fallback, &self.engine);
            (self.wake)(GuiWake::StateChanged);
        }
        match action {
            DisplayTabAction::Select(id) => {
                let failed = tabs
                    .selected
                    .and_then(|request| request.stream(info))
                    .is_some_and(|stream| stream.frames.is_err());
                if previous == id && !failed {
                    return;
                }
                tabs.select(id, &self.engine);
            }
            DisplayTabAction::Detach { .. } => {}
            #[cfg(windows)]
            DisplayTabAction::Drop { .. } => {}
            DisplayTabAction::Close(_) => {
                if id == previous {
                    if let Some(fallback) = tabs.alternate_tab(id, info) {
                        tabs.select(fallback, &self.engine);
                    } else if has_other_window {
                        let window_id = main.window.id();
                        self.close_session_window(window_id, true);
                        return;
                    } else {
                        return;
                    }
                }
                tabs.hide(id);
            }
        }
        let selected = tabs.selected.map(|request| request.id);
        if tabs.selected_id() != previous {
            if let Some(hook) = &self.kbd_hook {
                hook.set_active(false);
            }
            self.engine.send_input(InputEvent::ReleaseAll);
            main.show_tab(
                selected,
                selected.is_none().then(|| self.engine.frames.clone()),
            );
        }
        if detach && id == PRIMARY_DISPLAY {
            main.primary_layer = renderer::DesktopLayer::default();
        }
        main.egui_ctx.memory_mut(|memory| {
            if let Some(id) = memory.focused() {
                memory.surrender_focus(id);
            }
        });
        main.window.request_redraw();
    }

    fn open_file_transfer(&mut self, target: &EventLoopWindowTarget<GuiWake>) {
        let snap = self.engine.snapshot();
        let SessionStatus::Connected(info) = snap.session_status else {
            return;
        };
        let Some(client) = info.file_transfer.filter(|_| !info.view_only) else {
            return;
        };
        if let Some(transfer) = self
            .file_window
            .as_ref()
            .filter(|transfer| transfer.client.same_session(&client))
        {
            transfer.show();
            return;
        }
        match file_transfer::FileTransferWindow::new(
            target,
            client,
            &info.host_name,
            self.appearance,
            self.wake.clone(),
        ) {
            Ok(window) => self.file_window = Some(window),
            Err(error) => {
                self.engine.state.lock().unwrap().toast =
                    Some((format!("无法打开文件传输窗口: {error:#}"), true));
                (self.wake)(GuiWake::StateChanged);
            }
        }
    }

    fn process_web_ipc(&mut self, target: &EventLoopWindowTarget<GuiWake>) {
        if let Some(transfer) = &mut self.file_window {
            transfer.process_commands(&self.rt);
        }
        let cmds = self.webview_hub.drain_commands();
        if cmds.is_empty() {
            return;
        }
        for cmd in cmds {
            match cmd {
                WebIpcCommand::Ready => {
                    let snap = self.engine.snapshot();
                    self.sync_hub_state(&snap, true);
                }
                WebIpcCommand::WindowDrag => {
                    if (self.hub_focused || cfg!(not(target_os = "linux"))) && is_primary_mouse_down()
                    {
                        let _ = self.hub_window.drag_window();
                    }
                }
                WebIpcCommand::WindowResize { dir } => {
                    if !self.hub_window.is_maximized()
                        && (self.hub_focused || cfg!(not(target_os = "linux")))
                        && is_primary_mouse_down()
                    {
                        if let Some(d) = ipc::parse_resize_direction(&dir) {
                            let _ = self.hub_window.drag_resize_window(d);
                        }
                    }
                }
                WebIpcCommand::WindowMinimize => {
                    self.hub_window.set_minimized(true);
                }
                WebIpcCommand::WindowToggleMaximize => {
                    let next = !self.hub_window.is_maximized();
                    self.hub_window.set_maximized(next);
                    self.hub_maximized = self.hub_window.is_maximized();
                    apply_win11_window_chrome(&self.hub_window, self.appearance.effective_light());
                    let snap = self.engine.snapshot();
                    self.sync_hub_state(&snap, false);
                }
                WebIpcCommand::WindowClose => {
                    self.handle_hub_close();
                    if self.should_exit {
                        return;
                    }
                }
                WebIpcCommand::SetThemeMode { mode } => {
                    if let Some(m) = ipc::parse_theme_mode(&mode) {
                        self.appearance.set_theme_mode(m);
                        self.apply_appearance_everywhere();
                        let snap = self.engine.snapshot();
                        self.sync_hub_state(&snap, true);
                    }
                }
                WebIpcCommand::SetAccent { accent } => {
                    if let Some(ac) = ipc::parse_accent(&accent) {
                        self.appearance.set_accent(ac);
                        self.apply_appearance_everywhere();
                        let snap = self.engine.snapshot();
                        self.sync_hub_state(&snap, true);
                    }
                }
                WebIpcCommand::SetNetOverlayPrefs { show, style } => {
                    let mut prefs = state::UiPrefs::load();
                    if let Some(v) = show {
                        prefs.show_net_overlay = v;
                    }
                    if let Some(st) = style.as_deref() {
                        prefs.net_overlay_compact_card = st == "card";
                    }
                    prefs.save();
                    for sess in &mut self.session_windows {
                        sess.ui_state.hud.show_net_overlay = prefs.show_net_overlay;
                        sess.ui_state.hud.net_overlay_compact_card = prefs.net_overlay_compact_card;
                        sess.window.request_redraw();
                    }
                    let snap = self.engine.snapshot();
                    self.sync_hub_state(&snap, true);
                }
                WebIpcCommand::CopyText { text } => {
                    if let Ok(mut cb) = arboard::Clipboard::new() {
                        let _ = cb.set_text(text);
                    }
                }
                WebIpcCommand::FocusSessionWindow => {
                    if let Some(sess) = self.session_windows.first() {
                        let id = sess.window.id();
                        sess.window.set_minimized(false);
                        sess.window.set_visible(true);
                        sess.window.focus_window();
                        let snap = self.engine.snapshot();
                        if let SessionStatus::Connected(info) = &snap.session_status {
                            self.sync_session_focus_and_hook(id, info, false);
                        }
                    }
                }
                WebIpcCommand::OpenFileTransfer => {
                    self.open_file_transfer(target);
                }
                WebIpcCommand::FileTransfer { .. } => {}
                WebIpcCommand::ToggleAllowIncoming { enabled } => {
                    if let Some(tray) = &self.tray_handle {
                        tray.set_allow_incoming(enabled);
                    }
                    #[cfg(target_os = "macos")]
                    if enabled {
                        if !my_remote_media::macos_capture::has_screen_capture_access() {
                            let _ = my_remote_media::macos_capture::request_screen_capture_access();
                        } else {
                            let _ = my_remote_input::macos::prompt_accessibility_if_needed();
                        }
                    }
                    self.engine.send(EngineCommand::ToggleAllowIncoming(enabled));
                }
                WebIpcCommand::ToggleAlwaysOnMesh { enabled } => {
                    self.engine.send(EngineCommand::ToggleAlwaysOnMesh(enabled));
                }
                WebIpcCommand::RunQuickDoctor => {
                    self.engine.send(EngineCommand::RunQuickDoctor);
                }
                WebIpcCommand::ConnectPeer {
                    target_name,
                    target_ip,
                    view_only,
                    access_password,
                } => {
                    self.engine.send(EngineCommand::ConnectPeer {
                        target_name,
                        target_ip,
                        view_only,
                        access_password,
                    });
                }
                WebIpcCommand::StartAssistance => {
                    self.engine.send(EngineCommand::StartAssistance);
                }
                WebIpcCommand::StartLanPairing => {
                    self.engine.send(EngineCommand::StartLanPairing);
                }
                WebIpcCommand::AllowAssistance => {
                    self.engine.send(EngineCommand::AllowAssistance);
                }
                WebIpcCommand::StopAssistance => {
                    self.engine.send(EngineCommand::StopAssistance);
                }
                WebIpcCommand::ConnectAssistance { code } => {
                    self.engine.send(EngineCommand::ConnectAssistance(code));
                }
                WebIpcCommand::CancelOrDisconnect => {
                    self.drop_session_windows(true);
                }
                WebIpcCommand::DismissPasswordPrompt => {
                    self.engine.send(EngineCommand::DismissPasswordPrompt);
                }
                WebIpcCommand::DismissToast => {
                    self.engine.send(EngineCommand::DismissToast);
                }
                WebIpcCommand::RemoveSavedPeer { virtual_ipv4 } => {
                    self.engine
                        .send(EngineCommand::RemoveSavedPeer(virtual_ipv4));
                }
                WebIpcCommand::SaveConfig { draft, silent } => {
                    let base = self.engine.snapshot().config;
                    let new_cfg = draft.apply_into(&base);
                    if let Some(tray) = &self.tray_handle {
                        tray.set_allow_incoming(new_cfg.allow_incoming);
                    }
                    self.engine.send(EngineCommand::SaveConfig {
                        config: new_cfg,
                        silent,
                    });
                }
                WebIpcCommand::InstallService { draft } => {
                    if let Some(d) = draft {
                        let base = self.engine.snapshot().config;
                        let new_cfg = d.apply_into(&base);
                        self.engine.send(EngineCommand::SaveConfig {
                            config: new_cfg,
                            silent: true,
                        });
                    }
                    self.engine.send(EngineCommand::InstallWindowsService);
                }
                WebIpcCommand::UninstallService => {
                    self.engine.send(EngineCommand::UninstallWindowsService);
                }
                WebIpcCommand::SetAutostart { enabled } => {
                    self.engine.send(EngineCommand::SetAutostart(enabled));
                }
                WebIpcCommand::InstallVirtualDisplayDriver => {
                    self.engine.send(EngineCommand::InstallVirtualDisplayDriver);
                }
                WebIpcCommand::UninstallVirtualDisplayDriver => {
                    self.engine
                        .send(EngineCommand::UninstallVirtualDisplayDriver);
                }
                WebIpcCommand::CheckForUpdates { draft } => {
                    if let Some(d) = draft {
                        let base = self.engine.snapshot().config;
                        let new_cfg = d.apply_into(&base);
                        self.engine.send(EngineCommand::SaveConfig {
                            config: new_cfg,
                            silent: true,
                        });
                    }
                    self.engine
                        .send(EngineCommand::CheckForUpdates { manual: true });
                }
                WebIpcCommand::InstallAvailableUpdate => {
                    self.engine.send(EngineCommand::InstallAvailableUpdate);
                }
                WebIpcCommand::RequestMacosPermission { kind } => {
                    #[cfg(target_os = "macos")]
                    {
                        match kind.as_str() {
                            "screen_recording" => {
                                if !my_remote_media::macos_capture::request_screen_capture_access()
                                {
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
                        let snap = self.engine.snapshot();
                        self.sync_hub_state(&snap, false);
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        let _ = kind;
                    }
                }
            }
        }
        let snap = self.engine.snapshot();
        self.reconcile_session_lifecycle(target, &snap);
    }

    #[cfg(windows)]
    fn finish_remote_drag(&mut self) {
        if self.remote_drag_origin.take().is_some() {
            self.engine.send_input(InputEvent::MouseButton {
                button: MouseButton::Left,
                pressed: false,
            });
        }
    }

    #[cfg(windows)]
    fn reconcile_remote_drag_capture(&mut self) {
        if let Some(origin) = self.remote_drag_origin {
            let captured = self.session_windows.iter().any(|session| {
                session.window.id() == origin && remote_drag::has_mouse_capture(&session.window)
            });
            if !captured || !is_primary_mouse_down() {
                self.finish_remote_drag();
            }
        }
    }

    #[cfg(windows)]
    fn route_remote_drag_motion(&mut self, window_id: WindowId, position: PhysicalPosition<f64>) {
        let Some(origin) = self.session_windows.iter().find(|s| s.window.id() == window_id)
        else {
            self.finish_remote_drag();
            return;
        };
        let snap = self.engine.snapshot();
        if origin.ui_state.pan_mode
            || !matches!(snap.session_status, SessionStatus::Connected(info) if !info.view_only)
        {
            self.finish_remote_drag();
            return;
        }
        let hit = remote_drag::target_window(&origin.window, position);

        for session in &mut self.session_windows {
            let pointer = hit
                .filter(|(hwnd, _)| *hwnd == window_native_hwnd(&session.window))
                .filter(|_| !session.ui_state.pan_mode && session.can_send_input())
                .and_then(|(_, screen)| {
                    let client = remote_drag::client_position(
                        screen,
                        session.window.inner_position().ok()?,
                    );
                    let (x, y) = map_window_cursor_to_remote(
                        client,
                        &session.window,
                        session.desktop_size(),
                        session.ui_state.scale_mode,
                        session.ui_state.pan_origin,
                    )?;
                    Some((client, session.move_event(x, y)))
                });

            let pointer_px = pointer.as_ref().map(|(client, _)| *client);
            if session.ui_state.pointer_px != pointer_px {
                session.ui_state.pointer_px = pointer_px;
                if session.ui_state.custom_cursor_tex.is_some() {
                    session.window.request_redraw();
                }
            }
            if let Some((_, movement)) = pointer {
                self.engine.send_input(movement);
            }
        }
    }

    fn handle_session_window_event(&mut self, window_id: WindowId, event: WindowEvent) {
        #[cfg(windows)]
        let multiple_viewers = self.session_windows.len() > 1;
        #[cfg(windows)]
        if self.remote_drag_origin == Some(window_id) {
            match &event {
                WindowEvent::CursorMoved { position, .. } => {
                    self.route_remote_drag_motion(window_id, *position);
                    return;
                }
                WindowEvent::Focused(false) | WindowEvent::CloseRequested => {
                    self.finish_remote_drag();
                }
                _ => {}
            }
        }

        #[cfg(windows)]
        if let Some(sess) = self
            .session_windows
            .iter_mut()
            .find(|sess| sess.window.id() == window_id)
        {
            let was_dragging = sess.tab_drag.active();
            let (consumed, action) = sess.tab_drag.handle(
                &sess.window,
                &sess.egui_ctx,
                sess.ui_state.pointer_px,
                &event,
            );
            let dragging = sess.tab_drag.active();
            if consumed {
                if let WindowEvent::CursorMoved { position, .. } = &event {
                    sess.ui_state.pointer_px = Some((position.x, position.y));
                } else if was_dragging && !dragging {
                    sess.ui_state.pointer_px = None;
                }
                if dragging && !was_dragging {
                    if let Some(hook) = &self.kbd_hook {
                        hook.set_active(false);
                    }
                    self.engine.send_input(InputEvent::ReleaseAll);
                } else if was_dragging && !dragging {
                    self.sync_focused_session_hook();
                }
                if let Some(action) = action {
                    self.apply_display_tab_action(action);
                }
                return;
            }
        }

        let mut request_close_session = false;
        let mut request_disconnect_all = false;
        let mut request_lock_and_disconnect_all = false;
        let mut tab_action = None;
        let mut need_sync_hook = false;
        let mut need_reinstall_hook = false;
        let mut need_promote_hook = false;

        if let Some(sess) = self
            .session_windows
            .iter_mut()
            .find(|s| s.window.id() == window_id)
        {
            let desktop_size = sess.desktop_size();
            if display_tabs::is_menu_open(&sess.egui_ctx)
                && matches!(&event, WindowEvent::KeyboardInput { event, .. }
                    if matches!(event.physical_key, PhysicalKey::Code(
                        KeyCode::Escape | KeyCode::Tab | KeyCode::Enter | KeyCode::Space
                        | KeyCode::ArrowUp | KeyCode::ArrowDown)))
            {
                let _ = sess.egui_state.on_window_event(&sess.window, &event);
                sess.window.request_redraw();
                return;
            }
            // 远控叠加层无任何文本输入框：禁止向 egui 派发键盘/IME 事件，
            // 防止 Tab 给 HUD 按钮上焦点或 Space/Enter 误触工具条按钮、Ctrl+± 误缩放叠加层。
            if !matches!(event, WindowEvent::KeyboardInput { .. } | WindowEvent::Ime(_))
                && !(matches!(event, WindowEvent::CursorLeft { .. })
                    && display_tabs::is_dragging(&sess.egui_ctx))
            {
                let egui_resp = sess.egui_state.on_window_event(&sess.window, &event);
                if egui_resp.repaint {
                    sess.window.request_redraw();
                }
            }

            match event {
                WindowEvent::CloseRequested => {
                    request_close_session = true;
                }
                WindowEvent::ThemeChanged(t) => {
                    let sys_dark = t == winit::window::Theme::Dark;
                    if self.appearance.system_dark != sys_dark {
                        self.appearance.system_dark = sys_dark;
                        self.apply_appearance_everywhere();
                        let snap = self.engine.snapshot();
                        self.sync_hub_state(&snap, true);
                    }
                    return;
                }
                WindowEvent::ModifiersChanged(m) => {
                    sess.modifiers = m.state();
                }
                WindowEvent::Focused(focused) => {
                    sess.ui_state.focused = focused;
                    if focused {
                        if self.focused_session != Some(window_id) {
                            self.engine.send_input(InputEvent::ReleaseAll);
                        }
                        self.focused_session = Some(window_id);
                        need_sync_hook = true;
                        need_promote_hook = true;
                        let snap = self.engine.snapshot();
                        if let SessionStatus::Connected(info) = &snap.session_status {
                            self.engine.sync_clipboard_now();
                            if let Some(hook) = &self.kbd_hook {
                                hook.set_target_hwnd(window_native_hwnd(&sess.window));
                                hook.set_can_pan(renderer::can_pan_viewport(
                                    remote_viewport_size(&sess.window),
                                    desktop_size,
                                    sess.ui_state.scale_mode,
                                ));
                                hook.set_active(
                                    sess.can_send_input()
                                        && sess.ui_state.captures_system_hotkeys(info.view_only),
                                );
                            }
                        }
                    } else {
                        sess.ui_state.middle_dragging = false;
                        sess.ui_state.hud.dragging = false;
                        if self.focused_session == Some(window_id) {
                            self.focused_session = None;
                            if let Some(hook) = &self.kbd_hook {
                                hook.set_active(false);
                                hook.set_target_hwnd(0);
                            }
                            self.engine.send_input(InputEvent::ReleaseAll);
                        }
                    }
                }
                WindowEvent::Resized(size) => {
                    sess.renderer
                        .set_top_inset_px(session_top_inset_px(&sess.window, true));
                    sess.renderer.resize(size);
                    let now_max = sess.window.is_maximized();
                    if now_max != sess.ui_state.window_maximized {
                        sess.ui_state.window_maximized = now_max;
                        apply_win11_window_chrome(&sess.window, sess.ui_state.effective_light());
                    }
                    let snap = self.engine.snapshot();
                    if matches!(&snap.session_status, SessionStatus::Connected(_)) {
                        renderer::clamp_pan_origin(
                            &mut sess.ui_state.pan_origin,
                            desktop_size,
                            remote_viewport_size(&sess.window),
                            sess.ui_state.scale_mode,
                        );
                        sess.renderer.pan(
                            sess.ui_state.pan_origin[0] as u32,
                            sess.ui_state.pan_origin[1] as u32,
                        );
                    }
                    sess.window.request_redraw();
                }
                WindowEvent::ScaleFactorChanged { .. } => {
                    sess.renderer.resize(sess.window.inner_size());
                    sess.window.request_redraw();
                }
                WindowEvent::RedrawRequested => {
                    let snap = self.engine.snapshot();
                    if snap.exit_for_update {
                        self.shutdown_all();
                        return;
                    }
                    let SessionStatus::Connected(info) = &snap.session_status else {
                        self.drop_session_windows(false);
                        return;
                    };
                    if let Some(tabs) = sess.ui_state.display_tabs.as_ref() {
                        let selected = tabs.selected;
                        let id = selected.map(|request| request.id);
                        let frames = match selected {
                            None => Some(self.engine.frames.clone()),
                            Some(request) => request
                                .stream(info)
                                .and_then(|stream| stream.frames.as_ref().ok().cloned()),
                        };
                        let was_ready = sess.can_send_input();
                        sess.show_tab(id, frames);
                        if was_ready && !sess.can_send_input() {
                            self.engine.send_input(InputEvent::ReleaseAll);
                        }
                    }
                    sess.renderer
                        .set_top_inset_px(session_top_inset_px(&sess.window, true));
                    sess.upload_pending_video(&self.engine.frames);
                    let desktop_size = sess.desktop_size();
                    let mut display_info;
                    let info = if sess.ui_state.remote_monitor_id.is_some()
                        || sess.detached_display_id.is_some()
                    {
                        display_info = info.clone();
                        if let Some(frames) = &sess.frames {
                            let fb = frames.lock().unwrap();
                            display_info.desktop_size = fb.desktop_size;
                            display_info.fps = fb.fps;
                            display_info.mbps = fb.mbps;
                            display_info.telemetry.decode_ms = fb.decode_ms;
                        } else if let Some(monitor) = info
                            .monitors
                            .iter()
                            .find(|m| Some(m.id) == sess.ui_state.remote_monitor_id)
                        {
                            display_info.desktop_size = (monitor.width, monitor.height);
                            display_info.fps = 0.0;
                            display_info.mbps = 0.0;
                            display_info.telemetry.decode_ms = 0.0;
                        }
                        if let Some(id) = sess.detached_display_id {
                            display_info.host_name = format!("{} · 屏幕 {id}", info.host_name);
                        }
                        &display_info
                    } else {
                        info
                    };

                    // 更新远控窗口系统标题（每秒最多一次）
                    if sess.last_title_update.elapsed() >= Duration::from_secs(1) {
                        sess.last_title_update = Instant::now();
                        let mode_str = sess.ui_state.scale_mode.short_label();
                        sess.window.set_title(&format!(
                            "{} ({}) · {}×{} {} · {:.1}ms · {:.0} FPS · {:.2} Mbps",
                            info.host_name,
                            info.host_ip,
                            desktop_size.0,
                            desktop_size.1,
                            mode_str,
                            info.rtt_ms,
                            info.fps,
                            info.mbps
                        ));
                    }

                    let raw_input = sess.egui_state.take_egui_input(&sess.window);
                    let is_fullscreen = sess.window.fullscreen().is_some();
                    let local_monitor_px = resolve_session_local_monitor_px(
                        &sess.window,
                        &mut sess.ui_state.cached_local_monitor_px,
                    );
                    if !sess.ui_state.auto_vdd_triggered
                        && sess.ui_state.remote_monitor_id.is_none()
                        && sess.detached_display_id.is_none()
                        && local_monitor_px.is_some()
                    {
                        if let Some(vdd) = info.virtual_display_state.as_ref() {
                            if let Some((mw, mh)) = should_trigger_auto_exclusive_vdd(
                                false,
                                true,
                                info,
                                local_monitor_px,
                            ) {
                                sess.ui_state.auto_vdd_triggered = true;
                                tracing::info!(
                                    "按设备偏好或无头自动虚拟屏适配本机分辨率 {}×{} (vdd_mode={:?})",
                                    mw,
                                    mh,
                                    vdd.mode
                                );
                                self.engine.send(EngineCommand::VirtualDisplayCommand(
                                    VirtualDisplayAction::EnableExclusive {
                                        width: Some(mw),
                                        height: Some(mh),
                                    },
                                ));
                            } else if matches!(
                                vdd.mode,
                                VirtualDisplayMode::Exclusive | VirtualDisplayMode::Extended
                            ) {
                                // 已处于独占/扩展虚拟屏时不再重复自动触发；若当前仅为 Off 则保留未触发态，
                                // 以便远端关屏检测 1.5~2.5s 后切入 AutoFallback 时仍能自动升至本机分辨率。
                                sess.ui_state.auto_vdd_triggered = true;
                            }
                        }
                    }
                    let prev_scale_mode = sess.ui_state.scale_mode;
                    let prev_capture_hotkeys = sess.ui_state.capture_hotkeys;
                    sess.ui_state.window_maximized = sess.window.is_maximized();
                    theme::apply_appearance(
                        &sess.egui_ctx,
                        if sess.ui_state.effective_light() {
                            theme::ThemeKind::Light
                        } else {
                            theme::ThemeKind::Dark
                        },
                        sess.ui_state.accent,
                    );
                    let viewport_px = remote_viewport_size(&sess.window);
                    let waiting_for_tab = (sess.ui_state.remote_monitor_id.is_some()
                        || sess.detached_display_id.is_some())
                        && !sess.renderer.has_frame_content();
                    let engine_ref = &self.engine;
                    let ui_state_ref = &mut sess.ui_state;
                    let full_output = sess.egui_ctx.run(raw_input, |ctx| {
                        #[cfg(windows)]
                        display_tab_drag::reset_targets(ctx);
                        if waiting_for_tab {
                            display_tabs::render_waiting(ctx, info, ui_state_ref);
                        }
                        render_session_overlay(
                            ctx,
                            info,
                            ui_state_ref,
                            engine_ref,
                            is_fullscreen,
                            local_monitor_px,
                            viewport_px,
                        );
                    });
                    tab_action = sess.ui_state.display_tab_action.take();
                    if !display_tabs::is_menu_open(&sess.egui_ctx) {
                        sess.egui_ctx.memory_mut(|memory| {
                            if let Some(id) = memory.focused() {
                                memory.surrender_focus(id);
                            }
                        });
                    }
                    sess.egui_state
                        .handle_platform_output(&sess.window, full_output.platform_output.clone());

                    let repaint_delay = full_output
                        .viewport_output
                        .get(&egui::ViewportId::ROOT)
                        .map(|v| v.repaint_delay)
                        .unwrap_or(Duration::MAX);
                    if repaint_delay.is_zero() {
                        sess.next_repaint = None;
                        sess.window.request_redraw();
                    } else if repaint_delay < Duration::from_secs(2) {
                        sess.next_repaint = Some(Instant::now() + repaint_delay);
                    } else {
                        sess.next_repaint = None;
                    }

                    if let Some(cmd) = sess.ui_state.window_cmd.take() {
                        match cmd {
                            WindowCmd::Drag => {
                                if sess.ui_state.focused && is_primary_mouse_down() {
                                    let _ = sess.window.drag_window();
                                    #[cfg(windows)]
                                    {
                                        let pos = sess
                                            .egui_ctx
                                            .pointer_latest_pos()
                                            .unwrap_or(egui::Pos2::ZERO);
                                        sess.egui_state.egui_input_mut().events.push(
                                            egui::Event::PointerButton {
                                                pos,
                                                button: egui::PointerButton::Primary,
                                                pressed: false,
                                                modifiers: egui::Modifiers::NONE,
                                            },
                                        );
                                        sess.window.request_redraw();
                                    }
                                }
                            }
                            WindowCmd::Resize(dir) => {
                                if sess.ui_state.focused && is_primary_mouse_down() {
                                    let _ = sess.window.drag_resize_window(dir);
                                    #[cfg(windows)]
                                    {
                                        let pos = sess
                                            .egui_ctx
                                            .pointer_latest_pos()
                                            .unwrap_or(egui::Pos2::ZERO);
                                        sess.egui_state.egui_input_mut().events.push(
                                            egui::Event::PointerButton {
                                                pos,
                                                button: egui::PointerButton::Primary,
                                                pressed: false,
                                                modifiers: egui::Modifiers::NONE,
                                            },
                                        );
                                        sess.window.request_redraw();
                                    }
                                }
                            }
                            WindowCmd::Minimize => sess.window.set_minimized(true),
                            WindowCmd::ToggleMaximize => {
                                let next = !sess.window.is_maximized();
                                sess.window.set_maximized(next);
                                sess.ui_state.window_maximized = sess.window.is_maximized();
                                apply_win11_window_chrome(
                                    &sess.window,
                                    sess.ui_state.effective_light(),
                                );
                            }
                            WindowCmd::Close => {
                                request_close_session = true;
                            }
                        }
                    }

                    sess.renderer.set_scale_mode(sess.ui_state.scale_mode);
                    if sess.ui_state.scale_mode != prev_scale_mode {
                        let vp = remote_viewport_size(&sess.window);
                        renderer::clamp_pan_origin(
                            &mut sess.ui_state.pan_origin,
                            desktop_size,
                            vp,
                            sess.ui_state.scale_mode,
                        );
                        sess.renderer.pan(
                            sess.ui_state.pan_origin[0] as u32,
                            sess.ui_state.pan_origin[1] as u32,
                        );
                        if !renderer::can_pan_viewport(vp, desktop_size, sess.ui_state.scale_mode) {
                            sess.ui_state.pan_mode = false;
                        }
                    }

                    if !prev_capture_hotkeys && sess.ui_state.capture_hotkeys {
                        need_promote_hook = true;
                    }
                    if sess.detached_display_id.is_none() && !info.assisted {
                        let scale_changed =
                            sess.ui_state.scale_mode != sess.ui_state.persisted_scale_mode;
                        let hotkeys_changed = sess.ui_state.capture_hotkeys
                            != sess.ui_state.persisted_capture_hotkeys;
                        if scale_changed || hotkeys_changed {
                            sess.ui_state.persisted_scale_mode = sess.ui_state.scale_mode;
                            sess.ui_state.persisted_capture_hotkeys = sess.ui_state.capture_hotkeys;
                            self.engine.send(EngineCommand::RememberSessionUiPrefs {
                                host_ip: info.host_ip.clone(),
                                scale_mode: scale_changed.then_some(sess.ui_state.scale_mode),
                                capture_hotkeys: hotkeys_changed
                                    .then_some(sess.ui_state.capture_hotkeys),
                            });
                        }
                    }

                    let mut fullscreen_changed = false;
                    if sess.ui_state.request_toggle_fullscreen {
                        sess.ui_state.request_toggle_fullscreen = false;
                        sess.toggle_fullscreen();
                        fullscreen_changed = true;
                        need_promote_hook = true;
                        self.engine.send_input(InputEvent::ReleaseAll);
                    }
                    if sess.ui_state.request_disconnect {
                        sess.ui_state.request_disconnect = false;
                        request_disconnect_all = true;
                    }
                    if sess.ui_state.request_lock_and_disconnect {
                        sess.ui_state.request_lock_and_disconnect = false;
                        request_lock_and_disconnect_all = true;
                    }
                    if sess.ui_state.request_open_file_transfer {
                        sess.ui_state.request_open_file_transfer = false;
                        (self.wake)(GuiWake::OpenFileTransfer);
                    }

                    if !request_close_session
                        && !request_disconnect_all
                        && !request_lock_and_disconnect_all
                        && !fullscreen_changed
                    {
                        let ppp = full_output.pixels_per_point;
                        match sess
                            .renderer
                            .render_with_egui(true, &sess.egui_ctx, full_output, ppp)
                        {
                            Ok(true) => sess.waiting_for_present = waiting_for_tab,
                            Ok(false) => sess.window.request_redraw(),
                            Err(_) => {}
                        }
                    }

                    need_sync_hook = true;
                }
                WindowEvent::KeyboardInput {
                    event,
                    is_synthetic: false,
                    ..
                } => 'kbd: {
                    let snap = self.engine.snapshot();
                    if let SessionStatus::Connected(info) = &snap.session_status {
                        let os_foreground =
                            is_window_foreground(&sess.window) || sess.window.has_focus();
                        if !sess.ui_state.focused && os_foreground {
                            sess.ui_state.focused = true;
                            need_sync_hook = true;
                        }
                        if !sess.ui_state.focused {
                            break 'kbd;
                        }
                        let pressed = event.state == ElementState::Pressed;
                        let mapped_key =
                            crate::keyboard::physical_key_to_logical(event.physical_key);
                        if cfg!(windows)
                            && pressed
                            && sess.can_send_input()
                            && sess.ui_state.captures_system_hotkeys(info.view_only)
                            && is_window_foreground(&sess.window)
                            && mapped_key.is_some()
                        {
                            sess.ui_state.win_hook_leaked =
                                sess.ui_state.win_hook_leaked.saturating_add(1);
                            need_sync_hook = true;
                            need_promote_hook = true;
                            let t = self
                                .kbd_hook
                                .as_ref()
                                .map(|hook| hook.telemetry())
                                .unwrap_or_default();
                            if self.kbd_hook.is_none()
                                || !t.alive
                                || (self.focused_session == Some(window_id)
                                    && t.callback_count == self.last_seen_hook_callbacks)
                            {
                                tracing::warn!(
                                    "检测到按键穿透至 winit（key={:?}, hook_present={}, alive={}, cb={}, intercepted={}, rehooks={}, last_vk=0x{:x}, last_dec={}, elevated={}, fg=0x{:x}, target=0x{:x}），触发钩子重建",
                                    event.physical_key,
                                    self.kbd_hook.is_some(),
                                    t.alive,
                                    t.callback_count,
                                    t.intercepted_count,
                                    t.rehook_count,
                                    t.last_vk,
                                    t.last_decision,
                                    crate::engine::is_process_elevated(),
                                    foreground_native_hwnd(),
                                    window_native_hwnd(&sess.window),
                                );
                                need_reinstall_hook = true;
                            } else {
                                if sess.ui_state.win_hook_leaked <= 5 {
                                    tracing::warn!(
                                        "检测到按键穿透至 winit 但钩子仍在回调（key={:?}, cb={}, intercepted={}, rehooks={}, last_vk=0x{:x}, last_dec={}, fg=0x{:x}, target=0x{:x}），原位重挂至链首",
                                        event.physical_key,
                                        t.callback_count,
                                        t.intercepted_count,
                                        t.rehook_count,
                                        t.last_vk,
                                        t.last_decision,
                                        foreground_native_hwnd(),
                                        window_native_hwnd(&sess.window),
                                    );
                                }
                                self.last_seen_hook_callbacks = t.callback_count;
                            }
                        }
                        let ctrl_alt = sess.modifiers.control_key() && sess.modifiers.alt_key();

                        if ctrl_alt && event.physical_key == PhysicalKey::Code(KeyCode::Pause) {
                            if pressed && !event.repeat {
                                sess.ui_state.capture_hotkeys = !sess.ui_state.capture_hotkeys;
                                self.engine.send_input(InputEvent::ReleaseAll);
                                sess.window.request_redraw();
                                need_sync_hook = true;
                                if sess.ui_state.capture_hotkeys {
                                    need_promote_hook = true;
                                }
                            }
                            break 'kbd;
                        }
                        if event.physical_key == PhysicalKey::Code(KeyCode::F11)
                            && (!sess.ui_state.capture_hotkeys || ctrl_alt)
                        {
                            if pressed && !event.repeat {
                                sess.toggle_fullscreen();
                                self.engine.send_input(InputEvent::ReleaseAll);
                                need_sync_hook = true;
                                need_promote_hook = true;
                            }
                            break 'kbd;
                        }
                        if event.physical_key == PhysicalKey::Code(KeyCode::F10)
                            && (!sess.ui_state.capture_hotkeys || ctrl_alt)
                        {
                            if pressed && !event.repeat {
                                sess.ui_state.scale_mode = match sess.ui_state.scale_mode {
                                    ScaleMode::Fit => ScaleMode::OneToOne,
                                    ScaleMode::OneToOne => ScaleMode::Stretch,
                                    ScaleMode::Stretch | ScaleMode::CustomPercent(_) => {
                                        ScaleMode::Fit
                                    }
                                };
                                let vp = remote_viewport_size(&sess.window);
                                if !renderer::can_pan_viewport(
                                    vp,
                                    desktop_size,
                                    sess.ui_state.scale_mode,
                                ) {
                                    sess.ui_state.pan_mode = false;
                                }
                                renderer::clamp_pan_origin(
                                    &mut sess.ui_state.pan_origin,
                                    desktop_size,
                                    vp,
                                    sess.ui_state.scale_mode,
                                );
                                sess.renderer.set_scale_mode(sess.ui_state.scale_mode);
                                sess.renderer.pan(
                                    sess.ui_state.pan_origin[0] as u32,
                                    sess.ui_state.pan_origin[1] as u32,
                                );
                                sess.window.request_redraw();
                                need_sync_hook = true;
                            }
                            break 'kbd;
                        }
                        if event.physical_key == PhysicalKey::Code(KeyCode::ScrollLock)
                            && renderer::can_pan_viewport(
                                remote_viewport_size(&sess.window),
                                desktop_size,
                                sess.ui_state.scale_mode,
                            )
                        {
                            if pressed && !event.repeat {
                                sess.ui_state.pan_mode = !sess.ui_state.pan_mode;
                                self.engine.send_input(InputEvent::ReleaseAll);
                                sess.window.request_redraw();
                                need_sync_hook = true;
                            }
                            break 'kbd;
                        }
                        if sess.ui_state.pan_mode {
                            if pressed {
                                match event.physical_key {
                                    PhysicalKey::Code(KeyCode::ArrowLeft) => {
                                        sess.ui_state.pan_origin[0] -= 128
                                    }
                                    PhysicalKey::Code(KeyCode::ArrowRight) => {
                                        sess.ui_state.pan_origin[0] += 128
                                    }
                                    PhysicalKey::Code(KeyCode::ArrowUp) => {
                                        sess.ui_state.pan_origin[1] -= 128
                                    }
                                    PhysicalKey::Code(KeyCode::ArrowDown) => {
                                        sess.ui_state.pan_origin[1] += 128
                                    }
                                    _ => break 'kbd,
                                }
                                renderer::clamp_pan_origin(
                                    &mut sess.ui_state.pan_origin,
                                    desktop_size,
                                    remote_viewport_size(&sess.window),
                                    sess.ui_state.scale_mode,
                                );
                                sess.renderer.pan(
                                    sess.ui_state.pan_origin[0] as u32,
                                    sess.ui_state.pan_origin[1] as u32,
                                );
                                sess.window.request_redraw();
                            }
                            break 'kbd;
                        }
                        if sess.can_send_input() && !info.view_only {
                            if let Some(key) = mapped_key {
                                self.engine.send_input(InputEvent::Key { key, pressed });
                            }
                        }
                    }
                }
                WindowEvent::CursorLeft { .. } => {
                    sess.ui_state.pointer_px = None;
                    sess.ui_state.middle_dragging = false;
                    if sess.ui_state.custom_cursor_tex.is_some() {
                        sess.window.request_redraw();
                    }
                }
                WindowEvent::CursorMoved { position, .. } => {
                    let cur = (position.x, position.y);
                    let prev = sess.ui_state.pointer_px;
                    sess.ui_state.pointer_px = Some(cur);

                    let snap = self.engine.snapshot();
                    if let SessionStatus::Connected(info) = &snap.session_status {
                        if sess.ui_state.hud.is_dragging() {
                            return;
                        }

                        if sess.ui_state.middle_dragging
                            && sess.ui_state.scale_mode.supports_pan()
                        {
                            if let Some(last) = sess.ui_state.last_drag_pos.or(prev) {
                                let dx = (last.0 - cur.0).round() as i32;
                                let dy = (last.1 - cur.1).round() as i32;
                                sess.ui_state.pan_origin[0] += dx;
                                sess.ui_state.pan_origin[1] += dy;
                                renderer::clamp_pan_origin(
                                    &mut sess.ui_state.pan_origin,
                                    desktop_size,
                                    remote_viewport_size(&sess.window),
                                    sess.ui_state.scale_mode,
                                );
                                sess.renderer.pan(
                                    sess.ui_state.pan_origin[0] as u32,
                                    sess.ui_state.pan_origin[1] as u32,
                                );
                                sess.ui_state.last_drag_pos = Some(cur);
                                sess.window.request_redraw();
                            }
                            return;
                        }

                        if matches!(
                            info.remote_cursor,
                            my_remote_media::cursor_capture::ResolvedCursor::Custom(_)
                        ) {
                            sess.window.request_redraw();
                        }

                        if sess.ui_state.focused
                            && sess.can_send_input()
                            && !info.view_only
                            && !sess.ui_state.pan_mode
                            && !sess.egui_ctx.is_pointer_over_area()
                            && !sess.egui_ctx.wants_pointer_input()
                        {
                            if let Some((x, y)) = map_window_cursor_to_remote(
                                cur,
                                &sess.window,
                                desktop_size,
                                sess.ui_state.scale_mode,
                                sess.ui_state.pan_origin,
                            ) {
                                self.engine.send_input(sess.move_event(x, y));
                            }
                        }
                    }
                }
                WindowEvent::MouseInput { state, button, .. } => 'mouse: {
                    #[cfg(windows)]
                    if state == ElementState::Released
                        && button == winit::event::MouseButton::Left
                        && self.remote_drag_origin.is_some()
                    {
                        // Release after egui sees the event, even over an overlay or outside a viewer.
                        self.finish_remote_drag();
                        return;
                    }
                    let snap = self.engine.snapshot();
                    if let SessionStatus::Connected(info) = &snap.session_status {
                        let pressed = state == ElementState::Pressed;
                        if pressed
                            && (is_window_foreground(&sess.window) || sess.window.has_focus())
                        {
                            sess.ui_state.focused = true;
                            need_sync_hook = true;
                        }
                        if sess.egui_ctx.is_pointer_over_area()
                            || sess.egui_ctx.wants_pointer_input()
                            || sess.ui_state.hud.is_dragging()
                        {
                            if !pressed {
                                sess.ui_state.middle_dragging = false;
                            }
                            break 'mouse;
                        }

                        if button == winit::event::MouseButton::Middle
                            && sess.ui_state.scale_mode.supports_pan()
                            && sess.ui_state.pan_mode
                        {
                            sess.ui_state.middle_dragging = pressed;
                            sess.ui_state.last_drag_pos =
                                if pressed { sess.ui_state.pointer_px } else { None };
                            break 'mouse;
                        }

                        if !sess.ui_state.focused
                            || !sess.can_send_input()
                            || info.view_only
                            || sess.ui_state.pan_mode
                        {
                            break 'mouse;
                        }
                        if pressed {
                            let Some(pt) = sess.ui_state.pointer_px else {
                                break 'mouse;
                            };
                            let Some((x, y)) = map_window_cursor_to_remote(
                                pt,
                                &sess.window,
                                desktop_size,
                                sess.ui_state.scale_mode,
                                sess.ui_state.pan_origin,
                            ) else {
                                break 'mouse;
                            };
                            self.engine.send_input(sess.move_event(x, y));
                        }
                        use winit::event::MouseButton as B;
                        let btn = match button {
                            B::Left => MouseButton::Left,
                            B::Right => MouseButton::Right,
                            B::Middle => MouseButton::Middle,
                            B::Back => MouseButton::Back,
                            B::Forward => MouseButton::Forward,
                            _ => break 'mouse,
                        };
                        self.engine.send_input(InputEvent::MouseButton {
                            button: btn,
                            pressed,
                        });
                        #[cfg(windows)]
                        if pressed
                            && btn == MouseButton::Left
                            && multiple_viewers
                            && remote_drag::has_mouse_capture(&sess.window)
                        {
                            self.remote_drag_origin = Some(window_id);
                        }
                    }
                }
                WindowEvent::MouseWheel { delta, .. } => {
                    let snap = self.engine.snapshot();
                    if let SessionStatus::Connected(info) = &snap.session_status {
                        if !sess.ui_state.focused
                            || !sess.can_send_input()
                            || info.view_only
                            || sess.ui_state.pan_mode
                            || sess.ui_state.hud.is_dragging()
                            || sess.egui_ctx.is_pointer_over_area()
                            || sess.egui_ctx.wants_pointer_input()
                        {
                            return;
                        }
                        if let Some(pt) = sess.ui_state.pointer_px {
                            if let Some((x, y)) = map_window_cursor_to_remote(
                                pt,
                                &sess.window,
                                desktop_size,
                                sess.ui_state.scale_mode,
                                sess.ui_state.pan_origin,
                            ) {
                                self.engine.send_input(sess.move_event(x, y));
                                let (dx, dy) = match delta {
                                    MouseScrollDelta::LineDelta(x, y) => {
                                        (x as f64 * 120.0, y as f64 * 120.0)
                                    }
                                    MouseScrollDelta::PixelDelta(p) => (p.x * 3.0, p.y * 3.0),
                                };
                                self.engine.send_input(InputEvent::MouseWheel {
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

        let closing_any =
            request_close_session || request_disconnect_all || request_lock_and_disconnect_all;
        if !closing_any && (need_sync_hook || need_reinstall_hook || need_promote_hook) {
            if need_reinstall_hook {
                tracing::warn!("检测到 Windows 低级键盘钩子未响应或被系统卸载，正在自动重建");
                self.ensure_kbd_hook_started(true);
            }
            let snap = self.engine.snapshot();
            if let SessionStatus::Connected(info) = &snap.session_status {
                self.sync_session_focus_and_hook(window_id, info, false);
                if need_promote_hook && !need_reinstall_hook {
                    if let Some(hook) = &self.kbd_hook {
                        hook.promote_to_front();
                    }
                }
            }
        }

        if request_lock_and_disconnect_all {
            self.engine.send(EngineCommand::LockAndDisconnectRemote);
            self.drop_session_windows(false);
        } else if request_disconnect_all {
            self.drop_session_windows(true);
        } else if request_close_session {
            self.close_session_window(window_id, false);
        } else if let Some(action) = tab_action {
            self.apply_display_tab_action(action);
        }
    }
}

pub(crate) fn render_session_overlay(
    ctx: &egui::Context,
    info: &ConnectedSessionInfo,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
    is_fullscreen: bool,
    local_monitor_px: Option<(u32, u32)>,
    viewport_px: PhysicalSize<u32>,
) {
    chrome::render_session_bar(ctx, info, ui_state, is_fullscreen);
    let can_pan = renderer::can_pan_viewport(viewport_px, info.desktop_size, ui_state.scale_mode);
    hud::render_remote_hud(
        ctx,
        info,
        ui_state,
        engine,
        is_fullscreen,
        local_monitor_px,
        can_pan,
    );
    chrome::resize_edges(ctx, ui_state, is_fullscreen);
}

pub fn run_gui(rt: tokio::runtime::Handle, start_minimized: bool) -> Result<()> {
    // Windows 单实例保护：若后台托盘已存在运行中的 GUI 实例，直接唤醒它并优雅退出当前进程
    let mut single_instance_guard = match acquire_single_instance_or_wake() {
        Some(guard) => Some(guard),
        None => return Ok(()),
    };

    #[cfg(target_os = "linux")]
    {
        // 统一 GTK (gdkx11) 与 winit 至 X11/XWayland 窗口后端，确保 wry WebKitGTK 在 X11 和 Wayland 桌面均稳定挂载
        if std::env::var_os("GDK_BACKEND").is_none() {
            std::env::set_var("GDK_BACKEND", "x11");
        }
        let _ = gtk::init();
    }

    let mut el_builder = EventLoopBuilder::<GuiWake>::with_user_event();
    #[cfg(target_os = "linux")]
    {
        use winit::platform::x11::EventLoopBuilderExtX11;
        el_builder.with_x11();
    }
    let event_loop = el_builder.build()?;
    #[cfg(windows)]
    {
        // 本程序仅处理窗口事件、不消费 DeviceEvent；显式取消 winit 默认注册的键盘/鼠标 Raw Input，
        // 避免 Windows 下 Raw Input 注册与 WH_KEYBOARD_LL 全局热键钩子产生兼容性干扰。
        event_loop.listen_device_events(winit::event_loop::DeviceEvents::Never);
    }

    let initial_logical = LogicalSize::new(1180.0, 740.0);
    let mut wb = configure_frameless_window(
        WindowBuilder::new()
            .with_title(APP_TITLE)
            .with_inner_size(initial_logical)
            .with_min_inner_size(LogicalSize::new(880.0, 560.0)),
    );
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

    let hub_window = Arc::new(wb.build(&event_loop)?);
    webview_hub::configure_macos_unified_titlebar(&hub_window, false);

    let proxy = std::sync::Mutex::new(event_loop.create_proxy());
    let wake_fn: Arc<dyn Fn(GuiWake) + Send + Sync> = Arc::new(move |ev| {
        if let Ok(p) = proxy.lock() {
            let _ = p.send_event(ev);
        }
    });
    let engine = spawn_engine(&rt, wake_fn.clone());

    // Windows 低级键盘钩子回调：按远控会话生命周期按需安装与卸载，避免托盘长期闲置被系统超时摘除；
    // 读锁零竞争地投递按键，彻底杜绝鼠标移动期间 try_lock 失败丢键。
    let hook_input_slot = engine.input_tx.clone();
    let hook_send_input: Arc<dyn Fn(InputEvent) + Send + Sync> = Arc::new(move |ev| {
        if let Ok(guard) = hook_input_slot.try_read() {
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

    let initial_snap = engine.snapshot();
    let tray_wake = wake_fn.clone();
    let tray_handle = SystemTrayHandle::start(
        initial_snap.config.allow_incoming,
        Arc::new(move |action| {
            let ev = match action {
                TrayAction::ShowWindow => GuiWake::ShowWindow,
                TrayAction::ToggleAllowIncoming => GuiWake::TrayToggleAllowIncoming,
                TrayAction::QuitApp => GuiWake::QuitApp,
            };
            (tray_wake)(ev);
        }),
    );

    let hub_visible = !(start_minimized && tray_handle.is_some());
    if start_minimized && tray_handle.is_none() {
        hub_window.set_visible(true);
    }

    let system_dark = !matches!(hub_window.theme(), Some(winit::window::Theme::Light));
    let appearance = AppearanceState::load_with_system_dark(system_dark);
    let effective_light = appearance.effective_light();
    theme::sync_global_appearance(
        if effective_light {
            theme::ThemeKind::Light
        } else {
            theme::ThemeKind::Dark
        },
        appearance.accent,
    );
    sync_window_theme(&hub_window, appearance.theme_mode, effective_light);

    let hub_maximized = hub_window.is_maximized();
    let mut initial_payload = ipc::build_hub_payload(
        &initial_snap,
        appearance.theme_mode,
        effective_light,
        appearance.accent,
        hub_maximized,
        tray_handle.is_some(),
    );
    let init_prefs = state::UiPrefs::load();
    initial_payload.show_net_overlay = init_prefs.show_net_overlay;
    initial_payload.net_overlay_style = if init_prefs.net_overlay_compact_card {
        "card"
    } else {
        "single"
    };
    let webview_hub = WebViewHub::new(&hub_window, &initial_payload, wake_fn.clone())?;
    if !hub_visible {
        webview_hub.set_visible(false);
    }

    let mut app = HybridGuiController {
        hub_focused: hub_visible && hub_window.has_focus(),
        hub_window,
        webview_hub,
        hub_visible,
        hub_maximized,
        appearance,
        file_window: None,
        wake: wake_fn.clone(),
        session_windows: Vec::new(),
        focused_session: None,
        #[cfg(windows)]
        remote_drag_origin: None,
        engine,
        rt,
        tray_handle,
        hook_send_input,
        hook_local_action,
        kbd_hook: None,
        last_seen_hook_callbacks: 0,
        last_hook_reinstall: None,
        last_hook_error: None,
        should_exit: false,
    };

    event_loop.run(move |event, target| {
        if app.should_exit {
            let _ = single_instance_guard.take();
            target.exit();
            return;
        }

        let base_poll_ms = if cfg!(target_os = "linux") && app.hub_visible {
            20
        } else if !app.session_windows.is_empty() {
            250
        } else if app.hub_visible {
            500
        } else {
            1500
        };
        let idle_deadline = Instant::now() + Duration::from_millis(base_poll_ms);
        let wait_until = app
            .session_windows
            .iter()
            .filter_map(|s| s.next_repaint)
            .min()
            .map(|t| t.min(idle_deadline))
            .unwrap_or(idle_deadline);
        target.set_control_flow(ControlFlow::WaitUntil(wait_until));

        match event {
            Event::UserEvent(GuiWake::WebIpc) => {
                app.process_web_ipc(target);
            }
            Event::UserEvent(GuiWake::FileTransferUpdated) => {
                if let Some(transfer) = &mut app.file_window {
                    transfer.push_updates();
                }
            }
            Event::UserEvent(GuiWake::OpenFileTransfer) => {
                app.open_file_transfer(target);
            }
            #[cfg(windows)]
            Event::UserEvent(GuiWake::SyncHubDpi) => {
                app.webview_hub.sync_window_metrics(&app.hub_window);
                if let Some(transfer) = &app.file_window {
                    transfer.webview.sync_window_metrics(&transfer.window);
                }
            }
            Event::UserEvent(GuiWake::StateChanged) => {
                let snap = app.engine.snapshot();
                if let Some(tray) = &app.tray_handle {
                    tray.set_allow_incoming(snap.config.allow_incoming);
                }
                if snap.exit_for_update {
                    app.shutdown_all();
                } else {
                    app.reconcile_session_lifecycle(target, &snap);
                    app.sync_hub_state(&snap, false);
                    for sess in &app.session_windows {
                        sess.window.request_redraw();
                    }
                }
            }
            Event::UserEvent(GuiWake::VideoFrame(display_id)) => {
                for sess in &app.session_windows {
                    if sess.ui_state.remote_monitor_id == display_id
                        || (display_id.is_none() && sess.detached_display_id.is_none())
                    {
                        sess.window.request_redraw();
                    }
                }
            }
            Event::UserEvent(GuiWake::ShowWindow) => {
                app.show_hub_window();
            }
            Event::UserEvent(GuiWake::TrayToggleAllowIncoming) => {
                let cur = app.engine.snapshot().config.allow_incoming;
                let next = !cur;
                if let Some(tray) = &app.tray_handle {
                    tray.set_allow_incoming(next);
                }
                app.engine.send(EngineCommand::ToggleAllowIncoming(next));
            }
            Event::UserEvent(GuiWake::QuitApp) => {
                app.shutdown_all();
            }
            Event::UserEvent(GuiWake::ToggleFullscreen) => {
                if let Some(sess) = app.focused_window() {
                    sess.toggle_fullscreen();
                    app.engine.send_input(InputEvent::ReleaseAll);
                }
                app.sync_focused_session_hook();
                if let Some(hook) = &app.kbd_hook {
                    hook.promote_to_front();
                }
            }
            Event::UserEvent(GuiWake::CycleScaleMode) => {
                if let Some(sess) = app.focused_window() {
                    sess.ui_state.scale_mode = match sess.ui_state.scale_mode {
                        ScaleMode::Fit => ScaleMode::OneToOne,
                        ScaleMode::OneToOne => ScaleMode::Stretch,
                        ScaleMode::Stretch | ScaleMode::CustomPercent(_) => ScaleMode::Fit,
                    };
                    let vp = remote_viewport_size(&sess.window);
                    let size = sess.desktop_size();
                    if !renderer::can_pan_viewport(vp, size, sess.ui_state.scale_mode) {
                        sess.ui_state.pan_mode = false;
                    }
                    renderer::clamp_pan_origin(
                        &mut sess.ui_state.pan_origin,
                        size,
                        vp,
                        sess.ui_state.scale_mode,
                    );
                    sess.renderer.set_scale_mode(sess.ui_state.scale_mode);
                    sess.renderer.pan(
                        sess.ui_state.pan_origin[0] as u32,
                        sess.ui_state.pan_origin[1] as u32,
                    );
                    sess.window.request_redraw();
                }
                app.sync_focused_session_hook();
            }
            Event::UserEvent(GuiWake::ToggleHotkeyCapture) => {
                let mut turned_on = false;
                if let Some(sess) = app.focused_window() {
                    sess.ui_state.capture_hotkeys = !sess.ui_state.capture_hotkeys;
                    turned_on = sess.ui_state.capture_hotkeys;
                    sess.window.request_redraw();
                    app.engine.send_input(InputEvent::ReleaseAll);
                }
                app.sync_focused_session_hook();
                if turned_on {
                    if let Some(hook) = &app.kbd_hook {
                        hook.promote_to_front();
                    }
                }
            }
            Event::UserEvent(GuiWake::TogglePanMode) => {
                if let Some(sess) = app.focused_window() {
                    if renderer::can_pan_viewport(
                        remote_viewport_size(&sess.window),
                        sess.desktop_size(),
                        sess.ui_state.scale_mode,
                    ) {
                        sess.ui_state.pan_mode = !sess.ui_state.pan_mode;
                        sess.window.request_redraw();
                        app.engine.send_input(InputEvent::ReleaseAll);
                    }
                }
                app.sync_focused_session_hook();
            }
            Event::WindowEvent { window_id, event } => {
                if window_id == app.hub_window.id() {
                    match event {
                        WindowEvent::CloseRequested => {
                            app.handle_hub_close();
                        }
                        WindowEvent::Focused(f) => {
                            app.hub_focused = f;
                            #[cfg(target_os = "macos")]
                            if f && app.hub_visible {
                                app.webview_hub.focus();
                                let snap = app.engine.snapshot();
                                app.sync_hub_state(&snap, false);
                            }
                        }
                        WindowEvent::Resized(_) => {
                            webview_hub::set_macos_toolbar_visible(
                                &app.hub_window,
                                app.hub_window.fullscreen().is_none(),
                            );
                            app.webview_hub.sync_window_metrics(&app.hub_window);
                            let now_max = app.hub_window.is_maximized();
                            if now_max != app.hub_maximized {
                                app.hub_maximized = now_max;
                                apply_win11_window_chrome(
                                    &app.hub_window,
                                    app.appearance.effective_light(),
                                );
                                let snap = app.engine.snapshot();
                                app.sync_hub_state(&snap, false);
                            }
                        }
                        WindowEvent::Moved(_) => {
                            #[cfg(windows)]
                            app.webview_hub
                                .sync_scale_hint(app.hub_window.scale_factor());
                        }
                        WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                            // 模态拖拽跨屏瞬间立即更新光栅化缩放，同时排队事件在客户区新尺寸生效后复核边界与 DPI
                            app.webview_hub.sync_scale_hint(scale_factor);
                            #[cfg(windows)]
                            wake_fn(GuiWake::SyncHubDpi);
                            #[cfg(not(windows))]
                            app.webview_hub.sync_bounds(&app.hub_window);
                        }
                        WindowEvent::ThemeChanged(t) => {
                            let sys_dark = t == winit::window::Theme::Dark;
                            if app.appearance.system_dark != sys_dark {
                                app.appearance.system_dark = sys_dark;
                                app.apply_appearance_everywhere();
                                let snap = app.engine.snapshot();
                                app.sync_hub_state(&snap, true);
                            }
                        }
                        _ => {}
                    }
                } else if let Some(transfer) = app
                    .file_window
                    .as_ref()
                    .filter(|transfer| transfer.window.id() == window_id)
                {
                    match event {
                        WindowEvent::CloseRequested => transfer.hide(),
                        WindowEvent::Resized(_) => {
                            transfer.webview.sync_window_metrics(&transfer.window);
                        }
                        WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                            transfer.webview.sync_scale_hint(scale_factor);
                            transfer.webview.sync_bounds(&transfer.window);
                        }
                        #[cfg(windows)]
                        WindowEvent::Moved(_) => {
                            transfer.webview.sync_scale_hint(transfer.window.scale_factor());
                        }
                        _ => {}
                    }
                } else {
                    app.handle_session_window_event(window_id, event);
                }
            }
            Event::AboutToWait => {
                app.process_web_ipc(target);
                #[cfg(windows)]
                {
                    app.reconcile_remote_drag_capture();
                    let mut cleared = false;
                    for sess in &mut app.session_windows {
                        if sess.tab_drag.active() && !remote_drag::has_mouse_capture(&sess.window) {
                            if is_primary_mouse_down() {
                                sess.tab_drag.cancel();
                            } else {
                                sess.tab_drag.clear();
                                cleared = true;
                            }
                        }
                    }
                    if cleared {
                        app.sync_focused_session_hook();
                    }
                }

                #[cfg(target_os = "linux")]
                while gtk::events_pending() {
                    gtk::main_iteration_do(false);
                }

                for sess in &mut app.session_windows {
                    let due = sess
                        .next_repaint
                        .map(|t| Instant::now() >= t)
                        .unwrap_or(false);
                    if due {
                        sess.next_repaint = None;
                        sess.window.request_redraw();
                    }
                }
            }
            _ => {}
        }

        if app.should_exit {
            let _ = single_instance_guard.take();
            target.exit();
        }
    })?;

    Ok(())
}
