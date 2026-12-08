use super::icons::{self, Icon};
use super::state::UiLocalState;
use super::theme::*;
use crate::engine::{ConnectedSessionInfo, EngineCommand, EngineHandle, RemoteDisplayStream};
use egui::{pos2, vec2, Align2, Color32, CursorIcon, Id, Rect, Rounding, Sense, Stroke, Ui};

const TAB_WIDTH: f32 = 72.0;
const SEG_PAD: f32 = 2.0;
pub(super) const TAB_HEIGHT: f32 = 26.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DisplayTabAction {
    Select(Option<u32>),
    Detach(u32),
}

#[derive(Clone, Copy, Debug)]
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

#[derive(Default)]
pub(super) struct DisplayTabs {
    pub selected: Option<DisplayRequest>,
    pub detached: Vec<DisplayRequest>,
    serial: u64,
}

impl DisplayTabs {
    pub(super) fn visible(&self, info: &ConnectedSessionInfo) -> bool {
        !info.assisted && !info.monitors.is_empty()
    }

    pub(super) fn select(&mut self, id: Option<u32>, engine: &EngineHandle) {
        if let Some(old) = self.selected.take() {
            if Some(old.id) != id {
                close_stream(old.id, engine);
            }
        }
        self.selected = id.map(|id| self.open_stream(id, engine));
    }

    pub(super) fn detach(&mut self, id: u32, engine: &EngineHandle) {
        if self.selected.is_some_and(|current| current.id == id) {
            self.selected = None;
        }
        let request = self.open_stream(id, engine);
        self.detached.push(request);
    }

    pub(super) fn close_detached(&mut self, id: u32, engine: &EngineHandle) {
        self.detached.retain(|request| request.id != id);
        close_stream(id, engine);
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

    pub(super) fn strip_width(&self, info: &ConnectedSessionInfo, width: f32) -> f32 {
        let count = info.monitors.len() + 1;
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
        let count = info.monitors.len() + 1;
        let overflow = slots < count;
        let visible = slots.saturating_sub(usize::from(overflow)).min(count);
        let selected = self.selected.map(|request| request.id);
        let mut displays: Vec<_> = std::iter::once((None, info.desktop_size))
            .chain(
                info.monitors
                    .iter()
                    .map(|m| (Some(m.id), (m.width, m.height))),
            )
            .collect();
        if visible > 1 {
            if let Some(index) = displays
                .iter()
                .position(|(id, _)| *id == selected && id.is_some())
            {
                if index >= visible {
                    displays.swap(visible - 1, index);
                }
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
            let label = format!("屏幕 {}", id.unwrap_or(1));
            let response = ui.interact(
                tab,
                ui.make_persistent_id(("display_tab", id)),
                Sense::click(),
            );
            let is_selected = id == selected;
            let detached = id.is_some_and(|id| self.is_detached(id));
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
                if is_selected { semibold(11.5) } else { font(11.5) },
                color,
            );
            if response.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
            }
            if response.clicked() {
                response.surrender_focus();
                *action = Some(DisplayTabAction::Select(id));
            }
            let hint = if detached {
                " · 点击切到独立窗口"
            } else if id.is_some() {
                " · 右键可独立开窗"
            } else {
                ""
            };
            let tooltip = match id {
                Some(_) => format!("{}×{}{hint}", size.0, size.1),
                None => format!("远端主屏幕 · {}×{}", size.0, size.1),
            };
            let response = response.on_hover_text(tooltip);
            if let Some(id) = id.filter(|_| !detached) {
                response.context_menu(|ui| {
                    if ui.button("在独立窗口打开").clicked() {
                        *action = Some(DisplayTabAction::Detach(id));
                        ui.close_menu();
                    }
                });
            }
        }
        if overflow && slots > 0 {
            let overflow_rect = Rect::from_min_size(
                rect.min + vec2(SEG_PAD + visible as f32 * TAB_WIDTH, SEG_PAD),
                vec2(TAB_WIDTH, inner_h),
            );
            ui.allocate_ui_at_rect(overflow_rect, |ui| {
                ui.menu_button("更多屏幕", |ui| {
                    for &(id, size) in displays.iter().skip(visible) {
                        let label = format!("屏幕 {} · {}×{}", id.unwrap_or(1), size.0, size.1);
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
                        ui.label(egui::RichText::new(error).font(font(12.0)).color(hud_text_2()));
                        if ui.button("重试").clicked() {
                            ui_state.display_tab_action =
                                Some(DisplayTabAction::Select(Some(request.id)));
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
