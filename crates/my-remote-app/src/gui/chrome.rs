//! 自绘一体化标题栏：去掉系统原生标题栏，侧栏延伸到窗口顶部，页头与窗口按钮合并为同一行；
//! 窗口化远控时呈现 36px 超薄自绘状态标题栏（`.sbar`），全屏自动隐藏。
//!
//! - Windows：右上角方形按钮（主界面 46×34 / 远控条 46×36，关闭悬停为系统红 `#C42B1C`）
//! - Linux（GNOME 风格）：右上角圆形按钮（主界面 24px / 远控条 20px）
//! - macOS：保留系统原生红黄绿按钮（透明标题栏 + 全尺寸内容视图），侧栏顶部与远控条左侧为其留出空间

use super::icons;
use super::state::{UiLocalState, WindowCmd};
use super::theme::*;
use crate::engine::ConnectedSessionInfo;
use egui::{
    pos2, vec2, Color32, CursorIcon, Id, Order, Pos2, Rect, Rounding, Sense, Stroke, Ui, Vec2,
};
use winit::window::ResizeDirection;

/// 主工作台一体化标题行高度（侧栏品牌区与页头共用）
pub const TITLEBAR_H: f32 = 52.0;

/// 窗口化远控时的超薄一体化状态标题栏高度（与 ui_preview.html `.sbar` 一致）
pub const SESSION_BAR_H: f32 = 36.0;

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
const GNOME_SESSION_BTN: f32 = 20.0;
const GNOME_GAP: f32 = 10.0;
const GNOME_PAD: f32 = 14.0;

/// 页头右侧需要为窗口按钮预留的宽度（主界面 52px 工具栏内使用，减去 CentralPanel 右侧 28px 外边距）
pub fn caption_reserve() -> f32 {
    match CHROME {
        Chrome::Windows => (WIN_BTN_W * 3.0 - 28.0 + 10.0).max(0.0),
        Chrome::Linux => (GNOME_BTN * 3.0 + GNOME_GAP * 2.0 + GNOME_PAD - 28.0 + 8.0).max(0.0),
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

/// 在给定区域登记「拖拽移动窗口 / 双击最大化」交互
pub fn drag_region(ui: &mut Ui, rect: Rect, id_salt: &str, ui_state: &mut UiLocalState) {
    let resp = ui.interact(rect, Id::new(("titlebar_drag", id_salt)), Sense::click_and_drag());
    if resp.double_clicked() && CHROME != Chrome::Mac {
        ui_state.window_cmd = Some(WindowCmd::ToggleMaximize);
    } else if resp.drag_started_by(egui::PointerButton::Primary) {
        ui_state.window_cmd = Some(WindowCmd::Drag);
    }
}

fn controls_rect(screen: Rect, session_bar: bool) -> Option<Rect> {
    match CHROME {
        Chrome::Windows => {
            let h = if session_bar { SESSION_BAR_H } else { WIN_BTN_H };
            Some(Rect::from_min_max(
                pos2(screen.right() - WIN_BTN_W * 3.0, screen.top()),
                pos2(screen.right(), screen.top() + h),
            ))
        }
        Chrome::Linux => {
            let h = if session_bar { SESSION_BAR_H } else { TITLEBAR_H };
            let btn = if session_bar { GNOME_SESSION_BTN } else { GNOME_BTN };
            let w = btn * 3.0 + GNOME_GAP * 2.0 + GNOME_PAD + 8.0;
            Some(Rect::from_min_max(
                pos2(screen.right() - w, screen.top()),
                pos2(screen.right(), screen.top() + h),
            ))
        }
        Chrome::Mac => None,
    }
}

/// 右上角窗口按钮（Windows / Linux）。macOS 使用系统原生按钮，不绘制。
pub fn window_controls(ctx: &egui::Context, ui_state: &mut UiLocalState) {
    render_window_controls_inner(ctx, ui_state, false);
}

fn render_window_controls_inner(
    ctx: &egui::Context,
    ui_state: &mut UiLocalState,
    session_bar: bool,
) {
    let screen = ctx.screen_rect();
    let Some(area) = controls_rect(screen, session_bar) else {
        return;
    };
    let bar_h = if session_bar { SESSION_BAR_H } else { TITLEBAR_H };
    let win_h = if session_bar { SESSION_BAR_H } else { WIN_BTN_H };
    let gnome_sz = if session_bar { GNOME_SESSION_BTN } else { GNOME_BTN };

    egui::Area::new(Id::new(if session_bar {
        "session_window_controls"
    } else {
        "window_controls"
    }))
    .order(Order::Foreground)
    .fixed_pos(area.min)
    .interactable(true)
    .show(ctx, |ui| {
        ui.allocate_rect(area, Sense::hover());
        match CHROME {
            Chrome::Windows => {
                for (i, kind) in [Btn::Min, Btn::Max, Btn::Close].into_iter().enumerate() {
                    let x = screen.right() - WIN_BTN_W * (3 - i) as f32;
                    let r = Rect::from_min_size(pos2(x, screen.top()), vec2(WIN_BTN_W, win_h));
                    win_button(ui, r, kind, ui_state);
                }
            }
            Chrome::Linux => {
                let cy = screen.top() + bar_h * 0.5;
                for (i, kind) in [Btn::Min, Btn::Max, Btn::Close].into_iter().enumerate() {
                    let right =
                        screen.right() - GNOME_PAD - (gnome_sz + GNOME_GAP) * (2 - i) as f32;
                    let r = Rect::from_center_size(
                        pos2(right - gnome_sz * 0.5, cy),
                        vec2(gnome_sz, gnome_sz),
                    );
                    gnome_button(ui, r, kind, ui_state, if session_bar { 7.5 } else { 8.5 });
                }
            }
            Chrome::Mac => {}
        }
    });
}

/// 窗口化远控时的 36px 超薄一体化状态标题栏（与 ui_preview.html `.sbar` 1:1 对齐）
pub fn render_session_bar(
    ctx: &egui::Context,
    info: &ConnectedSessionInfo,
    ui_state: &mut UiLocalState,
    is_fullscreen: bool,
) {
    if is_fullscreen {
        return;
    }
    let screen = ctx.screen_rect();
    let bar_rect = Rect::from_min_size(screen.min, vec2(screen.width(), SESSION_BAR_H));

    egui::Area::new(Id::new("remote_session_topbar"))
        .order(Order::Foreground)
        .fixed_pos(bar_rect.min)
        .interactable(true)
        .show(ctx, |ui| {
            let p = ui.painter();
            p.rect_filled(bar_rect, Rounding::ZERO, SIDEBAR());
            p.line_segment(
                [
                    pos2(bar_rect.left(), bar_rect.bottom() - 0.5),
                    pos2(bar_rect.right(), bar_rect.bottom() - 0.5),
                ],
                Stroke::new(1.0_f32, BORDER()),
            );

            drag_region(ui, bar_rect, "session_bar", ui_state);

            let rtt_col = if info.rtt_ms < 25.0 {
                GREEN()
            } else if info.rtt_ms < 60.0 {
                AMBER()
            } else {
                RED()
            };
            let res_txt = format!("{}×{}", info.desktop_size.0, info.desktop_size.1);
            let rtt_txt = format!("{:.1}ms", info.rtt_ms);
            let fps_txt = format!("{:.0} FPS", info.fps);

            let left_pad = if CHROME == Chrome::Mac { 78.0 } else { 12.0 };
            let right_pad = match CHROME {
                Chrome::Windows => WIN_BTN_W * 3.0 + 8.0,
                Chrome::Linux => GNOME_SESSION_BTN * 3.0 + GNOME_GAP * 2.0 + GNOME_PAD + 12.0,
                Chrome::Mac => 14.0,
            };
            let max_x = (bar_rect.right() - right_pad).max(bar_rect.left() + left_pad + 40.0);
            let cp = ui.painter().with_clip_rect(Rect::from_min_max(
                pos2(bar_rect.left() + left_pad, bar_rect.top()),
                pos2(max_x, bar_rect.bottom()),
            ));
            let cy = bar_rect.center().y;
            let mut x = bar_rect.left() + left_pad;

            let logo_r = Rect::from_center_size(pos2(x + 8.0, cy), Vec2::splat(16.0));
            icons::paint_logo(&cp, logo_r);
            x += 16.0 + 10.0;

            let draw_seg = |cp: &egui::Painter, x: &mut f32, text: &str, f: egui::FontId, col: Color32| {
                let g = cp.layout_no_wrap(text.to_string(), f, col);
                let w = g.size().x;
                cp.galley(pos2(*x, cy - g.size().y * 0.5), g, col);
                *x += w;
            };
            let draw_dot = |cp: &egui::Painter, x: &mut f32| {
                *x += 10.0;
                cp.circle_filled(pos2(*x + 1.5, cy), 1.35, TEXT_3());
                *x += 3.0 + 10.0;
            };

            draw_seg(&cp, &mut x, &info.host_name, semibold(12.0), TEXT());
            x += 10.0;
            draw_seg(&cp, &mut x, &info.host_ip, mono(11.5), TEXT_2());
            draw_dot(&cp, &mut x);
            draw_seg(&cp, &mut x, &res_txt, mono(11.5), TEXT_2());
            draw_dot(&cp, &mut x);
            draw_seg(&cp, &mut x, &rtt_txt, mono(11.5), rtt_col);
            x += 10.0;
            draw_seg(&cp, &mut x, &fps_txt, mono(11.5), TEXT_2());
            if info.view_only {
                draw_dot(&cp, &mut x);
                draw_seg(&cp, &mut x, "只读", semibold(11.0), AMBER());
            }
        });

    render_window_controls_inner(ctx, ui_state, true);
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
            Rounding {
                ne: 8.0,
                ..Rounding::ZERO
            }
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

fn gnome_button(ui: &mut Ui, rect: Rect, kind: Btn, ui_state: &mut UiLocalState, glyph_sz: f32) {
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
    p.circle_filled(
        rect.center(),
        rect.width() * 0.5,
        alpha(TEXT(), (255.0 * t) as u8),
    );
    paint_glyph(
        p,
        rect.center(),
        glyph_sz,
        kind,
        ui_state.window_maximized,
        TEXT(),
    );
    if resp.clicked() {
        ui_state.window_cmd = Some(kind.cmd());
    }
}

fn paint_glyph(
    p: &egui::Painter,
    c: Pos2,
    s: f32,
    kind: Btn,
    maximized: bool,
    col: egui::Color32,
) {
    let st = Stroke::new(1.15_f32, col);
    let h = s * 0.5;
    match kind {
        Btn::Min => {
            p.line_segment([pos2(c.x - h, c.y), pos2(c.x + h, c.y)], st);
        }
        Btn::Max if maximized => {
            let o = s * 0.22;
            let back = Rect::from_min_max(pos2(c.x - h + o, c.y - h), pos2(c.x + h, c.y + h - o));
            let front = Rect::from_min_max(pos2(c.x - h, c.y - h + o), pos2(c.x + h - o, c.y + h));
            p.line_segment([back.left_top(), back.right_top()], st);
            p.line_segment([back.right_top(), back.right_bottom()], st);
            p.rect_stroke(front, Rounding::same(1.0), st);
        }
        Btn::Max => {
            p.rect_stroke(
                Rect::from_center_size(c, vec2(s - 0.5, s - 0.5)),
                Rounding::same(1.0),
                st,
            );
        }
        Btn::Close => {
            p.line_segment([pos2(c.x - h, c.y - h), pos2(c.x + h, c.y + h)], st);
            p.line_segment([pos2(c.x + h, c.y - h), pos2(c.x - h, c.y + h)], st);
        }
    }
}

/// 无边框窗口的边缘缩放热区（Windows / Linux；macOS 由系统处理）
pub fn resize_edges(
    ctx: &egui::Context,
    ui_state: &mut UiLocalState,
    is_fullscreen: bool,
    session_bar: bool,
) {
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
    if controls_rect(screen, session_bar).is_some_and(|r| r.contains(p)) {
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
