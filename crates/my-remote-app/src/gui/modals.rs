//! 模态弹窗：3 阶段 P2P 连接管线进度框 + 固定访问短密码验证框

use super::icons::{self, Icon};
use super::state::UiLocalState;
use super::theme::*;
use super::widgets::{self, Btn, FieldOpts, Lead};
use crate::engine::{EngineCommand, EngineHandle};
use egui::{
    vec2, Align, Align2, Color32, Frame, Key, Layout, Margin, Order, Pos2, Rect, Rounding, Sense,
    Stroke, Ui, Vec2,
};

fn render_scrim(ctx: &egui::Context, id_salt: &str) {
    let screen = ctx.screen_rect();
    egui::Area::new(egui::Id::new(id_salt))
        .order(Order::Middle)
        .interactable(false)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            ui.painter()
                .rect_filled(screen, 0.0, scrim());
        });
}

fn infer_pipeline_step(stage: &str) -> usize {
    if stage.contains("握手")
        || stage.contains("4:4:4")
        || stage.contains("画面")
        || stage.contains("协商")
    {
        2
    } else if stage.contains("打洞")
        || stage.contains("唤醒")
        || stage.contains("P2P 直连")
        || stage.contains("重连")
        || stage.contains("重试")
        || stage.contains("等待对端")
        || stage.contains("加密连接")
        || stage.contains("加密会话")
    {
        1
    } else {
        0
    }
}

pub fn render_connecting_modal(
    ctx: &egui::Context,
    target_name: &str,
    target_ip: &str,
    stage: &str,
    engine: &EngineHandle,
) {
    render_scrim(ctx, "connecting_backdrop");

    let esc_hit = ctx.input(|i| i.key_pressed(Key::Escape));
    let active_step = infer_pipeline_step(stage);

    egui::Area::new(egui::Id::new("connecting_modal_card"))
        .order(Order::Foreground)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            let mut prep = Frame::none()
                .fill(SURFACE())
                .stroke(Stroke::new(1.0_f32, BORDER_STRONG()))
                .rounding(Rounding::same(16.0))
                .shadow(modal_shadow())
                .inner_margin(Margin::symmetric(26.0, 24.0))
                .begin(ui);

            prep.content_ui.set_width(390.0);
            prep.content_ui.vertical_centered(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;

                // 顶部动态进度环 + 中心闪电矢量图标
                let (ring_r, _) = ui.allocate_exact_size(Vec2::splat(60.0), Sense::hover());
                ui.painter()
                    .circle_filled(ring_r.center(), 27.0, alpha(ACCENT(), 20));
                widgets::progress_ring(ui, ring_r.center(), 24.0, ACCENT_HI());
                icons::paint(
                    ui.painter(),
                    Rect::from_center_size(ring_r.center(), Vec2::splat(18.0)),
                    Icon::Bolt,
                    ACCENT_HI(),
                );

                ui.add_space(14.0);

                // 目标设备标题
                widgets::text(ui, &format!("正在连接 {target_name}"), bold(17.5), TEXT());
                ui.add_space(6.0);

                // 目标 IP 胶囊
                Frame::none()
                    .fill(INSET())
                    .stroke(Stroke::new(1.0_f32, BORDER_SOFT()))
                    .rounding(Rounding::same(7.0))
                    .inner_margin(Margin::symmetric(10.0, 3.0))
                    .show(ui, |ui| {
                        widgets::text(ui, target_ip, mono(12.0), TEXT_2());
                    });

                ui.add_space(20.0);

                // 3 阶段连接管线指示器（按需组网 → P2P 打洞 → 4:4:4 串流）
                paint_connection_pipeline(ui, active_step);

                ui.add_space(16.0);

                // 当前阶段详情条
                Frame::none()
                    .fill(INSET())
                    .stroke(Stroke::new(1.0_f32, BORDER_SOFT()))
                    .rounding(Rounding::same(9.0))
                    .inner_margin(Margin::symmetric(12.0, 8.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.vertical_centered(|ui| {
                            widgets::para(ui, stage, font(12.5), TEXT_2());
                        });
                    });

                ui.add_space(18.0);

                if Btn::secondary("取消连接")
                    .icon(Icon::Close)
                    .height(34.0)
                    .min_width(126.0)
                    .show(ui)
                    .clicked()
                    || esc_hit
                {
                    engine.send(EngineCommand::CancelOrDisconnect);
                }
            });

            let outer = prep.end(ui).rect;
            // 顶部微妙光泽线
            ui.painter().line_segment(
                [
                    Pos2::new(outer.left() + 20.0, outer.top() + 1.0),
                    Pos2::new(outer.right() - 20.0, outer.top() + 1.0),
                ],
                Stroke::new(1.0_f32, sheen(26)),
            );
        });
}

fn paint_connection_pipeline(ui: &mut Ui, active_step: usize) {
    let steps = ["按需组网", "P2P 打洞", "4:4:4 串流"];
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, 54.0), Sense::hover());
    let p = ui.painter();

    let pad_x = 46.0;
    let cy = rect.top() + 16.0;
    let xs = [
        rect.left() + pad_x,
        rect.center().x,
        rect.right() - pad_x,
    ];

    // 连接轨道线
    for i in 0..2 {
        let a = Pos2::new(xs[i] + 13.0, cy);
        let b = Pos2::new(xs[i + 1] - 13.0, cy);
        let col = if active_step > i { GREEN() } else { BORDER() };
        p.line_segment([a, b], Stroke::new(2.0_f32, col));
        if active_step == i {
            // 流动进度高光
            let phase = (ui.input(|inp| inp.time) * 1.4 % 1.0) as f32;
            let seg_len = (b.x - a.x) * 0.36;
            let sx = egui::lerp(a.x..=(b.x - seg_len).max(a.x), phase);
            p.line_segment(
                [Pos2::new(sx, cy), Pos2::new((sx + seg_len).min(b.x), cy)],
                Stroke::new(2.0_f32, ACCENT_HI()),
            );
        }
    }

    // 三个节点圆圈与标签
    for (i, label) in steps.iter().enumerate() {
        let center = Pos2::new(xs[i], cy);
        if i < active_step {
            p.circle_filled(center, 11.0, alpha(GREEN(), 38));
            p.circle_stroke(center, 11.0, Stroke::new(1.4_f32, GREEN()));
            icons::paint(
                p,
                Rect::from_center_size(center, Vec2::splat(11.0)),
                Icon::Check,
                GREEN(),
            );
            widgets::paint_text(
                p,
                Pos2::new(xs[i], cy + 25.0),
                Align2::CENTER_CENTER,
                label,
                font(12.0),
                GREEN(),
            );
        } else if i == active_step {
            let t = (ui.input(|inp| inp.time) % 1.6 / 1.6) as f32;
            p.circle_stroke(
                center,
                11.0 + t * 8.0,
                Stroke::new(1.2_f32, alpha(ACCENT_HI(), ((1.0 - t) * 150.0) as u8)),
            );
            p.circle_filled(center, 11.0, alpha(ACCENT(), 48));
            p.circle_stroke(center, 11.0, Stroke::new(1.6_f32, ACCENT_HI()));
            p.circle_filled(center, 4.0, ACCENT_HI());
            widgets::paint_text(
                p,
                Pos2::new(xs[i], cy + 25.0),
                Align2::CENTER_CENTER,
                label,
                bold(12.0),
                TEXT(),
            );
        } else {
            p.circle_filled(center, 10.5, INSET());
            p.circle_stroke(center, 10.5, Stroke::new(1.2_f32, BORDER_STRONG()));
            p.circle_filled(center, 3.0, TEXT_3());
            widgets::paint_text(
                p,
                Pos2::new(xs[i], cy + 25.0),
                Align2::CENTER_CENTER,
                label,
                font(12.0),
                TEXT_3(),
            );
        }
    }
}

pub fn render_password_modal(
    ctx: &egui::Context,
    target_name: &str,
    target_ip: &str,
    view_only: bool,
    error: Option<&str>,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    render_scrim(ctx, "pw_backdrop");

    let esc_hit = ctx.input(|i| i.key_pressed(Key::Escape));

    egui::Area::new(egui::Id::new("password_modal_card"))
        .order(Order::Foreground)
        .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
        .show(ctx, |ui| {
            let mut prep = Frame::none()
                .fill(SURFACE())
                .stroke(Stroke::new(1.0_f32, BORDER_STRONG()))
                .rounding(Rounding::same(16.0))
                .shadow(modal_shadow())
                .inner_margin(Margin::same(24.0))
                .begin(ui);

            prep.content_ui.set_width(376.0);
            prep.content_ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;

                // 顶部图标与标题
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    let (emblem, _) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::hover());
                    ui.painter().rect(
                        emblem,
                        Rounding::same(11.0),
                        alpha(AMBER(), 28),
                        Stroke::new(1.0_f32, alpha(AMBER(), 82)),
                    );
                    icons::paint(
                        ui.painter(),
                        Rect::from_center_size(emblem.center(), Vec2::splat(19.0)),
                        Icon::Lock,
                        AMBER(),
                    );

                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            widgets::text(ui, "输入访问密码", bold(16.5), TEXT());
                            if view_only {
                                widgets::badge(ui, Lead::Icon(Icon::Eye), "只读", AMBER());
                            }
                        });
                        widgets::text(
                            ui,
                            &format!("{target_name}  ·  {target_ip}"),
                            mono(12.0),
                            TEXT_2(),
                        );
                    });
                });

                ui.add_space(16.0);
                widgets::para(
                    ui,
                    "目标主机已开启固定访问密码二次校验，请输入 6~8 位访问密码后继续连接。",
                    font(12.5),
                    TEXT_2(),
                );
                ui.add_space(12.0);

                // 聚焦密码输入框（仅打开时请求一次焦点，不干扰显示密码与取消按钮）
                let resp = widgets::text_field(
                    ui,
                    "modal_access_pw",
                    &mut ui_state.password_input,
                    "请输入访问密码",
                    ui.available_width(),
                    FieldOpts {
                        icon: Some(Icon::Key),
                        password: true,
                        reveal: Some(&mut ui_state.show_modal_password),
                        invalid: error.is_some(),
                        height: Some(38.0),
                        ..Default::default()
                    },
                );
                if !ui_state.password_focused_once {
                    resp.request_focus();
                    ui_state.password_focused_once = true;
                }
                let enter_hit = widgets::submitted(ui, &resp)
                    || (resp.has_focus() && ui.input(|i| i.key_pressed(Key::Enter)));

                // 错误提示横幅
                if let Some(err) = error {
                    ui.add_space(10.0);
                    Frame::none()
                        .fill(tint_bg(RED()))
                        .stroke(Stroke::new(1.0_f32, alpha(RED(), 120)))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(Margin::symmetric(10.0, 7.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 7.0;
                                widgets::icon_at(ui, Icon::Alert, 14.0, RED());
                                widgets::para(ui, err, font(12.0), if is_light() { RED_DEEP() } else { Color32::from_rgb(254, 202, 202) });
                            });
                        });
                }

                ui.add_space(18.0);

                // 底部按钮行
                let can_submit = !ui_state.password_input.trim().is_empty();
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 9.0;

                    if Btn::primary("确认连接")
                        .icon(Icon::Bolt)
                        .height(35.0)
                        .min_width(114.0)
                        .enabled(can_submit)
                        .show(ui)
                        .clicked()
                        || (enter_hit && can_submit)
                    {
                        let pw = ui_state.password_input.trim().to_string();
                        engine.send(EngineCommand::ConnectPeer {
                            target_name: target_name.to_string(),
                            target_ip: target_ip.to_string(),
                            view_only,
                            access_password: Some(pw),
                        });
                    }

                    if Btn::secondary("取消")
                        .height(35.0)
                        .min_width(80.0)
                        .show(ui)
                        .clicked()
                        || esc_hit
                    {
                        ui_state.password_input.clear();
                        ui_state.password_focused_once = false;
                        engine.send(EngineCommand::DismissPasswordPrompt);
                    }
                });
            });

            let outer = prep.end(ui).rect;
            ui.painter().line_segment(
                [
                    Pos2::new(outer.left() + 20.0, outer.top() + 1.0),
                    Pos2::new(outer.right() - 20.0, outer.top() + 1.0),
                ],
                Stroke::new(1.0_f32, sheen(26)),
            );
        });
}
