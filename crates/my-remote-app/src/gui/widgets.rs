//! 自绘原生控件库：按钮 / 动画开关 / 分段控件 / 无边框状态胶囊 / 输入框 / 复制按钮 / 进度环
//! 1:1 严格对齐 ui_preview.html 设计规范。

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
    pub fn danger_solid(label: &'a str) -> Self {
        Self::new(label, Tone::DangerSolid)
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
    pub fn tint(mut self, c: Color32) -> Self {
        self.tint = Some(c);
        self
    }

    pub fn show(self, ui: &mut Ui) -> Response {
        // 对齐 ui_preview.html `.btn { font-weight: 600; font-size: 13px; }`
        let fid = if self.tone == Tone::Ghost && !self.selected {
            semibold(self.font_size)
        } else {
            semibold(self.font_size)
        };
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
                if pressed {
                    ACCENT_LO()
                } else {
                    ACCENT()
                },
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
                // 对齐 ui_preview.html `.btn.danger`：14% 红淡底 + 30% 红描边 + 红字
                alpha(RED(), (36.0 + 18.0 * ht + if pressed { 14.0 } else { 0.0 }) as u8),
                Stroke::new(1.0_f32, alpha(RED(), (76.0 + 40.0 * ht) as u8)),
                RED(),
            ),
            Tone::DangerSolid => (
                // 对齐 ui_preview.html `.hc.end`：实心红胶囊 + 纯白文字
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
        // 主按钮柔和蓝影（严格匹配 ui_preview.html: 0 4px 14px color-mix(in srgb, var(--accent) 35%, transparent)）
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
            // 顶部 1px 内侧高光 (0 1px 0 rgba(255,255,255,.25) inset)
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

        let mut x = rect.center().x - content_w * 0.5;
        let cy = rect.center().y;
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

/// 方形描边图标按钮（与设计稿 `.btn.sec.icon` 一致：34×34 卡片「只读」辅助按钮）
pub fn icon_button_bordered(ui: &mut Ui, icon: Icon, side: f32, color: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(side), Sense::click());
    if !ui.is_rect_visible(rect) {
        return resp;
    }
    let hovered = resp.hovered();
    let pressed = resp.is_pointer_button_down_on();
    let ht = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("ibb_hover"), hovered, 0.12);
    let p = ui.painter();
    let rounding = Rounding::same(R_CTRL);
    let fill = if pressed {
        if is_light() { BORDER_SOFT() } else { INSET() }
    } else {
        mix(SURFACE(), RAISED(), ht)
    };
    p.rect(
        rect,
        rounding,
        fill,
        Stroke::new(1.0_f32, mix(BORDER(), BORDER_STRONG(), ht)),
    );
    p.line_segment(
        [
            rect.left_top() + vec2(6.0, 1.0),
            rect.right_top() + vec2(-6.0, 1.0),
        ],
        Stroke::new(1.0_f32, sheen(15)),
    );
    let ic_col = mix(color, TEXT(), ht * 0.8);
    icons::paint(
        p,
        Rect::from_center_size(rect.center(), Vec2::splat(15.0)),
        icon,
        ic_col,
    );
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

/// 带计数与右侧水平细线的分组标题栏（与设计稿 `.sect` 一致：`在线 3 ────────`）
pub fn section_divider(ui: &mut Ui, title: &str, count: usize, count_col: Color32) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, 18.0), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let g_title = p.layout_no_wrap(title.to_string(), bold(12.0), TEXT_3());
    let g_cnt = p.layout_no_wrap(count.to_string(), bold(12.0), count_col);
    let cy = rect.center().y;
    p.galley(
        Pos2::new(rect.left(), cy - g_title.size().y * 0.5),
        g_title.clone(),
        TEXT_3(),
    );
    let cx = rect.left() + g_title.size().x + 8.0;
    p.galley(
        Pos2::new(cx, cy - g_cnt.size().y * 0.5),
        g_cnt.clone(),
        count_col,
    );
    let lx = cx + g_cnt.size().x + 8.0;
    if lx < rect.right() {
        p.line_segment(
            [Pos2::new(lx, cy), Pos2::new(rect.right(), cy)],
            Stroke::new(1.0_f32, BORDER()),
        );
    }
}

/// 一键复制按钮（点击后短暂显示绿色对勾，14px 精致图标尺寸与设计稿 `.strip .cp svg` 一致）
pub fn copy_button(ui: &mut Ui, id_salt: impl Hash, value: &str, side: f32) -> Response {
    let id = ui.make_persistent_id(id_salt).with("copy_t");
    let now = ui.input(|i| i.time);
    let last: f64 = ui.ctx().data(|d| d.get_temp(id).unwrap_or(-10.0));
    let fresh = now - last < 1.4;
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(side), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        if hovered {
            ui.painter()
                .rect_filled(rect, Rounding::same(5.0), hl(14));
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        let col = if fresh {
            GREEN()
        } else if hovered {
            TEXT()
        } else {
            TEXT_3()
        };
        icons::paint(
            ui.painter(),
            Rect::from_center_size(rect.center(), Vec2::splat(14.0)),
            if fresh { Icon::Check } else { Icon::Copy },
            col,
        );
    }
    if resp.clicked() {
        ui.ctx().output_mut(|o| o.copied_text = value.to_string());
        ui.ctx().data_mut(|d| d.insert_temp(id, now));
        ui.ctx().request_repaint_after(Duration::from_millis(1450));
    }
    resp.on_hover_text(if fresh { "已复制到剪贴板" } else { "复制" })
}

// ───────────────────────────── 开关 / 分段控件 ─────────────────────────────

/// 34×20 胶囊开关（严格匹配 ui_preview.html `.tog`：关闭态 `--border-strong`，开启态 `--accent`，2px 内边距 16px 纯白圆滑块）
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

/// 侧栏极简无图标开关行（严格匹配 ui_preview.html `.trow`：12.5px `TEXT_2` 标题 + 右侧 34×20 `.tog`）
pub fn simple_toggle_row(
    ui: &mut Ui,
    id_salt: impl Hash,
    label: &str,
    on: &mut bool,
) -> Response {
    let w = ui.available_width();
    let h = 22.0;
    let id = ui.make_persistent_id(id_salt);
    let (rect, mut resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let p = ui.painter();
        let col = if hovered { TEXT() } else { TEXT_2() };
        let toggle_rect = Rect::from_center_size(
            Pos2::new(rect.right() - 17.0, rect.center().y),
            vec2(34.0, 20.0),
        );
        let max_w = (toggle_rect.left() - rect.left() - 8.0).max(20.0);
        let g = galley_truncated(p, label, font(12.5), col, max_w);
        p.galley(Pos2::new(rect.left(), rect.center().y - g.size().y * 0.5), g, col);
        paint_toggle(ui, toggle_rect, id.with("knob"), *on, hovered);
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

/// 整行可点击的「图标 + 标题 + 副标题 …… 开关」设置项（用于设置页与浮层面板）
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

/// 分段控件（严格对齐 ui_preview.html `.segc`：凹槽 `INSET` 轨道 + `SURFACE` 抬升滑块）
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
        .animate_value_with_time(id.with("thumb"), sel_idx as f32, 0.16);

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
        p.rect(
            rect,
            Rounding::same(R_CTRL),
            INSET(),
            Stroke::new(1.0_f32, inset_border()),
        );
        let thumb = Rect::from_min_size(
            Pos2::new(rect.left() + pad + seg_w * pos, rect.top() + pad),
            vec2(seg_w, rect.height() - pad * 2.0),
        );
        let sh = Shadow {
            offset: vec2(0.0, 1.0),
            blur: 3.0,
            spread: 0.0,
            color: Color32::from_black_alpha(shadow_alpha(45)),
        };
        p.add(Shape::mesh(sh.tessellate(thumb, Rounding::same(7.0))));
        p.rect(
            thumb,
            Rounding::same(7.0),
            SURFACE(),
            Stroke::new(1.0_f32, inset_border()),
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
                semibold(12.5)
            } else {
                font(12.5)
            };
            let g = galley_truncated(
                p,
                label,
                fid,
                col,
                seg_w - if ic.is_some() { 32.0 } else { 12.0 },
            );
            let isz = 14.0;
            let cw = g.size().x + if ic.is_some() { isz + 6.0 } else { 0.0 };
            let mut x = seg.center().x - cw * 0.5;
            if let Some(icon) = ic {
                let ic_col = mix(base, TEXT(), active_t);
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

/// 胶囊状态徽章（严格对齐 ui_preview.html `.badge`：22px 高、无边框、14% 柔和淡底、600 字重）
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

/// 中性细框标签（深色下透明细线框，浅色下采用柔和无边框淡底胶囊，彻底消除琐碎灰框）
pub fn tag(ui: &mut Ui, s: &str) -> Response {
    let g = ui.painter().layout_no_wrap(s.to_string(), font(10.5), TEXT_3());
    let (rect, resp) = ui.allocate_exact_size(vec2(g.size().x + 12.0, 18.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if is_light() {
            p.rect_filled(rect, Rounding::same(5.0), alpha(TEXT_3(), 22));
        } else {
            p.rect_stroke(rect, Rounding::same(5.0), Stroke::new(1.0_f32, BORDER()));
        }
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
    p.circle_filled(center, r * 2.0, alpha(color, 36));
    p.circle_filled(center, r, color);
}

/// 旋转进度环（严格对齐 ui_preview.html `.ring`：4px 宽圆环轨道 + 28% 高亮圆弧平滑旋转）
pub fn progress_ring(ui: &Ui, center: Pos2, radius: f32, color: Color32) {
    let p = ui.painter();
    let t = ui.input(|i| i.time) as f32;
    p.circle_stroke(center, radius, Stroke::new(4.0_f32, alpha(ACCENT(), 38)));
    let start = t * 3.2 - std::f32::consts::FRAC_PI_2;
    let sweep = std::f32::consts::TAU * 0.28;
    let n = 36;
    let pts: Vec<Pos2> = (0..=n)
        .map(|i| {
            let a = start + sweep * i as f32 / n as f32;
            center + vec2(a.cos(), a.sin()) * radius
        })
        .collect();
    p.add(Shape::line(pts, Stroke::new(4.0_f32, color)));
    ui.ctx().request_repaint();
}

// ───────────────────────────── 容器 / 结构 ─────────────────────────────

pub fn card() -> Frame {
    Frame::none()
        .fill(SURFACE())
        .stroke(Stroke::new(1.0_f32, BORDER()))
        .shadow(card_resting_shadow())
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
        Stroke::new(1.0_f32, BORDER()),
    );
}

/// 图标方块 + 标题 + 副标题（严格对齐 ui_preview.html `.shd`：34×34 无边框柔和色块 + 17px 图标）
pub fn section_header(ui: &mut Ui, icon: Icon, color: Color32, title: &str, subtitle: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::hover());
        let p = ui.painter();
        p.rect_filled(
            rect,
            Rounding::same(10.0),
            alpha(color, if is_light() { 28 } else { 36 }),
        );
        icons::paint(
            p,
            Rect::from_center_size(rect.center(), Vec2::splat(17.0)),
            icon,
            color,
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

/// 现代风格输入框（严格对齐 ui_preview.html `.input`：34px 高 / 9px 圆角 / 12.5px 字号 / 11px 内边距）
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
    let fsize = 12.5;
    let height = opts.height.unwrap_or(if multiline {
        opts.rows as f32 * 18.5 + 16.0
    } else {
        34.0
    });
    let width = width.min(ui.available_width()).max(60.0);
    let (rect, bg_resp) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    let focused = ui.ctx().memory(|m| m.has_focus(edit_id));
    let hovered = ui.rect_contains_pointer(rect);
    let ft = ui
        .ctx()
        .animate_bool_with_time(id.with("focus_t"), focused, 0.14);

    {
        let p = ui.painter();
        let rounding = Rounding::same(R_CTRL);
        let accent = if opts.invalid { RED() } else { ACCENT() };
        if ft > 0.01 {
            p.rect_stroke(
                rect.expand(1.5),
                Rounding::same(R_CTRL + 1.5),
                Stroke::new(2.5_f32, alpha(accent, (48.0 * ft) as u8)),
            );
        }
        let base_border = if opts.invalid {
            alpha(RED(), 150)
        } else if hovered {
            BORDER_STRONG()
        } else {
            inset_border()
        };
        p.rect(
            rect,
            rounding,
            mix(
                INSET(),
                if is_light() {
                    SURFACE()
                } else {
                    Color32::from_rgb(14, 19, 30)
                },
                ft,
            ),
            Stroke::new(1.0_f32, mix(base_border, accent, ft)),
        );
    }
    if bg_resp.clicked() {
        ui.ctx().memory_mut(|m| m.request_focus(edit_id));
    }
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::Text);
    }

    let inner = rect.shrink2(vec2(11.0, if multiline { 8.0 } else { 0.0 }));
    let layout = if multiline {
        Layout::left_to_right(Align::Min)
    } else {
        Layout::left_to_right(Align::Center)
    };
    let mut child = ui.child_ui(inner, layout);
    child.spacing_mut().item_spacing.x = 8.0;
    if let Some(ic) = opts.icon {
        let col = mix(TEXT_3(), ACCENT_TEXT(), ft);
        icon_at(&mut child, ic, 15.0, col);
    }
    let reveal_w = if opts.reveal.is_some() { 26.0 } else { 0.0 };
    let edit_w = (child.available_width() - reveal_w).max(24.0);
    let show_plain = opts.reveal.as_ref().map(|r| **r).unwrap_or(false);
    let fid = if opts.mono { mono(fsize) } else { font(fsize) };
    // 空态占位符采用比例字体，保证中文提示间距自然紧凑，输入 IP 时呈等宽
    let hint_rt = egui::RichText::new(hint).color(TEXT_3()).font(font(fsize));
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
        let r = icon_button(&mut child, ic, 22.0, TEXT_3(), false);
        if r.clicked() {
            *reveal = !*reveal;
        }
        r.on_hover_text(if *reveal { "隐藏" } else { "显示" });
    }
    resp
}

/// 请求将输入焦点定位到指定 `text_field`
pub fn focus_text_field(ctx: &egui::Context, ui_id: egui::Id, id_salt: impl Hash) {
    let edit_id = ui_id.with(id_salt).with("edit");
    ctx.memory_mut(|m| m.request_focus(edit_id));
}

/// 回车提交检测（单行输入框失焦 + Enter）
pub fn submitted(ui: &Ui, resp: &Response) -> bool {
    resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter))
}

/// 小号分组标题（严格对齐 ui_preview.html `.overline`）
pub fn overline(ui: &mut Ui, s: &str) {
    text(ui, s, bold(11.0), TEXT_3());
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
