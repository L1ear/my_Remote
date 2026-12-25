//! 跨平台混合架构桌面 GUI（路线 2）：
//! - **主工作台窗口 (`hub_window`)**：`winit` 无边框/透明标题栏窗口 + `wry` 系统原生 WebView
//!   （Windows Edge WebView2 / macOS WKWebView / Linux WebKitGTK），提供 ClearType/CoreText/FreeType
//!   亚像素锐利排版与 1:1 设计稿交互，通过轻量 JSON IPC 直连 `EngineHandle`；
//! - **远控桌面窗口 (`SessionWindowSet`)**：显式区分主会话窗口与独立副屏窗口
//!   （DX12 / Metal / Vulkan 零拷贝混合管线 + 状态顶栏 + `egui` 悬浮控制胶囊 HUD +
//!   Windows 低级键盘钩子动态跟随），与主工作台窗口互不抢占层级、零性能折损。

mod chrome;
#[cfg(windows)]
mod display_tab_drag;
mod display_tabs;
mod file_transfer;
mod hud;
mod icons;
pub(crate) mod ipc;
mod platform;
mod presenter;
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
    lock_unpoisoned, spawn_engine, ConnectedSessionInfo, EngineCommand, EngineHandle,
    EngineUiSnapshot, FrameBufferState, GuiWake, PendingConnectStatus, SessionId,
};
use std::collections::{HashMap, HashSet};
use crate::tray::{acquire_single_instance_or_wake, SystemTrayHandle, TrayAction};
use crate::viewer::renderer;
use crate::win_kbd_hook::{HookLocalAction, WinKeyboardHook};
use anyhow::Result;
use display_tabs::{DisplayTabAction, TabPlacement, PRIMARY_DISPLAY};
use ipc::WebIpcCommand;
use my_remote_proto::{InputEvent, MouseButton};
use platform::sync_window_theme;
use state::{AppearanceState, SessionAction, UiLocalState, UiPrefs, WindowCmd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use webview_hub::WebViewHub;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Event, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ControlFlow, EventLoopBuilder, EventLoopWindowTarget};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::monitor::MonitorHandle;
use winit::window::{Fullscreen, Icon as WinitIcon, Window, WindowBuilder, WindowButtons, WindowId};

#[cfg(test)]
use platform::{
    win11_window_chrome_attrs, DWMWCP_DONOTROUND, DWMWCP_ROUND, DWMWA_COLOR_NONE,
    WIN11_BORDER_DARK_COLORREF, WIN11_BORDER_LIGHT_COLORREF,
};
#[cfg(test)]
use presenter::should_trigger_auto_exclusive_vdd;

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
    let display_id = platform::monitor_native_display_id(&monitor);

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

fn load_window_icon() -> Option<WinitIcon> {
    WinitIcon::from_rgba(APP_ICON_128_RGBA.to_vec(), 128, 128).ok()
}

fn configure_frameless_window(wb: WindowBuilder) -> WindowBuilder {
    platform::configure_frameless_window(wb, load_window_icon())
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
    session_id: SessionId,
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
    restore_maximized_on_exit: bool,
}

impl ActiveSessionWindow {
    fn set_fullscreen(&mut self, fullscreen: bool) {
        let currently_fullscreen = self.window.fullscreen().is_some();
        if currently_fullscreen == fullscreen {
            if fullscreen {
                platform::apply_window_chrome_with_state(
                    &self.window,
                    self.ui_state.effective_light(),
                    true,
                );
            }
            return;
        }
        if fullscreen {
            let target_monitor = self.window.current_monitor();
            platform::prepare_enter_fullscreen(&self.window, &mut self.restore_maximized_on_exit);
            self.window
                .set_fullscreen(Some(Fullscreen::Borderless(target_monitor)));
            platform::apply_window_chrome_with_state(
                &self.window,
                self.ui_state.effective_light(),
                true,
            );
        } else {
            self.window.set_fullscreen(None);
            platform::finish_exit_fullscreen(&self.window, &mut self.restore_maximized_on_exit);
            platform::apply_window_chrome(&self.window, self.ui_state.effective_light());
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
            .map_or((0, 0), |frames| lock_unpoisoned(frames).desktop_size)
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
            let mut primary = lock_unpoisoned(primary_frames);
            if primary.pending_nv12.is_some() || !primary.pending_lossless_rects.is_empty() {
                self.renderer.swap_desktop(&mut self.primary_layer);
                upload_pending_frame(&mut self.renderer, &mut primary, true);
                self.renderer.swap_desktop(&mut self.primary_layer);
            }
        }
        if let Some(frames) = &self.frames {
            let mut frames = lock_unpoisoned(frames);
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
        cascade_index: usize,
    ) -> Result<Self> {
        let desktop_size = frames.as_ref().map_or_else(
            || {
                info.monitors
                    .iter()
                    .find(|monitor| Some(monitor.id) == display_id)
                    .map_or(info.desktop_size, |monitor| (monitor.width, monitor.height))
            },
            |frames| lock_unpoisoned(frames).desktop_size,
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
            let cascade_offset = if display_id.is_none() {
                ((cascade_index % 5) as i32) * 32
            } else {
                0
            };
            let center = PhysicalPosition::new(
                origin.x
                    + (area.width.saturating_sub(size.width) / 2) as i32
                    + cascade_offset,
                origin.y
                    + (area.height.saturating_sub(size.height) / 2) as i32
                    + cascade_offset,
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
            session_id: info.session_id,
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
            restore_maximized_on_exit: false,
        })
    }
}

/// 显式区分主会话窗口与独立副屏窗口的集合（彻底消除隐式的 `vec[0]` 位置不变量）
#[derive(Default)]
struct SessionWindowSet {
    primary: Option<ActiveSessionWindow>,
    detached: Vec<ActiveSessionWindow>,
}

impl SessionWindowSet {
    fn is_empty(&self) -> bool {
        self.primary.is_none() && self.detached.is_empty()
    }

    fn len(&self) -> usize {
        usize::from(self.primary.is_some()) + self.detached.len()
    }

    fn has_multiple(&self) -> bool {
        self.len() > 1
    }

    fn primary(&self) -> Option<&ActiveSessionWindow> {
        self.primary.as_ref()
    }

    fn primary_mut(&mut self) -> Option<&mut ActiveSessionWindow> {
        self.primary.as_mut()
    }

    fn set_primary(&mut self, win: ActiveSessionWindow) {
        self.primary = Some(win);
    }

    fn push_detached(&mut self, win: ActiveSessionWindow) {
        self.detached.push(win);
    }

    fn iter(&self) -> impl Iterator<Item = &ActiveSessionWindow> {
        self.primary.iter().chain(self.detached.iter())
    }

    fn iter_mut(&mut self) -> impl Iterator<Item = &mut ActiveSessionWindow> {
        self.primary.iter_mut().chain(self.detached.iter_mut())
    }

    fn find_by_window_id(&self, id: WindowId) -> Option<&ActiveSessionWindow> {
        self.iter().find(|s| s.window.id() == id)
    }

    fn find_by_window_id_mut(&mut self, id: WindowId) -> Option<&mut ActiveSessionWindow> {
        self.iter_mut().find(|s| s.window.id() == id)
    }

    fn find_detached_by_display(&self, display_id: u32) -> Option<&ActiveSessionWindow> {
        self.detached
            .iter()
            .find(|s| s.detached_display_id == Some(display_id))
    }

    fn retain_detached_mut(&mut self, f: impl FnMut(&mut ActiveSessionWindow) -> bool) {
        self.detached.retain_mut(f);
    }

    /// 移除指定窗口；若被移除的是主窗且仍有副屏窗存活，显式将首个副屏窗晋升为新主窗。
    /// 返回 `(removed_window, was_primary)`。
    fn remove_window(&mut self, id: WindowId) -> Option<(ActiveSessionWindow, bool)> {
        if self.primary.as_ref().is_some_and(|p| p.window.id() == id) {
            let removed = self.primary.take()?;
            if !self.detached.is_empty() {
                self.primary = Some(self.detached.remove(0));
            }
            return Some((removed, true));
        }
        let pos = self.detached.iter().position(|s| s.window.id() == id)?;
        Some((self.detached.remove(pos), false))
    }

    fn clear(&mut self) {
        self.detached.clear();
        self.primary = None;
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
    file_windows: HashMap<SessionId, file_transfer::FileTransferWindow>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
    sessions: HashMap<SessionId, SessionWindowSet>,
    focused_session: Option<(SessionId, WindowId)>,
    #[cfg(windows)]
    remote_drag_origin: Option<(SessionId, WindowId)>,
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
    fn has_any_session_windows(&self) -> bool {
        self.sessions.values().any(|s| !s.is_empty())
    }

    fn all_windows(&self) -> impl Iterator<Item = &ActiveSessionWindow> {
        self.sessions.values().flat_map(|s| s.iter())
    }

    fn all_windows_mut(&mut self) -> impl Iterator<Item = &mut ActiveSessionWindow> {
        self.sessions.values_mut().flat_map(|s| s.iter_mut())
    }

    fn find_window(&self, id: WindowId) -> Option<(SessionId, &ActiveSessionWindow)> {
        for (&sid, set) in &self.sessions {
            if let Some(win) = set.find_by_window_id(id) {
                return Some((sid, win));
            }
        }
        None
    }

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
        let prefs = UiPrefs::cached();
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
        for transfer in self.file_windows.values() {
            transfer.apply_theme(self.appearance);
        }
        let appearance = self.appearance;
        for sess in self.all_windows_mut() {
            sess.ui_state.theme_mode = appearance.theme_mode;
            sess.ui_state.accent = appearance.accent;
            sess.ui_state.system_dark = appearance.system_dark;
            sync_window_theme(&sess.window, appearance.theme_mode, light);
            theme::apply_appearance(&sess.egui_ctx, kind, appearance.accent);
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

    fn focused_window(&mut self) -> Option<(SessionId, &mut ActiveSessionWindow)> {
        let (sid, wid) = self.focused_session?;
        self.sessions
            .get_mut(&sid)?
            .find_by_window_id_mut(wid)
            .map(|w| (sid, w))
    }

    fn focus_session_window(&mut self, session_id: SessionId) {
        let target = self
            .sessions
            .get(&session_id)
            .and_then(|set| set.primary())
            .map(|sess| {
                sess.window.set_minimized(false);
                sess.window.set_visible(true);
                sess.window.focus_window();
                sess.window.id()
            });
        if let Some(wid) = target {
            if self.engine.handles_for(session_id).is_some() {
                let view_only = !self.engine.can_send_input_for(session_id);
                self.sync_session_focus_and_hook(session_id, wid, view_only, false);
            }
        }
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
        session_id: SessionId,
        window_id: WindowId,
        view_only: bool,
        request_close_session: bool,
    ) {
        if !request_close_session {
            self.ensure_kbd_hook_started(false);
        }
        if self
            .sessions
            .get(&session_id)
            .and_then(|s| s.find_by_window_id(window_id))
            .is_none()
        {
            return;
        }

        let hook_installed = !cfg!(windows)
            || self.kbd_hook.as_ref().is_some_and(|hook| hook.is_alive());
        let hook_intercepted = self
            .kbd_hook
            .as_ref()
            .map_or(0, |hook| hook.telemetry().intercepted_count);
        let os_focused = if let Some(sess) = self
            .sessions
            .get_mut(&session_id)
            .and_then(|s| s.find_by_window_id_mut(window_id))
        {
            sess.ui_state.win_hook_installed = hook_installed;
            sess.ui_state.win_hook_intercepted = hook_intercepted;
            sess.ui_state.win_hook_error = self.last_hook_error.clone();
            !request_close_session
                && (platform::is_window_foreground(&sess.window) || sess.window.has_focus())
        } else {
            return;
        };

        let mut newly_focused = false;
        if os_focused {
            if self.focused_session != Some((session_id, window_id)) {
                newly_focused = true;
                if let Some((prev_sid, _)) = self.focused_session {
                    self.engine.send_input(prev_sid, InputEvent::ReleaseAll);
                }
                self.focused_session = Some((session_id, window_id));
                self.engine.set_focused_session(Some(session_id));
                for sess in self.all_windows_mut() {
                    sess.ui_state.focused = sess.window.id() == window_id;
                }
                self.engine.send_input(session_id, InputEvent::ReleaseAll);
                self.engine.sync_clipboard_for(session_id);
            } else if let Some(sess) = self
                .sessions
                .get_mut(&session_id)
                .and_then(|s| s.find_by_window_id_mut(window_id))
            {
                sess.ui_state.focused = true;
            }
        }

        if self.focused_session == Some((session_id, window_id)) {
            if let Some(sess) = self
                .sessions
                .get(&session_id)
                .and_then(|s| s.find_by_window_id(window_id))
            {
                let can_pan = renderer::can_pan_viewport(
                    remote_viewport_size(&sess.window),
                    sess.desktop_size(),
                    sess.ui_state.scale_mode,
                );
                let hook_active = !request_close_session
                    && sess.can_send_input()
                    && sess.ui_state.captures_system_hotkeys(view_only);
                #[cfg(windows)]
                let hook_active = hook_active
                    && !sess.tab_drag.active()
                    && !display_tabs::is_menu_open(&sess.egui_ctx);
                if let Some(hook) = &self.kbd_hook {
                    hook.set_target_hwnd(platform::window_native_hwnd(&sess.window));
                    hook.set_can_pan(can_pan);
                    hook.set_active(hook_active);
                    if newly_focused && hook_active {
                        hook.promote_to_front();
                    }
                }
            }
        }
    }

    fn sync_focused_session_hook(&mut self) {
        let Some((session_id, window_id)) = self.focused_session.or_else(|| {
            self.all_windows()
                .find(|s| platform::is_window_foreground(&s.window) || s.window.has_focus())
                .map(|s| (s.session_id, s.window.id()))
        }) else {
            return;
        };
        if self.engine.handles_for(session_id).is_none() {
            return;
        }
        let view_only = !self.engine.can_send_input_for(session_id);
        self.sync_session_focus_and_hook(session_id, window_id, view_only, false);
    }

    fn release_session_focus(&mut self) {
        if let Some((sid, _)) = self.focused_session.take() {
            self.engine.send_input(sid, InputEvent::ReleaseAll);
        }
        self.engine.set_focused_session(None);
        #[cfg(windows)]
        {
            self.remote_drag_origin = None;
        }
        if let Some(hook) = &self.kbd_hook {
            hook.set_active(false);
            hook.set_target_hwnd(0);
        }
    }

    fn unload_hook_if_no_sessions(&mut self) {
        if !self.has_any_session_windows() {
            self.kbd_hook = None;
            self.last_seen_hook_callbacks = 0;
            self.last_hook_reinstall = None;
            self.last_hook_error = None;
        }
    }

    fn drop_one_session(&mut self, session_id: SessionId, notify_engine_disconnect: bool) {
        if self
            .focused_session
            .is_some_and(|(sid, _)| sid == session_id)
        {
            self.release_session_focus();
        }
        #[cfg(windows)]
        if self
            .remote_drag_origin
            .is_some_and(|(sid, _)| sid == session_id)
        {
            self.remote_drag_origin = None;
        }
        self.file_windows.remove(&session_id);
        if let Some(mut set) = self.sessions.remove(&session_id) {
            set.clear();
        }
        self.unload_hook_if_no_sessions();
        if notify_engine_disconnect {
            self.engine.send(EngineCommand::DisconnectSession(session_id));
        }
    }

    fn drop_all_sessions(&mut self, notify_engine_disconnect: bool) {
        if self.has_any_session_windows() {
            self.release_session_focus();
            for set in self.sessions.values_mut() {
                set.clear();
            }
            self.sessions.clear();
        }
        self.file_windows.clear();
        self.unload_hook_if_no_sessions();
        if notify_engine_disconnect {
            self.engine.send(EngineCommand::DisconnectAllSessions);
        }
    }

    fn shutdown_all(&mut self) {
        crate::privacy::mark_app_exiting();
        self.drop_all_sessions(false);
        self.engine.shutdown_and_wait(Duration::from_millis(2500));
        self.should_exit = true;
    }

    fn handle_hub_close(&mut self) {
        self.engine.send(EngineCommand::StopAssistance);
        let snap = self.engine.snapshot();
        if self.tray_handle.is_some() && snap.config.close_to_tray {
            // 关闭主工作台到系统托盘：仅取消尚未建立的握手/密码/证书/抢占弹窗，绝不断开已建立的独立远控桌面窗口！
            match snap.pending_connect {
                Some(PendingConnectStatus::Connecting { .. }) => {
                    self.engine.send(EngineCommand::CancelPendingConnect);
                }
                Some(PendingConnectStatus::NeedPassword { .. }) => {
                    self.engine.send(EngineCommand::DismissPasswordPrompt);
                }
                Some(PendingConnectStatus::CertChanged { .. }) => {
                    self.engine.send(EngineCommand::DismissCertChanged);
                }
                Some(PendingConnectStatus::HostBusy { .. }) => {
                    self.engine.send(EngineCommand::DismissHostBusy);
                }
                None => {}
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
        let Some((session_id, _)) = self.find_window(window_id) else {
            return;
        };
        let len = self.sessions.get(&session_id).map_or(0, |s| s.len());
        if len <= 1 {
            self.drop_one_session(session_id, true);
            return;
        }
        if self.focused_session == Some((session_id, window_id)) {
            self.release_session_focus();
        }
        let Some(set) = self.sessions.get_mut(&session_id) else {
            return;
        };
        let Some((mut closed, was_primary)) = set.remove_window(window_id) else {
            return;
        };
        let Some(main) = set.primary_mut() else {
            return;
        };
        if !was_primary {
            if let Some(id) = closed.detached_display_id {
                if let Some(tabs) = main.ui_state.display_tabs.as_mut() {
                    #[cfg(windows)]
                    if let Some(monitor) = closed.window.current_monitor() {
                        tabs.last_monitor.insert(id, monitor);
                    }
                    tabs.close_detached(session_id, id, &self.engine);
                    if hide_tab {
                        tabs.hide(id);
                    }
                }
            }
        } else if let Some(mut tabs) = closed.ui_state.display_tabs.take() {
            let closed_id = tabs.selected_id();
            if let Some(id) = main.detached_display_id.take() {
                tabs.promote(session_id, id, &self.engine);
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
        }
        main.window.request_redraw();
    }

    fn reconcile_session_lifecycle(
        &mut self,
        target: &EventLoopWindowTarget<GuiWake>,
        snap: &EngineUiSnapshot,
    ) {
        let live_ids: HashSet<SessionId> = snap.sessions.iter().map(|s| s.session_id).collect();
        let stale_ids: Vec<SessionId> = self
            .sessions
            .keys()
            .copied()
            .filter(|id| !live_ids.contains(id))
            .collect();
        let had_stale = !stale_ids.is_empty();
        for sid in stale_ids {
            self.drop_one_session(sid, false);
        }
        self.file_windows.retain(|sid, window| {
            snap.session(*sid)
                .filter(|info| !info.view_only)
                .and_then(|info| info.file_transfer.as_ref())
                .is_some_and(|client| window.client.same_session(client))
        });

        if snap.sessions.is_empty() {
            if had_stale && !self.hub_visible && snap.toast.is_some() {
                self.show_hub_window();
            }
            return;
        }

        for (cascade_idx, info) in snap.sessions.iter().enumerate() {
            let sid = info.session_id;
            let Some(handles) = self.engine.handles_for(sid) else {
                continue;
            };
            let set = self.sessions.entry(sid).or_default();
            if let Some(main) = set.primary_mut() {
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
                        tabs.close_detached(sid, id, &self.engine);
                    }
                    let selected = tabs.selected_id();
                    if selected != PRIMARY_DISPLAY && !info.monitors.iter().any(|m| m.id == selected)
                    {
                        let fallback = tabs.alternate_tab(selected, info).unwrap_or(PRIMARY_DISPLAY);
                        if tabs.is_detached(fallback) {
                            tabs.close_detached(sid, fallback, &self.engine);
                        }
                        tabs.select(sid, fallback, &self.engine);
                    }
                }
            }
            let detached: Vec<_> = set
                .primary()
                .and_then(|main| main.ui_state.display_tabs.as_ref())
                .into_iter()
                .flat_map(|tabs| &tabs.detached)
                .filter_map(|display| {
                    let frames = match display.request {
                        Some(request) => request
                            .stream(info)
                            .and_then(|stream| stream.frames.as_ref().ok().cloned()),
                        None => Some(handles.frames.clone()),
                    };
                    (cfg!(windows) || frames.is_some()).then_some((
                        display.id,
                        display.placement,
                        frames,
                    ))
                })
                .collect();
            set.retain_detached_mut(|sess| {
                let Some(id) = sess.detached_display_id else {
                    return false;
                };
                let Some((_, _, frames)) =
                    detached.iter().find(|(display_id, _, _)| id == *display_id)
                else {
                    return false;
                };
                sess.show_tab((id != PRIMARY_DISPLAY).then_some(id), frames.clone());
                true
            });

            if set.primary().is_none() {
                match ActiveSessionWindow::create(
                    target,
                    &self.rt,
                    &self.hub_window,
                    snap,
                    info,
                    self.appearance,
                    None,
                    None,
                    Some(handles.frames.clone()),
                    cascade_idx,
                ) {
                    Ok(sess) => {
                        let new_id = sess.window.id();
                        self.engine.sync_clipboard_for(sid);
                        set.set_primary(sess);
                        self.sync_session_focus_and_hook(sid, new_id, info.view_only, false);
                    }
                    Err(err) => {
                        tracing::error!("创建独立远控渲染窗口失败 (session={sid}): {err:#}");
                        self.engine.send(EngineCommand::DisconnectSession(sid));
                        continue;
                    }
                }
            }

            for (id, placement, frames) in detached {
                let already = self
                    .sessions
                    .get(&sid)
                    .is_some_and(|s| s.find_detached_by_display(id).is_some());
                if already {
                    continue;
                }
                let Some(anchor_win) = self
                    .sessions
                    .get(&sid)
                    .and_then(|s| s.primary())
                    .map(|p| p.window.clone())
                else {
                    break;
                };
                #[cfg(windows)]
                let placement = placement.or_else(|| self.menu_display_placement(target, sid, id));
                match ActiveSessionWindow::create(
                    target,
                    &self.rt,
                    &anchor_win,
                    snap,
                    info,
                    self.appearance,
                    Some(id),
                    placement,
                    frames,
                    0,
                ) {
                    Ok(sess) => {
                        let new_id = sess.window.id();
                        if let Some(s) = self.sessions.get_mut(&sid) {
                            s.push_detached(sess);
                        }
                        self.sync_session_focus_and_hook(sid, new_id, info.view_only, false);
                    }
                    Err(err) => {
                        tracing::error!("无法创建屏幕 {id} 的窗口: {err:#}");
                        if let Some(tabs) = self
                            .sessions
                            .get_mut(&sid)
                            .and_then(|s| s.primary_mut())
                            .and_then(|p| p.ui_state.display_tabs.as_mut())
                        {
                            tabs.placement_failed(sid, id, &self.engine);
                        }
                    }
                }
            }
        }

        if let Some((sid, wid)) = self.focused_session {
            let exists = self
                .sessions
                .get(&sid)
                .and_then(|s| s.find_by_window_id(wid))
                .is_some();
            if !exists {
                self.release_session_focus();
            }
        }
    }

    #[cfg(windows)]
    fn menu_display_placement(
        &self,
        target: &EventLoopWindowTarget<GuiWake>,
        session_id: SessionId,
        id: u32,
    ) -> Option<TabPlacement> {
        let set = self.sessions.get(&session_id)?;
        let main = set.primary()?;
        let requested = main.ui_state.display_tabs.as_ref()?.last_monitor.get(&id);
        let occupied: Vec<_> = set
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

    fn apply_display_tab_action(&mut self, session_id: SessionId, action: DisplayTabAction) {
        let snap = self.engine.snapshot();
        let Some(info) = snap.session(session_id) else {
            return;
        };
        let Some(handles) = self.engine.handles_for(session_id) else {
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
            .sessions
            .get(&session_id)
            .and_then(|s| s.find_detached_by_display(id))
        {
            let win_id = sess.window.id();
            if matches!(action, DisplayTabAction::Close(_)) {
                self.close_session_window(win_id, true);
            } else {
                sess.window.set_minimized(false);
                sess.window.focus_window();
            }
            return;
        }
        let has_other_window = self
            .sessions
            .get(&session_id)
            .is_some_and(|s| s.has_multiple());
        let Some(main) = self
            .sessions
            .get_mut(&session_id)
            .and_then(|s| s.primary_mut())
        else {
            return;
        };
        let Some(tabs) = main.ui_state.display_tabs.as_mut() else {
            return;
        };
        if tabs.is_detached(id) {
            if matches!(action, DisplayTabAction::Close(_)) {
                tabs.close_detached(session_id, id, &self.engine);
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
            tabs.detach(session_id, id, placement, fallback, &self.engine);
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
                tabs.select(session_id, id, &self.engine);
            }
            DisplayTabAction::Detach { .. } => {}
            #[cfg(windows)]
            DisplayTabAction::Drop { .. } => {}
            DisplayTabAction::Close(_) => {
                if id == previous {
                    if let Some(fallback) = tabs.alternate_tab(id, info) {
                        tabs.select(session_id, fallback, &self.engine);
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
            self.engine.send_input(session_id, InputEvent::ReleaseAll);
            main.show_tab(selected, selected.is_none().then(|| handles.frames.clone()));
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

    fn open_file_transfer(
        &mut self,
        target: &EventLoopWindowTarget<GuiWake>,
        session_id: SessionId,
    ) {
        let snap = self.engine.snapshot();
        let Some(info) = snap.session(session_id).cloned() else {
            return;
        };
        let Some(client) = info.file_transfer.filter(|_| !info.view_only) else {
            return;
        };
        if let Some(transfer) = self
            .file_windows
            .get(&session_id)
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
            Ok(window) => {
                self.file_windows.insert(session_id, window);
            }
            Err(error) => {
                lock_unpoisoned(&self.engine.state).toast =
                    Some((format!("无法打开文件传输窗口: {error:#}"), true));
                (self.wake)(GuiWake::StateChanged);
            }
        }
    }

    fn process_web_ipc(&mut self, target: &EventLoopWindowTarget<GuiWake>) {
        for transfer in self.file_windows.values_mut() {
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
                    if (self.hub_focused || platform::allow_unfocused_hub_drag())
                        && platform::is_primary_mouse_down()
                    {
                        let _ = self.hub_window.drag_window();
                    }
                }
                WebIpcCommand::WindowResize { dir } => {
                    if self.hub_window.is_resizable()
                        && !platform::is_window_maximized(&self.hub_window)
                        && (self.hub_focused || platform::allow_unfocused_hub_drag())
                        && platform::is_primary_mouse_down()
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
                    if !self.hub_window.is_resizable() {
                        continue;
                    }
                    let next = !platform::is_window_maximized(&self.hub_window);
                    self.hub_window.set_maximized(next);
                    self.hub_maximized = platform::is_window_maximized(&self.hub_window);
                    platform::apply_window_chrome(
                        &self.hub_window,
                        self.appearance.effective_light(),
                    );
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
                    let prefs = UiPrefs::update(|p| {
                        if let Some(v) = show {
                            p.show_net_overlay = v;
                        }
                        if let Some(st) = style.as_deref() {
                            p.net_overlay_compact_card = st == "card";
                        }
                    });
                    for sess in self.all_windows_mut() {
                        sess.ui_state.hud.show_net_overlay = prefs.show_net_overlay;
                        sess.ui_state.hud.net_overlay_compact_card = prefs.net_overlay_compact_card;
                        sess.window.request_redraw();
                    }
                    let snap = self.engine.snapshot();
                    self.sync_hub_state(&snap, true);
                }
                WebIpcCommand::CopyText { text } => {
                    let _ = crate::clipboard::copy_text_to_local_clipboard(&text);
                }
                WebIpcCommand::FocusSessionWindow { session_id } => {
                    let target_sid = session_id.or_else(|| {
                        self.engine
                            .snapshot()
                            .sessions
                            .first()
                            .map(|s| s.session_id)
                    });
                    if let Some(sid) = target_sid {
                        self.focus_session_window(sid);
                    }
                }
                WebIpcCommand::OpenFileTransfer { session_id } => {
                    let target_sid = session_id.or_else(|| {
                        self.engine
                            .snapshot()
                            .sessions
                            .first()
                            .map(|s| s.session_id)
                    });
                    if let Some(sid) = target_sid {
                        self.open_file_transfer(target, sid);
                    }
                }
                WebIpcCommand::FileTransfer { .. } => {}
                WebIpcCommand::ToggleAllowIncoming { enabled } => {
                    if let Some(tray) = &self.tray_handle {
                        tray.set_allow_incoming(enabled);
                    }
                    platform::on_toggle_allow_incoming(enabled);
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
                    force_takeover,
                } => {
                    self.engine.send(EngineCommand::ConnectPeer {
                        target_name,
                        target_ip,
                        view_only,
                        access_password,
                        force_takeover,
                    });
                }
                WebIpcCommand::DisconnectRemoteController {
                    target_name,
                    target_ip,
                    access_password,
                } => {
                    self.engine.send(EngineCommand::DisconnectRemoteController {
                        target_name,
                        target_ip,
                        access_password,
                    });
                }
                WebIpcCommand::DisconnectLocalIncoming => {
                    self.engine.send(EngineCommand::DisconnectLocalIncoming);
                }
                WebIpcCommand::StartAssistance => {
                    self.engine.send(EngineCommand::StartAssistance);
                }
                WebIpcCommand::StartLanPairing => {
                    self.engine.send(EngineCommand::StartLanPairing);
                }
                WebIpcCommand::StartMobilePairing => {
                    self.engine.send(EngineCommand::StartMobilePairing);
                }
                WebIpcCommand::ApproveMobile => {
                    self.engine.send(EngineCommand::ApproveMobile);
                }
                WebIpcCommand::CancelMobile => {
                    self.engine.send(EngineCommand::CancelMobile);
                }
                WebIpcCommand::RevokeMobile { id } => {
                    self.engine.send(EngineCommand::RevokeMobile { id });
                }
                WebIpcCommand::StartLanExtendedDisplay => {
                    self.engine.send(EngineCommand::StartLanExtendedDisplay);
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
                WebIpcCommand::DisconnectSession { session_id } => {
                    self.drop_one_session(session_id, true);
                }
                WebIpcCommand::DisconnectAllSessions => {
                    self.drop_all_sessions(true);
                }
                WebIpcCommand::CancelPendingConnect => {
                    self.engine.send(EngineCommand::CancelPendingConnect);
                }
                WebIpcCommand::DismissPasswordPrompt => {
                    self.engine.send(EngineCommand::DismissPasswordPrompt);
                }
                WebIpcCommand::DismissHostBusy => {
                    self.engine.send(EngineCommand::DismissHostBusy);
                }
                WebIpcCommand::TrustPeerAndReconnect {
                    target_name,
                    target_ip,
                    view_only,
                } => {
                    self.engine.send(EngineCommand::TrustPeerAndReconnect {
                        target_name,
                        target_ip,
                        view_only,
                    });
                }
                WebIpcCommand::DismissCertChanged => {
                    self.engine.send(EngineCommand::DismissCertChanged);
                }
                WebIpcCommand::DismissToast => {
                    self.engine.send(EngineCommand::DismissToast);
                }
                WebIpcCommand::RenamePeer { virtual_ipv4, alias } => {
                    self.engine.send(EngineCommand::RenamePeer(virtual_ipv4, alias));
                }
                WebIpcCommand::RemoveSavedPeer { virtual_ipv4 } => {
                    self.engine
                        .send(EngineCommand::RemoveSavedPeer(virtual_ipv4));
                }
                WebIpcCommand::RequestDesktopPreview { target_ip } => {
                    if self.hub_visible {
                        self.engine
                            .send(EngineCommand::RequestDesktopPreview { target_ip });
                    }
                }
                WebIpcCommand::SaveConfig { draft, silent } => {
                    self.engine
                        .send(EngineCommand::ApplyConfigDraft { draft, silent });
                }
                WebIpcCommand::InstallService { draft } => {
                    if let Some(draft) = draft {
                        self.engine.send(EngineCommand::ApplyConfigDraft {
                            draft,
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
                WebIpcCommand::InstallVirtualMicDriver => {
                    self.engine.send(EngineCommand::InstallLocalVirtualMic);
                }
                WebIpcCommand::CheckForUpdates { draft } => {
                    if let Some(draft) = draft {
                        self.engine.send(EngineCommand::ApplyConfigDraft {
                            draft,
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
                    if platform::handle_macos_permission_request(&kind) {
                        let snap = self.engine.snapshot();
                        self.sync_hub_state(&snap, false);
                    }
                }
            }
        }
        let snap = self.engine.snapshot();
        self.reconcile_session_lifecycle(target, &snap);
    }

    #[cfg(windows)]
    fn finish_remote_drag(&mut self) {
        if let Some((sid, _)) = self.remote_drag_origin.take() {
            self.engine.send_input(
                sid,
                InputEvent::MouseButton {
                    button: MouseButton::Left,
                    pressed: false,
                },
            );
        }
    }

    #[cfg(windows)]
    fn reconcile_remote_drag_capture(&mut self) {
        if let Some((sid, origin)) = self.remote_drag_origin {
            let captured = self.sessions.get(&sid).is_some_and(|set| {
                set.iter().any(|session| {
                    session.window.id() == origin
                        && remote_drag::has_mouse_capture(&session.window)
                })
            });
            if !captured || !platform::is_primary_mouse_down() {
                self.finish_remote_drag();
            }
        }
    }

    #[cfg(windows)]
    fn route_remote_drag_motion(
        &mut self,
        session_id: SessionId,
        window_id: WindowId,
        position: PhysicalPosition<f64>,
    ) {
        let Some(set) = self.sessions.get(&session_id) else {
            self.finish_remote_drag();
            return;
        };
        let Some(origin) = set.find_by_window_id(window_id) else {
            self.finish_remote_drag();
            return;
        };
        if origin.ui_state.pan_mode || !self.engine.can_send_input_for(session_id) {
            self.finish_remote_drag();
            return;
        }
        let hit = remote_drag::target_window(&origin.window, position);

        if let Some(set_mut) = self.sessions.get_mut(&session_id) {
            for session in set_mut.iter_mut() {
                let pointer = hit
                    .filter(|(hwnd, _)| *hwnd == platform::window_native_hwnd(&session.window))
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
                    self.engine.send_input(session_id, movement);
                }
            }
        }
    }

    fn handle_session_window_event(&mut self, window_id: WindowId, event: WindowEvent) {
        let Some((session_id, _)) = self.find_window(window_id) else {
            return;
        };
        #[cfg(windows)]
        let multiple_viewers = self
            .sessions
            .get(&session_id)
            .is_some_and(|s| s.has_multiple());
        #[cfg(windows)]
        if self.remote_drag_origin == Some((session_id, window_id)) {
            match &event {
                WindowEvent::CursorMoved { position, .. } => {
                    self.route_remote_drag_motion(session_id, window_id, *position);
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
            .sessions
            .get_mut(&session_id)
            .and_then(|s| s.find_by_window_id_mut(window_id))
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
                    self.engine.send_input(session_id, InputEvent::ReleaseAll);
                } else if was_dragging && !dragging {
                    self.sync_focused_session_hook();
                }
                if let Some(action) = action {
                    self.apply_display_tab_action(session_id, action);
                }
                return;
            }
        }

        let mut request_close_session = false;
        let mut request_disconnect_this = false;
        let mut request_lock_and_disconnect_this = false;
        let mut tab_action = None;
        let mut need_sync_hook = false;
        let mut need_reinstall_hook = false;
        let mut need_promote_hook = false;

        let handles_opt = self.engine.handles_for(session_id);

        if let Some(sess) = self
            .sessions
            .get_mut(&session_id)
            .and_then(|s| s.find_by_window_id_mut(window_id))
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
                        if self.focused_session != Some((session_id, window_id)) {
                            if let Some((prev_sid, _)) = self.focused_session {
                                self.engine.send_input(prev_sid, InputEvent::ReleaseAll);
                            }
                            self.engine.send_input(session_id, InputEvent::ReleaseAll);
                        }
                        self.focused_session = Some((session_id, window_id));
                        self.engine.set_focused_session(Some(session_id));
                        need_sync_hook = true;
                        need_promote_hook = true;
                        if handles_opt.is_some() {
                            let view_only = !self.engine.can_send_input_for(session_id);
                            self.engine.sync_clipboard_for(session_id);
                            if let Some(hook) = &self.kbd_hook {
                                hook.set_target_hwnd(platform::window_native_hwnd(&sess.window));
                                hook.set_can_pan(renderer::can_pan_viewport(
                                    remote_viewport_size(&sess.window),
                                    desktop_size,
                                    sess.ui_state.scale_mode,
                                ));
                                hook.set_active(
                                    sess.can_send_input()
                                        && sess.ui_state.captures_system_hotkeys(view_only),
                                );
                            }
                        }
                    } else {
                        sess.ui_state.middle_dragging = false;
                        sess.ui_state.hud.dragging = false;
                        if self.focused_session == Some((session_id, window_id)) {
                            self.focused_session = None;
                            self.engine.set_focused_session(None);
                            if let Some(hook) = &self.kbd_hook {
                                hook.set_active(false);
                                hook.set_target_hwnd(0);
                            }
                            self.engine.send_input(session_id, InputEvent::ReleaseAll);
                        }
                    }
                }
                WindowEvent::Resized(size) => {
                    sess.renderer
                        .set_top_inset_px(session_top_inset_px(&sess.window, true));
                    sess.renderer.resize(size);
                    let now_max = platform::is_window_maximized(&sess.window);
                    if now_max != sess.ui_state.window_maximized {
                        sess.ui_state.window_maximized = now_max;
                        platform::apply_window_chrome(
                            &sess.window,
                            sess.ui_state.effective_light(),
                        );
                    }
                    if handles_opt.is_some() {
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
                    let Some(info) = snap.session(session_id) else {
                        self.drop_one_session(session_id, false);
                        return;
                    };
                    let Some(handles) = &handles_opt else {
                        self.drop_one_session(session_id, false);
                        return;
                    };
                    if let Some(tabs) = sess.ui_state.display_tabs.as_ref() {
                        let selected = tabs.selected;
                        let id = selected.map(|request| request.id);
                        let frames = match selected {
                            None => Some(handles.frames.clone()),
                            Some(request) => request
                                .stream(info)
                                .and_then(|stream| stream.frames.as_ref().ok().cloned()),
                        };
                        let was_ready = sess.can_send_input();
                        sess.show_tab(id, frames);
                        if was_ready && !sess.can_send_input() {
                            self.engine.send_input(session_id, InputEvent::ReleaseAll);
                        }
                    }
                    sess.renderer
                        .set_top_inset_px(session_top_inset_px(&sess.window, true));
                    sess.upload_pending_video(&handles.frames);
                    let desktop_size = sess.desktop_size();
                    let mut display_info;
                    let info = if sess.ui_state.remote_monitor_id.is_some()
                        || sess.detached_display_id.is_some()
                    {
                        display_info = info.clone();
                        if let Some(frames) = &sess.frames {
                            let fb = lock_unpoisoned(frames);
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
                    if let Some(vdd_action) = presenter::evaluate_auto_vdd_action(
                        &mut sess.ui_state,
                        sess.detached_display_id.is_some(),
                        info,
                        local_monitor_px,
                    ) {
                        self.engine.send(EngineCommand::VirtualDisplayCommand {
                            session_id,
                            action: vdd_action,
                        });
                    }

                    let prev_scale_mode = sess.ui_state.scale_mode;
                    let prev_capture_hotkeys = sess.ui_state.capture_hotkeys;
                    sess.ui_state.window_maximized = platform::is_window_maximized(&sess.window);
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
                                if sess.ui_state.focused && platform::is_primary_mouse_down() {
                                    let _ = sess.window.drag_window();
                                    platform::post_drag_or_resize_cleanup(
                                        &sess.window,
                                        &sess.egui_ctx,
                                        &mut sess.egui_state,
                                    );
                                }
                            }
                            WindowCmd::Resize(dir) => {
                                if sess.ui_state.focused && platform::is_primary_mouse_down() {
                                    let _ = sess.window.drag_resize_window(dir);
                                    platform::post_drag_or_resize_cleanup(
                                        &sess.window,
                                        &sess.egui_ctx,
                                        &mut sess.egui_state,
                                    );
                                }
                            }
                            WindowCmd::Minimize => sess.window.set_minimized(true),
                            WindowCmd::ToggleMaximize => {
                                let next = !platform::is_window_maximized(&sess.window);
                                sess.window.set_maximized(next);
                                sess.ui_state.window_maximized =
                                    platform::is_window_maximized(&sess.window);
                                platform::apply_window_chrome(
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
                    let actions: Vec<SessionAction> = sess.ui_state.drain_actions().collect();
                    for act in actions {
                        match act {
                            SessionAction::ToggleFullscreen => {
                                sess.toggle_fullscreen();
                                fullscreen_changed = true;
                                need_promote_hook = true;
                                self.engine.send_input(session_id, InputEvent::ReleaseAll);
                            }
                            SessionAction::Disconnect => {
                                request_disconnect_this = true;
                            }
                            SessionAction::LockAndDisconnect => {
                                request_lock_and_disconnect_this = true;
                            }
                            SessionAction::OpenFileTransfer => {
                                (self.wake)(GuiWake::OpenFileTransfer(session_id));
                            }
                        }
                    }

                    if !request_close_session
                        && !request_disconnect_this
                        && !request_lock_and_disconnect_this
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
                    if handles_opt.is_none() {
                        break 'kbd;
                    }
                    let view_only = !self.engine.can_send_input_for(session_id);
                    let os_foreground =
                        platform::is_window_foreground(&sess.window) || sess.window.has_focus();
                    if !sess.ui_state.focused && os_foreground {
                        sess.ui_state.focused = true;
                        need_sync_hook = true;
                    }
                    if !sess.ui_state.focused {
                        break 'kbd;
                    }
                    let pressed = event.state == ElementState::Pressed;
                    let mapped_key = crate::keyboard::physical_key_to_logical(event.physical_key);
                    if cfg!(windows)
                        && pressed
                        && sess.can_send_input()
                        && sess.ui_state.captures_system_hotkeys(view_only)
                        && platform::is_window_foreground(&sess.window)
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
                            || (self.focused_session == Some((session_id, window_id))
                                && t.callback_count == self.last_seen_hook_callbacks)
                        {
                            need_reinstall_hook = true;
                        } else {
                            self.last_seen_hook_callbacks = t.callback_count;
                        }
                    }
                    let ctrl_alt = sess.modifiers.control_key() && sess.modifiers.alt_key();

                    if ctrl_alt && event.physical_key == PhysicalKey::Code(KeyCode::Pause) {
                        if pressed && !event.repeat {
                            sess.ui_state.capture_hotkeys = !sess.ui_state.capture_hotkeys;
                            self.engine.send_input(session_id, InputEvent::ReleaseAll);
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
                            self.engine.send_input(session_id, InputEvent::ReleaseAll);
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
                                ScaleMode::Stretch | ScaleMode::CustomPercent(_) => ScaleMode::Fit,
                            };
                            let vp = remote_viewport_size(&sess.window);
                            if !renderer::can_pan_viewport(vp, desktop_size, sess.ui_state.scale_mode)
                            {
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
                            self.engine.send_input(session_id, InputEvent::ReleaseAll);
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
                    if sess.can_send_input() && !view_only {
                        if let Some(key) = mapped_key {
                            self.engine
                                .send_input(session_id, InputEvent::Key { key, pressed });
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

                    if handles_opt.is_none() {
                        return;
                    }
                    if sess.ui_state.hud.is_dragging() {
                        return;
                    }

                    if sess.ui_state.middle_dragging && sess.ui_state.scale_mode.supports_pan() {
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

                    if sess.ui_state.has_custom_cursor {
                        sess.window.request_redraw();
                    }

                    if sess.ui_state.focused
                        && sess.can_send_input()
                        && self.engine.can_send_input_for(session_id)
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
                            self.engine.send_input(session_id, sess.move_event(x, y));
                        }
                    }
                }
                WindowEvent::MouseInput { state, button, .. } => 'mouse: {
                    #[cfg(windows)]
                    if state == ElementState::Released
                        && button == winit::event::MouseButton::Left
                        && self.remote_drag_origin.is_some()
                    {
                        self.finish_remote_drag();
                        return;
                    }
                    if handles_opt.is_none() {
                        break 'mouse;
                    }
                    let pressed = state == ElementState::Pressed;
                    if pressed
                        && (platform::is_window_foreground(&sess.window)
                            || sess.window.has_focus())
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
                        || !self.engine.can_send_input_for(session_id)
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
                        self.engine.send_input(session_id, sess.move_event(x, y));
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
                    self.engine.send_input(
                        session_id,
                        InputEvent::MouseButton {
                            button: btn,
                            pressed,
                        },
                    );
                    #[cfg(windows)]
                    if pressed
                        && btn == MouseButton::Left
                        && multiple_viewers
                        && remote_drag::has_mouse_capture(&sess.window)
                    {
                        self.remote_drag_origin = Some((session_id, window_id));
                    }
                }
                WindowEvent::MouseWheel { delta, .. } => {
                    if !self.engine.can_send_input_for(session_id)
                        || !sess.ui_state.focused
                        || !sess.can_send_input()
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
                            self.engine.send_input(session_id, sess.move_event(x, y));
                            let (dx, dy) = match delta {
                                MouseScrollDelta::LineDelta(x, y) => {
                                    (x as f64 * 120.0, y as f64 * 120.0)
                                }
                                MouseScrollDelta::PixelDelta(p) => (p.x * 3.0, p.y * 3.0),
                            };
                            self.engine.send_input(
                                session_id,
                                InputEvent::MouseWheel {
                                    dx: -dx.round() as i32,
                                    dy: dy.round() as i32,
                                },
                            );
                        }
                    }
                }
                _ => {}
            }
        }

        let closing_any =
            request_close_session || request_disconnect_this || request_lock_and_disconnect_this;
        if !closing_any && (need_sync_hook || need_reinstall_hook || need_promote_hook) {
            if need_reinstall_hook {
                tracing::warn!("检测到 Windows 低级键盘钩子未响应或被系统卸载，正在自动重建");
                self.ensure_kbd_hook_started(true);
            }
            if self.engine.handles_for(session_id).is_some() {
                let view_only = !self.engine.can_send_input_for(session_id);
                self.sync_session_focus_and_hook(session_id, window_id, view_only, false);
                if need_promote_hook && !need_reinstall_hook {
                    if let Some(hook) = &self.kbd_hook {
                        hook.promote_to_front();
                    }
                }
            }
        }

        if request_lock_and_disconnect_this {
            self.engine
                .send(EngineCommand::LockAndDisconnectRemote(session_id));
            self.drop_one_session(session_id, false);
        } else if request_disconnect_this {
            self.drop_one_session(session_id, true);
        } else if request_close_session {
            self.close_session_window(window_id, false);
        } else if let Some(action) = tab_action {
            self.apply_display_tab_action(session_id, action);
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

    platform::init_gui_env();

    let mut el_builder = EventLoopBuilder::<GuiWake>::with_user_event();
    platform::configure_event_loop_builder(&mut el_builder);
    let event_loop = el_builder.build()?;
    platform::configure_event_loop_post_build(&event_loop);

    // 主工作台采用固定尺寸（类似 UU 远程），保证桌面壁纸预览区与卡片始终保持最佳比例；远控会话窗口仍自由缩放/全屏
    let initial_logical = LogicalSize::new(1000.0, 740.0);
    let mut wb = configure_frameless_window(
        WindowBuilder::new()
            .with_title(APP_TITLE)
            .with_inner_size(initial_logical)
            .with_resizable(false)
            .with_enabled_buttons(WindowButtons::MINIMIZE | WindowButtons::CLOSE),
    );
    if start_minimized && platform::start_minimized_hides_initial_window() {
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

    // Windows 低级键盘钩子回调：按当前聚焦的远控会话精准转发按键（KeyUp/KeyDown 走无界可靠通道永不丢键）。
    let hook_send_input = engine.focused_input_callback();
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

    let hub_maximized = platform::is_window_maximized(&hub_window);
    let mut initial_payload = ipc::build_hub_payload(
        &initial_snap,
        appearance.theme_mode,
        effective_light,
        appearance.accent,
        hub_maximized,
        tray_handle.is_some(),
    );
    let init_prefs = UiPrefs::cached();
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
        file_windows: HashMap::new(),
        wake: wake_fn.clone(),
        sessions: HashMap::new(),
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

        let base_poll_ms =
            platform::hub_poll_interval_ms(app.hub_visible, app.has_any_session_windows());
        let idle_deadline = Instant::now() + Duration::from_millis(base_poll_ms);
        let wait_until = app
            .all_windows()
            .filter_map(|s| s.next_repaint)
            .min()
            .map(|t| t.min(idle_deadline))
            .unwrap_or(idle_deadline);
        target.set_control_flow(ControlFlow::WaitUntil(wait_until));

        match event {
            Event::UserEvent(GuiWake::WebIpc) => {
                app.process_web_ipc(target);
            }
            Event::UserEvent(GuiWake::DesktopPreview) => {
                let updates = app.engine.previews.drain();
                app.webview_hub.push_desktop_previews(&updates);
            }
            Event::UserEvent(GuiWake::FileTransferUpdated) => {
                for transfer in app.file_windows.values_mut() {
                    transfer.push_updates();
                }
            }
            Event::UserEvent(GuiWake::OpenFileTransfer(session_id)) => {
                app.open_file_transfer(target, session_id);
            }
            Event::UserEvent(GuiWake::FocusSessionWindow(session_id)) => {
                app.focus_session_window(session_id);
            }
            #[cfg(windows)]
            Event::UserEvent(GuiWake::SyncHubDpi) => {
                app.webview_hub.sync_window_metrics(&app.hub_window);
                for transfer in app.file_windows.values() {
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
                    for sess in app.all_windows() {
                        sess.window.request_redraw();
                    }
                }
            }
            Event::UserEvent(GuiWake::VideoFrame {
                session_id,
                display_id,
            }) => {
                if let Some(set) = app.sessions.get(&session_id) {
                    for sess in set.iter() {
                        if sess.ui_state.remote_monitor_id == display_id
                            || (display_id.is_none() && sess.detached_display_id.is_none())
                        {
                            sess.window.request_redraw();
                        }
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
                let focused_sid = if let Some((sid, sess)) = app.focused_window() {
                    sess.toggle_fullscreen();
                    Some(sid)
                } else {
                    None
                };
                if let Some(sid) = focused_sid {
                    app.engine.send_input(sid, InputEvent::ReleaseAll);
                }
                app.sync_focused_session_hook();
                if let Some(hook) = &app.kbd_hook {
                    hook.promote_to_front();
                }
            }
            Event::UserEvent(GuiWake::CycleScaleMode) => {
                if let Some((_, sess)) = app.focused_window() {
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
                let focused_sid = if let Some((sid, sess)) = app.focused_window() {
                    sess.ui_state.capture_hotkeys = !sess.ui_state.capture_hotkeys;
                    turned_on = sess.ui_state.capture_hotkeys;
                    sess.window.request_redraw();
                    Some(sid)
                } else {
                    None
                };
                if let Some(sid) = focused_sid {
                    app.engine.send_input(sid, InputEvent::ReleaseAll);
                }
                app.sync_focused_session_hook();
                if turned_on {
                    if let Some(hook) = &app.kbd_hook {
                        hook.promote_to_front();
                    }
                }
            }
            Event::UserEvent(GuiWake::TogglePanMode) => {
                let focused_sid = if let Some((sid, sess)) = app.focused_window() {
                    if renderer::can_pan_viewport(
                        remote_viewport_size(&sess.window),
                        sess.desktop_size(),
                        sess.ui_state.scale_mode,
                    ) {
                        sess.ui_state.pan_mode = !sess.ui_state.pan_mode;
                        sess.window.request_redraw();
                        Some(sid)
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(sid) = focused_sid {
                    app.engine.send_input(sid, InputEvent::ReleaseAll);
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
                            if platform::on_hub_focused(f, app.hub_visible, &app.webview_hub) {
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
                            let now_max = platform::is_window_maximized(&app.hub_window);
                            if now_max != app.hub_maximized {
                                app.hub_maximized = now_max;
                                platform::apply_window_chrome(
                                    &app.hub_window,
                                    app.appearance.effective_light(),
                                );
                                let snap = app.engine.snapshot();
                                app.sync_hub_state(&snap, false);
                            }
                        }
                        WindowEvent::Moved(_) => {
                            if platform::should_sync_scale_hint_on_move() {
                                app.webview_hub
                                    .sync_scale_hint(app.hub_window.scale_factor());
                            }
                        }
                        WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                            app.webview_hub.sync_scale_hint(scale_factor);
                            platform::on_hub_scale_factor_changed(
                                &app.webview_hub,
                                &app.hub_window,
                                &*wake_fn,
                            );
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
                    .file_windows
                    .values()
                    .find(|transfer| transfer.window.id() == window_id)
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
                        WindowEvent::Moved(_) => {
                            if platform::should_sync_scale_hint_on_move() {
                                transfer
                                    .webview
                                    .sync_scale_hint(transfer.window.scale_factor());
                            }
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
                    for sess in app.all_windows_mut() {
                        if sess.tab_drag.active() && !remote_drag::has_mouse_capture(&sess.window) {
                            if platform::is_primary_mouse_down() {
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
                platform::pump_events();

                for sess in app.all_windows_mut() {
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
