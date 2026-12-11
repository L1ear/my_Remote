//! 右下角任务栏上方纯叠加（100% 鼠标穿透）网络与性能监控角标 OSD。

use super::snap_px;
use crate::engine::ConnectedSessionInfo;
use crate::gui::presenter::format_compact_rate;
use crate::gui::theme::{mono, semibold};
use egui::{vec2, Color32, Id, Order, Pos2, Rect, Rounding, Stroke, Vec2};
use my_remote_proto::LinkMode;

/// 右下角网络 OSD 底部留白（避开远端 Windows 48px 任务栏/系统托盘/时钟区）
pub(crate) const NET_OVERLAY_BOTTOM_MARGIN: f32 = 56.0;

/// 计算右下角纯叠加网络状态 OSD 坐标（位于远端任务栏上方、贴近右缘，绝不挡时钟/托盘或顶部控制条）
pub(crate) fn compute_net_overlay_pos(
    screen: Rect,
    overlay_size: Vec2,
    ppp: f32,
) -> Pos2 {
    let min_x = screen.left() + 8.0;
    let max_x = (screen.right() - overlay_size.x - 10.0).max(min_x);
    let min_y = screen.top() + 8.0;
    let max_y = (screen.bottom() - overlay_size.y - NET_OVERLAY_BOTTOM_MARGIN).max(min_y);
    Pos2::new(snap_px(max_x, ppp), snap_px(max_y, ppp))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_always_on_net_overlay(
    ctx: &egui::Context,
    overlay_id: Id,
    screen: Rect,
    info: &ConnectedSessionInfo,
    link_short: &str,
    ppp: f32,
    scrim_ratio: f32,
) -> Rect {
    let p = ctx.layer_painter(egui::LayerId::new(Order::Foreground, overlay_id));
    paint_net_overlay_with_scrim(ctx, &p, overlay_id, screen, info, link_short, ppp, scrim_ratio)
}

#[allow(dead_code, clippy::too_many_arguments)]
pub(crate) fn paint_net_overlay_with_scrim(
    ctx: &egui::Context,
    p: &egui::Painter,
    overlay_id: Id,
    screen: Rect,
    info: &ConnectedSessionInfo,
    link_short: &str,
    ppp: f32,
    scrim_ratio: f32,
) -> Rect {
    let frm_ms = info.telemetry.decode_ms;
    let loss_pct = info.telemetry.loss_rate_pct;

    let osd_neutral = Color32::from_rgb(238, 242, 248);
    let osd_subtle = Color32::from_rgb(208, 216, 228);
    let osd_sage = Color32::from_rgb(154, 206, 186);
    let osd_slate_cyan = Color32::from_rgb(158, 206, 226);
    let osd_amber = Color32::from_rgb(228, 192, 128);
    let osd_coral = Color32::from_rgb(228, 146, 146);

    let osd_link_col = match info.link_mode {
        LinkMode::LanDirect => osd_slate_cyan,
        LinkMode::P2pDirect => osd_sage,
        LinkMode::MeshRelay { .. } | LinkMode::CloudRelay { .. } => osd_amber,
        LinkMode::Connecting => osd_subtle,
    };
    let osd_rtt_col = if info.rtt_ms < 60.0 {
        osd_neutral
    } else if info.rtt_ms < 100.0 {
        osd_amber
    } else {
        osd_coral
    };
    let osd_frm_col = if frm_ms < 18.0 {
        osd_subtle
    } else if frm_ms < 30.0 {
        osd_amber
    } else {
        osd_coral
    };
    let osd_loss_col = if loss_pct < 0.5 {
        osd_subtle
    } else if loss_pct < 3.0 {
        osd_amber
    } else {
        osd_coral
    };

    let rtt_txt = if info.rtt_ms < 10.0 {
        format!("{:.1}ms", info.rtt_ms)
    } else {
        format!("{:.0}ms", info.rtt_ms)
    };
    let row1: [(String, Color32, egui::FontId); 3] = [
        (link_short.to_string(), osd_link_col, semibold(11.0)),
        (rtt_txt, osd_rtt_col, mono(11.0)),
        (format!("{:.0}fps", info.fps), osd_neutral, mono(11.0)),
    ];

    let mut row2: Vec<(String, Color32, egui::FontId)> = Vec::with_capacity(3);
    row2.push((format!("解{:.1}ms", frm_ms), osd_frm_col, mono(10.0)));
    if loss_pct >= 0.5 {
        row2.push((format!("丢{:.1}%", loss_pct), osd_loss_col, mono(10.0)));
    }
    row2.push((format_compact_rate(info.mbps), osd_subtle, mono(10.0)));

    let pad_x = 8.0;
    let pad_y = 4.5;
    let gap_x = 6.5;
    let dot_slot = 10.0;
    let row_gap = 2.0;

    let measure_row = |items: &[(String, Color32, egui::FontId)]| -> (Vec<f32>, f32, f32) {
        let mut ws = Vec::with_capacity(items.len());
        let mut total = 0.0_f32;
        let mut max_h = 0.0_f32;
        for (i, (txt, col, f)) in items.iter().enumerate() {
            let g = p.layout_no_wrap(txt.clone(), f.clone(), *col);
            ws.push(g.size().x);
            total += g.size().x;
            max_h = max_h.max(g.size().y);
            if i > 0 {
                total += gap_x;
            }
        }
        (ws, total, max_h)
    };

    let (r1_ws, r1_w, r1_h) = measure_row(&row1);
    let (r2_ws, r2_w, r2_h) = measure_row(&row2);

    let content_w = (dot_slot + r1_w).max(r2_w);
    let size = vec2(
        (pad_x * 2.0 + content_w).ceil(),
        (pad_y * 2.0 + r1_h + row_gap + r2_h).ceil(),
    );
    let pos = compute_net_overlay_pos(screen, size, ppp);
    let rect = Rect::from_min_size(pos, size);

    let pointer_over = ctx
        .input(|i| i.pointer.hover_pos())
        .map(|pt| rect.contains(pt))
        .unwrap_or(false);
    let vis = ctx.animate_value_with_time(
        overlay_id.with("osd_alpha"),
        if pointer_over { 0.42 } else { 1.0 },
        0.16,
    );

    let scale_c = |c: Color32, base_a: f32| -> Color32 {
        Color32::from_rgba_unmultiplied(
            c.r(),
            c.g(),
            c.b(),
            (base_a * vis).round().clamp(0.0, 255.0) as u8,
        )
    };

    let ratio = scrim_ratio.clamp(0.0, 1.0);
    let scrim = Color32::from_rgba_unmultiplied(
        16,
        20,
        28,
        ((255.0 * ratio) * vis).round().clamp(0.0, 255.0) as u8,
    );
    let border_base = (38.0 * ratio).clamp(0.0, 32.0);
    let stroke_col = Color32::from_rgba_unmultiplied(
        255,
        255,
        255,
        (border_base * vis).round().clamp(0.0, 255.0) as u8,
    );
    p.rect(
        rect,
        Rounding::same(6.0),
        scrim,
        Stroke::new(1.0 / ppp, stroke_col),
    );

    let shadow_col = Color32::from_rgba_unmultiplied(
        8,
        10,
        16,
        (108.0 * vis).round().clamp(0.0, 255.0) as u8,
    );

    let paint_clean = |x: f32, cy: f32, txt: String, f: egui::FontId, fg: Color32| {
        let g = p.layout_no_wrap(txt.clone(), f.clone(), fg);
        let ty = cy - g.size().y * 0.5;
        let sg = p.layout_no_wrap(txt, f, shadow_col);
        p.galley(Pos2::new(x + 0.5, ty + 0.8), sg, shadow_col);
        p.galley(Pos2::new(x, ty), g, fg);
    };

    let fg1_a = 238.0;
    let fg2_a = 218.0;

    let r1_cy = rect.top() + pad_y + r1_h * 0.5;
    let mut x1 = rect.right() - pad_x - (dot_slot + r1_w);
    let dot_col = if loss_pct >= 3.0 || info.rtt_ms >= 120.0 {
        osd_coral
    } else if loss_pct >= 1.0 || info.rtt_ms >= 60.0 {
        osd_amber
    } else {
        osd_link_col
    };
    p.circle_filled(Pos2::new(x1 + 2.8, r1_cy), 2.4, scale_c(dot_col, fg1_a));
    x1 += dot_slot;

    for (i, ((txt, col, f), gw)) in row1.into_iter().zip(r1_ws).enumerate() {
        if i > 0 {
            x1 += gap_x;
        }
        paint_clean(x1, r1_cy, txt, f, scale_c(col, fg1_a));
        x1 += gw;
    }

    let r2_cy = rect.top() + pad_y + r1_h + row_gap + r2_h * 0.5;
    let mut x2 = rect.right() - pad_x - r2_w;
    for (i, ((txt, col, f), gw)) in row2.into_iter().zip(r2_ws).enumerate() {
        if i > 0 {
            x2 += gap_x;
        }
        paint_clean(x2, r2_cy, txt, f, scale_c(col, fg2_a));
        x2 += gw;
    }

    rect
}
