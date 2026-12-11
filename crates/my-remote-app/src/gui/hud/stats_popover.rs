//! 实时网络与性能监控浮层（RTT + 码率/丢包双趋势图 + 2×4 核心指标 + 智能诊断）。

use super::popover_shell::{show_popover, PopoverAlign};
use super::{compact_pill_btn, decode_color, loss_color};
use crate::engine::ConnectedSessionInfo;
use crate::gui::icons::Icon;
use crate::gui::presenter::{
    diagnose_stream_health, format_duration_hms, format_short_bytes, StreamHealthSeverity,
};
use crate::gui::state::{HudPopover, UiLocalState};
use crate::gui::theme::*;
use crate::gui::widgets::{self, Lead};
use egui::{
    epaint::Mesh, pos2, vec2, Align, Align2, Color32, Frame, Id, Layout, Margin, Pos2, Rect,
    Rounding, Sense, Shape, Stroke, Ui,
};
use my_remote_proto::LinkMode;

#[allow(clippy::too_many_arguments)]
pub(super) fn render_stats_popover(
    ctx: &egui::Context,
    popover_id: Id,
    screen: Rect,
    hud_rect: Rect,
    info: &ConnectedSessionInfo,
    link_full: &str,
    link_col: Color32,
    rtt_col: Color32,
    ui_state: &mut UiLocalState,
) {
    show_popover(
        ctx,
        popover_id,
        screen,
        hud_rect,
        376.0,
        420.0,
        PopoverAlign::LeftOrRight,
        9.0,
        |ui, inner_w| {
            // 页头：实时网络监控 + 链路胶囊 + 「常驻显示」快速开关 + 关闭
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if widgets::icon_button(ui, Icon::Close, 22.0, TEXT_3(), false).clicked() {
                        ui_state.hud.set_popover(HudPopover::Stats, false);
                    }
                    if compact_pill_btn(
                        ui,
                        if ui_state.hud.show_net_overlay {
                            "常驻已开"
                        } else {
                            "常驻浮条"
                        },
                        ui_state.hud.show_net_overlay,
                        CYAN(),
                    )
                    .on_hover_text("在画面右下角纯叠加显示极简网络状态（鼠标完全穿透，不遮挡操作）")
                    .clicked()
                    {
                        ui_state.hud.show_net_overlay = !ui_state.hud.show_net_overlay;
                        ui_state.hud.persist_prefs();
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 7.0;
                        widgets::text(ui, "网络与性能监控", bold(13.0), TEXT());
                        widgets::badge(ui, Lead::Dot, link_full, link_col);
                    });
                });
            });

            // 1. RTT 延迟面积折线图
            paint_rtt_sparkline(
                ui,
                &ui_state.hud.rtt_history,
                info.rtt_ms,
                info.telemetry.jitter_ms,
                link_col,
            );

            // 2. 码率 + 丢包联合迷你趋势图
            paint_bitrate_loss_chart(
                ui,
                &ui_state.hud.mbps_history,
                &ui_state.hud.loss_history,
                info.mbps,
                info.telemetry.loss_rate_pct,
            );

            // 3. 2 列 × 4 行核心指标网格
            let t = &info.telemetry;
            let loss_col = loss_color(t.loss_rate_pct);
            let frm_col = decode_color(t.decode_ms);
            let gap = 7.0;
            let tile_w = (inner_w - gap) * 0.5;
            let target_fps = info
                .stream_qualities
                .as_ref()
                .and_then(|q| q.get(&ui_state.remote_monitor_id.unwrap_or(1)))
                .map(|q| format!("上限 {} FPS", q.max_fps))
                .unwrap_or_else(|| "VFR 自适应".to_string());

            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = gap;

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    stat_tile_rich(
                        ui,
                        tile_w,
                        "网络延迟 (RTT)",
                        &format!("{:.1} ms", info.rtt_ms),
                        &format!("抖动 ±{:.1}ms", t.jitter_ms),
                        rtt_col,
                        true,
                    );
                    stat_tile_rich(
                        ui,
                        tile_w,
                        "实时丢包 (Loss)",
                        &format!("{:.1}%", t.loss_rate_pct),
                        if t.host_loss_reported {
                            format!("双向 · 拥塞 {}", t.congestion_delta)
                        } else {
                            format!("拥塞事件 {}", t.congestion_delta)
                        }
                        .as_str(),
                        loss_col,
                        true,
                    );
                });

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    stat_tile_rich(
                        ui,
                        tile_w,
                        "帧解码耗时 (Frm)",
                        &format!("{:.1} ms", t.decode_ms),
                        if t.decode_ms < 8.0 {
                            "硬件/无损顺畅"
                        } else if t.decode_ms < 20.0 {
                            "负载正常"
                        } else {
                            "解码偏重"
                        },
                        frm_col,
                        true,
                    );
                    stat_tile_rich(
                        ui,
                        tile_w,
                        "渲染帧率 (FPS)",
                        &format!("{:.0} FPS", info.fps),
                        &target_fps,
                        TEXT(),
                        true,
                    );
                });

                let up_str = if t.tx_kbps >= 1000.0 {
                    format!("↑ {:.2} Mbps", t.tx_kbps / 1000.0)
                } else {
                    format!("↑ {:.0} Kbps", t.tx_kbps)
                };
                let total_traffic =
                    format_short_bytes(t.total_rx_bytes.saturating_add(t.total_tx_bytes));
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    stat_tile_rich(
                        ui,
                        tile_w,
                        "实时速率",
                        &format!("↓ {:.2} Mbps", info.mbps.max(t.rx_total_mbps)),
                        &up_str,
                        TEXT(),
                        true,
                    );
                    stat_tile_rich(
                        ui,
                        tile_w,
                        "累计流量 / 时长",
                        &total_traffic,
                        &format_duration_hms(t.session_secs),
                        TEXT(),
                        true,
                    );
                });

                let res_str = format!("{}×{}", info.desktop_size.0, info.desktop_size.1);
                let transport_sub = if t.mtu > 0 {
                    format!("MTU {} · {}K", t.mtu, t.cwnd_kb)
                } else {
                    info.host_ip.clone()
                };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    stat_tile_rich(
                        ui,
                        tile_w,
                        "编解码管线",
                        &info.codec_label,
                        &transport_sub,
                        TEXT(),
                        false,
                    );
                    stat_tile_rich(
                        ui,
                        tile_w,
                        "远端分辨率 / 缩放",
                        &res_str,
                        &ui_state.scale_mode.short_label(),
                        TEXT(),
                        true,
                    );
                });
            });

            // 4. 智能健康诊断条
            let (sev_col, diag_msg, suggest_tune) = evaluate_stream_health(
                &info.link_mode,
                info.rtt_ms,
                t.jitter_ms,
                t.loss_rate_pct,
                t.decode_ms,
            );
            Frame::none()
                .fill(alpha(sev_col, if is_light() { 18 } else { 22 }))
                .stroke(Stroke::new(1.0_f32, alpha(sev_col, 72)))
                .rounding(Rounding::same(9.0))
                .inner_margin(Margin::symmetric(10.0, 7.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if suggest_tune
                                && compact_pill_btn(ui, "调画质", false, sev_col).clicked()
                            {
                                ui_state.hud.set_popover(HudPopover::Display, true);
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 7.0;
                                let (dot_r, _) =
                                    ui.allocate_exact_size(vec2(10.0, 14.0), Sense::hover());
                                widgets::glow_dot(ui, dot_r.center(), 3.2, sev_col, false);
                                widgets::para(ui, &diag_msg, font(11.0), sev_col);
                            });
                        });
                    });
                });
        },
    );
}

pub(crate) fn evaluate_stream_health(
    link_mode: &LinkMode,
    rtt_ms: f64,
    jitter_ms: f64,
    loss_pct: f64,
    decode_ms: f64,
) -> (Color32, String, bool) {
    let (sev, msg, suggest_tune) =
        diagnose_stream_health(link_mode, rtt_ms, jitter_ms, loss_pct, decode_ms);
    let col = match sev {
        StreamHealthSeverity::Good => GREEN(),
        StreamHealthSeverity::Warning => AMBER(),
        StreamHealthSeverity::Critical => RED(),
    };
    (col, msg, suggest_tune)
}

fn paint_rtt_sparkline(
    ui: &mut Ui,
    history: &std::collections::VecDeque<f32>,
    cur_rtt: f64,
    jitter_ms: f64,
    color: Color32,
) {
    let w = ui.available_width();
    let h = 60.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let p = ui.painter();

    p.rect(
        rect,
        Rounding::same(9.0),
        INSET(),
        Stroke::new(1.0_f32, BORDER()),
    );

    let plot = Rect::from_min_max(
        pos2(rect.left() + 2.0, rect.top() + 20.0),
        pos2(rect.right() - 2.0, rect.bottom() - 2.0),
    );

    let peak = history
        .iter()
        .copied()
        .fold(cur_rtt as f32, f32::max)
        .max(0.1);
    let avg = if history.is_empty() {
        cur_rtt as f32
    } else {
        history.iter().copied().sum::<f32>() / history.len() as f32
    };
    let max_val = (peak * 1.45).max(4.0);

    if history.len() >= 2 {
        let n = history.len();
        let pts: Vec<Pos2> = history
            .iter()
            .enumerate()
            .map(|(i, &val)| {
                let x = egui::lerp(plot.left()..=plot.right(), i as f32 / (n - 1) as f32);
                let norm = (val / max_val).clamp(0.0, 1.0);
                let y = egui::lerp(plot.bottom()..=plot.top(), norm);
                pos2(x, y)
            })
            .collect();

        let mut mesh = Mesh::default();
        let fill_top = alpha(color, 72);
        let fill_bot = alpha(color, 0);
        for seg in pts.windows(2) {
            let base = mesh.vertices.len() as u32;
            mesh.colored_vertex(seg[0], fill_top);
            mesh.colored_vertex(seg[1], fill_top);
            mesh.colored_vertex(pos2(seg[0].x, rect.bottom() - 1.0), fill_bot);
            mesh.colored_vertex(pos2(seg[1].x, rect.bottom() - 1.0), fill_bot);
            mesh.add_triangle(base, base + 1, base + 2);
            mesh.add_triangle(base + 1, base + 3, base + 2);
        }
        p.add(Shape::mesh(mesh));
        p.add(Shape::line(pts, Stroke::new(1.6_f32, color)));
    } else {
        let y = plot.center().y;
        p.line_segment(
            [pos2(plot.left(), y), pos2(plot.right(), y)],
            Stroke::new(1.6_f32, color),
        );
    }

    widgets::paint_text(
        p,
        pos2(rect.left() + 8.0, rect.top() + 5.0),
        Align2::LEFT_TOP,
        "RTT 延迟曲线",
        font(10.5),
        TEXT_3(),
    );
    widgets::paint_text(
        p,
        pos2(rect.right() - 8.0, rect.top() + 5.0),
        Align2::RIGHT_TOP,
        &format!("均值 {avg:.1} · 峰值 {peak:.1} · ±{jitter_ms:.1}ms"),
        mono(10.0),
        TEXT_3(),
    );
}

fn paint_bitrate_loss_chart(
    ui: &mut Ui,
    mbps_history: &std::collections::VecDeque<f32>,
    loss_history: &std::collections::VecDeque<f32>,
    cur_mbps: f64,
    cur_loss_pct: f64,
) {
    let w = ui.available_width();
    let h = 42.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let p = ui.painter();

    p.rect(
        rect,
        Rounding::same(9.0),
        INSET(),
        Stroke::new(1.0_f32, BORDER()),
    );

    let plot = Rect::from_min_max(
        pos2(rect.left() + 2.0, rect.top() + 18.0),
        pos2(rect.right() - 2.0, rect.bottom() - 2.0),
    );

    let peak_mbps = mbps_history
        .iter()
        .copied()
        .fold(cur_mbps as f32, f32::max)
        .max(0.5);
    let max_mbps = (peak_mbps * 1.35).max(2.0);
    let col = CYAN();

    if mbps_history.len() >= 2 {
        let n = mbps_history.len();
        let pts: Vec<Pos2> = mbps_history
            .iter()
            .enumerate()
            .map(|(i, &val)| {
                let x = egui::lerp(plot.left()..=plot.right(), i as f32 / (n - 1) as f32);
                let norm = (val / max_mbps).clamp(0.0, 1.0);
                let y = egui::lerp(plot.bottom()..=plot.top(), norm);
                pos2(x, y)
            })
            .collect();

        let mut mesh = Mesh::default();
        let fill_top = alpha(col, 56);
        let fill_bot = alpha(col, 0);
        for seg in pts.windows(2) {
            let base = mesh.vertices.len() as u32;
            mesh.colored_vertex(seg[0], fill_top);
            mesh.colored_vertex(seg[1], fill_top);
            mesh.colored_vertex(pos2(seg[0].x, rect.bottom() - 1.0), fill_bot);
            mesh.colored_vertex(pos2(seg[1].x, rect.bottom() - 1.0), fill_bot);
            mesh.add_triangle(base, base + 1, base + 2);
            mesh.add_triangle(base + 1, base + 3, base + 2);
        }
        p.add(Shape::mesh(mesh));
        p.add(Shape::line(pts, Stroke::new(1.4_f32, col)));

        for (i, &loss) in loss_history.iter().enumerate() {
            if loss >= 0.5 && n > 1 {
                let x = egui::lerp(plot.left()..=plot.right(), i as f32 / (n - 1) as f32);
                let h_ratio = (loss / 10.0).clamp(0.25, 1.0);
                let top_y = egui::lerp(plot.bottom()..=plot.top(), h_ratio);
                p.line_segment(
                    [pos2(x, plot.bottom()), pos2(x, top_y)],
                    Stroke::new(2.0_f32, alpha(RED(), 210)),
                );
            }
        }
    }

    widgets::paint_text(
        p,
        pos2(rect.left() + 8.0, rect.top() + 4.0),
        Align2::LEFT_TOP,
        "码率 & 丢包趋势",
        font(10.5),
        TEXT_3(),
    );
    let right_txt = if cur_loss_pct >= 0.5 {
        format!("峰值 {peak_mbps:.1}M · 丢包 {cur_loss_pct:.1}%")
    } else {
        format!("峰值 {peak_mbps:.1} Mbps · 0 丢包")
    };
    widgets::paint_text(
        p,
        pos2(rect.right() - 8.0, rect.top() + 4.0),
        Align2::RIGHT_TOP,
        &right_txt,
        mono(10.0),
        if cur_loss_pct >= 1.0 {
            loss_color(cur_loss_pct)
        } else {
            TEXT_3()
        },
    );
}

fn stat_tile_rich(
    ui: &mut Ui,
    width: f32,
    label: &str,
    value: &str,
    sub: &str,
    color: Color32,
    is_mono: bool,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 50.0), Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        Rounding::same(9.0),
        INSET(),
        Stroke::new(1.0_f32, BORDER()),
    );
    let label_g = p.layout_no_wrap(label.to_string(), font(10.0), TEXT_3());
    let label_w = label_g.size().x;
    p.galley(pos2(rect.left() + 9.0, rect.top() + 5.0), label_g, TEXT_3());
    let sub_max_w = (width - 18.0 - label_w - 6.0).max(52.0);
    let sub_g = widgets::galley_truncated(p, sub, font(9.5), TEXT_3(), sub_max_w);
    p.galley(
        pos2(rect.right() - sub_g.size().x - 9.0, rect.top() + 5.5),
        sub_g,
        TEXT_3(),
    );
    let vf = if is_mono { mono(13.0) } else { semibold(11.5) };
    let vg = widgets::galley_truncated(p, value, vf, color, width - 18.0);
    p.galley(
        pos2(rect.left() + 9.0, rect.bottom() - vg.size().y - 7.0),
        vg,
        color,
    );
}
