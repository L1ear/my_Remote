//! 自绘原生控件库：按钮 / 动画开关 / 分段控件 / 徽章 / 输入框 / 复制按钮 / 进度环

use super::icons::{self, Icon};
use super::theme::*;
use egui::{
    epaint::Shadow,
    text::{LayoutJob, TextWrapping},
    vec2, Align, Align2, Color32, CursorIcon, FontId, Frame, Galley, Key, Layout, Margin, Painter,
    Pos2, Rect, Response, Rounding, Sense, Shape, Stroke, TextFormat, Ui, Vec2,
};
use std::hash::Hash;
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

/// 带快捷键提示的精致 Tooltip
pub fn tip(resp: Response, title: &str, shortcut: Option<&str>) -> Response {
    resp.on_hover_ui(|ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            text(ui, title, font(12.5), TEXT());
            if let Some(k) = shortcut {
                kbd(ui, k);
            }
        });
    })
}

/// 键帽样式快捷键标记
pub fn kbd(ui: &mut Ui, k: &str) {
    let g = ui
        .painter()
        .layout_no_wrap(k.to_string(), mono(11.0), TEXT_2());
    let size = vec2(g.size().x + 12.0, 18.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        Rounding::same(5.0),
        RAISED(),
        Stroke::new(1.0_f32, BORDER_STRONG()),
    );
    p.line_segment(
        [
            rect.left_bottom() + vec2(3.0, -0.5),
            rect.right_bottom() + vec2(-3.0, -0.5),
        ],
        Stroke::new(1.0_f32, Color32::from_black_alpha(shadow_alpha(120))),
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
    pub fn primary(label: &'a str) -> Self {
        Self::new(label, Tone::Primary)
    }
    pub fn secondary(label: &'a str) -> Self {
        Self::new(label, Tone::Secondary)
    }
    pub fn ghost(label: &'a str) -> Self {
        Self::new(label, Tone::Ghost)
    }
    pub fn danger(label: &'a str) -> Self {
        Self::new(label, Tone::Danger)
    }
    pub fn warning(label: &'a str) -> Self {
        Self::new(label, Tone::Warning)
    }
    pub fn icon(mut self, icon: Icon) -> Self {
        self.icon = Some(icon);
        self
    }
    pub fn height(mut self, h: f32) -> Self {
        self.height = h;
        self
    }
    pub fn min_width(mut self, w: f32) -> Self {
        self.min_width = w;
        self
    }
    pub fn full_width(mut self) -> Self {
        self.full_width = true;
        self
    }
    pub fn enabled(mut self, e: bool) -> Self {
        self.enabled = e;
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
    pub fn selected(mut self, s: bool) -> Self {
        self.selected = s;
        self
    }
    /// 选中态 / Ghost 图标强调色
    pub fn tint(mut self, c: Color32) -> Self {
        self.tint = Some(c);
        self
    }

    pub fn show(self, ui: &mut Ui) -> Response {
        let strong = matches!(self.tone, Tone::Primary | Tone::Danger | Tone::Warning);
        let fid = if strong || self.selected {
            bold(self.font_size)
        } else {
            font(self.font_size)
        };
        let galley = ui
            .painter()
            .layout_no_wrap(self.label.to_string(), fid, Color32::PLACEHOLDER);
        let icon_sz = (self.font_size + 2.5).round();
        let gap = if self.label.is_empty() { 0.0 } else { 7.0 };
        let content_w =
            galley.size().x + self.icon.map(|_| icon_sz + gap).unwrap_or(0.0);
        let pad = if self.height >= 34.0 { 16.0 } else { 11.0 };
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
                if pressed {
                    ACCENT_LO()
                } else {
                    mix(ACCENT(), ACCENT_HI(), ht * 0.45)
                },
                Stroke::new(1.0_f32, alpha(ACCENT_HI(), (60.0 + 60.0 * ht) as u8)),
                Color32::WHITE,
            ),
            Tone::Secondary => (
                if pressed {
                    if is_light() { BORDER() } else { Color32::from_rgb(22, 30, 44) }
                } else {
                    mix(RAISED(), if is_light() { BORDER_SOFT() } else { Color32::from_rgb(35, 47, 69) }, ht)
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
                if pressed {
                    Color32::from_rgb(185, 28, 28)
                } else {
                    mix(RED_DEEP(), RED(), ht)
                },
                Stroke::new(1.0_f32, alpha(RED(), (90.0 + 80.0 * ht) as u8)),
                Color32::WHITE,
            ),
            Tone::Warning => (
                if pressed {
                    Color32::from_rgb(217, 119, 6)
                } else {
                    mix(AMBER(), Color32::from_rgb(251, 191, 36), ht * 0.6)
                },
                Stroke::new(1.0_f32, alpha(Color32::from_rgb(252, 211, 77), 120)),
                Color32::from_rgb(28, 18, 2),
            ),
        };
        if self.selected {
            fill = mix(alpha(tint, 40), alpha(tint, 58), ht);
            stroke = Stroke::new(1.0_f32, alpha(tint, 130));
            fg = lift(tint, 0.25);
        }
        if !self.enabled {
            fill = fill.gamma_multiply(0.45);
            stroke.color = stroke.color.gamma_multiply(0.45);
            fg = fg.gamma_multiply(0.45);
        }

        let p = ui.painter();
        // 主按钮 / 危险按钮悬停辉光
        if self.enabled && matches!(self.tone, Tone::Primary | Tone::Danger) && ht > 0.01 {
            let glow_c = if self.tone == Tone::Primary { ACCENT() } else { RED() };
            let sh = Shadow {
                offset: vec2(0.0, 4.0),
                blur: 16.0,
                spread: 0.0,
                color: alpha(glow_c, (70.0 * ht) as u8),
            };
            p.add(Shape::mesh(sh.tessellate(rect, rounding)));
        }
        p.rect(rect, rounding, fill, stroke);
        if strong && self.enabled {
            // 顶部内高光，营造立体质感
            let hl = Rect::from_min_max(
                rect.left_top() + vec2(rounding.nw * 0.6, 1.0),
                rect.right_top() + vec2(-rounding.ne * 0.6, 1.8),
            );
            p.rect_filled(hl, Rounding::same(1.0), alpha(Color32::WHITE, 38));
        }

        let mut x = rect.center().x - content_w * 0.5;
        let cy = rect.center().y;
        if let Some(ic) = self.icon {
            let ic_col = match (self.tone, self.tint) {
                (Tone::Ghost | Tone::Secondary, Some(t)) if !self.selected => {
                    if self.enabled {
                        t
                    } else {
                        t.gamma_multiply(0.45)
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
        let gpos = Pos2::new(x, cy - galley.size().y * 0.5);
        p.galley(gpos, galley, fg);

        if hovered {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        resp
    }
}

/// 方形图标按钮（Ghost 风格）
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
            alpha(ACCENT(), 46),
            Stroke::new(1.0_f32, alpha(ACCENT(), 120)),
        );
    } else if ht > 0.01 {
        p.rect_filled(rect, rounding, hl((ht * 16.0) as u8));
    }
    let ic_col = if active {
        ACCENT_HI()
    } else {
        mix(color, TEXT(), ht * 0.7)
    };
    let isz = (side * 0.56).round();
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

/// 一键复制按钮（点击后短暂显示绿色对勾）
pub fn copy_button(ui: &mut Ui, id_salt: impl Hash, value: &str, side: f32) -> Response {
    let id = ui.make_persistent_id(id_salt).with("copy_t");
    let now = ui.input(|i| i.time);
    let last: f64 = ui.ctx().data(|d| d.get_temp(id).unwrap_or(-10.0));
    let fresh = now - last < 1.4;
    let resp = if fresh {
        icon_button(ui, Icon::Check, side, GREEN(), false)
    } else {
        icon_button(ui, Icon::Copy, side, TEXT_3(), false)
    };
    if resp.clicked() {
        ui.ctx().output_mut(|o| o.copied_text = value.to_string());
        ui.ctx().data_mut(|d| d.insert_temp(id, now));
        ui.ctx().request_repaint_after(Duration::from_millis(1450));
    }
    let label = if fresh { "已复制到剪贴板" } else { "复制" };
    resp.on_hover_text(label)
}

// ───────────────────────────── 开关 / 分段控件 ─────────────────────────────

fn paint_toggle(ui: &Ui, rect: Rect, id: egui::Id, on: bool, hovered: bool) {
    let t = ui.ctx().animate_bool_with_time(id, on, 0.16);
    let p = ui.painter();
    let r = rect.height() * 0.5;
    let off_track = if hovered {
        if is_light() { Color32::from_rgb(186, 198, 214) } else { Color32::from_rgb(52, 64, 88) }
    } else {
        if is_light() { Color32::from_rgb(203, 213, 225) } else { Color32::from_rgb(42, 52, 72) }
    };
    let on_track = if hovered { ACCENT_HI() } else { ACCENT() };
    let track = mix(off_track, on_track, t);
    if t > 0.01 {
        let sh = Shadow {
            offset: Vec2::ZERO,
            blur: 10.0,
            spread: 0.0,
            color: alpha(ACCENT(), (60.0 * t) as u8),
        };
        p.add(Shape::mesh(sh.tessellate(rect, Rounding::same(r))));
    }
    p.rect(
        rect,
        Rounding::same(r),
        track,
        Stroke::new(1.0_f32, alpha(Color32::WHITE, (14.0 + 20.0 * t) as u8)),
    );
    let kx = egui::lerp((rect.left() + r)..=(rect.right() - r), t);
    let c = Pos2::new(kx, rect.center().y);
    p.circle_filled(c + vec2(0.0, 1.0), r - 2.2, Color32::from_black_alpha(70));
    p.circle_filled(c, r - 2.6, Color32::WHITE);
}

/// 整行可点击的「图标 + 标题 + 副标题 …… 开关」设置项
pub fn toggle_row(
    ui: &mut Ui,
    icon: Icon,
    title: &str,
    subtitle: Option<&str>,
    on: &mut bool,
) -> Response {
    let h = if subtitle.is_some() { 38.0 } else { 30.0 };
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
                rect.expand2(vec2(6.0, 1.0)),
                Rounding::same(8.0),
                hl(8),
            );
        }
        let ic_col = if *on { ACCENT_HI() } else { TEXT_3() };
        icons::paint(
            p,
            Rect::from_center_size(Pos2::new(rect.left() + 8.0, rect.center().y), Vec2::splat(15.0)),
            icon,
            ic_col,
        );
        let tx = rect.left() + 24.0;
        let toggle_rect = Rect::from_center_size(
            Pos2::new(rect.right() - 19.0, rect.center().y),
            vec2(38.0, 22.0),
        );
        let max_w = toggle_rect.left() - tx - 8.0;
        let tg = galley_truncated(p, title, font(13.0), TEXT(), max_w);
        if let Some(sub) = subtitle {
            let sg = galley_truncated(p, sub, font(11.0), TEXT_3(), max_w);
            let total = tg.size().y + sg.size().y;
            let top = rect.center().y - total * 0.5;
            p.galley(Pos2::new(tx, top), tg.clone(), TEXT());
            p.galley(Pos2::new(tx, top + tg.size().y), sg, TEXT_3());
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

/// 分段控件（胶囊轨道 + 抬升滑块，滑块位置平滑动画）
pub fn segmented<T: PartialEq + Copy>(
    ui: &mut Ui,
    id_salt: impl Hash,
    value: &mut T,
    options: &[(T, Option<Icon>, &str)],
    width: f32,
    height: f32,
) -> bool {
    let id = ui.make_persistent_id(id_salt);
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let n = options.len().max(1);
    let pad = 3.0;
    let seg_w = (rect.width() - pad * 2.0) / n as f32;
    let sel_idx = options
        .iter()
        .position(|(v, _, _)| *v == *value)
        .unwrap_or(0);
    let pos = ui
        .ctx()
        .animate_value_with_time(id.with("thumb"), sel_idx as f32, 0.18);

    let mut changed = false;
    let mut hovers = vec![false; n];
    for (i, (v, _, _)) in options.iter().enumerate() {
        let seg = Rect::from_min_size(
            Pos2::new(rect.left() + pad + seg_w * i as f32, rect.top() + pad),
            vec2(seg_w, rect.height() - pad * 2.0),
        );
        let r = ui.interact(seg, id.with(i), Sense::click());
        hovers[i] = r.hovered();
        if r.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if r.clicked() && *v != *value {
            *value = *v;
            changed = true;
        }
    }

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let outer_r = Rounding::same(R_CTRL + 1.0);
        p.rect(rect, outer_r, INSET(), Stroke::new(1.0_f32, BORDER_SOFT()));
        let thumb = Rect::from_min_size(
            Pos2::new(rect.left() + pad + seg_w * pos, rect.top() + pad),
            vec2(seg_w, rect.height() - pad * 2.0),
        );
        let sh = Shadow {
            offset: vec2(0.0, 2.0),
            blur: 8.0,
            spread: 0.0,
            color: Color32::from_black_alpha(shadow_alpha(90)),
        };
        p.add(Shape::mesh(sh.tessellate(thumb, Rounding::same(R_CTRL - 1.0))));
        p.rect(
            thumb,
            Rounding::same(R_CTRL - 1.0),
            if is_light() { SURFACE() } else { Color32::from_rgb(34, 46, 68) },
            Stroke::new(1.0_f32, BORDER_STRONG()),
        );
        p.line_segment(
            [
                thumb.left_top() + vec2(6.0, 1.0),
                thumb.right_top() + vec2(-6.0, 1.0),
            ],
            Stroke::new(1.0_f32, sheen(22)),
        );
        for (i, (_, ic, label)) in options.iter().enumerate() {
            let seg = Rect::from_min_size(
                Pos2::new(rect.left() + pad + seg_w * i as f32, rect.top() + pad),
                vec2(seg_w, rect.height() - pad * 2.0),
            );
            let active_t = (1.0 - (pos - i as f32).abs()).clamp(0.0, 1.0);
            let base = if hovers[i] { TEXT() } else { TEXT_2() };
            let col = mix(base, TEXT(), active_t);
            let fid = if active_t > 0.5 {
                bold(12.5)
            } else {
                font(12.5)
            };
            let g = galley_truncated(
                p,
                label,
                fid,
                col,
                seg_w - if ic.is_some() { 34.0 } else { 14.0 },
            );
            let isz = 14.0;
            let cw = g.size().x + if ic.is_some() { isz + 6.0 } else { 0.0 };
            let mut x = seg.center().x - cw * 0.5;
            if let Some(icon) = ic {
                let ic_col = mix(base, ACCENT_HI(), active_t);
                icons::paint(
                    p,
                    Rect::from_center_size(Pos2::new(x + isz * 0.5, seg.center().y), Vec2::splat(isz)),
                    *icon,
                    ic_col,
                );
                x += isz + 6.0;
            }
            p.galley(Pos2::new(x, seg.center().y - g.size().y * 0.5), g, col);
        }
    }
    changed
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

/// 胶囊状态徽章
pub fn badge(ui: &mut Ui, lead: Lead, s: &str, color: Color32) -> Response {
    let h = 22.0;
    let g = ui
        .painter()
        .layout_no_wrap(s.to_string(), font(11.5), color);
    let lead_w = match lead {
        Lead::None => 0.0,
        Lead::Dot => 12.0,
        Lead::Icon(_) => 17.0,
        Lead::Bars(_) => 17.0,
    };
    let w = g.size().x + lead_w + 18.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect(
            rect,
            Rounding::same(h * 0.5),
            alpha(color, 26),
            Stroke::new(1.0_f32, alpha(color, 64)),
        );
        let mut x = rect.left() + 9.0;
        let cy = rect.center().y;
        match lead {
            Lead::None => {}
            Lead::Dot => {
                p.circle_filled(Pos2::new(x + 3.0, cy), 5.5, alpha(color, 50));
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
                x += 17.0;
            }
            Lead::Bars(level) => {
                icons::signal_bars(
                    p,
                    Rect::from_min_size(Pos2::new(x, cy - 5.5), vec2(12.0, 10.0)),
                    level,
                    color,
                    alpha(color, 60),
                );
                x += 17.0;
            }
        }
        p.galley(Pos2::new(x, cy - g.size().y * 0.5), g, color);
    }
    resp
}

/// 中性细标签（如 NAT 类型）
pub fn tag(ui: &mut Ui, s: &str) -> Response {
    let g = ui.painter().layout_no_wrap(s.to_string(), font(11.0), TEXT_3());
    let (rect, resp) = ui.allocate_exact_size(vec2(g.size().x + 14.0, 20.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect(
            rect,
            Rounding::same(6.0),
            hl(6),
            Stroke::new(1.0_f32, BORDER_SOFT()),
        );
        p.galley(rect.center() - g.size() * 0.5, g, TEXT_3());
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
    p.circle_filled(center, r * 2.1, alpha(color, 34));
    p.circle_filled(center, r, color);
}

/// 旋转进度环
pub fn progress_ring(ui: &Ui, center: Pos2, radius: f32, color: Color32) {
    let p = ui.painter();
    let t = ui.input(|i| i.time) as f32;
    p.circle_stroke(center, radius, Stroke::new(3.0_f32, alpha(color, 34)));
    let start = t * 4.2;
    let sweep = 1.4 + 0.9 * (t * 1.7).sin();
    let n = 40;
    let pts: Vec<Pos2> = (0..=n)
        .map(|i| {
            let a = start + sweep * i as f32 / n as f32;
            center + vec2(a.cos(), a.sin()) * radius
        })
        .collect();
    p.add(Shape::line(pts, Stroke::new(3.0_f32, color)));
    ui.ctx().request_repaint();
}

// ───────────────────────────── 容器 / 结构 ─────────────────────────────

pub fn card() -> Frame {
    Frame::none()
        .fill(SURFACE())
        .stroke(Stroke::new(1.0_f32, BORDER()))
        .rounding(Rounding::same(R_CARD))
        .inner_margin(Margin::same(18.0))
}

/// 细分隔线
pub fn divider(ui: &mut Ui, pad_y: f32) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, pad_y * 2.0 + 1.0), Sense::hover());
    ui.painter().line_segment(
        [
            Pos2::new(rect.left(), rect.center().y),
            Pos2::new(rect.right(), rect.center().y),
        ],
        Stroke::new(1.0_f32, BORDER_SOFT()),
    );
}

/// 图标方块 + 标题 + 副标题
pub fn section_header(ui: &mut Ui, icon: Icon, color: Color32, title: &str, subtitle: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::hover());
        let p = ui.painter();
        p.rect(
            rect,
            Rounding::same(10.0),
            alpha(color, 30),
            Stroke::new(1.0_f32, alpha(color, 60)),
        );
        icons::paint(
            p,
            Rect::from_center_size(rect.center(), Vec2::splat(17.0)),
            icon,
            lift(color, 0.2),
        );
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            text(ui, title, bold(15.0), TEXT());
            para(ui, subtitle, font(12.0), TEXT_3());
        });
    });
}

#[derive(Default)]
pub struct FieldOpts<'a> {
    pub icon: Option<Icon>,
    pub password: bool,
    pub reveal: Option<&'a mut bool>,
    pub mono: bool,
    pub rows: usize,
    pub invalid: bool,
    pub height: Option<f32>,
}

/// 现代风格输入框：内嵌底色 + 聚焦钴蓝描边与外发光 + 可选前置图标 / 显隐密码切换
pub fn text_field(
    ui: &mut Ui,
    id_salt: impl Hash,
    value: &mut String,
    hint: &str,
    width: f32,
    opts: FieldOpts<'_>,
) -> Response {
    let id = ui.make_persistent_id(id_salt);
    let edit_id = id.with("edit");
    let multiline = opts.rows > 1;
    let fsize = 13.5;
    let height = opts.height.unwrap_or(if multiline {
        opts.rows as f32 * 19.0 + 18.0
    } else {
        36.0
    });
    let width = width.min(ui.available_width()).max(60.0);
    let (rect, bg_resp) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    let focused = ui.ctx().memory(|m| m.has_focus(edit_id));
    let hovered = ui.rect_contains_pointer(rect);
    let ft = ui
        .ctx()
        .animate_bool_with_time(id.with("focus_t"), focused, 0.15);

    {
        let p = ui.painter();
        let rounding = Rounding::same(R_CTRL);
        let accent = if opts.invalid { RED() } else { ACCENT() };
        if ft > 0.01 {
            p.rect_stroke(
                rect.expand(2.0),
                Rounding::same(R_CTRL + 2.0),
                Stroke::new(3.0_f32, alpha(accent, (55.0 * ft) as u8)),
            );
        }
        let base_border = if opts.invalid {
            alpha(RED(), 150)
        } else if hovered {
            BORDER_STRONG()
        } else {
            BORDER()
        };
        p.rect(
            rect,
            rounding,
            mix(INSET(), if is_light() { SURFACE() } else { Color32::from_rgb(14, 19, 30) }, ft),
            Stroke::new(1.0_f32, mix(base_border, accent, ft)),
        );
    }
    if bg_resp.clicked() {
        ui.ctx().memory_mut(|m| m.request_focus(edit_id));
    }
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::Text);
    }

    let inner = rect.shrink2(vec2(10.0, if multiline { 8.0 } else { 0.0 }));
    let layout = if multiline {
        Layout::left_to_right(Align::Min)
    } else {
        Layout::left_to_right(Align::Center)
    };
    let mut child = ui.child_ui(inner, layout);
    child.spacing_mut().item_spacing.x = 8.0;
    if let Some(ic) = opts.icon {
        let col = mix(TEXT_3(), ACCENT_HI(), ft);
        icon_at(&mut child, ic, 15.0, col);
    }
    let reveal_w = if opts.reveal.is_some() { 30.0 } else { 0.0 };
    let edit_w = child.available_width() - reveal_w;
    let show_plain = opts.reveal.as_ref().map(|r| **r).unwrap_or(false);
    let fid = if opts.mono { mono(fsize) } else { font(fsize) };
    let hint_rt = egui::RichText::new(hint).color(TEXT_3()).font(fid.clone());
    let edit = if multiline {
        egui::TextEdit::multiline(value)
            .desired_rows(opts.rows)
            .desired_width(edit_w)
    } else {
        egui::TextEdit::singleline(value).desired_width(edit_w)
    };
    let resp = child.add(
        edit.id(edit_id)
            .frame(false)
            .margin(Margin::same(0.0))
            .font(fid)
            .text_color(TEXT())
            .hint_text(hint_rt)
            .password(opts.password && !show_plain),
    );
    if let Some(reveal) = opts.reveal {
        let ic = if *reveal { Icon::EyeOff } else { Icon::Eye };
        let r = icon_button(&mut child, ic, 26.0, TEXT_3(), false);
        if r.clicked() {
            *reveal = !*reveal;
        }
        r.on_hover_text(if *reveal { "隐藏" } else { "显示" });
    }
    resp
}

/// 回车提交检测（单行输入框失焦 + Enter）
pub fn submitted(ui: &Ui, resp: &Response) -> bool {
    resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))
}

/// 小号大写分组标题
pub fn overline(ui: &mut Ui, s: &str) {
    text(ui, s, bold(11.0), TEXT_3());
}

/// 将任意 Align2 锚点文本绘制到 painter（便捷封装）
pub fn paint_text(p: &Painter, pos: Pos2, anchor: Align2, s: &str, font: FontId, color: Color32) -> Rect {
    p.text(pos, anchor, s, font, color)
}
