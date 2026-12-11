//! 统一的 HUD 浮层壳体组件：集中处理相对悬浮胶囊的水平对齐、上下折返、视口钳制与毛玻璃边框。

use super::snap_px;
use crate::gui::theme::{modal_shadow, BORDER_STRONG, SURFACE};
use egui::{pos2, vec2, Frame, Id, Margin, Order, Rect, Rounding, Stroke, Ui};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PopoverAlign {
    /// 当悬浮胶囊偏右侧时右对齐，否则左对齐（用于网络监控浮层）
    LeftOrRight,
    /// 始终与悬浮胶囊右缘对齐（用于「更多」浮层）
    Right,
    /// 与悬浮胶囊水平居中对齐（用于「分辨率」与「隐私」浮层）
    Center,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn show_popover(
    ctx: &egui::Context,
    popover_id: Id,
    screen: Rect,
    hud_rect: Rect,
    width: f32,
    fallback_height: f32,
    align: PopoverAlign,
    item_spacing_y: f32,
    add_contents: impl FnOnce(&mut Ui, f32),
) {
    let est_h = ctx
        .data(|d| d.get_temp::<Rect>(popover_id.with("rect")))
        .map(|r| r.height())
        .unwrap_or(fallback_height);
    let place_above = hud_rect.bottom() + 8.0 + est_h > screen.bottom() - 8.0
        && hud_rect.top() - 8.0 - est_h >= screen.top() + 6.0;
    let ppp = ctx.pixels_per_point().max(1.0);
    let ideal_x = match align {
        PopoverAlign::LeftOrRight => {
            if hud_rect.center().x > screen.center().x + 120.0 {
                hud_rect.right() - width
            } else {
                hud_rect.left()
            }
        }
        PopoverAlign::Right => hud_rect.right() - width,
        PopoverAlign::Center => hud_rect.center().x - width * 0.5,
    };
    let px = snap_px(
        ideal_x.clamp(
            screen.left() + 8.0,
            (screen.right() - width - 8.0).max(screen.left() + 8.0),
        ),
        ppp,
    );
    let py = snap_px(
        if place_above {
            (hud_rect.top() - est_h - 8.0).max(screen.top() + 6.0)
        } else {
            hud_rect.bottom() + 8.0
        },
        ppp,
    );

    let mut pop_rect = Rect::from_min_size(pos2(px, py), vec2(width, est_h));
    let inner_w = width - 28.0;

    egui::Area::new(popover_id)
        .order(Order::Foreground)
        .fixed_pos(pos2(px, py))
        .show(ctx, |ui| {
            let mut prep = Frame::none()
                .fill(SURFACE())
                .stroke(Stroke::new(1.0_f32, BORDER_STRONG()))
                .rounding(Rounding::same(14.0))
                .shadow(modal_shadow())
                .inner_margin(Margin::same(14.0))
                .begin(ui);

            prep.content_ui.set_width(inner_w);
            prep.content_ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = item_spacing_y;
                add_contents(ui, inner_w);
            });

            pop_rect = prep.end(ui).rect;
        });

    ctx.data_mut(|d| d.insert_temp(popover_id.with("rect"), pop_rect));
}
