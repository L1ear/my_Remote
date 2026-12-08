use super::icons::{self, Icon};
use super::state::UiLocalState;
use super::theme::*;
use crate::engine::{ConnectedSessionInfo, EngineCommand, EngineHandle, RemoteDisplayStream};
use egui::{pos2, vec2, Align2, Color32, CursorIcon, Id, Rect, Rounding, Sense, Stroke, Ui};
use winit::dpi::PhysicalPosition;

pub(super) const PRIMARY_DISPLAY: u32 = 1;
const TAB_WIDTH: f32 = 90.0;
const SEG_PAD: f32 = 2.0;
pub(super) const TAB_HEIGHT: f32 = 26.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DisplayTabAction {
    Select(u32),
    Detach {
        id: u32,
        drop: Option<PhysicalPosition<i32>>,
    },
    Close(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DisplayRequest {
    pub id: u32,
    serial: u64,
}

impl DisplayRequest {
    pub(super) fn stream(self, info: &ConnectedSessionInfo) -> Option<&RemoteDisplayStream> {
        info.display_streams
            .get(&self.id)
            .filter(|stream| stream.request_id == self.serial)
    }
}

pub(super) struct DetachedDisplay {
    pub id: u32,
    pub request: Option<DisplayRequest>,
    pub drop: Option<PhysicalPosition<i32>>,
}

#[derive(Default)]
pub(super) struct DisplayTabs {
    pub selected: Option<DisplayRequest>,
    pub detached: Vec<DetachedDisplay>,
    closed: Vec<u32>,
    serial: u64,
}

impl DisplayTabs {
    pub(super) fn visible(&self, info: &ConnectedSessionInfo) -> bool {
        !info.assisted && !info.monitors.is_empty()
    }

    pub(super) fn selected_id(&self) -> u32 {
        self.selected.map_or(PRIMARY_DISPLAY, |request| request.id)
    }

    pub(super) fn select(&mut self, id: u32, engine: &EngineHandle) {
        self.closed.retain(|closed| *closed != id);
        if let Some(old) = self.selected.take() {
            if old.id != id {
                close_stream(old.id, engine);
            }
        }
        self.selected = (id != PRIMARY_DISPLAY).then(|| self.open_stream(id, engine));
    }

    pub(super) fn detach(
        &mut self,
        id: u32,
        drop: Option<PhysicalPosition<i32>>,
        engine: &EngineHandle,
    ) {
        let request = (id != PRIMARY_DISPLAY).then(|| self.open_stream(id, engine));
        self.detached.push(DetachedDisplay { id, request, drop });
    }

    pub(super) fn close_detached(&mut self, id: u32, engine: &EngineHandle) {
        self.detached.retain(|request| request.id != id);
        if id != PRIMARY_DISPLAY {
            close_stream(id, engine);
        }
    }

    pub(super) fn hide(&mut self, id: u32) {
        if !self.closed.contains(&id) {
            self.closed.push(id);
        }
    }

    pub(super) fn promote(&mut self, id: u32, engine: &EngineHandle) {
        if let Some(selected) = self.selected.take() {
            close_stream(selected.id, engine);
        }
        let index = self
            .detached
            .iter()
            .position(|display| display.id == id)
            .expect("the replacement window has a detached display");
        self.selected = self.detached.remove(index).request;
    }

    pub(super) fn alternate_tab(&self, id: u32, info: &ConnectedSessionInfo) -> Option<u32> {
        self.displays(info)
            .map(|(id, _)| id)
            .find(|other| *other != id && !self.closed.contains(other) && !self.is_detached(*other))
    }

    pub(super) fn is_detached(&self, id: u32) -> bool {
        self.detached.iter().any(|request| request.id == id)
    }

    fn open_stream(&mut self, id: u32, engine: &EngineHandle) -> DisplayRequest {
        self.serial += 1;
        engine.send(EngineCommand::SetRemoteDisplayOpen {
            display_id: id,
            request_id: Some(self.serial),
        });
        DisplayRequest {
            id,
            serial: self.serial,
        }
    }

    fn displays<'a>(
        &self,
        info: &'a ConnectedSessionInfo,
    ) -> impl Iterator<Item = (u32, (u32, u32))> + 'a {
        std::iter::once((PRIMARY_DISPLAY, info.desktop_size))
            .chain(info.monitors.iter().map(|m| (m.id, (m.width, m.height))))
    }

    pub(super) fn strip_width(&self, info: &ConnectedSessionInfo, width: f32) -> f32 {
        let (shown, hidden) = self
            .displays(info)
            .fold((0, false), |(shown, hidden), (id, _)| {
                if self.closed.contains(&id) {
                    (shown, true)
                } else {
                    (shown + 1, hidden)
                }
            });
        let count = shown + usize::from(hidden);
        let inner_avail = (width - SEG_PAD * 2.0).max(0.0);
        let slots = (inner_avail / TAB_WIDTH).floor() as usize;
        if slots == 0 {
            return 0.0;
        }
        count.min(slots) as f32 * TAB_WIDTH + SEG_PAD * 2.0
    }

    pub(super) fn render_styled(
        &self,
        ui: &mut Ui,
        rect: Rect,
        info: &ConnectedSessionInfo,
        action: &mut Option<DisplayTabAction>,
        dark_glass: bool,
    ) {
        let inner_w = (rect.width() - SEG_PAD * 2.0).max(0.0);
        let slots = (inner_w / TAB_WIDTH).floor() as usize;
        if slots == 0 {
            return;
        }
        let selected = self.selected_id();
        let (mut displays, hidden): (Vec<_>, Vec<_>) = self
            .displays(info)
            .partition(|(id, _)| !self.closed.contains(id));
        let overflow = slots < displays.len() || !hidden.is_empty();
        let visible = slots
            .saturating_sub(usize::from(overflow))
            .min(displays.len());
        if let Some(index) = displays.iter().position(|(id, _)| *id == selected) {
            if visible > 0 && index >= visible {
                displays.swap(visible - 1, index);
            }
        }

        // Apple 分段控件外槽（深色态为内凹暗槽，浅色态为柔和浅灰槽）
        let track_fill = if dark_glass {
            Color32::from_black_alpha(84)
        } else if is_light() {
            Color32::from_rgb(228, 228, 234)
        } else {
            Color32::from_rgb(24, 24, 26)
        };
        let track_stroke = if dark_glass {
            Stroke::new(0.8_f32, Color32::from_white_alpha(18))
        } else if is_light() {
            Stroke::NONE
        } else {
            Stroke::new(0.8_f32, Color32::from_white_alpha(14))
        };
        ui.painter()
            .rect(rect, Rounding::same(8.0), track_fill, track_stroke);

        let inner_h = (rect.height() - SEG_PAD * 2.0).max(16.0);
        for (index, &(id, size)) in displays.iter().take(visible).enumerate() {
            let tab = Rect::from_min_size(
                rect.min + vec2(SEG_PAD + index as f32 * TAB_WIDTH, SEG_PAD),
                vec2(TAB_WIDTH - 1.5, inner_h),
            );
            let label = format!("屏幕 {id}");
            let detached = self.is_detached(id);
            let can_detach =
                !detached && (id != selected || self.alternate_tab(id, info).is_some());
            let can_close = displays.len() > 1;
            let close = Rect::from_center_size(
                pos2(tab.right() - 10.0, tab.center().y),
                vec2(17.0, inner_h),
            );
            let response = ui.interact(
                if can_close {
                    tab.with_max_x(close.left())
                } else {
                    tab
                },
                ui.make_persistent_id(("display_tab", id)),
                if can_detach {
                    Sense::click_and_drag()
                } else {
                    Sense::click()
                },
            );
            let is_selected = id == selected;
            response.widget_info(|| {
                egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, is_selected, &label)
            });

            if is_selected {
                let (sel_bg, sel_stroke) = if dark_glass {
                    (
                        Color32::from_white_alpha(44),
                        Stroke::new(0.8_f32, Color32::from_white_alpha(32)),
                    )
                } else if is_light() {
                    (
                        Color32::WHITE,
                        Stroke::new(0.6_f32, Color32::from_black_alpha(18)),
                    )
                } else {
                    (
                        Color32::from_rgb(64, 64, 68),
                        Stroke::new(0.6_f32, Color32::from_white_alpha(22)),
                    )
                };
                ui.painter()
                    .rect(tab, Rounding::same(6.0), sel_bg, sel_stroke);
            } else if response.hovered() || response.has_focus() {
                let hov = if dark_glass {
                    Color32::from_white_alpha(18)
                } else {
                    hl(14)
                };
                ui.painter().rect_filled(tab, Rounding::same(6.0), hov);
            }

            let color = if dark_glass {
                if is_selected {
                    Color32::WHITE
                } else {
                    hud_text_2()
                }
            } else if is_selected {
                TEXT()
            } else {
                TEXT_2()
            };
            let icon_col = if is_selected {
                if dark_glass {
                    Color32::WHITE
                } else {
                    ACCENT()
                }
            } else {
                color
            };
            let icon = if detached {
                Icon::OneToOne
            } else {
                Icon::Monitor
            };
            icons::paint(
                ui.painter(),
                Rect::from_center_size(pos2(tab.left() + 14.0, tab.center().y), vec2(12.5, 12.5)),
                icon,
                icon_col,
            );
            ui.painter().text(
                pos2(tab.left() + 25.0, tab.center().y),
                Align2::LEFT_CENTER,
                &label,
                if is_selected {
                    semibold(11.5)
                } else {
                    font(11.5)
                },
                color,
            );
            if response.hovered() {
                ui.ctx().set_cursor_icon(if can_detach {
                    CursorIcon::Grab
                } else {
                    CursorIcon::PointingHand
                });
            }
            if response.clicked() {
                response.surrender_focus();
                *action = Some(DisplayTabAction::Select(id));
            }
            if response.is_pointer_button_down_on() {
                ui.ctx().data_mut(|data| {
                    data.insert_temp(Id::new("pressed_display_tab"), response.id);
                });
            }
            if response.dragged() {
                ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
            }
            if response.drag_stopped_by(egui::PointerButton::Primary) {
                if let Some(pointer) = response
                    .interact_pointer_pos()
                    .filter(|p| !rect.expand(10.0).contains(*p))
                {
                    let ppp = ui.ctx().pixels_per_point();
                    // A drop inside the original window uses the default adjacent monitor.
                    let drop = (!ui.ctx().screen_rect().contains(pointer)).then(|| {
                        PhysicalPosition::new(
                            (pointer.x * ppp).round() as i32,
                            (pointer.y * ppp).round() as i32,
                        )
                    });
                    *action = Some(DisplayTabAction::Detach { id, drop });
                }
            }
            let hint = if detached {
                " · 点击切到独立窗口"
            } else if can_detach {
                " · 拖出标签或右键可独立开窗"
            } else {
                ""
            };
            let tooltip = format!("{}×{}{hint}", size.0, size.1);
            let response = response.on_hover_text(tooltip);
            if can_detach {
                response.context_menu(|ui| {
                    if ui.button("在独立窗口打开").clicked() {
                        *action = Some(DisplayTabAction::Detach { id, drop: None });
                        ui.close_menu();
                    }
                });
            }
            if can_close {
                let button = ui
                    .interact(
                        close,
                        ui.make_persistent_id(("close_display_tab", id)),
                        Sense::click(),
                    )
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text(format!("关闭屏幕 {id}"));
                if button.hovered() {
                    ui.painter()
                        .rect_filled(close.shrink(1.0), Rounding::same(4.0), hl(24));
                }
                icons::paint(
                    ui.painter(),
                    Rect::from_center_size(close.center(), vec2(10.0, 10.0)),
                    Icon::Close,
                    color,
                );
                if button.clicked() {
                    *action = Some(DisplayTabAction::Close(id));
                }
            }
        }
        if overflow && slots > 0 {
            let overflow_rect = Rect::from_min_size(
                rect.min + vec2(SEG_PAD + visible as f32 * TAB_WIDTH, SEG_PAD),
                vec2(TAB_WIDTH, inner_h),
            );
            ui.allocate_ui_at_rect(overflow_rect, |ui| {
                ui.menu_button("更多屏幕", |ui| {
                    for &(id, size) in displays.iter().skip(visible).chain(&hidden) {
                        let label = format!("屏幕 {id} · {}×{}", size.0, size.1);
                        if ui.selectable_label(id == selected, label).clicked() {
                            *action = Some(DisplayTabAction::Select(id));
                            ui.close_menu();
                        }
                    }
                });
            });
        }
    }
}

pub(super) fn is_dragging(ctx: &egui::Context) -> bool {
    ctx.data(|data| data.get_temp::<Id>(Id::new("pressed_display_tab")))
        .is_some_and(|id| ctx.dragged_id() == Some(id) || ctx.drag_stopped_id() == Some(id))
}

pub(super) fn render_waiting(
    ctx: &egui::Context,
    info: &ConnectedSessionInfo,
    ui_state: &mut UiLocalState,
) {
    let Some(request) = ui_state
        .display_tabs
        .as_ref()
        .and_then(|tabs| tabs.selected)
    else {
        return;
    };
    let error = request
        .stream(info)
        .and_then(|stream| stream.frames.as_ref().err());
    egui::Area::new(Id::new("display_tab_status"))
        .order(egui::Order::Foreground)
        .anchor(Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            egui::Frame::none()
                .fill(glass(234))
                .stroke(Stroke::new(1.0_f32, glass_stroke()))
                .rounding(Rounding::same(R_CARD))
                .shadow(soft_shadow())
                .inner_margin(egui::Margin::symmetric(16.0, 12.0))
                .show(ui, |ui| {
                    ui.set_max_width(360.0);
                    if let Some(error) = error {
                        ui.label(
                            egui::RichText::new(format!("屏幕 {} 无法显示", request.id))
                                .font(semibold(13.0))
                                .color(hud_text()),
                        );
                        ui.label(
                            egui::RichText::new(error)
                                .font(font(12.0))
                                .color(hud_text_2()),
                        );
                        if ui.button("重试").clicked() {
                            ui_state.display_tab_action =
                                Some(DisplayTabAction::Select(request.id));
                        }
                    } else {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                egui::RichText::new(format!("正在打开屏幕 {}…", request.id))
                                    .font(font(12.5))
                                    .color(hud_text()),
                            );
                        });
                    }
                });
        });
}

fn close_stream(id: u32, engine: &EngineHandle) {
    engine.send(EngineCommand::SetRemoteDisplayOpen {
        display_id: id,
        request_id: None,
    });
}
