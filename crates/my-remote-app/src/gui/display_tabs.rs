use super::icons::{self, Icon};
use super::state::UiLocalState;
use super::theme::*;
use crate::engine::{
    ConnectedSessionInfo, EngineCommand, EngineHandle, RemoteDisplayStream, SessionId,
};
use egui::{
    pos2, vec2, Align2, Color32, CursorIcon, Id, LayerId, Order, Painter, Rect, Rounding, Sense,
    Stroke, Ui,
};
use winit::dpi::PhysicalPosition;

pub(super) const PRIMARY_DISPLAY: u32 = 1;
const MIN_TAB_WIDTH: f32 = 92.0;
pub(super) const TAB_WIDTH: f32 = 144.0;
const MENU_WIDTH: f32 = 34.0;
pub(super) const TAB_HEIGHT: f32 = 32.0;
const SCREEN_MENU: &str = "display_tab_screen_menu";

struct StripLayout {
    tabs: usize,
    tab_width: f32,
    menu: bool,
}

impl StripLayout {
    fn new(shown: usize, hidden: bool, width: f32) -> Self {
        let menu = (hidden || shown as f32 * MIN_TAB_WIDTH > width) && width >= MENU_WIDTH;
        let available = width - if menu { MENU_WIDTH } else { 0.0 };
        let tabs = shown.min((available / MIN_TAB_WIDTH) as usize);
        let tab_width = (available / tabs.max(1) as f32).floor().min(TAB_WIDTH);
        Self {
            tabs,
            tab_width,
            menu,
        }
    }

    fn width(&self) -> f32 {
        self.tabs as f32 * self.tab_width + if self.menu { MENU_WIDTH } else { 0.0 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DisplayTabAction {
    Select(u32),
    Detach {
        id: u32,
        drop: Option<PhysicalPosition<i32>>,
    },
    #[cfg(windows)]
    Drop {
        id: u32,
        placement: TabPlacement,
    },
    Close(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct TabPlacement {
    pub point: PhysicalPosition<i32>,
    pub grab_offset: Option<PhysicalPosition<i32>>,
    pub stagger: bool,
}

impl TabPlacement {
    pub fn origin_at_scale(self, scale: f64) -> Option<PhysicalPosition<i32>> {
        let grab = self.grab_offset?;
        Some(PhysicalPosition::new(
            self.point
                .x
                .saturating_sub((f64::from(grab.x) * scale).round() as i32),
            self.point
                .y
                .saturating_sub((f64::from(grab.y) * scale).round() as i32),
        ))
    }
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
    pub placement: Option<TabPlacement>,
    pub fallback: Option<u32>,
}

#[derive(Default)]
pub(super) struct DisplayTabs {
    pub selected: Option<DisplayRequest>,
    pub detached: Vec<DetachedDisplay>,
    closed: Vec<u32>,
    serial: u64,
    #[cfg(windows)]
    pub last_monitor: std::collections::HashMap<u32, winit::monitor::MonitorHandle>,
}

impl DisplayTabs {
    pub(super) fn visible(&self, info: &ConnectedSessionInfo) -> bool {
        !info.assisted && !info.monitors.is_empty()
    }

    pub(super) fn selected_id(&self) -> u32 {
        self.selected.map_or(PRIMARY_DISPLAY, |request| request.id)
    }

    pub(super) fn select(&mut self, session_id: SessionId, id: u32, engine: &EngineHandle) {
        self.closed.retain(|closed| *closed != id);
        if let Some(old) = self.selected.take() {
            if old.id != id {
                close_stream(session_id, old.id, engine);
            }
        }
        self.selected =
            (id != PRIMARY_DISPLAY).then(|| self.open_stream(session_id, id, engine));
    }

    pub(super) fn detach(
        &mut self,
        session_id: SessionId,
        id: u32,
        placement: Option<TabPlacement>,
        fallback: Option<u32>,
        engine: &EngineHandle,
    ) {
        if let Some(fallback) = fallback {
            self.select(session_id, fallback, engine);
        }
        // A fresh secondary subscription supplies an initial frame for its new renderer.
        let request = (id != PRIMARY_DISPLAY).then(|| self.open_stream(session_id, id, engine));
        self.detached.push(DetachedDisplay {
            id,
            request,
            placement,
            fallback,
        });
    }

    pub(super) fn placement_failed(&mut self, session_id: SessionId, id: u32, engine: &EngineHandle) {
        let restore = self
            .detached
            .iter()
            .any(|display| display.id == id && display.fallback == Some(self.selected_id()));
        if restore {
            self.promote(session_id, id, engine);
        } else {
            self.close_detached(session_id, id, engine);
        }
    }

    pub(super) fn close_detached(&mut self, session_id: SessionId, id: u32, engine: &EngineHandle) {
        self.detached.retain(|request| request.id != id);
        if id != PRIMARY_DISPLAY {
            close_stream(session_id, id, engine);
        }
    }

    pub(super) fn hide(&mut self, id: u32) {
        if !self.closed.contains(&id) {
            self.closed.push(id);
        }
    }

    pub(super) fn promote(&mut self, session_id: SessionId, id: u32, engine: &EngineHandle) {
        if let Some(selected) = self.selected.take() {
            close_stream(session_id, selected.id, engine);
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

    fn open_stream(
        &mut self,
        session_id: SessionId,
        id: u32,
        engine: &EngineHandle,
    ) -> DisplayRequest {
        self.serial += 1;
        engine.send(EngineCommand::SetRemoteDisplayOpen {
            session_id,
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
        StripLayout::new(shown, hidden, width).width()
    }

    pub(super) fn render_styled(
        &self,
        ui: &mut Ui,
        rect: Rect,
        info: &ConnectedSessionInfo,
        action: &mut Option<DisplayTabAction>,
        dark_glass: bool,
    ) {
        let selected = self.selected_id();
        let (mut displays, hidden): (Vec<_>, Vec<_>) = self
            .displays(info)
            .partition(|(id, _)| !self.closed.contains(id));
        let layout = StripLayout::new(displays.len(), !hidden.is_empty(), rect.width());
        let visible = layout.tabs;
        if let Some(index) = displays.iter().position(|(id, _)| *id == selected) {
            if visible > 0 && index >= visible {
                displays.swap(visible - 1, index);
            }
        }

        for (index, &(id, size)) in displays.iter().take(visible).enumerate() {
            let tab = Rect::from_min_size(
                rect.min + vec2(index as f32 * layout.tab_width, 0.0),
                vec2(layout.tab_width - 3.0, rect.height()),
            );
            let label = format!("屏幕 {id}");
            let detached = self.is_detached(id);
            let can_detach =
                !detached && (id != selected || self.alternate_tab(id, info).is_some());
            let can_close = displays.len() > 1;
            let close = close_rect(tab);
            let hit = if can_close {
                tab.with_max_x(close.left())
            } else {
                tab
            };
            #[cfg(windows)]
            let native_drag = can_detach
                && super::display_tab_drag::register_target(
                    ui.ctx(),
                    super::display_tab_drag::HitTarget {
                        id,
                        layer: ui.layer_id(),
                        tab: hit.intersect(ui.clip_rect()),
                        strip: rect,
                    },
                );
            #[cfg(not(windows))]
            let native_drag = false;
            let response = ui.interact(
                hit,
                ui.make_persistent_id(("display_tab", id)),
                if can_detach && !native_drag {
                    Sense::click_and_drag()
                } else {
                    Sense::click()
                },
            );
            let is_selected = id == selected;
            response.widget_info(|| {
                egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, is_selected, &label)
            });

            let color = tab_text(is_selected, dark_glass);
            paint_tab_background(
                ui.painter(),
                tab,
                is_selected,
                response.hovered() || response.has_focus(),
                dark_glass,
            );
            paint_tab_label(ui.painter(), tab, &label, is_selected, detached, dark_glass);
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
            if !native_drag && response.is_pointer_button_down_on() {
                ui.ctx().data_mut(|data| {
                    data.insert_temp(Id::new("pressed_display_tab"), response.id);
                });
            }
            if !native_drag && response.dragged() {
                ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
                if let Some(pointer) = response.interact_pointer_pos() {
                    let preview = Rect::from_min_size(pointer + vec2(14.0, 12.0), tab.size());
                    let painter = ui.ctx().layer_painter(LayerId::new(
                        Order::Tooltip,
                        response.id.with("drag_preview"),
                    ));
                    painter.rect(
                        preview,
                        Rounding::same(8.0),
                        RAISED(),
                        Stroke::new(1.0_f32, BORDER()),
                    );
                    paint_tab_label(&painter, preview, &label, true, false, false);
                }
            }
            if !native_drag && response.drag_stopped_by(egui::PointerButton::Primary) {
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
                " · 单击切换，拖出分窗"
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
            if can_close && close_button(ui, close, id, color) {
                *action = Some(DisplayTabAction::Close(id));
            }
        }
        if layout.menu {
            let menu_rect = Rect::from_center_size(
                pos2(
                    rect.left() + visible as f32 * layout.tab_width + MENU_WIDTH * 0.5,
                    rect.center().y,
                ),
                vec2(28.0, 24.0),
            );
            let reopen = !hidden.is_empty();
            let glyph = if reopen { "+" } else { "⋯" };
            let button = ui
                .interact(
                    menu_rect,
                    ui.make_persistent_id(SCREEN_MENU),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand)
                .on_hover_text(if reopen {
                    "重新打开屏幕"
                } else {
                    "更多屏幕"
                });
            let menu_id = Id::new(SCREEN_MENU);
            let opening = button.clicked() && !is_menu_open(ui.ctx());
            button.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::WidgetType::Button,
                    if reopen {
                        "重新打开屏幕"
                    } else {
                        "更多屏幕"
                    },
                )
            });
            if button.clicked() {
                ui.memory_mut(|memory| memory.toggle_popup(menu_id));
            }
            egui::popup_below_widget(ui, menu_id, &button, |ui| {
                ui.set_min_width(148.0);
                for (index, &(id, size)) in displays.iter().skip(visible).chain(&hidden).enumerate()
                {
                    let label = format!("屏幕 {id} · {}×{}", size.0, size.1);
                    let entry = ui.selectable_label(id == selected, label);
                    if opening && index == 0 {
                        entry.request_focus();
                    }
                    if entry.clicked() {
                        *action = Some(DisplayTabAction::Select(id));
                        ui.memory_mut(|memory| memory.close_popup());
                    }
                }
            });
            let open = is_menu_open(ui.ctx());
            let pressed = button.is_pointer_button_down_on();
            let fill = if pressed {
                hl(56)
            } else if open {
                hl(42)
            } else if button.hovered() {
                hl(24)
            } else {
                Color32::TRANSPARENT
            };
            ui.painter().rect(
                menu_rect.shrink(1.0),
                Rounding::same(6.0),
                fill,
                if button.has_focus() || open {
                    Stroke::new(1.0_f32, BORDER_STRONG())
                } else {
                    Stroke::NONE
                },
            );
            ui.painter().text(
                menu_rect.center() + vec2(0.0, if pressed { 1.0 } else { 0.0 }),
                Align2::CENTER_CENTER,
                glyph,
                semibold(19.0),
                tab_text(open, dark_glass),
            );
        }
    }
}

fn tab_text(selected: bool, dark_glass: bool) -> Color32 {
    match (selected, dark_glass) {
        (true, true) => Color32::WHITE,
        (false, true) => TEXT_2(),
        (true, false) => TEXT(),
        (false, false) => TEXT_2(),
    }
}

fn paint_tab_background(
    painter: &Painter,
    tab: Rect,
    selected: bool,
    hover: bool,
    dark_glass: bool,
) {
    let rounding = if dark_glass {
        Rounding::same(7.0)
    } else {
        Rounding {
            nw: 9.0,
            ne: 9.0,
            sw: 0.0,
            se: 0.0,
        }
    };
    if selected {
        let fill = if dark_glass {
            Color32::from_white_alpha(36)
        } else if is_light() {
            SURFACE()
        } else {
            RAISED()
        };
        let border = if dark_glass {
            glass_stroke()
        } else {
            BORDER_STRONG()
        };
        painter.rect(tab, rounding, fill, Stroke::new(1.0_f32, border));
    } else if hover {
        painter.rect_filled(tab, rounding, hl(18));
    } else {
        let x = tab.right() + 1.0;
        painter.line_segment(
            [pos2(x, tab.center().y - 7.0), pos2(x, tab.center().y + 7.0)],
            Stroke::new(1.0_f32, if dark_glass { glass_stroke() } else { BORDER() }),
        );
    }
}

fn paint_tab_label(
    painter: &Painter,
    tab: Rect,
    label: &str,
    selected: bool,
    detached: bool,
    dark_glass: bool,
) {
    let color = tab_text(selected, dark_glass);
    let icon = if detached {
        Icon::OneToOne
    } else {
        Icon::Monitor
    };
    icons::paint(
        painter,
        Rect::from_center_size(pos2(tab.left() + 15.0, tab.center().y), vec2(14.0, 14.0)),
        icon,
        if selected && !dark_glass {
            ACCENT_TEXT()
        } else {
            color
        },
    );
    painter.text(
        pos2(tab.left() + 29.0, tab.center().y),
        Align2::LEFT_CENTER,
        label,
        if selected { semibold(12.5) } else { font(12.5) },
        color,
    );
}

fn close_rect(tab: Rect) -> Rect {
    Rect::from_center_size(pos2(tab.right() - 14.0, tab.center().y), vec2(24.0, 24.0))
}

fn close_button(ui: &mut Ui, rect: Rect, id: u32, color: Color32) -> bool {
    let button = ui
        .interact(
            rect,
            ui.make_persistent_id(("close_display_tab", id)),
            Sense::click(),
        )
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(format!("关闭屏幕 {id}"));
    if button.hovered() {
        ui.painter()
            .rect_filled(rect.shrink(1.0), Rounding::same(5.0), hl(24));
    }
    icons::paint(
        ui.painter(),
        Rect::from_center_size(rect.center(), vec2(12.0, 12.0)),
        Icon::Close,
        color,
    );
    button.clicked()
}

pub(super) fn render_detached(ui: &mut Ui, rect: Rect, id: u32) -> bool {
    let tab = rect.with_max_x(rect.right() - 3.0);
    paint_tab_background(ui.painter(), tab, true, false, false);
    paint_tab_label(ui.painter(), tab, &format!("屏幕 {id}"), true, false, false);
    close_button(ui, close_rect(tab), id, TEXT())
}

pub(super) fn is_dragging(ctx: &egui::Context) -> bool {
    ctx.data(|data| data.get_temp::<Id>(Id::new("pressed_display_tab")))
        .is_some_and(|id| ctx.dragged_id() == Some(id) || ctx.drag_stopped_id() == Some(id))
}

pub(super) fn is_menu_open(ctx: &egui::Context) -> bool {
    ctx.memory(|memory| memory.is_popup_open(Id::new(SCREEN_MENU)))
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
                .rounding(Rounding::same(R_CARD))
                .shadow(soft_shadow())
                .inner_margin(egui::Margin::symmetric(16.0, 12.0))
                .show(ui, |ui| {
                    ui.set_max_width(360.0);
                    if let Some(error) = error {
                        ui.label(
                            egui::RichText::new(format!("屏幕 {} 无法显示", request.id))
                                .font(semibold(13.0))
                                .color(TEXT()),
                        );
                        ui.label(egui::RichText::new(error).font(font(12.0)).color(TEXT_2()));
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
                                    .color(TEXT()),
                            );
                        });
                    }
                });
        });
}

fn close_stream(session_id: SessionId, id: u32, engine: &EngineHandle) {
    engine.send(EngineCommand::SetRemoteDisplayOpen {
        session_id,
        display_id: id,
        request_id: None,
    });
}
