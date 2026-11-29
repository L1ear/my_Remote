//! 自绘一体化标题栏：去掉系统原生标题栏，侧栏延伸到窗口顶部，页头与窗口按钮合并为同一行。
//!
//! - Windows：右上角 46×34 方形按钮（最小化 / 最大化·还原 / 关闭，关闭悬停为系统红）
//! - Linux（GNOME 风格）：右上角 24px 圆形按钮
//! - macOS：保留系统原生红黄绿按钮（透明标题栏 + 全尺寸内容视图），侧栏顶部为其留出空间
//!
//! 窗口拖拽 / 双击最大化 / 边缘缩放都通过 `UiLocalState::window_cmd` 交给事件循环执行。

use super::state::{UiLocalState, WindowCmd};
use super::theme::*;
use egui::{pos2, vec2, CursorIcon, Id, Order, Pos2, Rect, Rounding, Sense, Stroke, Ui};
use winit::window::ResizeDirection;

/// 一体化标题行高度（侧栏品牌区与页头共用）
pub const TITLEBAR_H: f32 = 52.0;

#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Chrome {
    Windows,
    Mac,
    Linux,
}

#[cfg(windows)]
const CHROME: Chrome = Chrome::Windows;
#[cfg(target_os = "macos")]
const CHROME: Chrome = Chrome::Mac;
#[cfg(all(unix, not(target_os = "macos")))]
const CHROME: Chrome = Chrome::Linux;

const WIN_BTN_W: f32 = 46.0;
const WIN_BTN_H: f32 = 34.0;
const GNOME_BTN: f32 = 24.0;
const GNOME_GAP: f32 = 10.0;
const GNOME_PAD: f32 = 14.0;

/// 页头右侧需要为窗口按钮预留的宽度
pub fn caption_reserve() -> f32 {
    match CHROME {
        Chrome::Windows => WIN_BTN_W * 3.0 - 12.0,
        Chrome::Linux => GNOME_BTN * 3.0 + GNOME_GAP * 2.0 + GNOME_PAD - 12.0,
        Chrome::Mac => 0.0,
    }
}

/// 侧栏顶部为 macOS 红黄绿按钮预留的高度
pub fn sidebar_top_inset() -> f32 {
    if CHROME == Chrome::Mac {
        30.0
    } else {
        0.0
    }
}

/// 在给定区域登记「拖拽移动窗口 / 双击最大化」交互。
/// 需在该区域其他控件之前调用，使按钮等控件仍优先响应点击。
pub fn drag_region(ui: &mut Ui, rect: Rect, id_salt: &str, ui_state: &mut UiLocalState) {
    let resp = ui.interact(rect, Id::new(("titlebar_drag", id_salt)), Sense::click_and_drag());
    if resp.double_clicked() && CHROME != Chrome::Mac {
        ui_state.window_cmd = Some(WindowCmd::ToggleMaximize);
    } else if resp.drag_started_by(egui::PointerButton::Primary) {
        ui_state.window_cmd = Some(WindowCmd::Drag);
    }
}

fn controls_rect(screen: Rect) -> Option<Rect> {
    match CHROME {
        Chrome::Windows => Some(Rect::from_min_max(
            pos2(screen.right() - WIN_BTN_W * 3.0, screen.top()),
            pos2(screen.right(), screen.top() + WIN_BTN_H),
        )),
        Chrome::Linux => Some(Rect::from_min_max(
            pos2(screen.right() - caption_reserve() - 12.0, screen.top()),
            pos2(screen.right(), screen.top() + TITLEBAR_H),
        )),
        Chrome::Mac => None,
    }
}

/// 右上角窗口按钮（Windows / Linux）。macOS 使用系统原生按钮，不绘制。
pub fn window_controls(ctx: &egui::Context, ui_state: &mut UiLocalState) {
    let screen = ctx.screen_rect();
    let Some(area) = controls_rect(screen) else {
        return;
    };
    egui::Area::new(Id::new("window_controls"))
        .order(Order::Foreground)
        .fixed_pos(area.min)
        .interactable(true)
        .show(ctx, |ui| {
            // 让 Area 的命中区域覆盖全部按钮
            ui.allocate_rect(area, Sense::hover());
            match CHROME {
            Chrome::Windows => {
                for (i, kind) in [Btn::Min, Btn::Max, Btn::Close].into_iter().enumerate() {
                    let x = screen.right() - WIN_BTN_W * (3 - i) as f32;
                    let r = Rect::from_min_size(pos2(x, screen.top()), vec2(WIN_BTN_W, WIN_BTN_H));
                    win_button(ui, r, kind, ui_state);
                }
            }
            Chrome::Linux => {
                let cy = screen.top() + TITLEBAR_H * 0.5;
                for (i, kind) in [Btn::Min, Btn::Max, Btn::Close].into_iter().enumerate() {
                    let right = screen.right() - GNOME_PAD - (GNOME_BTN + GNOME_GAP) * (2 - i) as f32;
                    let r = Rect::from_center_size(
                        pos2(right - GNOME_BTN * 0.5, cy),
                        vec2(GNOME_BTN, GNOME_BTN),
                    );
                    gnome_button(ui, r, kind, ui_state);
                }
            }
            Chrome::Mac => {}
            }
        });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Btn {
    Min,
    Max,
    Close,
}

impl Btn {
    fn cmd(self) -> WindowCmd {
        match self {
            Btn::Min => WindowCmd::Minimize,
            Btn::Max => WindowCmd::ToggleMaximize,
            Btn::Close => WindowCmd::Close,
        }
    }
    fn tooltip(self, maximized: bool) -> &'static str {
        match self {
            Btn::Min => "最小化",
            Btn::Max if maximized => "还原",
            Btn::Max => "最大化",
            Btn::Close => "关闭",
        }
    }
}

fn win_button(ui: &mut Ui, rect: Rect, kind: Btn, ui_state: &mut UiLocalState) {
    let resp = ui
        .interact(rect, Id::new(("win_caption", kind as u8)), Sense::click())
        .on_hover_text(kind.tooltip(ui_state.window_maximized));
    let hovered = resp.hovered();
    let pressed = resp.is_pointer_button_down_on();
    let p = ui.painter();
    let mut fg = TEXT_2();
    if hovered {
        let bg = if kind == Btn::Close {
            fg = egui::Color32::WHITE;
            if pressed {
                egui::Color32::from_rgb(148, 20, 16)
            } else {
                egui::Color32::from_rgb(196, 43, 28)
            }
        } else {
            fg = TEXT();
            hl(if pressed { 22 } else { 14 })
        };
        let rounding = if kind == Btn::Close && !ui_state.window_maximized {
            Rounding { ne: 8.0, ..Rounding::ZERO }
        } else {
            Rounding::ZERO
        };
        p.rect_filled(rect, rounding, bg);
    }
    paint_glyph(p, rect.center(), 10.0, kind, ui_state.window_maximized, fg);
    if resp.clicked() {
        ui_state.window_cmd = Some(kind.cmd());
    }
}

fn gnome_button(ui: &mut Ui, rect: Rect, kind: Btn, ui_state: &mut UiLocalState) {
    let resp = ui
        .interact(rect, Id::new(("gnome_caption", kind as u8)), Sense::click())
        .on_hover_text(kind.tooltip(ui_state.window_maximized));
    let t = if resp.is_pointer_button_down_on() {
        0.20
    } else if resp.hovered() {
        0.14
    } else {
        0.09
    };
    let p = ui.painter();
    p.circle_filled(rect.center(), rect.width() * 0.5, alpha(TEXT(), (255.0 * t) as u8));
    paint_glyph(p, rect.center(), 8.0, kind, ui_state.window_maximized, TEXT());
    if resp.clicked() {
        ui_state.window_cmd = Some(kind.cmd());
    }
}

fn paint_glyph(p: &egui::Painter, c: Pos2, s: f32, kind: Btn, maximized: bool, col: egui::Color32) {
    let st = Stroke::new(1.0_f32, col);
    let h = s * 0.5;
    match kind {
        Btn::Min => {
            p.line_segment([pos2(c.x - h, c.y + 0.5), pos2(c.x + h, c.y + 0.5)], st);
        }
        Btn::Max if maximized => {
            let o = s * 0.2;
            let back = Rect::from_min_max(pos2(c.x - h + o, c.y - h), pos2(c.x + h, c.y + h - o));
            let front = Rect::from_min_max(pos2(c.x - h, c.y - h + o), pos2(c.x + h - o, c.y + h));
            p.line_segment([back.left_top(), back.right_top()], st);
            p.line_segment([back.right_top(), back.right_bottom()], st);
            p.rect_stroke(front, Rounding::same(1.0), st);
        }
        Btn::Max => {
            p.rect_stroke(Rect::from_center_size(c, vec2(s, s)), Rounding::same(1.0), st);
        }
        Btn::Close => {
            p.line_segment([pos2(c.x - h, c.y - h), pos2(c.x + h, c.y + h)], st);
            p.line_segment([pos2(c.x + h, c.y - h), pos2(c.x - h, c.y + h)], st);
        }
    }
}

/// 无边框窗口的边缘缩放热区（Windows / Linux；macOS 由系统处理）
pub fn resize_edges(ctx: &egui::Context, ui_state: &mut UiLocalState, is_fullscreen: bool) {
    if CHROME == Chrome::Mac
        || is_fullscreen
        || ui_state.window_maximized
        || ui_state.window_cmd.is_some()
    {
        return;
    }
    const EDGE: f32 = 5.0;
    const CORNER: f32 = 12.0;
    let screen = ctx.screen_rect();
    let (pos, pressed) = ctx.input(|i| (i.pointer.hover_pos(), i.pointer.primary_pressed()));
    let Some(p) = pos else { return };
    // 右上角窗口按钮区永不触发边缘缩放，避免点击关闭/最大化按钮顶部或右上角时被缩放劫持
    if controls_rect(screen).is_some_and(|r| r.contains(p)) {
        return;
    }
    let l = p.x - screen.left() <= EDGE;
    let r = screen.right() - p.x <= EDGE;
    let t = p.y - screen.top() <= EDGE;
    let b = screen.bottom() - p.y <= EDGE;
    let lc = p.x - screen.left() <= CORNER;
    let rc = screen.right() - p.x <= CORNER;
    let tc = p.y - screen.top() <= CORNER;
    let bc = screen.bottom() - p.y <= CORNER;
    let dir = if (t && lc) || (l && tc) {
        Some((ResizeDirection::NorthWest, CursorIcon::ResizeNwSe))
    } else if (t && rc) || (r && tc) {
        Some((ResizeDirection::NorthEast, CursorIcon::ResizeNeSw))
    } else if (b && lc) || (l && bc) {
        Some((ResizeDirection::SouthWest, CursorIcon::ResizeNeSw))
    } else if (b && rc) || (r && bc) {
        Some((ResizeDirection::SouthEast, CursorIcon::ResizeNwSe))
    } else if l {
        Some((ResizeDirection::West, CursorIcon::ResizeHorizontal))
    } else if r {
        Some((ResizeDirection::East, CursorIcon::ResizeHorizontal))
    } else if t {
        Some((ResizeDirection::North, CursorIcon::ResizeVertical))
    } else if b {
        Some((ResizeDirection::South, CursorIcon::ResizeVertical))
    } else {
        None
    };
    if let Some((d, icon)) = dir {
        ctx.set_cursor_icon(icon);
        if pressed {
            ui_state.window_cmd = Some(WindowCmd::Resize(d));
        }
    }
}
