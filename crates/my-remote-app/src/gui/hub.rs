//! 主设备中心（我的设备）：网络状态摘要、诊断横幅、首次引导、快捷直连栏与 Parsec × UU 风格设备卡片网格

use super::icons::{self, Icon};
use super::state::{NavTab, SettingsDraft, UiLocalState};
use super::theme::*;
use super::widgets::{self, Btn, FieldOpts, Lead};
use crate::engine::{EngineCommand, EngineHandle, EngineUiSnapshot, MeshStatus, PeerCardModel};
use crate::updater::{self, UpdateStatus};
use egui::{
    vec2, Align, Color32, CursorIcon, Frame, Layout, Margin, Pos2, Rect, Rounding, Sense, Stroke,
    Ui, Vec2,
};
use my_remote_proto::LinkMode;
use std::time::Duration;

/// 顶部 Toast 提示条（供主界面的设备页与设置页共用）
pub fn render_toast(ui: &mut Ui, msg: &str, is_err: bool, engine: &EngineHandle) {
    let (accent, bg, icon) = if is_err {
        (RED(), tint_bg(RED()), Icon::Alert)
    } else {
        (GREEN(), tint_bg(GREEN()), Icon::Check)
    };
    let mut prep = Frame::none()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, alpha(accent, 110)))
        .rounding(Rounding::same(11.0))
        .inner_margin(Margin::symmetric(14.0, 9.0))
        .begin(ui);

    prep.content_ui.set_width(prep.content_ui.available_width());
    prep.content_ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if widgets::icon_button(ui, Icon::Close, 24.0, TEXT_2(), false).clicked() {
                engine.send(EngineCommand::DismissToast);
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 9.0;
                widgets::icon_at(ui, icon, 15.0, accent);
                widgets::para(ui, msg, font(13.0), TEXT());
            });
        });
    });

    let outer = prep.end(ui).rect;
    // 左侧 3px 状态强调色条
    let bar = Rect::from_min_max(
        Pos2::new(outer.left() + 1.0, outer.top() + 5.0),
        Pos2::new(outer.left() + 4.0, outer.bottom() - 5.0),
    );
    ui.painter().rect_filled(bar, Rounding::same(2.0), accent);
    ui.add_space(10.0);
}

fn render_update_banner(
    ui: &mut Ui,
    snap: &EngineUiSnapshot,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    match &snap.update_status {
        UpdateStatus::Available(upd) => {
            if ui_state.dismissed_update_version.as_deref() == Some(upd.version.as_str()) {
                return;
            }
            ui.add_space(10.0);
            Frame::none()
                .fill(tint_bg(CYAN()))
                .stroke(Stroke::new(1.0_f32, alpha(CYAN(), 110)))
                .rounding(Rounding::same(12.0))
                .inner_margin(Margin::symmetric(14.0, 10.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if widgets::icon_button(ui, Icon::Close, 24.0, TEXT_3(), false).clicked()
                            {
                                ui_state.dismissed_update_version = Some(upd.version.clone());
                            }
                            if Btn::primary("立即更新并重启")
                                .icon(Icon::Bolt)
                                .height(30.0)
                                .show(ui)
                                .on_hover_text(
                                    "自动下载、校验 SHA-256 与签名、热替换程序并无缝重启服务",
                                )
                                .clicked()
                            {
                                engine.send(EngineCommand::InstallAvailableUpdate);
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 9.0;
                                widgets::icon_at(ui, Icon::Bolt, 15.0, CYAN());
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 7.0;
                                        widgets::text(
                                            ui,
                                            &format!("发现新版本 v{}", upd.version),
                                            bold(13.0),
                                            TEXT(),
                                        );
                                        widgets::tag(
                                            ui,
                                            &format!("当前 v{}", updater::CURRENT_VERSION),
                                        );
                                        if upd.signature_enforced {
                                            widgets::badge(
                                                ui,
                                                Lead::Icon(Icon::ShieldCheck),
                                                "Ed25519 已验签",
                                                GREEN(),
                                            );
                                        }
                                    });
                                    let summary = upd
                                        .notes
                                        .lines()
                                        .map(str::trim)
                                        .find(|l| !l.is_empty())
                                        .unwrap_or("包含最新性能优化与问题修复，支持一键无损热替换升级。");
                                    widgets::para(ui, summary, font(11.5), TEXT_2());
                                });
                            });
                        });
                    });
                });
        }
        UpdateStatus::Downloading {
            version,
            downloaded,
            total,
        } => {
            ui.add_space(10.0);
            let frac = if *total > 0 {
                (*downloaded as f32 / *total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let dl_mb = *downloaded as f64 / (1024.0 * 1024.0);
            let tot_mb = *total as f64 / (1024.0 * 1024.0);
            Frame::none()
                .fill(tint_bg(ACCENT()))
                .stroke(Stroke::new(1.0_f32, alpha(ACCENT_HI(), 100)))
                .rounding(Rounding::same(12.0))
                .inner_margin(Margin::symmetric(14.0, 10.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui.horizontal(|ui| {
                            widgets::icon_at(ui, Icon::Refresh, 14.0, ACCENT_HI());
                            widgets::text(
                                ui,
                                &format!(
                                    "正在下载 v{version} · {dl_mb:.1} / {tot_mb:.1} MB ({:.0}%)",
                                    frac * 100.0
                                ),
                                bold(12.5),
                                TEXT(),
                            );
                        });
                        let (bar_rect, _) =
                            ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
                        ui.painter()
                            .rect_filled(bar_rect, Rounding::same(3.0), INSET());
                        let fill_w = (bar_rect.width() * frac).max(6.0);
                        let fill_rect =
                            Rect::from_min_size(bar_rect.min, vec2(fill_w, bar_rect.height()));
                        ui.painter()
                            .rect_filled(fill_rect, Rounding::same(3.0), ACCENT_HI());
                    });
                });
        }
        UpdateStatus::Installing { version, stage } => {
            ui.add_space(10.0);
            Frame::none()
                .fill(tint_bg(GREEN()))
                .stroke(Stroke::new(1.0_f32, alpha(GREEN(), 100)))
                .rounding(Rounding::same(12.0))
                .inner_margin(Margin::symmetric(14.0, 10.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        widgets::icon_at(ui, Icon::ShieldCheck, 15.0, GREEN());
                        widgets::text(
                            ui,
                            &format!("正在安装 v{version} · {stage}"),
                            bold(12.5),
                            TEXT(),
                        );
                    });
                });
        }
        _ => {}
    }
}

pub fn render_devices_tab(
    ui: &mut Ui,
    snap: &EngineUiSnapshot,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    let online_count = snap.peers.iter().filter(|p| p.online).count();
    let total_count = snap.peers.len();

    // ── 1. Hero 页头（与窗口按钮同处一体化标题行）+ 本机网络摘要芯片 ──
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add_space(super::chrome::caption_reserve());
            if Btn::secondary("网络诊断")
                .icon(Icon::Pulse)
                .tint(ACCENT_HI())
                .height(34.0)
                .show(ui)
                .on_hover_text("检测本机虚拟网卡、引导服务器连通性与 NAT 类型")
                .clicked()
            {
                ui_state.dismissed_doctor = None;
                engine.send(EngineCommand::RunQuickDoctor);
            }

            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                widgets::text(ui, "我的设备", bold(23.0), TEXT());
                if online_count > 0 {
                    widgets::badge(
                        ui,
                        Lead::Dot,
                        &format!("{online_count} 台在线 · 共 {total_count} 台"),
                        GREEN(),
                    );
                } else if total_count > 0 {
                    widgets::badge(
                        ui,
                        Lead::Dot,
                        &format!("共 {total_count} 台记忆设备"),
                        TEXT_3(),
                    );
                }
            });
        });
    });

    ui.add_space(8.0);
    render_network_summary_chips(ui, snap);

    // ── 2. 可折叠诊断结果横幅 ──
    if let Some(doc) = &snap.last_doctor_summary {
        if ui_state.dismissed_doctor.as_deref() != Some(doc.as_str()) {
            ui.add_space(10.0);
            render_doctor_banner(ui, doc, ui_state);
        }
    }

    // ── 2.5 GitHub Releases 自动更新横幅（发现新版 / 正在下载进度条 / 正在热替换安装） ──
    render_update_banner(ui, snap, ui_state, engine);

    // ── 3. 首次使用引导卡片（未配置私人网络名/密钥） ──
    if !snap.config.has_network_credentials() {
        ui.add_space(14.0);
        render_onboarding_card(ui, snap, ui_state);
    }

    ui.add_space(14.0);

    // ── 4. 统一全宽快捷直连栏 ──
    render_quick_connect_bar(ui, ui_state, engine);

    ui.add_space(16.0);

    // ── 5. 响应式设备卡片网格 ──
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if snap.peers.is_empty() {
                render_empty_devices(ui, snap, ui_state);
                return;
            }

            let avail = ui.available_width();
            let cols = if avail >= 1060.0 {
                3
            } else if avail >= 620.0 {
                2
            } else {
                1
            };

            for (row_idx, row) in snap.peers.chunks(cols).enumerate() {
                if row_idx > 0 {
                    ui.add_space(14.0);
                }
                ui.columns(cols, |columns| {
                    for (col_idx, peer) in row.iter().enumerate() {
                        let col_ui = &mut columns[col_idx];
                        // 给相邻列留出清晰呼吸间距
                        let left_pad = if col_idx == 0 { 0.0 } else { 5.0 };
                        let right_pad = if col_idx + 1 == cols { 0.0 } else { 5.0 };
                        Frame::none()
                            .inner_margin(Margin {
                                left: left_pad,
                                right: right_pad,
                                top: 0.0,
                                bottom: 0.0,
                            })
                            .show(col_ui, |ui| {
                                render_peer_card(ui, peer, engine);
                            });
                    }
                });
            }
            ui.add_space(12.0);
        });
}

fn render_network_summary_chips(ui: &mut Ui, snap: &EngineUiSnapshot) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);

        match &snap.mesh_status {
            MeshStatus::Running {
                virtual_ipv4,
                nat_type,
                ..
            } => {
                if let Some(ip) = virtual_ipv4 {
                    summary_copy_chip(ui, "hero_ip", "本机虚拟 IP", ip, GREEN());
                } else {
                    summary_chip(ui, Icon::Clock, "本机虚拟 IP", "分配中...", ACCENT_HI());
                }
                if !nat_type.is_empty() && nat_type != "-" {
                    let nat_col = if nat_type.to_lowercase().contains("sym") {
                        AMBER()
                    } else {
                        CYAN()
                    };
                    summary_chip(ui, Icon::Globe, "NAT", nat_type, nat_col);
                }
            }
            MeshStatus::ExternalActive { virtual_ipv4 } => {
                summary_copy_chip(ui, "hero_ext_ip", "外部组网 IP", virtual_ipv4, CYAN());
            }
            MeshStatus::NeedsAdmin => {
                summary_chip(ui, Icon::Shield, "组网状态", "需管理员权限启动", AMBER());
            }
            MeshStatus::Starting(s) => {
                summary_chip(ui, Icon::Bolt, "组网状态", s, ACCENT_HI());
            }
            MeshStatus::Error(_) => {
                summary_chip(ui, Icon::Alert, "组网状态", "初始化异常", RED());
            }
            MeshStatus::Stopped => {
                summary_chip(ui, Icon::Network, "组网模式", "按需待机 · 点击即连", TEXT_2());
            }
        }

        if snap.config.require_access_password {
            summary_chip(ui, Icon::Lock, "被控鉴权", "固定短密码", AMBER());
        } else {
            summary_chip(ui, Icon::ShieldCheck, "被控鉴权", "同网一键免密", ACCENT_HI());
        }

        let scale_txt = snap.config.default_scale_mode.short_label();
        summary_chip(ui, Icon::Monitor, "默认画面", &scale_txt, TEXT_2());
    });
}

fn summary_chip(ui: &mut Ui, icon: Icon, key: &str, val: &str, accent: Color32) {
    Frame::none()
        .fill(SURFACE())
        .stroke(Stroke::new(1.0_f32, BORDER_SOFT()))
        .rounding(Rounding::same(8.0))
        .inner_margin(Margin::symmetric(9.0, 4.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                widgets::icon_at(ui, icon, 12.5, accent);
                widgets::text(ui, key, font(11.5), TEXT_3());
                widgets::text(ui, val, font(12.0), TEXT());
            });
        });
}

fn summary_copy_chip(ui: &mut Ui, id_salt: &str, key: &str, ip: &str, accent: Color32) {
    let id = ui.make_persistent_id(id_salt).with("copied_t");
    let now = ui.input(|i| i.time);
    let last: f64 = ui.ctx().data(|d| d.get_temp(id).unwrap_or(-10.0));
    let fresh = now - last < 1.4;

    let mut prep = Frame::none()
        .fill(SURFACE())
        .stroke(Stroke::new(
            1.0_f32,
            if fresh { alpha(GREEN(), 130) } else { BORDER_SOFT() },
        ))
        .rounding(Rounding::same(8.0))
        .inner_margin(Margin::symmetric(9.0, 4.0))
        .begin(ui);

    prep.content_ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (dot_r, _) = ui.allocate_exact_size(vec2(8.0, 12.0), Sense::hover());
        widgets::glow_dot(ui, dot_r.center(), 2.8, accent, false);
        widgets::text(ui, key, font(11.5), TEXT_3());
        widgets::text(ui, ip, mono(12.0), TEXT());
        widgets::icon_at(
            ui,
            if fresh { Icon::Check } else { Icon::Copy },
            11.5,
            if fresh { GREEN() } else { TEXT_3() },
        );
    });

    let rect = prep.content_ui.min_rect().expand2(vec2(9.0, 4.0));
    prep.end(ui);
    let resp = ui.interact(rect, id.with("click"), Sense::click());
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        ui.painter().rect_stroke(
            rect,
            Rounding::same(8.0),
            Stroke::new(1.0_f32, BORDER_STRONG()),
        );
    }
    if resp.clicked() {
        ui.ctx().output_mut(|o| o.copied_text = ip.to_string());
        ui.ctx().data_mut(|d| d.insert_temp(id, now));
        ui.ctx().request_repaint_after(Duration::from_millis(1450));
    }
    resp.on_hover_text(if fresh {
        "已复制本机虚拟 IP"
    } else {
        "点击复制本机虚拟 IP"
    });
}

fn render_doctor_banner(ui: &mut Ui, doc: &str, ui_state: &mut UiLocalState) {
    let mut prep = Frame::none()
        .fill(tint_bg(ACCENT()))
        .stroke(Stroke::new(1.0_f32, alpha(ACCENT(), 85)))
        .rounding(Rounding::same(11.0))
        .inner_margin(Margin::symmetric(14.0, 10.0))
        .begin(ui);

    prep.content_ui.set_width(prep.content_ui.available_width());
    prep.content_ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
            if widgets::icon_button(ui, Icon::Close, 24.0, TEXT_3(), false)
                .on_hover_text("收起诊断结果")
                .clicked()
            {
                ui_state.dismissed_doctor = Some(doc.to_string());
            }
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    widgets::icon_at(ui, Icon::Pulse, 14.0, ACCENT_HI());
                    widgets::text(ui, "网络诊断摘要", bold(12.5), ACCENT_HI());
                });
                widgets::para(ui, doc, mono(12.0), TEXT_2());
            });
        });
    });

    let outer = prep.end(ui).rect;
    let accent_bar = Rect::from_min_max(
        Pos2::new(outer.left() + 1.0, outer.top() + 5.0),
        Pos2::new(outer.left() + 4.0, outer.bottom() - 5.0),
    );
    ui.painter()
        .rect_filled(accent_bar, Rounding::same(2.0), ACCENT());
}

fn render_onboarding_card(ui: &mut Ui, snap: &EngineUiSnapshot, ui_state: &mut UiLocalState) {
    let mut prep = Frame::none()
        .fill(tint_bg(ACCENT()))
        .stroke(Stroke::new(1.0_f32, alpha(ACCENT(), 130)))
        .rounding(Rounding::same(R_CARD))
        .inner_margin(Margin::same(18.0))
        .begin(ui);

    prep.content_ui.set_width(prep.content_ui.available_width());
    prep.content_ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if Btn::primary("立即配置")
                .icon(Icon::ChevronRight)
                .height(38.0)
                .min_width(116.0)
                .show(ui)
                .clicked()
            {
                ui_state.draft = SettingsDraft::from_config(&snap.config);
                ui_state.tab = NavTab::Settings;
            }

            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 14.0;

                // 发光图标徽章
                let (emblem_r, _) = ui.allocate_exact_size(Vec2::splat(44.0), Sense::hover());
                let p = ui.painter();
                p.rect(
                    emblem_r,
                    Rounding::same(12.0),
                    alpha(ACCENT(), 38),
                    Stroke::new(1.0_f32, alpha(ACCENT_HI(), 95)),
                );
                icons::paint(
                    p,
                    Rect::from_center_size(emblem_r.center(), Vec2::splat(22.0)),
                    Icon::Network,
                    ACCENT_HI(),
                );

                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    widgets::text(
                        ui,
                        "首次使用 · 配置您的私人 P2P 虚拟局域网",
                        bold(15.5),
                        TEXT(),
                    );
                    widgets::para(
                        ui,
                        "在您的 Windows / macOS / Linux 设备上填写相同的网络名称与密钥，即可自动发现彼此并一键建立 4:4:4 无损直连，无需百位配对码。",
                        font(12.5),
                        TEXT_2(),
                    );
                    ui.add_space(2.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        widgets::badge(ui, Lead::Icon(Icon::ShieldCheck), "端到端加密", GREEN());
                        widgets::badge(ui, Lead::Icon(Icon::Bolt), "按需零打洞待机", ACCENT_HI());
                        widgets::badge(ui, Lead::Icon(Icon::Monitor), "2K/4K 4:4:4", CYAN());
                    });
                });
            });
        });
    });

    let outer = prep.end(ui).rect;
    // 顶部钴蓝渐隐高光条
    let top_strip = Rect::from_min_max(
        Pos2::new(outer.left() + 14.0, outer.top() + 1.0),
        Pos2::new(outer.right() - 14.0, outer.top() + 2.5),
    );
    icons::gradient_rect_h(ui.painter(), top_strip, ACCENT(), CYAN());
}

fn render_quick_connect_bar(ui: &mut Ui, ui_state: &mut UiLocalState, engine: &EngineHandle) {
    Frame::none()
        .fill(SURFACE())
        .stroke(Stroke::new(1.0_f32, BORDER()))
        .rounding(Rounding::same(12.0))
        .inner_margin(Margin::symmetric(14.0, 10.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;

                widgets::icon_at(ui, Icon::Link, 15.0, ACCENT_HI());
                widgets::text(ui, "快速直连", bold(13.0), TEXT());

                let can_go = !ui_state.manual_ip.trim().is_empty();
                let mut trigger_connect = false;
                let mut trigger_view_only = false;

                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;

                    if Btn::secondary("只读")
                        .icon(Icon::Eye)
                        .height(34.0)
                        .enabled(can_go)
                        .show(ui)
                        .on_hover_text("以纯观看只读模式连接（不转发本地键鼠）")
                        .clicked()
                    {
                        trigger_view_only = true;
                    }

                    if Btn::primary("一键连接")
                        .icon(Icon::Bolt)
                        .height(34.0)
                        .min_width(106.0)
                        .enabled(can_go)
                        .show(ui)
                        .clicked()
                    {
                        trigger_connect = true;
                    }

                    let input_w = ui.available_width().max(120.0);
                    let resp = widgets::text_field(
                        ui,
                        "quick_connect_ip",
                        &mut ui_state.manual_ip,
                        "输入同网设备虚拟 IP，例如 10.126.126.2",
                        input_w,
                        FieldOpts {
                            mono: true,
                            height: Some(34.0),
                            ..Default::default()
                        },
                    );
                    if widgets::submitted(ui, &resp) {
                        trigger_connect = true;
                    }
                });

                if (trigger_connect || trigger_view_only) && can_go {
                    let ip = ui_state.manual_ip.trim().to_string();
                    engine.send(EngineCommand::ConnectPeer {
                        target_name: ip.clone(),
                        target_ip: ip,
                        view_only: trigger_view_only && !trigger_connect,
                        access_password: None,
                    });
                }
            });
        });
}

fn render_empty_devices(ui: &mut Ui, snap: &EngineUiSnapshot, ui_state: &mut UiLocalState) {
    widgets::card().inner_margin(Margin::same(36.0)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.vertical_centered(|ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(56.0), Sense::hover());
            let p = ui.painter();
            p.rect(
                r,
                Rounding::same(16.0),
                alpha(ACCENT(), 22),
                Stroke::new(1.0_f32, alpha(ACCENT(), 65)),
            );
            icons::paint(
                p,
                Rect::from_center_size(r.center(), Vec2::splat(28.0)),
                Icon::Monitor,
                ACCENT_HI(),
            );
            ui.add_space(14.0);
            widgets::text(ui, "暂未发现同网其他设备", bold(16.5), TEXT());
            ui.add_space(6.0);
            widgets::para(
                ui,
                "在另一台电脑打开 Lucidesk 澄屏 并配置相同的私人网络名称与密钥，设备卡片将自动在此呈现；\n也可以在上方输入对端虚拟 IP 直接发起连接。",
                font(13.0),
                TEXT_2(),
            );
            if !snap.config.has_network_credentials() {
                ui.add_space(16.0);
                if Btn::primary("前往配置私人网络")
                    .icon(Icon::Gear)
                    .height(36.0)
                    .show(ui)
                    .clicked()
                {
                    ui_state.draft = SettingsDraft::from_config(&snap.config);
                    ui_state.tab = NavTab::Settings;
                }
            }
        });
    });
}

/// Parsec × UU 远程风格设备卡片：
/// 顶部迷你屏幕插画横幅（OS 矢量标志 + 实时链路状态与信号柱） + 3 层清晰信息层级，零重叠、零溢出
fn render_peer_card(ui: &mut Ui, peer: &PeerCardModel, engine: &EngineHandle) {
    let card_id = ui.make_persistent_id(("peer_card", &peer.virtual_ipv4, &peer.hostname));
    let last_rect: Option<Rect> = ui.ctx().data(|d| d.get_temp(card_id.with("rect")));
    let hovered = last_rect
        .map(|r| ui.rect_contains_pointer(r))
        .unwrap_or(false);
    let ht = ui
        .ctx()
        .animate_bool_with_time(card_id.with("hov"), hovered, 0.14);

    let (accent_col, link_lead, link_label) = peer_link_presentation(peer);
    let base_border = if peer.online {
        mix(BORDER(), BORDER_STRONG(), 0.45)
    } else {
        BORDER()
    };
    let hover_border = if peer.online {
        mix(BORDER_STRONG(), ACCENT(), 0.35)
    } else {
        BORDER_STRONG()
    };
    let card_bg = mix(SURFACE(), RAISED(), ht * 0.48);
    let card_border = mix(base_border, hover_border, ht);

    let mut prep = Frame::none()
        .fill(card_bg)
        .stroke(Stroke::new(1.0_f32, card_border))
        .rounding(Rounding::same(R_CARD))
        .inner_margin(Margin::same(0.0))
        .begin(ui);

    prep.content_ui.vertical(|ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.y = 0.0;

        // ── 顶部迷你屏幕预览横幅（56px） ──
        let banner_w = ui.available_width();
        let (banner_rect, banner_resp) =
            ui.allocate_exact_size(vec2(banner_w, 56.0), Sense::click());
        paint_card_banner(
            ui,
            banner_rect,
            peer,
            accent_col,
            link_lead,
            &link_label,
            ht,
        );
        if banner_resp.double_clicked() {
            engine.send(EngineCommand::ConnectPeer {
                target_name: peer.hostname.clone(),
                target_ip: peer.virtual_ipv4.clone(),
                view_only: false,
                access_password: None,
            });
        }

        // ── 卡片主体（3 层层级） ──
        Frame::none()
            .inner_margin(Margin::symmetric(15.0, 13.0))
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 10.0;

                    // 第 1 层：在线发光点 + 粗体截断主机名 + 右侧 OS 徽章
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let (os_ic, os_col) = icons::os_icon(&peer.os_hint);
                            let os_label = if peer.os_hint.is_empty() {
                                "Desktop"
                            } else {
                                peer.os_hint.as_str()
                            };
                            widgets::badge(ui, Lead::Icon(os_ic), os_label, os_col);

                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                let (dot_r, _) =
                                    ui.allocate_exact_size(vec2(10.0, 16.0), Sense::hover());
                                let dot_col = if peer.online { GREEN() } else { TEXT_3() };
                                widgets::glow_dot(ui, dot_r.center(), 3.6, dot_col, false);

                                let name_w = ui.available_width().max(24.0);
                                let g = widgets::galley_truncated(
                                    ui.painter(),
                                    &peer.hostname,
                                    bold(15.5),
                                    TEXT(),
                                    name_w,
                                );
                                let (nr, _) = ui.allocate_exact_size(
                                    vec2(g.size().x.min(name_w), g.size().y.max(20.0)),
                                    Sense::hover(),
                                );
                                ui.painter().galley(
                                    Pos2::new(nr.left(), nr.center().y - g.size().y * 0.5),
                                    g,
                                    TEXT(),
                                );
                            });
                        });
                    });

                    // 第 2 层：内嵌虚拟 IP 条 + 一键复制 + NAT 细标签
                    Frame::none()
                        .fill(INSET())
                        .stroke(Stroke::new(1.0_f32, BORDER_SOFT()))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(Margin::symmetric(10.0, 5.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if !peer.nat_type.is_empty() && peer.nat_type != "-" {
                                        widgets::tag(ui, &compact_nat_label(&peer.nat_type));
                                    }
                                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        widgets::text(
                                            ui,
                                            &peer.virtual_ipv4,
                                            mono(12.5),
                                            if peer.online { TEXT_2() } else { TEXT_3() },
                                        );
                                        widgets::copy_button(
                                            ui,
                                            ("copy_peer_ip", &peer.virtual_ipv4),
                                            &peer.virtual_ipv4,
                                            22.0,
                                        );
                                    });
                                });
                            });
                        });

                    // 第 3 层：全高操作按钮栏（连接桌面 + 只读 + 离线移除，右对齐预留防溢出）
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;

                            if !peer.online {
                                if widgets::icon_button(ui, Icon::Close, 34.0, TEXT_3(), false)
                                    .on_hover_text("从已记忆设备列表中移除")
                                    .clicked()
                                {
                                    engine.send(EngineCommand::RemoveSavedPeer(
                                        peer.virtual_ipv4.clone(),
                                    ));
                                }
                            }

                            if Btn::secondary("只读")
                                .icon(Icon::Eye)
                                .height(34.0)
                                .show(ui)
                                .on_hover_text("纯观看模式，不接管远端键鼠")
                                .clicked()
                            {
                                engine.send(EngineCommand::ConnectPeer {
                                    target_name: peer.hostname.clone(),
                                    target_ip: peer.virtual_ipv4.clone(),
                                    view_only: true,
                                    access_password: None,
                                });
                            }

                            let primary_w = ui.available_width().max(88.0);
                            if Btn::primary("连接桌面")
                                .icon(Icon::Monitor)
                                .height(34.0)
                                .min_width(primary_w)
                                .show(ui)
                                .clicked()
                            {
                                engine.send(EngineCommand::ConnectPeer {
                                    target_name: peer.hostname.clone(),
                                    target_ip: peer.virtual_ipv4.clone(),
                                    view_only: false,
                                    access_password: None,
                                });
                            }
                        });
                    });
                });
            });
    });

    let outer = prep.end(ui).rect;
    ui.ctx()
        .data_mut(|d| d.insert_temp(card_id.with("rect"), outer));
}

fn peer_link_presentation(peer: &PeerCardModel) -> (Color32, Lead, String) {
    if !peer.online {
        return (TEXT_3(), Lead::Icon(Icon::Clock), "离线记忆 · 按需唤醒".to_string());
    }
    let rtt = peer
        .rtt_ms
        .map(|r| format!(" {:.1}ms", r))
        .unwrap_or_default();
    let bars = icons::rtt_level(peer.rtt_ms);
    match &peer.link_mode {
        Some(LinkMode::LanDirect) => (CYAN(), Lead::Bars(bars), format!("局域网直连{rtt}")),
        Some(LinkMode::P2pDirect) => (GREEN(), Lead::Bars(bars), format!("P2P 直连{rtt}")),
        Some(LinkMode::MeshRelay { .. }) | Some(LinkMode::CloudRelay { .. }) => {
            (AMBER(), Lead::Bars(bars.min(2)), format!("按需待机{rtt}"))
        }
        _ => (ACCENT_HI(), Lead::Dot, format!("在线就绪{rtt}")),
    }
}

fn paint_card_banner(
    ui: &mut Ui,
    rect: Rect,
    peer: &PeerCardModel,
    accent: Color32,
    lead: Lead,
    link_label: &str,
    hover_t: f32,
) {
    let p = ui.painter();
    let top_round = Rounding {
        nw: R_CARD - 1.0,
        ne: R_CARD - 1.0,
        sw: 0.0,
        se: 0.0,
    };

    // 迷你屏幕展示区深邃背景 + 顶部微环境光晕
    let bg_top = if peer.online {
        mix(
            INSET(),
            accent,
            0.07 + hover_t * 0.05,
        )
    } else {
        INSET()
    };
    let fill_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 1.0, rect.top() + 1.0),
        Pos2::new(rect.right() - 1.0, rect.bottom()),
    );
    p.rect_filled(fill_rect, top_round, bg_top);

    // 柔和环境渐变层
    let glow_rect = fill_rect.shrink2(vec2(0.0, 1.0));
    icons::gradient_rect(
        p,
        glow_rect,
        alpha(accent, if peer.online { (22.0 + hover_t * 18.0) as u8 } else { 8 }),
        Color32::TRANSPARENT,
    );

    // 顶部 2px 强调色装饰条
    let accent_strip = Rect::from_min_max(
        Pos2::new(rect.left() + 14.0, rect.top() + 1.0),
        Pos2::new(rect.right() - 14.0, rect.top() + 3.0),
    );
    p.rect_filled(
        accent_strip,
        Rounding::same(1.5),
        alpha(accent, if peer.online { (150.0 + hover_t * 85.0) as u8 } else { 55 }),
    );

    // 左侧迷你显示器矢量插画（含系统图标 + 状态光晕）
    let (os_ic, os_col) = icons::os_icon(&peer.os_hint);
    let mon = Rect::from_min_size(Pos2::new(rect.left() + 15.0, rect.center().y - 14.0), vec2(40.0, 26.0));
    if peer.online {
        p.circle_filled(mon.center(), 20.0, alpha(accent, (18.0 + hover_t * 14.0) as u8));
    }
    p.rect(
        mon,
        Rounding::same(5.5),
        if is_light() { SURFACE() } else { Color32::from_rgb(10, 14, 23) },
        Stroke::new(
            1.2_f32,
            if peer.online {
                mix(BORDER_STRONG(), accent, 0.35 + hover_t * 0.25)
            } else {
                BORDER()
            },
        ),
    );
    // 显示器底座
    p.line_segment(
        [
            Pos2::new(mon.center().x, mon.bottom()),
            Pos2::new(mon.center().x, mon.bottom() + 3.0),
        ],
        Stroke::new(1.5_f32, BORDER_STRONG()),
    );
    p.line_segment(
        [
            Pos2::new(mon.center().x - 7.0, mon.bottom() + 3.0),
            Pos2::new(mon.center().x + 7.0, mon.bottom() + 3.0),
        ],
        Stroke::new(1.5_f32, BORDER_STRONG()),
    );
    // 屏幕内部装饰微光 + OS 标志
    let inner_mon = mon.shrink(2.0);
    icons::gradient_rect(
        p,
        inner_mon,
        alpha(os_col, if peer.online { 28 } else { 10 }),
        Color32::TRANSPARENT,
    );
    icons::paint(
        p,
        Rect::from_center_size(mon.center(), Vec2::splat(13.0)),
        os_ic,
        if peer.online { os_col } else { TEXT_3() },
    );

    // 底部细分割线
    p.line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0_f32, BORDER_SOFT()),
    );

    // 右侧链路质量胶囊徽章（置于独立横幅内，绝不与下方 IP 碰撞）
    let mut badge_ui = ui.child_ui(
        rect.shrink2(vec2(14.0, 0.0)),
        Layout::right_to_left(Align::Center),
    );
    widgets::badge(&mut badge_ui, lead, link_label, accent);
}

fn compact_nat_label(nat: &str) -> String {
    let lower = nat.to_lowercase();
    if lower.contains("fullcone") || lower.contains("full cone") {
        "FullCone".to_string()
    } else if lower.contains("restricted") {
        "Restricted".to_string()
    } else if lower.contains("port") {
        "PortRestr".to_string()
    } else if lower.contains("sym") {
        "Symmetric".to_string()
    } else if lower.contains("open") {
        "OpenNAT".to_string()
    } else {
        nat.chars().take(12).collect()
    }
}
