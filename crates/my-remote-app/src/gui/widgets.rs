//! 远控桌面悬浮胶囊（HUD）与统计/显示浮层专用轻量控件库
//! 1:1 严格对齐 ui_preview.html 设计规范。

use super::icons::{self, Icon};
use super::theme::*;
use egui::{
    epaint::Shadow,
    text::{LayoutJob, TextWrapping},
    vec2, Align2, Color32, CursorIcon, FontId, Galley, Painter, Pos2, Rect, Response, Rounding,
    Sense, Shape, Stroke, TextFormat, Ui, Vec2,
};
use std::sync::Arc;
use std::time::Duration;

// ───────────────────────────── 文本工具 ─────────────────────────────

/// 单行排版并在超出宽度时以省略号截断
pub fn galley_truncated(
    p: &Painter,
    text: &str,
    font: FontId,
    color: Color32,
    max_w: f32,
) -> Arc<Galley> {
    let mut job = LayoutJob::single_section(
        text.to_owned(),
        TextFormat {
            font_id: font,
            color,
            ..Default::default()
        },
    );
    job.wrap = TextWrapping {
        max_width: max_w.max(8.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    p.layout_job(job)
}

/// 自绘标签：不可选中、可截断
pub fn text(ui: &mut Ui, s: &str, font: FontId, color: Color32) -> Response {
    ui.add(
        egui::Label::new(egui::RichText::new(s).font(font).color(color))
            .selectable(false)
            .truncate(true),
    )
}

/// 自动换行段落
pub fn para(ui: &mut Ui, s: &str, font: FontId, color: Color32) -> Response {
    ui.add(
        egui::Label::new(egui::RichText::new(s).font(font).color(color))
            .selectable(false)
            .wrap(true),
    )
}

pub fn icon_at(ui: &mut Ui, icon: Icon, size: f32, color: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    if ui.is_rect_visible(rect) {
        icons::paint(ui.painter(), rect, icon, color);
    }
    resp
}

/// 带快捷键提示的精致 Tooltip（长诊断文案自动换行，避免被单行截断省略）
pub fn tip(resp: Response, title: &str, shortcut: Option<&str>) -> Response {
    resp.on_hover_ui(|ui| {
        ui.set_max_width(360.0);
        if title.chars().count() > 24 {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                para(ui, title, font(12.5), TEXT());
                if let Some(k) = shortcut {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new("快捷键").font(font(11.0)).color(TEXT_3()),
                            )
                            .selectable(false),
                        );
                        kbd(ui, k);
                    });
                }
            });
        } else {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.add(
                    egui::Label::new(egui::RichText::new(title).font(font(12.5)).color(TEXT()))
                        .selectable(false),
                );
                if let Some(k) = shortcut {
                    kbd(ui, k);
                }
            });
        }
    })
}

/// 键帽样式快捷键标记
pub fn kbd(ui: &mut Ui, k: &str) {
    let g = ui
        .painter()
        .layout_no_wrap(k.to_string(), font(11.0), TEXT_2());
    let size = vec2(g.size().x + 10.0, 18.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        Rounding::same(5.0),
        INSET(),
        Stroke::new(1.0_f32, inset_border()),
    );
    p.galley(rect.center() - g.size() * 0.5, g, TEXT_2());
}

// ───────────────────────────── 按钮 ─────────────────────────────

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Primary,
    Secondary,
    Ghost,
    Danger,
    DangerSolid,
    Warning,
}

pub struct Btn<'a> {
    label: &'a str,
    icon: Option<Icon>,
    tone: Tone,
    height: f32,
    min_width: f32,
    full_width: bool,
    enabled: bool,
    font_size: f32,
    pill: bool,
    selected: bool,
    tint: Option<Color32>,
}

#[allow(dead_code)]
impl<'a> Btn<'a> {
    pub fn new(label: &'a str, tone: Tone) -> Self {
        Self {
            label,
            icon: None,
            tone,
            height: 34.0,
            min_width: 0.0,
            full_width: false,
            enabled: true,
            font_size: 13.0,
            pill: false,
            selected: false,
            tint: None,
        }
    }
    pub fn danger_solid(label: &'a str) -> Self {
        Self::new(label, Tone::DangerSolid)
    }
    pub fn icon(mut self, icon: Icon) -> Self {
        self.icon = Some(icon);
        self
    }
    pub fn height(mut self, h: f32) -> Self {
        self.height = h;
        self
    }
    pub fn size(mut self, s: f32) -> Self {
        self.font_size = s;
        self
    }
    pub fn pill(mut self) -> Self {
        self.pill = true;
        self
    }

    pub fn show(self, ui: &mut Ui) -> Response {
        let fid = semibold(self.font_size);
        let galley = ui
            .painter()
            .layout_no_wrap(self.label.to_string(), fid, Color32::PLACEHOLDER);
        let icon_sz = if self.font_size >= 12.5 { 15.0 } else { 14.0 };
        let gap = if self.label.is_empty() { 0.0 } else { 7.0 };
        let content_w = galley.size().x + self.icon.map(|_| icon_sz + gap).unwrap_or(0.0);
        let pad = if self.height >= 34.0 {
            14.0
        } else if self.height >= 30.0 {
            12.0
        } else {
            10.0
        };
        let mut w = (content_w + pad * 2.0).max(self.min_width);
        if self.full_width {
            w = w.max(ui.available_width());
        }
        let sense = if self.enabled {
            Sense::click()
        } else {
            Sense::hover()
        };
        let (rect, resp) = ui.allocate_exact_size(vec2(w, self.height), sense);
        if !ui.is_rect_visible(rect) {
            return resp;
        }
        let hovered = self.enabled && resp.hovered();
        let pressed = self.enabled && resp.is_pointer_button_down_on();
        let ht = ui
            .ctx()
            .animate_bool_with_time(resp.id.with("btn_hover"), hovered, 0.12);
        let rounding = if self.pill {
            Rounding::same(self.height * 0.5)
        } else {
            Rounding::same(R_CTRL)
        };

        let tint = self.tint.unwrap_or(ACCENT());
        let (mut fill, mut stroke, mut fg) = match self.tone {
            Tone::Primary => (
                if pressed { ACCENT_LO() } else { ACCENT() },
                Stroke::NONE,
                Color32::WHITE,
            ),
            Tone::Secondary => (
                if pressed {
                    if is_light() { BORDER_SOFT() } else { INSET() }
                } else {
                    mix(SURFACE(), RAISED(), ht)
                },
                Stroke::new(1.0_f32, mix(BORDER(), BORDER_STRONG(), ht)),
                TEXT(),
            ),
            Tone::Ghost => (
                hl((ht * 14.0 + if pressed { 8.0 } else { 0.0 }) as u8),
                Stroke::NONE,
                mix(TEXT_2(), TEXT(), ht),
            ),
            Tone::Danger => (
                alpha(RED(), (36.0 + 18.0 * ht + if pressed { 14.0 } else { 0.0 }) as u8),
                Stroke::new(1.0_f32, alpha(RED(), (76.0 + 40.0 * ht) as u8)),
                RED(),
            ),
            Tone::DangerSolid => (
                if pressed {
                    RED_DEEP()
                } else {
                    mix(RED(), Color32::WHITE, ht * 0.10)
                },
                Stroke::NONE,
                Color32::WHITE,
            ),
            Tone::Warning => (
                alpha(AMBER(), (34.0 + 18.0 * ht) as u8),
                Stroke::new(1.0_f32, alpha(AMBER(), (84.0 + 36.0 * ht) as u8)),
                AMBER(),
            ),
        };
        if self.selected {
            fill = mix(alpha(tint, 36), alpha(tint, 52), ht);
            stroke = Stroke::new(1.0_f32, alpha(tint, 110));
            fg = lift(tint, 0.20);
        }
        if !self.enabled {
            fill = match self.tone {
                Tone::Primary => mix(INSET(), ACCENT(), if is_light() { 0.16 } else { 0.28 }),
                Tone::Secondary => INSET(),
                _ => Color32::TRANSPARENT,
            };
            stroke = match self.tone {
                Tone::Secondary => Stroke::new(1.0_f32, BORDER()),
                _ => Stroke::NONE,
            };
            fg = match self.tone {
                Tone::Primary => {
                    if is_light() {
                        alpha(ACCENT(), 155)
                    } else {
                        alpha(Color32::WHITE, 145)
                    }
                }
                _ => TEXT_3(),
            };
        }

        let p = ui.painter();
        if self.enabled && self.tone == Tone::Primary {
            let sh = Shadow {
                offset: vec2(0.0, 4.0),
                blur: 14.0,
                spread: 0.0,
                color: alpha(
                    ACCENT(),
                    ((if is_light() { 64.0 } else { 88.0 }) + 28.0 * ht) as u8,
                ),
            };
            p.add(Shape::mesh(sh.tessellate(rect, rounding)));
        }
        if self.enabled && self.tone == Tone::Primary && !pressed && !self.selected {
            let top_c = mix(ACCENT_HI(), Color32::WHITE, ht * 0.08);
            let bot_c = mix(ACCENT(), ACCENT_HI(), ht * 0.22);
            icons::rrect_gradient(p, rect, rounding.nw, |pt| {
                let t = ((pt.y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0);
                mix(top_c, bot_c, t)
            });
            p.line_segment(
                [
                    rect.left_top() + vec2(rounding.nw * 0.65, 0.8),
                    rect.right_top() + vec2(-rounding.ne * 0.65, 0.8),
                ],
                Stroke::new(1.0_f32, alpha(Color32::WHITE, 64)),
            );
        } else {
            p.rect(rect, rounding, fill, stroke);
            if self.tone == Tone::Secondary && self.enabled {
                p.line_segment(
                    [
                        rect.left_top() + vec2(rounding.nw * 0.65, 1.0),
                        rect.right_top() + vec2(-rounding.ne * 0.65, 1.0),
                    ],
                    Stroke::new(1.0_f32, sheen(15)),
                );
            }
        }

        let ppp = ui.ctx().pixels_per_point().max(1.0);
        let mut x = ((rect.center().x - content_w * 0.5) * ppp).round() / ppp;
        let cy = (rect.center().y * ppp).round() / ppp;
        if let Some(ic) = self.icon {
            let ic_col = match (self.tone, self.tint) {
                (Tone::Ghost | Tone::Secondary, Some(t)) if !self.selected => {
                    if self.enabled {
                        t
                    } else {
                        TEXT_3()
                    }
                }
                _ => fg,
            };
            icons::paint(
                p,
                Rect::from_center_size(Pos2::new(x + icon_sz * 0.5, cy), Vec2::splat(icon_sz)),
                ic,
                ic_col,
            );
            x += icon_sz + gap;
        }
        let gpos = Pos2::new(
            (x * ppp).round() / ppp,
            ((cy - galley.size().y * 0.5) * ppp).round() / ppp,
        );
        p.galley(gpos, galley, fg);

        if hovered {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        resp
    }
}

/// 方形图标按钮（Ghost 风格）
#[allow(dead_code)]
pub fn icon_button(ui: &mut Ui, icon: Icon, side: f32, color: Color32, active: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(side), Sense::click());
    if !ui.is_rect_visible(rect) {
        return resp;
    }
    let hovered = resp.hovered();
    let ht = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("ib_hover"), hovered, 0.12);
    let p = ui.painter();
    let rounding = Rounding::same((side * 0.28).min(R_CTRL));
    if active {
        p.rect(
            rect,
            rounding,
            alpha(ACCENT(), 38),
            Stroke::new(1.0_f32, alpha(ACCENT(), 96)),
        );
    } else if ht > 0.01 {
        p.rect_filled(rect, rounding, hl((ht * 16.0) as u8));
    }
    let ic_col = if active {
        ACCENT_TEXT()
    } else {
        mix(color, TEXT(), ht * 0.7)
    };
    let isz = (side * 0.56).round().clamp(12.0, 18.0);
    icons::paint(
        p,
        Rect::from_center_size(rect.center(), Vec2::splat(isz)),
        icon,
        ic_col,
    );
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

// ───────────────────────────── 开关 ─────────────────────────────

/// 34×20 胶囊开关（严格匹配 ui_preview.html `.tog`）
#[allow(dead_code)]
pub fn paint_toggle(ui: &Ui, rect: Rect, id: egui::Id, on: bool, hovered: bool) {
    let t = ui.ctx().animate_bool_with_time(id, on, 0.15);
    let p = ui.painter();
    let r = rect.height() * 0.5;
    let off_track = if hovered {
        lift(BORDER_STRONG(), 0.08)
    } else {
        BORDER_STRONG()
    };
    let on_track = if hovered { ACCENT_HI() } else { ACCENT() };
    let track = mix(off_track, on_track, t);
    p.rect_filled(rect, Rounding::same(r), track);

    let knob_r = (rect.height() * 0.5 - 2.0).max(5.0);
    let kx = egui::lerp((rect.left() + r)..=(rect.right() - r), t);
    let c = Pos2::new(kx, rect.center().y);
    p.circle_filled(c + vec2(0.0, 1.0), knob_r, Color32::from_black_alpha(64));
    p.circle_filled(c, knob_r, Color32::WHITE);
}

/// 整行可点击的「图标 + 标题 + 副标题 …… 开关」设置项（用于远控显示浮层面板）
#[allow(dead_code)]
pub fn toggle_row(
    ui: &mut Ui,
    icon: Icon,
    title: &str,
    subtitle: Option<&str>,
    on: &mut bool,
) -> Response {
    let h = if subtitle.is_some() { 38.0 } else { 28.0 };
    let w = ui.available_width();
    let (rect, mut resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let p = ui.painter();
        if hovered {
            p.rect_filled(
                rect.expand2(vec2(6.0, 2.0)),
                Rounding::same(8.0),
                hl(8),
            );
        }
        let ic_col = if *on { ACCENT_TEXT() } else { TEXT_3() };
        icons::paint(
            p,
            Rect::from_center_size(Pos2::new(rect.left() + 8.0, rect.center().y), Vec2::splat(15.0)),
            icon,
            ic_col,
        );
        let tx = rect.left() + 24.0;
        let toggle_rect = Rect::from_center_size(
            Pos2::new(rect.right() - 17.0, rect.center().y),
            vec2(34.0, 20.0),
        );
        let max_w = toggle_rect.left() - tx - 8.0;
        let tg = galley_truncated(p, title, semibold(13.0), TEXT(), max_w);
        if let Some(sub) = subtitle {
            let sg = galley_truncated(p, sub, font(11.0), TEXT_3(), max_w);
            let total = tg.size().y + sg.size().y + 1.0;
            let top = rect.center().y - total * 0.5;
            p.galley(Pos2::new(tx, top), tg.clone(), TEXT());
            p.galley(Pos2::new(tx, top + tg.size().y + 1.0), sg, TEXT_3());
        } else {
            p.galley(Pos2::new(tx, rect.center().y - tg.size().y * 0.5), tg, TEXT());
        }
        paint_toggle(ui, toggle_rect, resp.id.with("knob"), *on, hovered);
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

// ───────────────────────────── 徽章 / 状态 ─────────────────────────────

#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub enum Lead {
    None,
    Dot,
    Icon(Icon),
    Bars(u8),
}

/// 胶囊状态徽章（严格对齐 ui_preview.html `.badge`：22px 高、无边框、14% 柔和淡底、600 字重）
#[allow(dead_code)]
pub fn badge(ui: &mut Ui, lead: Lead, s: &str, color: Color32) -> Response {
    let h = 22.0;
    let g = ui
        .painter()
        .layout_no_wrap(s.to_string(), semibold(11.5), color);
    let lead_w = match lead {
        Lead::None => 0.0,
        Lead::Dot => 12.0,
        Lead::Icon(_) => 18.0,
        Lead::Bars(_) => 20.0,
    };
    let w = g.size().x + lead_w + 18.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg_a = if is_light() { 28 } else { 36 };
        p.rect_filled(rect, Rounding::same(h * 0.5), alpha(color, bg_a));
        let mut x = rect.left() + 9.0;
        let cy = rect.center().y;
        match lead {
            Lead::None => {}
            Lead::Dot => {
                p.circle_filled(Pos2::new(x + 3.0, cy), 5.5, alpha(color, 44));
                p.circle_filled(Pos2::new(x + 3.0, cy), 3.0, color);
                x += 12.0;
            }
            Lead::Icon(ic) => {
                icons::paint(
                    p,
                    Rect::from_center_size(Pos2::new(x + 6.0, cy), Vec2::splat(12.0)),
                    ic,
                    color,
                );
                x += 18.0;
            }
            Lead::Bars(level) => {
                icons::signal_bars(
                    p,
                    Rect::from_min_size(Pos2::new(x, cy - 5.0), vec2(14.0, 10.0)),
                    level,
                    color,
                    alpha(color, 64),
                );
                x += 20.0;
            }
        }
        p.galley(Pos2::new(x, cy - g.size().y * 0.5), g, color);
    }
    resp
}

/// 带光晕的状态圆点；`pulse` 时绘制扩散波纹（自动请求低频重绘）
pub fn glow_dot(ui: &Ui, center: Pos2, r: f32, color: Color32, pulse: bool) {
    let p = ui.painter();
    if pulse {
        let t = (ui.input(|i| i.time) % 1.8 / 1.8) as f32;
        let rr = r + 1.0 + t * r * 2.4;
        p.circle_stroke(
            center,
            rr,
            Stroke::new(1.2_f32, alpha(color, ((1.0 - t) * 150.0) as u8)),
        );
        ui.ctx().request_repaint_after(Duration::from_millis(40));
    }
    p.circle_filled(center, r * 2.0, alpha(color, 36));
    p.circle_filled(center, r, color);
}

/// 细分隔线
#[allow(dead_code)]
pub fn divider(ui: &mut Ui, pad_y: f32) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, pad_y * 2.0 + 1.0), Sense::hover());
    ui.painter().line_segment(
        [
            Pos2::new(rect.left(), rect.center().y),
            Pos2::new(rect.right(), rect.center().y),
        ],
        Stroke::new(1.0_f32, BORDER()),
    );
}

/// 将任意 Align2 锚点文本绘制到 painter
pub fn paint_text(
    p: &Painter,
    pos: Pos2,
    anchor: Align2,
    s: &str,
    font: FontId,
    color: Color32,
) -> Rect {
    p.text(pos, anchor, s, font, color)
}
