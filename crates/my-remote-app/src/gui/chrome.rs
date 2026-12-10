//! 独立远控桌面窗口的 40px Apple 风格一体化状态标题栏与无边框边缘缩放热区。
//!
//! - 多屏标签从左排列，右侧保留设备和连接状态
//! - Windows：右上角 46×40 标题栏按钮（关闭悬停为系统红 `#C42B1C`），左侧显示应用图标
//! - Linux（GNOME 风格）：右上角 24px 圆形按钮
//! - macOS：保留系统原生红黄绿按钮（透明标题栏 + 全尺寸内容视图），左侧留出 78px 安全区

use super::display_tabs::{self, PRIMARY_DISPLAY, TAB_HEIGHT, TAB_WIDTH};
use super::icons::{self, Icon};
use super::state::{UiLocalState, WindowCmd};
use super::theme::*;
use crate::engine::ConnectedSessionInfo;
use egui::{
    pos2, vec2, CursorIcon, Id, Order, Pos2, Rect, Rounding, Sense, Stroke, Ui, Vec2,
};
use my_remote_proto::LinkMode;
use winit::window::ResizeDirection;

/// 窗口化远控时的统一状态标题栏高度（macOS 无 NSToolbar 原生 32pt 标题栏配 34pt 居中对齐红绿灯，避免全屏白条；Win/Linux 40pt）
#[cfg(target_os = "macos")]
pub const SESSION_BAR_H: f32 = 34.0;
#[cfg(not(target_os = "macos"))]
pub const SESSION_BAR_H: f32 = 40.0;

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
const GNOME_SESSION_BTN: f32 = 24.0;
const GNOME_GAP: f32 = 8.0;
const GNOME_PAD: f32 = 12.0;

#[inline]
fn snap(v: f32, ppp: f32) -> f32 {
    (v * ppp).round() / ppp
}

/// 在给定区域登记「拖拽移动窗口 / 双击最大化」交互
fn drag_region(ui: &mut Ui, rect: Rect, id_salt: &str, ui_state: &mut UiLocalState) {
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
            pos2(screen.right(), screen.top() + SESSION_BAR_H),
        )),
        Chrome::Linux => {
            let w = GNOME_SESSION_BTN * 3.0 + GNOME_GAP * 2.0 + GNOME_PAD + 8.0;
            Some(Rect::from_min_max(
                pos2(screen.right() - w, screen.top()),
                pos2(screen.right(), screen.top() + SESSION_BAR_H),
            ))
        }
        Chrome::Mac => None,
    }
}

fn render_session_window_controls(ctx: &egui::Context, ui_state: &mut UiLocalState) {
    let screen = ctx.screen_rect();
    let Some(area) = controls_rect(screen) else {
        return;
    };

    egui::Area::new(Id::new("session_window_controls"))
        .order(Order::Foreground)
        .fixed_pos(area.min)
        .interactable(true)
        .show(ctx, |ui| {
            ui.allocate_rect(area, Sense::hover());
            match CHROME {
                Chrome::Windows => {
                    for (i, kind) in [Btn::Min, Btn::Max, Btn::Close].into_iter().enumerate() {
                        let x = screen.right() - WIN_BTN_W * (3 - i) as f32;
                        let r = Rect::from_min_size(
                            pos2(x, screen.top()),
                            vec2(WIN_BTN_W, SESSION_BAR_H),
                        );
                        win_button(ui, r, kind, ui_state);
                    }
                }
                Chrome::Linux => {
                    let cy = screen.top() + SESSION_BAR_H * 0.5;
                    for (i, kind) in [Btn::Min, Btn::Max, Btn::Close].into_iter().enumerate() {
                        let right = screen.right()
                            - GNOME_PAD
                            - (GNOME_SESSION_BTN + GNOME_GAP) * (2 - i) as f32;
                        let r = Rect::from_center_size(
                            pos2(right - GNOME_SESSION_BTN * 0.5, cy),
                            vec2(GNOME_SESSION_BTN, GNOME_SESSION_BTN),
                        );
                        gnome_button(ui, r, kind, ui_state, 8.0);
                    }
                }
                Chrome::Mac => {}
            }
        });
}

/// 窗口化远控时的 40px Apple 风格一体化状态标题栏
pub fn render_session_bar(
    ctx: &egui::Context,
    info: &ConnectedSessionInfo,
    ui_state: &mut UiLocalState,
    is_fullscreen: bool,
) {
    if is_fullscreen {
        return;
    }
    let ppp = ctx.pixels_per_point().max(1.0);
    let screen = ctx.screen_rect();
    let bar_rect = Rect::from_min_size(screen.min, vec2(screen.width(), SESSION_BAR_H));

    egui::Area::new(Id::new("remote_session_topbar"))
        .order(Order::Foreground)
        .fixed_pos(bar_rect.min)
        .interactable(true)
        .show(ctx, |ui| {
            {
                let p = ui.painter();
                p.rect_filled(bar_rect, Rounding::ZERO, SIDEBAR());
                let line_y = ((bar_rect.bottom() * ppp).round() - 0.5) / ppp;
                p.line_segment(
                    [pos2(bar_rect.left(), line_y), pos2(bar_rect.right(), line_y)],
                    Stroke::new(1.0 / ppp, BORDER()),
                );
            }

            // 标签和窗口按钮优先响应，标题栏空白处仍可拖动窗口。
            drag_region(ui, bar_rect, "session_bar", ui_state);

            let cy = snap(bar_rect.center().y, ppp);
            let left_pad = if CHROME == Chrome::Mac { 78.0 } else { 14.0 };
            let right_pad = match CHROME {
                Chrome::Windows => WIN_BTN_W * 3.0 + 10.0,
                Chrome::Linux => GNOME_SESSION_BTN * 3.0 + GNOME_GAP * 2.0 + GNOME_PAD + 12.0,
                Chrome::Mac => 14.0,
            };

            let mut left_content_x = snap(bar_rect.left() + left_pad, ppp);
            if CHROME != Chrome::Mac {
                let logo_r =
                    Rect::from_center_size(pos2(left_content_x + 8.0, cy), Vec2::splat(16.0));
                icons::paint_logo(ui.painter(), logo_r);
                left_content_x = snap(left_content_x + 26.0, ppp);
            }

            let right_limit = (bar_rect.right() - right_pad).max(left_content_x + 40.0);
            let tab_rect = |width| {
                Rect::from_min_size(
                    pos2(left_content_x, bar_rect.bottom() - TAB_HEIGHT),
                    vec2(width, TAB_HEIGHT),
                )
            };
            let mut has_tabs = false;
            if let Some(tabs) = ui_state.display_tabs.as_ref().filter(|t| t.visible(info)) {
                let width = tabs.strip_width(info, (right_limit - left_content_x - 150.0).max(0.0));
                if width > 0.0 {
                    tabs.render_styled(
                        ui,
                        tab_rect(width),
                        info,
                        &mut ui_state.display_tab_action,
                        false,
                    );
                    left_content_x = snap(left_content_x + width + 14.0, ppp);
                    has_tabs = true;
                }
            } else if ui_state.display_tabs.is_none() {
                let id = ui_state.remote_monitor_id.unwrap_or(PRIMARY_DISPLAY);
                if display_tabs::render_detached(ui, tab_rect(TAB_WIDTH), id) {
                    ui_state.window_cmd = Some(WindowCmd::Close);
                }
                left_content_x = snap(left_content_x + TAB_WIDTH + 14.0, ppp);
                has_tabs = true;
            }

            let p = ui.painter();

            // 居中状态标题簇：锁图标 + 主机名 + 虚拟 IP + 链路质量胶囊 [+ 只读]
            let (link_lbl, link_col) = match info.link_mode {
                LinkMode::LanDirect => ("局域网", GREEN()),
                LinkMode::P2pDirect => ("P2P 直连", GREEN()),
                LinkMode::MeshRelay { .. } | LinkMode::CloudRelay { .. } => ("中继", AMBER()),
                LinkMode::Connecting => ("连接中", ACCENT_TEXT()),
            };
            let bars_level = icons::rtt_level(Some(info.rtt_ms));

            let host_g = p.layout_no_wrap(info.host_name.clone(), semibold(12.5), TEXT());
            let ip_g = p.layout_no_wrap(info.host_ip.clone(), mono(11.0), TEXT_3());
            let link_g = p.layout_no_wrap(link_lbl.to_string(), semibold(11.0), link_col);
            let vo_g = info
                .view_only
                .then(|| p.layout_no_wrap("只读".to_string(), semibold(10.5), AMBER()));

            let lock_w = 12.0;
            let link_chip_w = 8.0 + 13.0 + 5.0 + link_g.size().x + 8.0;
            let vo_chip_w = vo_g.as_ref().map(|g| 6.0 + g.size().x + 12.0).unwrap_or(0.0);
            let avail_w = (right_limit - left_content_x).max(0.0);
            let show_ip = avail_w >= lock_w + 5.0 + host_g.size().x + 8.0 + ip_g.size().x + 10.0 + link_chip_w + vo_chip_w;
            let show_link = avail_w >= lock_w + 5.0 + host_g.size().x + 10.0 + link_chip_w;

            let mut cluster_w = lock_w + 5.0 + host_g.size().x;
            if show_ip {
                cluster_w += 8.0 + ip_g.size().x;
            }
            if show_link {
                cluster_w += 10.0 + link_chip_w;
            }
            cluster_w += vo_chip_w;

            let ideal_x = if has_tabs {
                right_limit - cluster_w
            } else {
                bar_rect.center().x - cluster_w * 0.5
            };
            let max_start_x = (right_limit - cluster_w).max(left_content_x);
            let start_x = snap(ideal_x.clamp(left_content_x, max_start_x), ppp);

            let cp = ui.painter().with_clip_rect(Rect::from_min_max(
                pos2(left_content_x, bar_rect.top()),
                pos2(right_limit.max(left_content_x), bar_rect.bottom()),
            ));

            let mut x = start_x;
            icons::paint(
                &cp,
                Rect::from_center_size(pos2(x + 6.0, cy), Vec2::splat(11.5)),
                Icon::Lock,
                TEXT_3(),
            );
            x += lock_w + 5.0;

            cp.galley(
                pos2(snap(x, ppp), snap(cy - host_g.size().y * 0.5, ppp)),
                host_g.clone(),
                TEXT(),
            );
            x += host_g.size().x;

            if show_ip {
                x += 8.0;
                cp.galley(
                    pos2(snap(x, ppp), snap(cy - ip_g.size().y * 0.5, ppp)),
                    ip_g.clone(),
                    TEXT_3(),
                );
                x += ip_g.size().x;
            }

            if show_link {
                x += 10.0;
                let chip_h = 20.0;
                let chip_r = Rect::from_min_size(
                    pos2(snap(x, ppp), snap(cy - chip_h * 0.5, ppp)),
                    vec2(link_chip_w, chip_h),
                );
                cp.rect_filled(
                    chip_r,
                    Rounding::same(chip_h * 0.5),
                    alpha(link_col, if is_light() { 26 } else { 36 }),
                );
                icons::signal_bars(
                    &cp,
                    Rect::from_min_size(pos2(chip_r.left() + 8.0, cy - 4.5), vec2(12.0, 9.0)),
                    bars_level,
                    link_col,
                    alpha(link_col, 72),
                );
                cp.galley(
                    pos2(
                        snap(chip_r.left() + 8.0 + 13.0 + 5.0, ppp),
                        snap(cy - link_g.size().y * 0.5, ppp),
                    ),
                    link_g,
                    link_col,
                );
                x += link_chip_w;
            }

            if let Some(vg) = vo_g {
                x += 6.0;
                let chip_h = 20.0;
                let w = vg.size().x + 12.0;
                let chip_r = Rect::from_min_size(
                    pos2(snap(x, ppp), snap(cy - chip_h * 0.5, ppp)),
                    vec2(w, chip_h),
                );
                cp.rect_filled(
                    chip_r,
                    Rounding::same(chip_h * 0.5),
                    alpha(AMBER(), if is_light() { 28 } else { 38 }),
                );
                cp.galley(
                    pos2(
                        snap(chip_r.center().x - vg.size().x * 0.5, ppp),
                        snap(cy - vg.size().y * 0.5, ppp),
                    ),
                    vg,
                    AMBER(),
                );
            }
        });

    render_session_window_controls(ctx, ui_state);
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
            Btn::Close => "关闭远控会话",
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
    let ppp = p.ctx().pixels_per_point().max(1.0);
    let px_center = |v: f32| ((v * ppp).floor() + 0.5) / ppp;
    let st = Stroke::new((1.0 / ppp).max(1.0_f32 / ppp), col);
    let h = (s * 0.5 * ppp).round() / ppp;
    let cx = px_center(c.x);
    let cy = px_center(c.y);
    match kind {
        Btn::Min => {
            p.line_segment([pos2(cx - h, cy), pos2(cx + h, cy)], st);
        }
        Btn::Max if maximized => {
            let o = (2.0_f32 / ppp).max((s * 0.22 * ppp).round() / ppp);
            let back = Rect::from_min_max(pos2(cx - h + o, cy - h), pos2(cx + h, cy + h - o));
            let front = Rect::from_min_max(pos2(cx - h, cy - h + o), pos2(cx + h - o, cy + h));
            p.line_segment([back.left_top(), back.right_top()], st);
            p.line_segment([back.right_top(), back.right_bottom()], st);
            p.rect_stroke(front, Rounding::same(1.0), st);
        }
        Btn::Max => {
            let r = Rect::from_min_max(pos2(cx - h, cy - h), pos2(cx + h, cy + h));
            p.rect_stroke(r, Rounding::same(1.0), st);
        }
        Btn::Close => {
            let diag = Stroke::new(1.15_f32, col);
            p.line_segment([pos2(c.x - h, c.y - h), pos2(c.x + h, c.y + h)], diag);
            p.line_segment([pos2(c.x + h, c.y - h), pos2(c.x - h, c.y + h)], diag);
        }
    }
}

/// 远控无边框窗口的边缘缩放热区（Windows / Linux；macOS 由系统处理）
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
