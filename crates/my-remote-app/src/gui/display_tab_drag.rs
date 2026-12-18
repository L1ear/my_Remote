use super::display_tabs::{DisplayTabAction, TabPlacement};
use egui::{Id, LayerId, Pos2, Rect};
use windows::core::{w, HSTRING};
use windows::Win32::{
    Foundation::{HWND, POINT},
    Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST},
    UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GetPhysicalCursorPos, SetWindowPos, HWND_TOPMOST,
        SWP_NOACTIVATE, SWP_SHOWWINDOW, WINDOW_STYLE, WS_BORDER, WS_DISABLED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
    },
};
use winit::{
    dpi::{PhysicalPosition, PhysicalSize},
    event::{ElementState, MouseButton, WindowEvent},
    keyboard::{KeyCode, PhysicalKey},
    window::Window,
};

const TARGETS: &str = "native_display_tab_targets";

#[derive(Clone, Copy)]
pub(super) struct HitTarget {
    pub id: u32,
    pub layer: LayerId,
    pub tab: Rect,
    pub strip: Rect,
}

pub(super) fn reset_targets(ctx: &egui::Context) {
    ctx.data_mut(|data| data.insert_temp(Id::new(TARGETS), Vec::<HitTarget>::new()));
}

pub(super) fn register_target(ctx: &egui::Context, target: HitTarget) -> bool {
    ctx.data_mut(|data| {
        let Some(mut targets) = data.get_temp::<Vec<HitTarget>>(Id::new(TARGETS)) else {
            return false;
        };
        targets.push(target);
        data.insert_temp(Id::new(TARGETS), targets);
        true
    })
}

pub(super) fn target_at(ctx: &egui::Context, point: Pos2) -> Option<HitTarget> {
    let top_layer = ctx.layer_id_at(point);
    ctx.data(|data| data.get_temp::<Vec<HitTarget>>(Id::new(TARGETS)))?
        .into_iter()
        .find(|target| {
            // The windowed chrome paints its rect without sizing the egui area to it.
            target.tab.contains(point)
                && top_layer
                    .is_none_or(|layer| layer == target.layer || layer.order < target.layer.order)
        })
}

fn cursor_position() -> Option<PhysicalPosition<i32>> {
    let mut point = POINT::default();
    unsafe { GetPhysicalCursorPos(&mut point).ok()? };
    Some(PhysicalPosition::new(point.x, point.y))
}

fn client_point(window: &Window, cursor: PhysicalPosition<i32>, scale: f32) -> Option<Pos2> {
    let origin = window.inner_position().ok()?;
    Some(egui::pos2(
        cursor.x.saturating_sub(origin.x) as f32 / scale,
        cursor.y.saturating_sub(origin.y) as f32 / scale,
    ))
}

pub(super) fn work_area(
    point: PhysicalPosition<i32>,
) -> Option<(PhysicalPosition<i32>, PhysicalSize<u32>)> {
    let point = POINT {
        x: point.x,
        y: point.y,
    };
    let monitor = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return None;
    }
    let area = info.rcWork;
    Some((
        PhysicalPosition::new(area.left, area.top),
        PhysicalSize::new(
            (area.right - area.left) as u32,
            (area.bottom - area.top) as u32,
        ),
    ))
}

/// A native, non-activating label can follow the pointer outside the source HWND.
struct Preview(HWND);

impl Preview {
    fn new(id: u32) -> Option<Self> {
        // SS_CENTER | SS_CENTERIMAGE on the system STATIC control.
        let style = WS_POPUP | WS_BORDER | WS_DISABLED | WINDOW_STYLE(0x0201);
        let title = HSTRING::from(format!("屏幕 {id}"));
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
                w!("STATIC"),
                &title,
                style,
                0,
                0,
                0,
                0,
                None,
                None,
                None,
                None,
            )
        }
        .ok()?;
        Some(Self(hwnd))
    }

    fn move_to(&self, placement: TabPlacement, scale: f64) {
        let Some(origin) = placement.origin_at_scale(scale) else {
            return;
        };
        unsafe {
            let _ = SetWindowPos(
                self.0,
                Some(HWND_TOPMOST),
                origin.x,
                origin.y,
                (146.0 * scale).round() as i32,
                (34.0 * scale).round() as i32,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

struct Gesture {
    target: HitTarget,
    start: Pos2,
    dragged: bool,
    cancelled: bool,
    preview: Option<Preview>,
}

impl Gesture {
    fn new(target: HitTarget, start: Pos2) -> Self {
        Self {
            target,
            start,
            dragged: false,
            cancelled: false,
            preview: None,
        }
    }

    fn moves_tab(&mut self, point: Pos2) -> bool {
        self.dragged |= point.distance_sq(self.start) >= 36.0;
        self.dragged && !self.target.strip.expand(10.0).contains(point) && !self.cancelled
    }

    fn placement(&self, cursor: PhysicalPosition<i32>) -> TabPlacement {
        let offset = self.start - self.target.tab.min;
        TabPlacement {
            point: cursor,
            grab_offset: Some(PhysicalPosition::new(
                offset.x.round() as i32,
                offset.y.round() as i32,
            )),
            stagger: false,
        }
    }

    fn finish(&mut self, cursor: PhysicalPosition<i32>, point: Pos2) -> Option<DisplayTabAction> {
        if self.moves_tab(point) {
            Some(DisplayTabAction::Drop {
                id: self.target.id,
                placement: self.placement(cursor),
            })
        } else if !self.dragged && !self.cancelled && self.target.tab.contains(point) {
            Some(DisplayTabAction::Select(self.target.id))
        } else {
            None
        }
    }
}

#[derive(Default)]
pub(super) struct TabDrag(Option<Gesture>);

impl TabDrag {
    pub fn active(&self) -> bool {
        self.0.is_some()
    }

    pub fn cancel(&mut self) {
        if let Some(gesture) = &mut self.0 {
            gesture.cancelled = true;
            gesture.preview = None;
        }
    }

    pub fn clear(&mut self) {
        self.0 = None;
    }

    /// Returns whether the event belongs to the local tab gesture and its optional action.
    pub fn handle(
        &mut self,
        window: &Window,
        ctx: &egui::Context,
        pointer_px: Option<(f64, f64)>,
        event: &WindowEvent,
    ) -> (bool, Option<DisplayTabAction>) {
        let scale = ctx.pixels_per_point();
        match event {
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => {
                self.clear();
                if ctx.memory(|memory| memory.any_popup_open()) {
                    return (false, None);
                }
                let point = pointer_px
                    .map(|(x, y)| egui::pos2(x as f32 / scale, y as f32 / scale))
                    .or_else(|| {
                        cursor_position().and_then(|cursor| client_point(window, cursor, scale))
                    });
                if let Some(point) = point {
                    if let Some(target) = target_at(ctx, point) {
                        self.0 = Some(Gesture::new(target, point));
                        return (true, None);
                    }
                }
            }
            WindowEvent::CursorMoved { position, .. } if self.active() => {
                let gesture = self.0.as_mut().unwrap();
                if let Ok(origin) = window.inner_position() {
                    let cursor = PhysicalPosition::new(
                        origin.x.saturating_add(position.x.round() as i32),
                        origin.y.saturating_add(position.y.round() as i32),
                    );
                    let point = egui::pos2(position.x as f32 / scale, position.y as f32 / scale);
                    if gesture.moves_tab(point) {
                        let placement = gesture.placement(cursor);
                        if gesture.preview.is_none() {
                            gesture.preview = Preview::new(gesture.target.id);
                        }
                        if let Some(preview) = &gesture.preview {
                            let scale = window
                                .available_monitors()
                                .find(|monitor| super::monitor_contains(monitor, cursor))
                                .map_or(window.scale_factor(), |monitor| monitor.scale_factor());
                            preview.move_to(placement, scale);
                        }
                    } else {
                        gesture.preview = None;
                    }
                }
                return (true, None);
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } if self.active() => {
                let mut gesture = self.0.take().unwrap();
                let action = cursor_position().and_then(|cursor| {
                    gesture.finish(cursor, client_point(window, cursor, scale)?)
                });
                return (true, action);
            }
            WindowEvent::KeyboardInput { event, .. }
                if self.active() && event.physical_key == PhysicalKey::Code(KeyCode::Escape) =>
            {
                self.cancel();
                return (true, None);
            }
            WindowEvent::Focused(false) | WindowEvent::CloseRequested => self.clear(),
            _ => {}
        }
        (false, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2, Order};

    fn gesture() -> Gesture {
        Gesture::new(
            HitTarget {
                id: 2,
                layer: LayerId::new(Order::Foreground, Id::new("tabs")),
                tab: Rect::from_min_size(pos2(144.0, 0.0), vec2(120.0, 32.0)),
                strip: Rect::from_min_size(Pos2::ZERO, vec2(288.0, 32.0)),
            },
            pos2(164.0, 8.0),
        )
    }

    #[test]
    fn a_fast_cross_window_release_keeps_its_desktop_point_and_target_dpi() {
        let mut drag = gesture();
        let cursor = PhysicalPosition::new(-1800, 100);
        let Some(DisplayTabAction::Drop { id, placement }) =
            drag.finish(cursor, pos2(-1300.0, 80.0))
        else {
            panic!("a release outside the source HWND must carry a desktop drop");
        };
        assert_eq!(id, 2);
        assert_eq!(placement.point, cursor);
        assert_eq!(
            placement.origin_at_scale(1.5),
            Some(PhysicalPosition::new(-1830, 88))
        );
        assert_eq!(
            super::super::clamp_window_origin(
                PhysicalPosition::new(-1830, 88),
                PhysicalPosition::new(-1920, 92),
                PhysicalSize::new(1920, 988),
                PhysicalSize::new(1200, 760),
            ),
            PhysicalPosition::new(-1830, 92),
        );
    }

    #[test]
    fn a_click_selects_and_return_or_cancel_does_not_detach() {
        let point = pos2(164.0, 8.0);
        let cursor = PhysicalPosition::new(164, 8);
        assert_eq!(
            gesture().finish(cursor, point),
            Some(DisplayTabAction::Select(2))
        );
        let mut drag = gesture();
        assert!(drag.moves_tab(pos2(400.0, 160.0)));
        assert_eq!(drag.finish(cursor, point), None);
        let mut drag = gesture();
        drag.cancelled = true;
        assert_eq!(drag.finish(cursor, pos2(400.0, 160.0)), None);
    }
}
