//! 会话悬浮提示气泡（消费结构化 `NoticeSeverity`）与剪贴板大文件/图片传输进度胶囊。

use super::snap_px;
use crate::gui::icons::{self, Icon};
use crate::gui::presenter::{format_short_bytes, truncate_chars};
use crate::gui::state::UiLocalState;
use crate::gui::theme::*;
use crate::gui::widgets;
use egui::{
    epaint::Shadow, pos2, vec2, Color32, Frame, Id, Margin, Order, Rect, Rounding, Sense, Shape,
    Stroke, Vec2,
};
use my_remote_proto::NoticeSeverity;
use std::time::Duration;

const SESSION_TOAST_DURATION: Duration = Duration::from_millis(5500);
const SESSION_TOAST_FADE: Duration = Duration::from_millis(500);

pub(super) fn render_session_toast_pill(
    ctx: &egui::Context,
    screen: Rect,
    hud_rect: Rect,
    ui_state: &mut UiLocalState,
    popover_open: bool,
    has_clipboard_pill: bool,
    ppp: f32,
) {
    let Some(toast) = ui_state.session_toast.clone() else {
        return;
    };
    let elapsed = toast.created_at.elapsed();
    if elapsed >= SESSION_TOAST_DURATION {
        ui_state.expire_current_toast();
        if ui_state.session_toast.is_some() {
            ctx.request_repaint();
        }
        return;
    }
    let remaining = SESSION_TOAST_DURATION.saturating_sub(elapsed);
    let opacity = if remaining < SESSION_TOAST_FADE {
        ctx.request_repaint_after(Duration::from_millis(33));
        (remaining.as_secs_f32() / SESSION_TOAST_FADE.as_secs_f32()).clamp(0.0, 1.0)
    } else {
        ctx.request_repaint_after(Duration::from_millis(250));
        1.0
    };

    let max_pill_w = 500.0_f32.min((screen.width() - 28.0).max(220.0));
    let toast_id = Id::new("remote_hud_session_toast");
    let prev_size = ctx
        .data(|d| d.get_temp::<Vec2>(toast_id.with("size")))
        .unwrap_or(vec2(max_pill_w.min(380.0), 40.0));
    let est_w = prev_size.x.min(max_pill_w);
    let est_h = prev_size.y.max(36.0);

    let px = snap_px(
        (screen.center().x - est_w * 0.5).clamp(
            screen.left() + 12.0,
            (screen.right() - est_w - 12.0).max(screen.left() + 12.0),
        ),
        ppp,
    );
    let bottom_offset = if has_clipboard_pill { 62.0 } else { 20.0 };
    let py = snap_px(
        if popover_open {
            (screen.bottom() - est_h - bottom_offset).max(screen.top() + 12.0)
        } else if hud_rect.bottom() + 10.0 + est_h <= screen.bottom() - 16.0
            && hud_rect.top() <= screen.top() + 96.0
        {
            hud_rect.bottom() + 10.0
        } else {
            (screen.top() + 18.0).min((screen.bottom() - est_h - 16.0).max(screen.top() + 10.0))
        },
        ppp,
    );

    let (lead_icon, tint) = match toast.severity {
        NoticeSeverity::Error => (Icon::Alert, RED()),
        NoticeSeverity::Warning => (Icon::Alert, AMBER()),
        NoticeSeverity::Success => (Icon::Check, GREEN()),
        NoticeSeverity::Info => (Icon::Monitor, CYAN()),
    };

    let mut dismiss = false;
    let mut measured_size = prev_size;
    egui::Area::new(toast_id)
        .order(Order::Tooltip)
        .fixed_pos(pos2(px, py))
        .show(ctx, |ui| {
            let fill = glass(if is_light() { 244 } else { 238 });
            let stroke = Stroke::new(1.0_f32, alpha(tint, 145));
            let shadow = Shadow {
                offset: vec2(0.0, 8.0),
                blur: 20.0,
                spread: 0.0,
                color: Color32::from_black_alpha(shadow_alpha((118.0 * opacity) as u8)),
            };
            let mut prep = Frame::none()
                .fill(fill)
                .stroke(stroke)
                .rounding(Rounding::same(13.0))
                .shadow(shadow)
                .multiply_with_opacity(opacity)
                .inner_margin(Margin::symmetric(12.0, 8.0))
                .begin(ui);

            prep.content_ui.set_opacity(opacity);
            prep.content_ui.set_max_width((max_pill_w - 24.0).max(180.0));
            prep.content_ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                widgets::icon_at(ui, lead_icon, 14.0, tint);
                let text_max_w = (max_pill_w - 24.0 - 14.0 - 20.0 - 16.0).max(120.0);
                ui.scope(|ui| {
                    ui.set_max_width(text_max_w);
                    let lbl = ui.add(
                        egui::Label::new(
                            egui::RichText::new(&toast.message)
                                .font(semibold(12.0))
                                .color(TEXT()),
                        )
                        .wrap(true)
                        .sense(Sense::click()),
                    );
                    if lbl.clicked() {
                        dismiss = true;
                    }
                });
                if widgets::icon_button(ui, Icon::Close, 18.0, TEXT_3(), false).clicked() {
                    dismiss = true;
                }
            });

            let resp = prep.end(ui);
            measured_size = resp.rect.size();
            if resp.clicked() {
                dismiss = true;
            }
        });

    if (measured_size - prev_size).length() > 1.5 {
        ctx.data_mut(|d| d.insert_temp(toast_id.with("size"), measured_size));
        ctx.request_repaint();
    }
    if dismiss {
        ui_state.dismiss_session_toast();
    }
}

pub(super) fn render_clipboard_progress_pill(
    ctx: &egui::Context,
    screen: Rect,
    hud_rect: Rect,
    prog: &crate::clipboard::ClipboardTransferProgress,
    popover_open: bool,
    ppp: f32,
) {
    let pill_w = 312.0_f32.min((screen.width() - 20.0).max(200.0));
    let pill_h = 36.0;
    let ideal_x = if popover_open {
        screen.center().x - pill_w * 0.5
    } else {
        hud_rect.center().x - pill_w * 0.5
    };
    let px = snap_px(
        ideal_x.clamp(
            screen.left() + 8.0,
            (screen.right() - pill_w - 8.0).max(screen.left() + 8.0),
        ),
        ppp,
    );
    let py = snap_px(
        if popover_open {
            (screen.bottom() - pill_h - 14.0).max(screen.top() + 8.0)
        } else if hud_rect.bottom() + 8.0 + pill_h <= screen.bottom() - 8.0 {
            hud_rect.bottom() + 8.0
        } else {
            (hud_rect.top() - pill_h - 8.0).max(screen.top() + 8.0)
        },
        ppp,
    );

    let dir_prefix = match (prog.direction, prog.kind) {
        (crate::clipboard::TransferDirection::Upload, crate::clipboard::TransferKind::Image) => {
            "发送图片"
        }
        (crate::clipboard::TransferDirection::Upload, crate::clipboard::TransferKind::Files) => {
            "发送文件"
        }
        (crate::clipboard::TransferDirection::Download, crate::clipboard::TransferKind::Image) => {
            "接收图片"
        }
        (crate::clipboard::TransferDirection::Download, crate::clipboard::TransferKind::Files) => {
            "接收文件"
        }
    };
    let ratio = if prog.completed {
        1.0
    } else if prog.total_bytes > 0 {
        (prog.transferred_bytes as f32 / prog.total_bytes as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let (ic, accent_col, right_txt) = if let Some(err) = &prog.error {
        (Icon::Alert, RED(), truncate_chars(err, 14))
    } else if prog.completed {
        (Icon::Check, GREEN(), "已同步 · 可粘贴".to_string())
    } else {
        let col = match prog.direction {
            crate::clipboard::TransferDirection::Upload => ACCENT(),
            crate::clipboard::TransferDirection::Download => CYAN(),
        };
        let pct = (ratio * 100.0).round() as u32;
        (
            Icon::Copy,
            col,
            format!("{} · {pct}%", format_short_bytes(prog.transferred_bytes)),
        )
    };

    let pill_id = Id::new("remote_hud_clipboard_pill");
    let anim_ratio = ctx.animate_value_with_time(
        pill_id.with(("ratio", prog.transfer_id)),
        ratio,
        0.08,
    );

    egui::Area::new(pill_id)
        .order(Order::Foreground)
        .fixed_pos(pos2(px, py))
        .interactable(false)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(pill_w, pill_h), Sense::hover());
            let p = ui.painter();
            let shadow = Shadow {
                offset: vec2(0.0, 6.0),
                blur: 18.0,
                spread: 0.0,
                color: Color32::from_black_alpha(shadow_alpha(95)),
            };
            let rounding = Rounding::same(11.0);
            p.add(Shape::mesh(shadow.tessellate(rect, rounding)));
            p.rect(
                rect,
                rounding,
                glass(if is_light() { 236 } else { 234 }),
                Stroke::new(1.0_f32, glass_stroke()),
            );

            let top_cy = snap_px(rect.top() + 14.0, ppp);
            icons::paint(
                p,
                Rect::from_center_size(pos2(rect.left() + 16.0, top_cy), Vec2::splat(13.0)),
                ic,
                accent_col,
            );

            let right_font = if prog.completed || prog.error.is_some() {
                semibold(11.0)
            } else {
                mono(11.0)
            };
            let right_col = if prog.completed || prog.error.is_some() {
                accent_col
            } else {
                TEXT_2()
            };
            let rg = p.layout_no_wrap(right_txt, right_font, right_col);
            let rx = snap_px(rect.right() - 12.0 - rg.size().x, ppp);
            p.galley(
                pos2(rx, snap_px(top_cy - rg.size().y * 0.5, ppp)),
                rg.clone(),
                right_col,
            );

            let title_x = rect.left() + 28.0;
            let max_title_w = (rx - title_x - 8.0).max(40.0);
            let full_title = format!("{dir_prefix} · {}", prog.label);
            let tg = widgets::galley_truncated(p, &full_title, semibold(11.5), TEXT(), max_title_w);
            p.galley(
                pos2(snap_px(title_x, ppp), snap_px(top_cy - tg.size().y * 0.5, ppp)),
                tg,
                TEXT(),
            );

            let track = Rect::from_min_max(
                pos2(rect.left() + 12.0, rect.bottom() - 6.5),
                pos2(rect.right() - 12.0, rect.bottom() - 3.5),
            );
            p.rect_filled(track, Rounding::same(1.5), alpha(TEXT(), 26));
            let fill_w = (track.width() * anim_ratio.clamp(0.0, 1.0)).max(if anim_ratio > 0.01 {
                4.0
            } else {
                0.0
            });
            if fill_w > 0.0 {
                let fill_rect =
                    Rect::from_min_size(track.min, vec2(fill_w.min(track.width()), track.height()));
                p.rect_filled(fill_rect, Rounding::same(1.5), accent_col);
            }
        });
}
