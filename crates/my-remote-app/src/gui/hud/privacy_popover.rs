//! 「远端隐私与安全」浮层面板（隐私屏保、断连自动锁屏与一键立即锁屏断开）。

use super::popover_shell::{show_popover, PopoverAlign};
use crate::engine::{ConnectedSessionInfo, EngineCommand, EngineHandle};
use crate::gui::icons::Icon;
use crate::gui::state::{HudPopover, SessionAction, UiLocalState};
use crate::gui::theme::*;
use crate::gui::widgets::{self, Btn, Lead};
use egui::{Align, Frame, Id, Layout, Margin, Rect, Rounding, Stroke};
use my_remote_proto::PlatformOs;

pub(super) fn render_privacy_popover(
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
        368.0,
        280.0,
        PopoverAlign::Center,
        10.0,
        |ui, _inner_w| {
            let (badge_txt, badge_col) = match &info.privacy_state {
                Some(ps) if ps.privacy_curtain_active => ("物理屏已遮挡", GREEN()),
                Some(ps) if ps.privacy_curtain_enabled => ("遮罩待命", AMBER()),
                Some(ps) if ps.auto_lock_on_disconnect => ("断连自动锁屏", CYAN()),
                _ => ("标准共享", TEXT_3()),
            };

            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::icon_button(ui, Icon::Close, 22.0, TEXT_3(), false).clicked() {
                        ui_state.hud.set_popover(HudPopover::Privacy, false);
                    }
                    widgets::badge(ui, Lead::Dot, badge_txt, badge_col);
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        widgets::icon_at(ui, Icon::ShieldCheck, 14.0, ACCENT_TEXT());
                        widgets::text(ui, "远端隐私与安全", bold(13.0), TEXT());
                    });
                });
            });

            widgets::divider(ui, 1.0);

            if let Some(ps) = &info.privacy_state {
                let mut curtain_flag = ps.privacy_curtain_enabled;
                let is_mac_host = info.host_os == PlatformOs::MacOs;
                let curtain_sub = if ps.supports_privacy_curtain {
                    if is_mac_host {
                        "遮挡被控端所有显示器并拦截现场键鼠（现场 Ctrl+Option+Esc 可退）"
                    } else {
                        "隐藏被控端所有显示器并拦截现场误触（现场 Ctrl+Alt+End 可退）"
                    }
                } else if is_mac_host {
                    "被控端需 macOS 12.3+ 且已授予「屏幕录制」权限才能开启无黑屏遮罩"
                } else {
                    "被控端需 Windows 10 2004+ 且开启 DWM 才能使用无黑屏遮罩"
                };
                if widgets::toggle_row(
                    ui,
                    Icon::EyeOff,
                    "隐私屏保（防现场窥屏与误触）",
                    Some(curtain_sub),
                    &mut curtain_flag,
                )
                .changed()
                {
                    engine.send(EngineCommand::SetRemotePrivacyConfig {
                        session_id: info.session_id,
                        privacy_curtain: Some(curtain_flag),
                        auto_lock_on_disconnect: None,
                    });
                }

                let mut lock_flag = ps.auto_lock_on_disconnect;
                let lock_sub = if is_mac_host {
                    "主动断开、关闭窗口或异常掉线时自动进入 macOS 锁屏"
                } else {
                    "主动断开、关闭窗口或异常掉线时自动进入 Windows 锁屏"
                };
                if widgets::toggle_row(
                    ui,
                    Icon::Lock,
                    "断开连接后自动锁定远端屏幕",
                    Some(lock_sub),
                    &mut lock_flag,
                )
                .changed()
                {
                    engine.send(EngineCommand::SetRemotePrivacyConfig {
                        session_id: info.session_id,
                        privacy_curtain: None,
                        auto_lock_on_disconnect: Some(lock_flag),
                    });
                }

                if let Some(notice) = &ps.last_notice {
                    let col = if ps.privacy_curtain_active {
                        CYAN()
                    } else {
                        AMBER()
                    };
                    Frame::none()
                        .fill(INSET())
                        .stroke(Stroke::new(1.0_f32, alpha(col, 75)))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(Margin::symmetric(9.0, 6.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            widgets::para(ui, notice, font(11.0), col);
                        });
                }

                if ps.supports_auto_lock {
                    widgets::divider(ui, 1.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if Btn::danger_solid("立即锁屏并断开")
                                .icon(Icon::Lock)
                                .height(30.0)
                                .size(12.0)
                                .show(ui)
                                .on_hover_text("立即锁定远端系统屏幕并结束本次远控")
                                .clicked()
                            {
                                ui_state.hud.set_popover(HudPopover::Privacy, false);
                                ui_state.push_action(SessionAction::LockAndDisconnect);
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                widgets::text(ui, "离开座位一键收尾", font(11.5), TEXT_3());
                            });
                        });
                    });
                }
            } else {
                Frame::none()
                    .fill(INSET())
                    .stroke(Stroke::new(1.0_f32, BORDER()))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(Margin::symmetric(10.0, 8.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        widgets::para(
                            ui,
                            "正在同步远端隐私与锁屏能力...",
                            font(11.5),
                            TEXT_3(),
                        );
                    });
            }
        },
    );
}
