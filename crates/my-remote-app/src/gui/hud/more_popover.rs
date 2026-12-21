//! 「控制与悬浮窗设置」浮层面板（释放卡键 / 只读 / CAD / 文件传输 + 悬浮窗与网络监控偏好）。

use super::compact_pill_btn;
use super::popover_shell::{show_popover, PopoverAlign};
use crate::engine::{ConnectedSessionInfo, EngineCommand, EngineHandle};
use crate::gui::icons::{self, Icon};
use crate::gui::state::{
    HudDockEdge, HudPopover, SessionAction, UiLocalState, MAX_NET_OVERLAY_OPACITY_PCT,
    MIN_NET_OVERLAY_OPACITY_PCT,
};
use crate::gui::theme::*;
use crate::gui::widgets;
use egui::{
    vec2, Align, Color32, CursorIcon, Frame, Id, Layout, Margin, Pos2, Rect, Response, Rounding,
    Sense, Stroke, Ui, Vec2,
};
use my_remote_proto::{InputEvent, PlatformOs};
use std::time::Duration;

#[allow(clippy::too_many_arguments)]
pub(super) fn render_more_popover(
    ctx: &egui::Context,
    popover_id: Id,
    screen: Rect,
    hud_rect: Rect,
    info: &ConnectedSessionInfo,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    show_popover(
        ctx,
        popover_id,
        screen,
        hud_rect,
        348.0,
        360.0,
        PopoverAlign::Right,
        9.0,
        |ui, inner_w| {
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::icon_button(ui, Icon::Close, 22.0, TEXT_3(), false).clicked() {
                        ui_state.hud.set_popover(HudPopover::More, false);
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        widgets::icon_at(ui, Icon::Sliders, 14.0, ACCENT_TEXT());
                        widgets::text(ui, "控制与悬浮窗设置", bold(13.0), TEXT());
                    });
                });
            });

            widgets::divider(ui, 1.0);

            // 2×2 快捷操作按钮网格
            let gap = 7.0;
            let btn_w = (inner_w - gap) * 0.5;
            let now = ui.input(|i| i.time);
            let flashed = now < ui_state.hud.release_flash_until;

            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = gap;

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    if action_grid_btn(
                        ui,
                        btn_w,
                        if flashed { Icon::Check } else { Icon::Keyboard },
                        if flashed { "已释放全部按键" } else { "释放卡键" },
                        flashed,
                        if flashed { GREEN() } else { TEXT() },
                        true,
                    )
                    .on_hover_text("释放远端所有可能卡住的修饰键与按键")
                    .clicked()
                    {
                        engine.send_input(info.session_id, InputEvent::ReleaseAll);
                        ui_state.hud.release_flash_until = now + 0.9;
                        ui.ctx().request_repaint_after(Duration::from_millis(950));
                    }

                    if action_grid_btn(
                        ui,
                        btn_w,
                        if info.view_only { Icon::Eye } else { Icon::Mouse },
                        if info.view_only { "切回键鼠控制" } else { "切换只读观看" },
                        info.view_only,
                        if info.view_only { AMBER() } else { GREEN() },
                        true,
                    )
                    .on_hover_text("在键鼠控制与纯观看只读模式间切换")
                    .clicked()
                    {
                        let next = !info.view_only;
                        if next {
                            engine.send_input(info.session_id, InputEvent::ReleaseAll);
                        }
                        engine.send(EngineCommand::SetViewOnly {
                            session_id: info.session_id,
                            view_only: next,
                        });
                    }
                });

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    let can_cad =
                        info.host_os == PlatformOs::Windows && !info.view_only && !info.assisted;
                    if action_grid_btn(
                        ui,
                        btn_w,
                        Icon::Key,
                        "发送 Ctrl+Alt+Del",
                        false,
                        if can_cad { TEXT() } else { TEXT_3() },
                        can_cad,
                    )
                    .on_hover_text(if can_cad {
                        "向远端 Windows 发送安全注意序列 (SAS)"
                    } else {
                        "仅支持控制中的 Windows 被控端"
                    })
                    .clicked()
                        && can_cad
                    {
                        engine.send(EngineCommand::SendSecureAttentionSequence(info.session_id));
                        ui_state.hud.set_popover(HudPopover::More, false);
                    }

                    let can_file =
                        info.file_transfer.is_some() && !info.view_only && !info.assisted;
                    if action_grid_btn(
                        ui,
                        btn_w,
                        Icon::Copy,
                        if can_file { "打开文件传输" } else { "查看网络监控" },
                        false,
                        if can_file { ACCENT_TEXT() } else { CYAN() },
                        true,
                    )
                    .clicked()
                    {
                        ui_state.hud.set_popover(HudPopover::More, false);
                        if can_file {
                            ui_state.push_action(SessionAction::OpenFileTransfer);
                        } else {
                            ui_state.hud.set_popover(HudPopover::Stats, true);
                        }
                    }
                });
            });

            widgets::divider(ui, 1.0);

            let mut changed = false;
            if widgets::toggle_row(
                ui,
                Icon::Pulse,
                "常驻显示网络状态",
                Some("右下角纯叠加显示延迟、丢包与帧率（鼠标穿透）"),
                &mut ui_state.hud.show_net_overlay,
            )
            .changed()
            {
                changed = true;
            }
            if ui_state.hud.show_net_overlay {
                Frame::none()
                    .fill(INSET())
                    .stroke(Stroke::new(1.0_f32, BORDER()))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(Margin::symmetric(9.0, 6.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                let cur = ui_state.hud.net_overlay_opacity_pct;
                                if compact_pill_btn(ui, "＋", false, TEXT_2()).clicked() {
                                    ui_state.hud.net_overlay_opacity_pct =
                                        cur.saturating_add(5).min(MAX_NET_OVERLAY_OPACITY_PCT);
                                    changed = true;
                                }
                                widgets::text(ui, &format!("{cur}%"), mono(11.0), TEXT());
                                if compact_pill_btn(ui, "－", false, TEXT_2()).clicked() {
                                    ui_state.hud.net_overlay_opacity_pct =
                                        cur.saturating_sub(5).max(MIN_NET_OVERLAY_OPACITY_PCT);
                                    changed = true;
                                }
                                for preset in [65u8, 50, 35] {
                                    if compact_pill_btn(
                                        ui,
                                        &format!("{preset}%"),
                                        cur == preset,
                                        CYAN(),
                                    )
                                    .clicked()
                                    {
                                        ui_state.hud.net_overlay_opacity_pct = preset;
                                        changed = true;
                                    }
                                }
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    widgets::text(ui, "角标底衬", font(11.0), TEXT_2());
                                });
                            });
                        });
                    });
            }
            if widgets::toggle_row(
                ui,
                Icon::Fullscreen,
                "全屏时自动隐藏悬浮窗",
                Some("仅留顶边极细微光条，鼠标移至顶部自动呼出"),
                &mut ui_state.hud.auto_hide_fullscreen,
            )
            .changed()
            {
                changed = true;
            }
            if widgets::toggle_row(
                ui,
                Icon::Pin,
                "固定悬浮窗亮度",
                Some("鼠标移开后保持高亮不淡化"),
                &mut ui_state.hud.pinned,
            )
            .changed()
            {
                changed = true;
            }
            if widgets::toggle_row(
                ui,
                Icon::ChevronUp,
                "新会话默认收起悬浮窗",
                Some("连接后以极简贴边胶囊进入，不遮挡顶栏标签"),
                &mut ui_state.hud.start_collapsed,
            )
            .changed()
            {
                changed = true;
            }
            if changed {
                ui_state.hud.persist_prefs();
            }

            widgets::divider(ui, 1.0);

            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if compact_pill_btn(ui, "复位位置", false, TEXT_2()).clicked() {
                        ui_state.hud.pos = None;
                        ui_state.hud.dock_edge = HudDockEdge::Top;
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        widgets::text(
                            ui,
                            "提示：拖动悬浮窗靠边缘松手可自动贴边",
                            font(10.5),
                            TEXT_3(),
                        );
                    });
                });
            });
        },
    );
}

fn action_grid_btn(
    ui: &mut Ui,
    width: f32,
    icon: Icon,
    label: &str,
    active: bool,
    accent: Color32,
    enabled: bool,
) -> Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 34.0), sense);
    let hovered = enabled && resp.hovered();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let (fill, stroke, fg) = if !enabled {
            (INSET(), BORDER(), TEXT_3())
        } else if active {
            (alpha(accent, 28), alpha(accent, 110), accent)
        } else if hovered {
            (mix(INSET(), TEXT(), 0.06), BORDER_STRONG(), accent)
        } else {
            (INSET(), BORDER(), accent)
        };
        p.rect(rect, Rounding::same(9.0), fill, Stroke::new(1.0_f32, stroke));
        let cy = rect.center().y;
        let x = rect.left() + 10.0;
        icons::paint(
            p,
            Rect::from_center_size(Pos2::new(x + 7.0, cy), Vec2::splat(14.0)),
            icon,
            fg,
        );
        let g = widgets::galley_truncated(p, label, semibold(11.5), fg, width - 34.0);
        p.galley(Pos2::new(x + 20.0, cy - g.size().y * 0.5), g, fg);
    }
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}
