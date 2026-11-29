//! 模态弹窗：3 阶段 P2P 连接管线进度框 + 固定访问短密码验证框
//! 1:1 严格对齐 ui_preview.html `.modal` 设计规范。

use super::icons::{self, Icon};
use super::state::UiLocalState;
use super::theme::*;
use super::widgets::{self, Btn, FieldOpts, Lead};
use crate::engine::{EngineCommand, EngineHandle};
use egui::{
    pos2, vec2, Align, Align2, Color32, Frame, Key, Layout, Margin, Order, Pos2, Rect, Rounding,
    Sense, Stroke, Ui, Vec2,
};

fn render_scrim(ctx: &egui::Context, id_salt: &str) {
    let screen = ctx.screen_rect();
    egui::Area::new(egui::Id::new(id_salt))
        .order(Order::Middle)
        .interactable(true)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            ui.allocate_rect(screen, Sense::click());
            ui.painter().rect_filled(screen, 0.0, scrim());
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
            // `.modal { width: 400px; padding: 26px 24px 22px; gap: 12px; }` -> inner_w = 352px
            let inner_w = 352.0;
            let mut prep = Frame::none()
                .fill(SURFACE())
                .stroke(Stroke::new(1.0_f32, BORDER_STRONG()))
                .rounding(Rounding::same(16.0))
                .shadow(modal_shadow())
                .inner_margin(Margin {
                    left: 24.0,
                    right: 24.0,
                    top: 26.0,
                    bottom: 22.0,
                })
                .begin(ui);

            prep.content_ui.set_width(inner_w);
            prep.content_ui.vertical_centered(|ui| {
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = 12.0;

                // 顶部 64×64 动态进度环（内嵌 SURFACE 空心底 + 24px 描边闪电，严格匹配 `.ring`）
                let (ring_r, _) = ui.allocate_exact_size(Vec2::splat(64.0), Sense::hover());
                widgets::progress_ring(ui, ring_r.center(), 29.0, ACCENT_HI());
                icons::paint(
                    ui.painter(),
                    Rect::from_center_size(ring_r.center(), Vec2::splat(24.0)),
                    Icon::Bolt,
                    ACCENT_TEXT(),
                );

                // 目标设备标题（`.modal .t { font-weight: 700; font-size: 17px; }`）
                widgets::text(ui, &format!("正在连接 {target_name}"), bold(17.0), TEXT());

                // 紧凑目标 IP 胶囊（`.pill`，精确按文本宽度分配，绝不拉满全宽！）
                {
                    let g_ip = ui
                        .painter()
                        .layout_no_wrap(target_ip.to_string(), mono(12.0), TEXT_2());
                    let pw = g_ip.size().x + 22.0;
                    let ph = 23.0;
                    let (pill_r, _) = ui.allocate_exact_size(vec2(pw, ph), Sense::hover());
                    ui.painter().rect(
                        pill_r,
                        Rounding::same(99.0),
                        INSET(),
                        Stroke::new(1.0_f32, BORDER()),
                    );
                    ui.painter()
                        .galley(pill_r.center() - g_ip.size() * 0.5, g_ip, TEXT_2());
                }

                // 3 阶段连接管线指示器（`.steps`：按需组网 → P2P 打洞 → 4:4:4 串流）
                paint_connection_pipeline(ui, active_step);

                // 当前阶段详情条（`.stage-txt`：左对齐文本！）
                ui.allocate_ui_with_layout(
                    vec2(inner_w, 0.0),
                    Layout::top_down(Align::Min),
                    |ui| {
                        Frame::none()
                            .fill(INSET())
                            .stroke(Stroke::new(1.0_f32, BORDER()))
                            .rounding(Rounding::same(9.0))
                            .inner_margin(Margin::symmetric(12.0, 9.0))
                            .show(ui, |ui| {
                                ui.set_width(inner_w - 24.0);
                                widgets::para(ui, stage, font(12.0), TEXT_2());
                            });
                    },
                );

                // 全宽「取消连接  Esc」按钮
                let cancel_clicked = paint_fullwidth_cancel_btn(ui, inner_w);
                if cancel_clicked || esc_hit {
                    engine.send(EngineCommand::CancelOrDisconnect);
                }
            });

            let outer = prep.end(ui).rect;
            ui.painter().line_segment(
                [
                    Pos2::new(outer.left() + 18.0, outer.top() + 0.8),
                    Pos2::new(outer.right() - 18.0, outer.top() + 0.8),
                ],
                Stroke::new(1.0_f32, sheen(20)),
            );
        });
}

fn paint_connection_pipeline(ui: &mut Ui, active_step: usize) {
    let steps = ["按需组网", "P2P 打洞", "4:4:4 串流"];
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, 52.0), Sense::hover());
    let p = ui.painter();

    let col_w = w / 3.0;
    let cy = rect.top() + 15.0;
    let xs = [
        rect.left() + col_w * 0.5,
        rect.center().x,
        rect.right() - col_w * 0.5,
    ];

    // 连接轨道线
    for i in 0..2 {
        let a = Pos2::new(xs[i] + 12.0, cy);
        let b = Pos2::new(xs[i + 1] - 12.0, cy);
        let col = if active_step > i { GREEN() } else { BORDER() };
        p.line_segment([a, b], Stroke::new(2.0_f32, col));
        if active_step == i {
            let phase = (ui.input(|inp| inp.time) * 1.3 % 1.0) as f32;
            let seg_len = (b.x - a.x) * 0.36;
            let sx = egui::lerp(a.x..=(b.x - seg_len).max(a.x), phase);
            p.line_segment(
                [pos2(sx, cy), pos2((sx + seg_len).min(b.x), cy)],
                Stroke::new(2.0_f32, ACCENT_HI()),
            );
        }
    }

    // 三个节点圆圈与标签（严格匹配 `.step.done` / `.step.act` / `.step`）
    for (i, label) in steps.iter().enumerate() {
        let center = Pos2::new(xs[i], cy);
        if i < active_step {
            p.circle_filled(center, 12.0, GREEN());
            icons::paint(
                p,
                Rect::from_center_size(center, Vec2::splat(13.0)),
                Icon::Check,
                Color32::WHITE,
            );
            widgets::paint_text(
                p,
                Pos2::new(xs[i], cy + 25.0),
                Align2::CENTER_CENTER,
                label,
                font(11.5),
                TEXT_2(),
            );
        } else if i == active_step {
            // CSS: box-shadow: 0 0 0 5px color-mix(in srgb, var(--accent) 22%, transparent)
            p.circle_filled(center, 17.0, alpha(ACCENT(), 56));
            p.circle_filled(center, 12.0, ACCENT());
            p.circle_filled(center, 3.5, Color32::WHITE);
            widgets::paint_text(
                p,
                Pos2::new(xs[i], cy + 25.0),
                Align2::CENTER_CENTER,
                label,
                semibold(11.5),
                TEXT(),
            );
        } else {
            p.circle_filled(center, 12.0, INSET());
            p.circle_stroke(center, 12.0, Stroke::new(1.0_f32, BORDER()));
            widgets::paint_text(
                p,
                Pos2::new(xs[i], cy + 25.0),
                Align2::CENTER_CENTER,
                label,
                font(11.5),
                TEXT_3(),
            );
        }
    }
}

fn paint_fullwidth_cancel_btn(ui: &mut Ui, width: f32) -> bool {
    let h = 34.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(width, h), Sense::click());
    let hovered = resp.hovered();
    let pressed = resp.is_pointer_button_down_on();
    let ht = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("cancel_hov"), hovered, 0.12);
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let p = ui.painter();
    let fill = if pressed {
        if is_light() { BORDER_SOFT() } else { INSET() }
    } else {
        mix(SURFACE(), RAISED(), ht)
    };
    p.rect(
        rect,
        Rounding::same(R_CTRL),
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
    let g_lbl = p.layout_no_wrap("取消连接".to_string(), semibold(13.0), TEXT());
    let g_esc = p.layout_no_wrap("Esc".to_string(), font(12.5), TEXT_3());
    let gap = 7.0;
    let total_w = g_lbl.size().x + gap + g_esc.size().x;
    let sx = rect.center().x - total_w * 0.5;
    p.galley(
        Pos2::new(sx, rect.center().y - g_lbl.size().y * 0.5),
        g_lbl.clone(),
        TEXT(),
    );
    p.galley(
        Pos2::new(
            sx + g_lbl.size().x + gap,
            rect.center().y - g_esc.size().y * 0.5,
        ),
        g_esc,
        TEXT_3(),
    );
    resp.clicked()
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

            prep.content_ui.set_width(368.0);
            prep.content_ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    let (emblem, _) = ui.allocate_exact_size(Vec2::splat(38.0), Sense::hover());
                    ui.painter()
                        .rect_filled(emblem, Rounding::same(10.0), alpha(AMBER(), 34));
                    icons::paint(
                        ui.painter(),
                        Rect::from_center_size(emblem.center(), Vec2::splat(18.0)),
                        Icon::Lock,
                        AMBER(),
                    );

                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            widgets::text(ui, "输入访问密码", bold(16.0), TEXT());
                            if view_only {
                                widgets::badge(ui, Lead::Icon(Icon::Eye), "只读", AMBER());
                            }
                        });
                        widgets::text(
                            ui,
                            &format!("{target_name} · {target_ip}"),
                            mono(12.0),
                            TEXT_2(),
                        );
                    });
                });

                ui.add_space(14.0);
                widgets::para(
                    ui,
                    "目标主机已开启固定访问密码二次校验，请输入访问密码后继续连接。",
                    font(12.5),
                    TEXT_2(),
                );
                ui.add_space(12.0);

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
                        height: Some(36.0),
                        ..Default::default()
                    },
                );
                if !ui_state.password_focused_once {
                    resp.request_focus();
                    ui_state.password_focused_once = true;
                }
                let enter_hit = widgets::submitted(ui, &resp)
                    || (resp.has_focus() && ui.input(|i| i.key_pressed(Key::Enter)));

                if let Some(err) = error {
                    ui.add_space(10.0);
                    Frame::none()
                        .fill(tint_bg(RED()))
                        .stroke(Stroke::new(1.0_f32, alpha(RED(), 100)))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(Margin::symmetric(10.0, 7.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 7.0;
                                widgets::icon_at(ui, Icon::Alert, 14.0, RED());
                                widgets::para(
                                    ui,
                                    err,
                                    font(12.0),
                                    if is_light() {
                                        RED_DEEP()
                                    } else {
                                        Color32::from_rgb(254, 202, 202)
                                    },
                                );
                            });
                        });
                }

                ui.add_space(16.0);

                let can_submit = !ui_state.password_input.trim().is_empty();
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;

                    if Btn::primary("确认连接")
                        .icon(Icon::Bolt)
                        .height(34.0)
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
                        .height(34.0)
                        .min_width(76.0)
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
                    Pos2::new(outer.left() + 18.0, outer.top() + 0.8),
                    Pos2::new(outer.right() - 18.0, outer.top() + 0.8),
                ],
                Stroke::new(1.0_f32, sheen(20)),
            );
        });
}
