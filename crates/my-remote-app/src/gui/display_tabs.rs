use super::icons::{self, Icon};
use super::state::UiLocalState;
use super::theme::*;
use crate::engine::{ConnectedSessionInfo, EngineCommand, EngineHandle, RemoteDisplayStream};
use egui::{pos2, vec2, Align2, Id, Rect, Rounding, Sense, Stroke, Ui};

const TAB_WIDTH: f32 = 76.0;
pub(super) const TAB_HEIGHT: f32 = 30.0;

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
        let slots = (width / TAB_WIDTH).floor() as usize;
        count.min(slots) as f32 * TAB_WIDTH
    }

    pub(super) fn render(
        &self,
        ui: &mut Ui,
        rect: Rect,
        info: &ConnectedSessionInfo,
        action: &mut Option<DisplayTabAction>,
    ) {
        let slots = (rect.width() / TAB_WIDTH).floor() as usize;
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
        for (index, &(id, size)) in displays.iter().take(visible).enumerate() {
            let tab = Rect::from_min_size(
                rect.min + vec2(index as f32 * TAB_WIDTH, 0.0),
                vec2(TAB_WIDTH - 2.0, TAB_HEIGHT),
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
            if is_selected || response.hovered() || response.has_focus() {
                ui.painter().rect_filled(
                    tab,
                    Rounding {
                        nw: 8.0,
                        ne: 8.0,
                        ..Rounding::ZERO
                    },
                    if is_selected { SURFACE() } else { hl(14) },
                );
            }
            if is_selected {
                ui.painter().line_segment(
                    [tab.left_bottom(), tab.right_bottom()],
                    Stroke::new(2.0_f32, ACCENT()),
                );
            }
            let color = if is_selected { ACCENT_TEXT() } else { TEXT() };
            let icon = if detached {
                Icon::OneToOne
            } else {
                Icon::Monitor
            };
            icons::paint(
                ui.painter(),
                Rect::from_center_size(pos2(tab.left() + 16.0, tab.center().y), vec2(14.0, 14.0)),
                icon,
                color,
            );
            ui.painter().text(
                pos2(tab.left() + 28.0, tab.center().y),
                Align2::LEFT_CENTER,
                &label,
                semibold(12.0),
                color,
            );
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
                None => "远端主屏幕".into(),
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
                rect.min + vec2(visible as f32 * TAB_WIDTH, 2.0),
                vec2(TAB_WIDTH, TAB_HEIGHT - 2.0),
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
                .fill(SURFACE())
                .stroke(Stroke::new(1.0_f32, BORDER()))
                .rounding(Rounding::same(10.0))
                .inner_margin(egui::Margin::symmetric(14.0, 10.0))
                .show(ui, |ui| {
                    ui.set_max_width(360.0);
                    if let Some(error) = error {
                        ui.label(
                            egui::RichText::new(format!("屏幕 {} 无法显示", request.id)).strong(),
                        );
                        ui.label(error);
                        if ui.button("重试").clicked() {
                            ui_state.display_tab_action =
                                Some(DisplayTabAction::Select(Some(request.id)));
                        }
                    } else {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(format!("正在打开屏幕 {}…", request.id));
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
