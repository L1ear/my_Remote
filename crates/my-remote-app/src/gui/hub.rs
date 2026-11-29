//! 主设备中心（我的设备）：一体化 52px 工具栏（含 Ctrl+K 搜索）、网络摘要芯片、快捷直连栏、
//! 在线 3 列大缩略卡片网格 + 离线 2 列紧凑唤醒行（与 ui_preview.html 设计稿 1:1 像素级对齐）。

use super::chrome;
use super::icons::{self, Icon};
use super::state::{NavTab, SettingsDraft, SettingsTab, UiLocalState};
use super::theme::*;
use super::widgets::{self, Btn, FieldOpts, Lead};
use crate::engine::{EngineCommand, EngineHandle, EngineUiSnapshot, MeshStatus, PeerCardModel};
use crate::updater::{self, UpdateStatus};
use egui::{
    epaint::Shadow, pos2, vec2, Align, Align2, Color32, CursorIcon, Frame, Key, Layout, Margin,
    Pos2, Rect, Rounding, Sense, Shape, Stroke, Ui, Vec2,
};
use my_remote_proto::LinkMode;
use std::time::Duration;

/// 底部浮层 Toast 提示条（供主界面的设备页与设置页共用）
pub fn render_toast(ui: &mut Ui, msg: &str, is_err: bool, engine: &EngineHandle) {
    let (accent, bg, icon) = if is_err {
        (RED(), tint_bg(RED()), Icon::Alert)
    } else {
        (GREEN(), tint_bg(GREEN()), Icon::Check)
    };
    let mut prep = Frame::none()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, tint_border(accent)))
        .rounding(Rounding::same(11.0))
        .shadow(soft_shadow())
        .inner_margin(Margin::symmetric(14.0, 9.0))
        .begin(ui);

    prep.content_ui.set_width(prep.content_ui.available_width());
    prep.content_ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if widgets::icon_button(ui, Icon::Close, 22.0, TEXT_2(), false).clicked() {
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
    let bar = Rect::from_min_max(
        Pos2::new(outer.left() + 1.0, outer.top() + 5.0),
        Pos2::new(outer.left() + 4.0, outer.bottom() - 5.0),
    );
    ui.painter().rect_filled(bar, Rounding::same(2.0), accent);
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
            ui.add_space(12.0);
            Frame::none()
                .fill(tint_bg(CYAN()))
                .stroke(Stroke::new(1.0_f32, tint_border(CYAN())))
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
                                        .unwrap_or(
                                            "包含最新性能优化与问题修复，支持一键无损热替换升级。",
                                        );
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
            ui.add_space(12.0);
            let frac = if *total > 0 {
                (*downloaded as f32 / *total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let dl_mb = *downloaded as f64 / (1024.0 * 1024.0);
            let tot_mb = *total as f64 / (1024.0 * 1024.0);
            Frame::none()
                .fill(tint_bg(ACCENT()))
                .stroke(Stroke::new(1.0_f32, tint_border(ACCENT())))
                .rounding(Rounding::same(12.0))
                .inner_margin(Margin::symmetric(14.0, 10.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui.horizontal(|ui| {
                            widgets::icon_at(ui, Icon::Refresh, 14.0, ACCENT_TEXT());
                            widgets::text(
                                ui,
                                &format!(
                                    "正在下载 v{version} · {dl_mb:.1} / {tot_mb:.1} MB ({:.0}%)",
                                    frac * 100.0
                                ),
                                semibold(12.5),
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
            ui.add_space(12.0);
            Frame::none()
                .fill(tint_bg(GREEN()))
                .stroke(Stroke::new(1.0_f32, tint_border(GREEN())))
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
                            semibold(12.5),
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
    ui.spacing_mut().item_spacing.y = 0.0;

    let online_count = snap.peers.iter().filter(|p| p.online).count();
    let total_count = snap.peers.len();

    // Ctrl+K / Cmd+K 快捷聚焦搜索框
    let ctrl_k = ui.input(|i| (i.modifiers.command || i.modifiers.ctrl) && i.key_pressed(Key::K));
    if ctrl_k {
        ui_state.focus_search_req = true;
    }

    // ── 1. 一体化 52px 顶部工具栏（与侧栏品牌行严格同高齐平） ──
    let bar_w = ui.available_width();
    ui.allocate_ui_with_layout(
        vec2(bar_w, chrome::TITLEBAR_H),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_height(chrome::TITLEBAR_H);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let cap_res = chrome::caption_reserve();
                if cap_res > 0.0 {
                    ui.add_space(cap_res);
                }

                if Btn::secondary("网络诊断")
                    .icon(Icon::Pulse)
                    .height(32.0)
                    .size(12.5)
                    .show(ui)
                    .on_hover_text("检测本机虚拟网卡、引导服务器连通性与 NAT 类型")
                    .clicked()
                {
                    ui_state.dismissed_doctor = None;
                    engine.send(EngineCommand::RunQuickDoctor);
                }

                // 搜索框（220px × 32px，右侧带 Ctrl K / ⌘K 提示）
                render_search_box(ui, ui_state);

                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    widgets::text(ui, "我的设备", bold(16.0), TEXT());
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
        },
    );

    // `.main { padding-top: 4px; gap: 16px; }`
    ui.add_space(4.0);

    // ── 2. 本机网络摘要芯片条（.chips） ──
    render_network_summary_chips(ui, snap);

    // ── 2.5 可折叠诊断结果 / 自动更新 / 记忆设备下的轻量待配置提示 ──
    if let Some(doc) = &snap.last_doctor_summary {
        if ui_state.dismissed_doctor.as_deref() != Some(doc.as_str()) {
            ui.add_space(12.0);
            render_doctor_banner(ui, doc, ui_state);
        }
    }
    render_update_banner(ui, snap, ui_state, engine);

    // 仅当已有记忆设备但网络凭证为空时才显示顶部横幅（无设备时由下方空态卡片统一引导，避免双重重复卡片）
    if !snap.config.has_network_credentials() && !snap.peers.is_empty() {
        ui.add_space(12.0);
        render_onboarding_banner(ui, snap, ui_state);
    }

    ui.add_space(16.0);

    // ── 3. 统一全宽快捷直连栏（.qc） ──
    render_quick_connect_bar(ui, ui_state, engine);

    ui.add_space(16.0);

    // ── 4. 分组设备区（在线 3 列大缩略卡 + 离线 2 列紧凑唤醒行） ──
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;

            if snap.peers.is_empty() {
                render_empty_devices(ui, snap, ui_state, engine);
                return;
            }

            let q = ui_state.device_search.trim().to_lowercase();
            let matches = |p: &&PeerCardModel| {
                q.is_empty()
                    || p.hostname.to_lowercase().contains(&q)
                    || p.virtual_ipv4.to_lowercase().contains(&q)
                    || p.os_hint.to_lowercase().contains(&q)
            };

            let online_peers: Vec<&PeerCardModel> =
                snap.peers.iter().filter(|p| p.online && matches(p)).collect();
            let offline_peers: Vec<&PeerCardModel> =
                snap.peers.iter().filter(|p| !p.online && matches(p)).collect();

            if online_peers.is_empty() && offline_peers.is_empty() {
                widgets::card().inner_margin(Margin::same(28.0)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.vertical_centered(|ui| {
                        widgets::text(
                            ui,
                            &format!("未找到匹配「{}」的设备", ui_state.device_search.trim()),
                            bold(14.5),
                            TEXT(),
                        );
                        ui.add_space(10.0);
                        if Btn::secondary("清空搜索").height(32.0).show(ui).clicked() {
                            ui_state.device_search.clear();
                        }
                    });
                });
                return;
            }

            let avail = ui.available_width();

            // ── 在线设备：精确等宽 3 列大缩略卡片网格（消除 egui::columns 左右不等宽偏差） ──
            if !online_peers.is_empty() {
                widgets::section_divider(ui, "在线", online_peers.len(), GREEN());
                ui.add_space(12.0);

                let cols = if avail >= 720.0 {
                    3
                } else if avail >= 460.0 {
                    2
                } else {
                    1
                };
                let gap = 12.0;
                let card_w = ((avail - gap * (cols - 1) as f32) / cols as f32)
                    .floor()
                    .max(180.0);

                for (row_idx, row) in online_peers.chunks(cols).enumerate() {
                    if row_idx > 0 {
                        ui.add_space(gap);
                    }
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for peer in row {
                            ui.allocate_ui_with_layout(
                                vec2(card_w, 0.0),
                                Layout::top_down(Align::Min),
                                |ui| {
                                    ui.set_width(card_w);
                                    render_online_peer_card(ui, peer, card_w, engine);
                                },
                            );
                        }
                    });
                }
            }

            // ── 离线 · 按需唤醒：精确等宽 2 列紧凑横条（.offrow） ──
            if !offline_peers.is_empty() {
                if !online_peers.is_empty() {
                    ui.add_space(16.0);
                }
                widgets::section_divider(ui, "离线 · 按需唤醒", offline_peers.len(), TEXT_3());
                ui.add_space(12.0);

                let off_cols = if avail >= 540.0 { 2 } else { 1 };
                let gap = 12.0;
                let row_w = ((avail - gap * (off_cols - 1) as f32) / off_cols as f32)
                    .floor()
                    .max(200.0);

                for (row_idx, row) in offline_peers.chunks(off_cols).enumerate() {
                    if row_idx > 0 {
                        ui.add_space(10.0);
                    }
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for peer in row {
                            render_offline_peer_row(ui, peer, row_w, engine);
                        }
                    });
                }
            }

            ui.add_space(12.0);
        });
}

fn render_search_box(ui: &mut Ui, ui_state: &mut UiLocalState) {
    let w = if ui.available_width() > 360.0 {
        220.0
    } else {
        156.0
    };
    let h = 32.0;
    let id = ui.make_persistent_id("device_search_box");
    let edit_id = id.with("edit");
    let (rect, bg_resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    let focused = ui.ctx().memory(|m| m.has_focus(edit_id));
    let hovered = ui.rect_contains_pointer(rect);
    let ft = ui
        .ctx()
        .animate_bool_with_time(id.with("focus_t"), focused, 0.14);

    if ui_state.focus_search_req {
        ui_state.focus_search_req = false;
        ui.ctx().memory_mut(|m| m.request_focus(edit_id));
    }
    if focused && ui.input(|i| i.key_pressed(Key::Escape)) {
        ui_state.device_search.clear();
        ui.ctx().memory_mut(|m| m.surrender_focus(edit_id));
    }

    {
        let p = ui.painter();
        let rounding = Rounding::same(R_CTRL);
        if ft > 0.01 {
            p.rect_stroke(
                rect.expand(1.5),
                Rounding::same(R_CTRL + 1.5),
                Stroke::new(2.5_f32, alpha(ACCENT(), (48.0 * ft) as u8)),
            );
        }
        let base_border = if hovered {
            BORDER_STRONG()
        } else if is_light() {
            BORDER()
        } else {
            BORDER()
        };
        p.rect(
            rect,
            rounding,
            mix(
                if is_light() { SURFACE() } else { INSET() },
                if is_light() {
                    SURFACE()
                } else {
                    Color32::from_rgb(14, 19, 30)
                },
                ft,
            ),
            Stroke::new(1.0_f32, mix(base_border, ACCENT(), ft)),
        );
    }
    if bg_resp.clicked() {
        ui.ctx().memory_mut(|m| m.request_focus(edit_id));
    }
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::Text);
    }

    let inner = rect.shrink2(vec2(10.0, 0.0));
    let mut child = ui.child_ui(inner, Layout::left_to_right(Align::Center));
    child.spacing_mut().item_spacing.x = 7.0;
    widgets::icon_at(
        &mut child,
        Icon::Search,
        14.0,
        mix(TEXT_3(), ACCENT_TEXT(), ft),
    );

    let has_text = !ui_state.device_search.is_empty();
    let right_w = if has_text { 20.0 } else { 44.0 };
    let edit_w = (child.available_width() - right_w).max(40.0);
    let hint_rt = egui::RichText::new("搜索设备名或 IP")
        .color(TEXT_3())
        .font(font(12.0));
    child.add(
        egui::TextEdit::singleline(&mut ui_state.device_search)
            .id(edit_id)
            .desired_width(edit_w)
            .frame(false)
            .margin(Margin::same(0.0))
            .font(font(12.5))
            .text_color(TEXT())
            .hint_text(hint_rt),
    );

    if has_text {
        if widgets::icon_button(&mut child, Icon::Close, 18.0, TEXT_3(), false).clicked() {
            ui_state.device_search.clear();
        }
    } else {
        let hint_k = if cfg!(target_os = "macos") { "⌘K" } else { "Ctrl K" };
        let g = child
            .painter()
            .layout_no_wrap(hint_k.to_string(), font(11.0), TEXT_3());
        let kr = Rect::from_min_size(
            Pos2::new(rect.right() - g.size().x - 18.0, rect.center().y - 9.0),
            vec2(g.size().x + 10.0, 18.0),
        );
        if is_light() {
            child
                .painter()
                .rect_filled(kr, Rounding::same(5.0), INSET());
        } else {
            child.painter().rect_stroke(
                kr,
                Rounding::same(5.0),
                Stroke::new(1.0_f32, BORDER()),
            );
        }
        child
            .painter()
            .galley(kr.center() - g.size() * 0.5, g, TEXT_3());
    }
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
                    summary_copy_chip(ui, "hero_ip", "本机 IP", ip);
                } else {
                    summary_chip(ui, Icon::Clock, "本机 IP", "分配中...", ACCENT_TEXT());
                }
                if !nat_type.is_empty() && nat_type != "-" {
                    let nat_col = if nat_type.to_lowercase().contains("sym") {
                        AMBER()
                    } else {
                        CYAN()
                    };
                    summary_chip(
                        ui,
                        Icon::Globe,
                        "NAT",
                        &compact_nat_label(nat_type),
                        nat_col,
                    );
                }
            }
            MeshStatus::ExternalActive { virtual_ipv4 } => {
                summary_copy_chip(ui, "hero_ext_ip", "外部 IP", virtual_ipv4);
            }
            MeshStatus::NeedsAdmin => {
                summary_chip(ui, Icon::Shield, "系统服务", "未运行", AMBER());
            }
            MeshStatus::Starting(s) => {
                summary_chip(ui, Icon::Bolt, "组网状态", s, ACCENT_TEXT());
            }
            MeshStatus::Error(_) => {
                summary_chip(ui, Icon::Alert, "组网状态", "初始化异常", RED());
            }
            MeshStatus::Stopped => {
                summary_chip(ui, Icon::Network, "组网模式", "按需待机", TEXT_2());
            }
        }

        if snap.config.require_access_password {
            summary_chip(ui, Icon::Lock, "被控鉴权", "固定短密码", AMBER());
        } else {
            summary_chip(ui, Icon::ShieldCheck, "被控鉴权", "同网免密", TEXT());
        }

        let scale_txt = snap.config.default_scale_mode.short_label();
        summary_chip(ui, Icon::Fit, "默认画面", &scale_txt, TEXT());
    });
}

/// 精确 30px 高摘要芯片（严格对齐 ui_preview.html `.chip`）
fn summary_chip(ui: &mut Ui, icon: Icon, key: &str, val: &str, val_col: Color32) {
    let p = ui.painter();
    let gk = p.layout_no_wrap(key.to_string(), font(12.0), TEXT_3());
    let gv = p.layout_no_wrap(val.to_string(), semibold(12.0), val_col);
    let w = 11.0 + 13.0 + 7.0 + gk.size().x + 7.0 + gv.size().x + 11.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, 30.0), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    p.rect(
        rect,
        Rounding::same(8.0),
        SURFACE(),
        Stroke::new(1.0_f32, BORDER()),
    );
    let cy = rect.center().y;
    let mut x = rect.left() + 11.0;
    icons::paint(
        p,
        Rect::from_center_size(pos2(x + 6.5, cy), Vec2::splat(13.0)),
        icon,
        TEXT_3(),
    );
    x += 20.0;
    p.galley(pos2(x, cy - gk.size().y * 0.5), gk.clone(), TEXT_3());
    x += gk.size().x + 7.0;
    p.galley(pos2(x, cy - gv.size().y * 0.5), gv, val_col);
}

fn summary_copy_chip(ui: &mut Ui, id_salt: &str, key: &str, ip: &str) {
    let id = ui.make_persistent_id(id_salt).with("copied_t");
    let now = ui.input(|i| i.time);
    let last: f64 = ui.ctx().data(|d| d.get_temp(id).unwrap_or(-10.0));
    let fresh = now - last < 1.4;

    let p = ui.painter();
    let gk = p.layout_no_wrap(key.to_string(), font(12.0), TEXT_3());
    let gv = p.layout_no_wrap(ip.to_string(), mono(12.0), TEXT());
    let w = 11.0 + 13.0 + 7.0 + gk.size().x + 7.0 + gv.size().x + 7.0 + 13.0 + 11.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 30.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let border_col = if fresh {
            alpha(GREEN(), 140)
        } else if hovered {
            BORDER_STRONG()
        } else {
            BORDER()
        };
        let p = ui.painter();
        p.rect(
            rect,
            Rounding::same(8.0),
            SURFACE(),
            Stroke::new(1.0_f32, border_col),
        );
        let cy = rect.center().y;
        let mut x = rect.left() + 11.0;
        icons::paint(
            p,
            Rect::from_center_size(pos2(x + 6.5, cy), Vec2::splat(13.0)),
            Icon::Network,
            TEXT_3(),
        );
        x += 20.0;
        p.galley(pos2(x, cy - gk.size().y * 0.5), gk.clone(), TEXT_3());
        x += gk.size().x + 7.0;
        p.galley(pos2(x, cy - gv.size().y * 0.5), gv.clone(), TEXT());
        x += gv.size().x + 7.0;
        icons::paint(
            p,
            Rect::from_center_size(pos2(x + 6.5, cy), Vec2::splat(13.0)),
            if fresh { Icon::Check } else { Icon::Copy },
            if fresh {
                GREEN()
            } else if hovered {
                TEXT()
            } else {
                TEXT_3()
            },
        );
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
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
        .stroke(Stroke::new(1.0_f32, tint_border(ACCENT())))
        .rounding(Rounding::same(11.0))
        .inner_margin(Margin::symmetric(14.0, 10.0))
        .begin(ui);

    prep.content_ui.set_width(prep.content_ui.available_width());
    prep.content_ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
            if widgets::icon_button(ui, Icon::Close, 22.0, TEXT_3(), false)
                .on_hover_text("收起诊断结果")
                .clicked()
            {
                ui_state.dismissed_doctor = Some(doc.to_string());
            }
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    widgets::icon_at(ui, Icon::Pulse, 14.0, ACCENT_TEXT());
                    widgets::text(ui, "网络诊断摘要", semibold(12.5), ACCENT_TEXT());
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

fn render_onboarding_banner(ui: &mut Ui, snap: &EngineUiSnapshot, ui_state: &mut UiLocalState) {
    Frame::none()
        .fill(tint_bg(ACCENT()))
        .stroke(Stroke::new(1.0_f32, tint_border(ACCENT())))
        .rounding(Rounding::same(12.0))
        .inner_margin(Margin::symmetric(14.0, 10.0))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if Btn::primary("配置网络")
                        .icon(Icon::Sliders)
                        .height(30.0)
                        .size(12.5)
                        .show(ui)
                        .clicked()
                    {
                        ui_state.draft = SettingsDraft::from_config(&snap.config);
                        ui_state.settings_tab = SettingsTab::Network;
                        ui_state.tab = NavTab::Settings;
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        widgets::icon_at(ui, Icon::Network, 15.0, ACCENT_TEXT());
                        widgets::text(
                            ui,
                            "填写私人网络名称与密钥后即可自动发现同网设备并一键 P2P 直连",
                            font(12.5),
                            TEXT_2(),
                        );
                    });
                });
            });
        });
}

fn render_quick_connect_bar(ui: &mut Ui, ui_state: &mut UiLocalState, engine: &EngineHandle) {
    let mut prep = Frame::none()
        .fill(SURFACE())
        .stroke(Stroke::new(1.0_f32, BORDER()))
        .shadow(card_resting_shadow())
        .rounding(Rounding::same(12.0))
        .inner_margin(Margin {
            left: 14.0,
            right: 9.0,
            top: 9.0,
            bottom: 9.0,
        })
        .begin(ui);

    prep.content_ui.set_width(prep.content_ui.available_width());
    prep.content_ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;

        widgets::icon_at(ui, Icon::Link, 15.0, ACCENT_TEXT());
        widgets::text(ui, "快速直连", semibold(13.0), TEXT());

        let can_go = !ui_state.manual_ip.trim().is_empty();
        let mut trigger_connect = false;
        let mut trigger_view_only = false;
        let mut focus_input = false;

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let field_parent_id = ui.id();

            // 保持与 ui_preview.html 一致的鲜明主次按钮质感；未填 IP 时点击自动聚焦输入框
            if Btn::secondary("只读")
                .icon(Icon::Eye)
                .height(34.0)
                .show(ui)
                .on_hover_text("以纯观看只读模式连接（不转发本地键鼠）")
                .clicked()
            {
                if can_go {
                    trigger_view_only = true;
                } else {
                    focus_input = true;
                }
            }

            if Btn::primary("连接")
                .icon(Icon::Bolt)
                .height(34.0)
                .show(ui)
                .clicked()
            {
                if can_go {
                    trigger_connect = true;
                } else {
                    focus_input = true;
                }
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
            if focus_input {
                widgets::focus_text_field(ui.ctx(), field_parent_id, "quick_connect_ip");
            }
            if widgets::submitted(ui, &resp) && can_go {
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

    let outer = prep.end(ui).rect;
    ui.painter().line_segment(
        [
            Pos2::new(outer.left() + 12.0, outer.top() + 0.8),
            Pos2::new(outer.right() - 12.0, outer.top() + 0.8),
        ],
        Stroke::new(1.0_f32, sheen(15)),
    );
}

fn render_empty_devices(
    ui: &mut Ui,
    snap: &EngineUiSnapshot,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    let has_creds = snap.config.has_network_credentials();
    widgets::card().inner_margin(Margin::same(32.0)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.vertical_centered(|ui| {
            let (r, _) = ui.allocate_exact_size(Vec2::splat(52.0), Sense::hover());
            let p = ui.painter();
            p.rect_filled(
                r,
                Rounding::same(14.0),
                alpha(ACCENT(), if is_light() { 26 } else { 34 }),
            );
            icons::paint(
                p,
                Rect::from_center_size(r.center(), Vec2::splat(24.0)),
                if has_creds { Icon::Monitor } else { Icon::Network },
                ACCENT_TEXT(),
            );
            ui.add_space(14.0);
            widgets::text(
                ui,
                if has_creds {
                    "暂未发现同网在线设备"
                } else {
                    "配置私人 P2P 网络以自动发现设备"
                },
                bold(15.5),
                TEXT(),
            );
            ui.add_space(6.0);
            widgets::para(
                ui,
                if has_creds {
                    "在另一台 Windows / macOS / Linux 设备填入相同的网络名称与密钥，设备卡片将自动在此呈现；也可直接在上方输入虚拟 IP 连接。"
                } else {
                    "在您的多台电脑上设置相同的私人网络名称与密钥，即可自动发现彼此并建立端到端加密的 4:4:4 无损远程桌面。"
                },
                font(12.5),
                TEXT_2(),
            );
            ui.add_space(16.0);
            if !has_creds {
                if Btn::primary("配置私人网络")
                    .icon(Icon::Sliders)
                    .height(34.0)
                    .show(ui)
                    .clicked()
                {
                    ui_state.draft = SettingsDraft::from_config(&snap.config);
                    ui_state.settings_tab = SettingsTab::Network;
                    ui_state.tab = NavTab::Settings;
                }
            } else if matches!(snap.mesh_status, MeshStatus::Stopped | MeshStatus::NeedsAdmin) {
                if Btn::secondary("启用系统组网服务")
                    .icon(Icon::Bolt)
                    .height(32.0)
                    .show(ui)
                    .clicked()
                {
                    engine.send(EngineCommand::InstallWindowsService);
                }
            }
        });
    });
}

/// 在线设备卡片（1:1 匹配 ui_preview.html `.card`：96px 无缝顶圆角缩略画布 + 84×52 显示器 + 32px 凹槽条 + 主次按钮）
fn render_online_peer_card(
    ui: &mut Ui,
    peer: &PeerCardModel,
    card_w: f32,
    engine: &EngineHandle,
) {
    let card_id = ui.make_persistent_id(("peer_card", &peer.virtual_ipv4, &peer.hostname));
    let last_rect: Option<Rect> = ui.ctx().data(|d| d.get_temp(card_id.with("rect")));
    let hovered = last_rect
        .map(|r| ui.rect_contains_pointer(r))
        .unwrap_or(false);
    let ht = ui
        .ctx()
        .animate_bool_with_time(card_id.with("hov"), hovered, 0.14);

    let (accent_col, link_lead, link_label) = peer_link_presentation(peer);
    let card_border = mix(BORDER(), mix(BORDER(), ACCENT(), 0.48), ht);

    // 静息态微阴影 + 悬停卡片浮起投影（对齐 `.card.hover`）
    if let Some(r) = last_rect {
        if ht > 0.01 {
            let sh = Shadow {
                offset: vec2(0.0, if is_light() { 6.0 } else { 10.0 }),
                blur: if is_light() { 20.0 } else { 28.0 },
                spread: 0.0,
                color: Color32::from_black_alpha(shadow_alpha((115.0 * ht) as u8)),
            };
            ui.painter()
                .add(Shape::mesh(sh.tessellate(r, Rounding::same(R_CARD))));
        } else if is_light() {
            ui.painter().add(Shape::mesh(
                card_resting_shadow().tessellate(r, Rounding::same(R_CARD)),
            ));
        }
    }

    // 注意：外边框仅在底部 line 1110 绘制一次在缩略图之上，避免双重抗锯齿叠加加深边线
    let mut prep = Frame::none()
        .fill(SURFACE())
        .stroke(Stroke::NONE)
        .rounding(Rounding::same(R_CARD))
        .inner_margin(Margin::same(0.0))
        .begin(ui);

    prep.content_ui.set_width(card_w);
    prep.content_ui.vertical(|ui| {
        ui.set_width(card_w);
        ui.spacing_mut().item_spacing.y = 0.0;

        // ── 顶部 96px 缩略图画布（.thumb） ──
        let (thumb_rect, thumb_resp) =
            ui.allocate_exact_size(vec2(card_w, 96.0), Sense::click());
        paint_card_thumb(
            ui,
            thumb_rect,
            peer,
            accent_col,
            link_lead,
            &link_label,
            ht,
        );
        if thumb_resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if thumb_resp.double_clicked() {
            engine.send(EngineCommand::ConnectPeer {
                target_name: peer.hostname.clone(),
                target_ip: peer.virtual_ipv4.clone(),
                view_only: false,
                access_password: None,
            });
        }

        // ── 卡片主体（.cbody：12px 内边距，10px 行距） ──
        let inner_w = (card_w - 24.0).max(120.0);
        Frame::none()
            .inner_margin(Margin::same(12.0))
            .show(ui, |ui| {
                ui.set_width(inner_w);
                ui.vertical(|ui| {
                    ui.set_width(inner_w);
                    ui.spacing_mut().item_spacing.y = 10.0;

                    // 行 1（.crow）：8px 绿发光点 + 14.5px 粗体主机名 + 右侧 .os 标签
                    let (crow_rect, _) = ui.allocate_exact_size(vec2(inner_w, 22.0), Sense::hover());
                    {
                        let p = ui.painter();
                        let cy = crow_rect.center().y;
                        let os_label = canonical_os_label(&peer.os_hint);
                        let g_os = p.layout_no_wrap(os_label.to_string(), font(11.0), TEXT_2());
                        let os_w = g_os.size().x + 14.0;
                        let os_r = Rect::from_min_size(
                            pos2(crow_rect.right() - os_w, cy - 10.0),
                            vec2(os_w, 20.0),
                        );
                        p.rect(
                            os_r,
                            Rounding::same(6.0),
                            INSET(),
                            if is_light() {
                                Stroke::NONE
                            } else {
                                Stroke::new(1.0_f32, BORDER())
                            },
                        );
                        p.galley(os_r.center() - g_os.size() * 0.5, g_os, TEXT_2());

                        widgets::glow_dot(ui, pos2(crow_rect.left() + 4.0, cy), 4.0, GREEN(), false);
                        let nx = crow_rect.left() + 16.0;
                        let max_nw = (os_r.left() - nx - 8.0).max(24.0);
                        let g_nm = widgets::galley_truncated(
                            ui.painter(),
                            &peer.hostname,
                            bold(14.5),
                            TEXT(),
                            max_nw,
                        );
                        ui.painter()
                            .galley(pos2(nx, cy - g_nm.size().y * 0.5), g_nm, TEXT());
                    }

                    // 行 2（.strip）：精确 32px 凹槽 IP 条 + NAT 标签 + 复制图标
                    let (strip_rect, _) =
                        ui.allocate_exact_size(vec2(inner_w, 32.0), Sense::hover());
                    {
                        let p = ui.painter();
                        p.rect(
                            strip_rect,
                            Rounding::same(8.0),
                            INSET(),
                            Stroke::new(1.0_f32, inset_border()),
                        );
                        let inner = Rect::from_min_max(
                            pos2(strip_rect.left() + 10.0, strip_rect.top()),
                            pos2(strip_rect.right() - 6.0, strip_rect.bottom()),
                        );
                        let mut srow = ui.child_ui(inner, Layout::right_to_left(Align::Center));
                        srow.spacing_mut().item_spacing.x = 6.0;
                        widgets::copy_button(
                            &mut srow,
                            ("copy_peer_ip", &peer.virtual_ipv4),
                            &peer.virtual_ipv4,
                            22.0,
                        );
                        if !peer.nat_type.is_empty() && peer.nat_type != "-" {
                            widgets::tag(&mut srow, &compact_nat_label(&peer.nat_type));
                        }
                        srow.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            widgets::text(ui, &peer.virtual_ipv4, mono(12.5), TEXT());
                        });
                    }

                    // 行 3（.cbtns）：主按钮精确撑满剩余宽度 + 34×34 方形描边只读图标按钮
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let pri_w = (inner_w - 34.0 - 8.0).max(90.0);
                        if Btn::primary("连接桌面")
                            .icon(Icon::Monitor)
                            .height(34.0)
                            .min_width(pri_w)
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
                        if widgets::icon_button_bordered(ui, Icon::Eye, 34.0, TEXT())
                            .on_hover_text("只读模式（仅观看，不转发键鼠）")
                            .clicked()
                        {
                            engine.send(EngineCommand::ConnectPeer {
                                target_name: peer.hostname.clone(),
                                target_ip: peer.virtual_ipv4.clone(),
                                view_only: true,
                                access_password: None,
                            });
                        }
                    });
                });
            });
    });

    let outer = prep.end(ui).rect;
    // 重绘外层 1px 卡片边框在缩略图之上，保证四角圆弧干净锋利
    ui.painter().rect_stroke(
        outer,
        Rounding::same(R_CARD),
        Stroke::new(1.0_f32, card_border),
    );
    ui.painter().line_segment(
        [
            Pos2::new(outer.left() + 14.0, outer.top() + 0.8),
            Pos2::new(outer.right() - 14.0, outer.top() + 0.8),
        ],
        Stroke::new(1.0_f32, sheen(15)),
    );
    ui.ctx()
        .data_mut(|d| d.insert_temp(card_id.with("rect"), outer));
}

/// 离线记忆设备紧凑横条（1:1 匹配 ui_preview.html `.offrow`；悬停时显示移除按钮）
fn render_offline_peer_row(
    ui: &mut Ui,
    peer: &PeerCardModel,
    row_w: f32,
    engine: &EngineHandle,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(row_w, 48.0), Sense::hover());
    let hovered = ui.rect_contains_pointer(rect);
    let border_col = if hovered { BORDER_STRONG() } else { BORDER() };
    if is_light() {
        ui.painter().add(Shape::mesh(
            card_resting_shadow().tessellate(rect, Rounding::same(12.0)),
        ));
    }
    ui.painter().rect(
        rect,
        Rounding::same(12.0),
        SURFACE(),
        Stroke::new(1.0_f32, border_col),
    );

    let inner = rect.shrink2(vec2(12.0, 0.0));
    let mut row = ui.child_ui(inner, Layout::right_to_left(Align::Center));
    row.spacing_mut().item_spacing.x = 6.0;

    if hovered {
        if widgets::icon_button(&mut row, Icon::Close, 24.0, TEXT_3(), false)
            .on_hover_text("从记忆列表中移除")
            .clicked()
        {
            engine.send(EngineCommand::RemoveSavedPeer(peer.virtual_ipv4.clone()));
        }
    }

    if Btn::ghost("唤醒连接")
        .height(28.0)
        .size(12.5)
        .show(&mut row)
        .on_hover_text("尝试按需唤醒并连接此设备")
        .clicked()
    {
        engine.send(EngineCommand::ConnectPeer {
            target_name: peer.hostname.clone(),
            target_ip: peer.virtual_ipv4.clone(),
            view_only: false,
            access_password: None,
        });
    }

    row.with_layout(Layout::left_to_right(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let (dot_r, _) = ui.allocate_exact_size(vec2(8.0, 14.0), Sense::hover());
        ui.painter().circle_filled(dot_r.center(), 4.0, TEXT_3());

        let (os_ic, os_col) = icons::os_icon(&peer.os_hint);
        widgets::icon_at(ui, os_ic, 15.0, os_col);

        widgets::text(ui, &peer.hostname, semibold(13.0), TEXT());
        widgets::text(ui, &peer.virtual_ipv4, mono(12.0), TEXT_3());
    });
}

fn canonical_os_label(os_hint: &str) -> &str {
    let lower = os_hint.to_lowercase();
    if lower.contains("mac") || lower.contains("darwin") {
        "macOS"
    } else if lower.contains("win") {
        "Windows"
    } else if lower.contains("linux")
        || lower.contains("ubuntu")
        || lower.contains("debian")
        || lower.contains("fedora")
        || lower.contains("arch")
    {
        "Linux"
    } else if os_hint.is_empty() {
        "Desktop"
    } else {
        os_hint
    }
}

fn peer_link_presentation(peer: &PeerCardModel) -> (Color32, Lead, String) {
    if !peer.online {
        return (TEXT_3(), Lead::Icon(Icon::Clock), "离线记忆".to_string());
    }
    let rtt = peer
        .rtt_ms
        .map(|r| {
            if r >= 10.0 && (r - r.round()).abs() < 0.05 {
                format!(" {:.0}ms", r)
            } else {
                format!(" {:.1}ms", r)
            }
        })
        .unwrap_or_default();
    let bars = icons::rtt_level(peer.rtt_ms);
    match &peer.link_mode {
        Some(LinkMode::LanDirect) => (CYAN(), Lead::Bars(bars), format!("局域网{rtt}")),
        Some(LinkMode::P2pDirect) => (GREEN(), Lead::Bars(bars), format!("P2P{rtt}")),
        Some(LinkMode::MeshRelay { .. }) | Some(LinkMode::CloudRelay { .. }) => {
            (AMBER(), Lead::Bars(bars.min(2)), format!("中继{rtt}"))
        }
        _ => (ACCENT_TEXT(), Lead::Dot, format!("在线就绪{rtt}")),
    }
}

/// 96px 卡片顶部缩略图画布（上圆角下直角无缝径向渐变，彻底杜绝浅/深色下底角补丁痕迹）
fn paint_card_thumb(
    ui: &mut Ui,
    rect: Rect,
    peer: &PeerCardModel,
    accent: Color32,
    lead: Lead,
    link_label: &str,
    hover_t: f32,
) {
    let p = ui.painter();
    let top_rounding = Rounding {
        nw: R_CARD,
        ne: R_CARD,
        sw: 0.0,
        se: 0.0,
    };

    // CSS: radial-gradient(120% 120% at 20% 0%, color-mix(in srgb, var(--accent) 22%, var(--inset)) 0, var(--inset) 60%)
    let base_bg = INSET();
    let glow_tint = mix(
        base_bg,
        ACCENT(),
        (if is_light() { 0.14 } else { 0.22 }) + hover_t * 0.05,
    );
    let focal = Pos2::new(rect.left() + rect.width() * 0.20, rect.top());
    let max_d = (rect.width() * 0.72).max(rect.height() * 1.15);
    icons::rrect_gradient_corners(p, rect, top_rounding, |pt| {
        let d = (pt.distance(focal) / max_d).clamp(0.0, 1.0);
        let k = (1.0 - d) * (1.0 - d);
        mix(base_bg, glow_tint, k)
    });

    // 左侧 84×52 玻璃显示器插画（.thumb .scr）
    let (os_ic, os_col) = icons::os_icon(&peer.os_hint);
    let scr = Rect::from_min_size(Pos2::new(rect.left() + 16.0, rect.top() + 18.0), vec2(84.0, 52.0));
    if is_light() {
        let scr_sh = Shadow {
            offset: vec2(0.0, 2.0),
            blur: 6.0,
            spread: 0.0,
            color: Color32::from_black_alpha(9),
        };
        p.add(Shape::mesh(scr_sh.tessellate(scr, Rounding::same(7.0))));
    }
    let scr_stroke = if is_light() {
        Stroke::new(1.0_f32, mix(BORDER(), ACCENT(), 0.16))
    } else {
        Stroke::new(1.5_f32, alpha(TEXT_3(), 140))
    };
    p.rect(
        scr,
        Rounding::same(7.0),
        alpha(SURFACE(), if is_light() { 238 } else { 178 }),
        scr_stroke,
    );
    let stand = Rect::from_min_max(
        Pos2::new(scr.left() + 30.0, scr.bottom() + 6.0),
        Pos2::new(scr.right() - 30.0, scr.bottom() + 9.0),
    );
    p.rect_filled(
        stand,
        Rounding::same(2.0),
        if is_light() {
            mix(BORDER_STRONG(), ACCENT(), 0.18)
        } else {
            alpha(TEXT_3(), 140)
        },
    );
    icons::paint(
        p,
        Rect::from_center_size(scr.center(), Vec2::splat(20.0)),
        os_ic,
        os_col,
    );

    // 右上角无边框链路状态胶囊（.thumb .lk）
    let badge_area = Rect::from_min_max(
        Pos2::new(scr.right() + 8.0, rect.top() + 12.0),
        Pos2::new(rect.right() - 10.0, rect.top() + 36.0),
    );
    let mut badge_ui = ui.child_ui(badge_area, Layout::right_to_left(Align::Min));
    widgets::badge(&mut badge_ui, lead, link_label, accent);

    // 右下角等宽信息（.thumb .res）
    let p = ui.painter();
    let meta = if !peer.protos.is_empty() {
        let joined = peer
            .protos
            .iter()
            .take(2)
            .map(|s| s.to_uppercase())
            .collect::<Vec<_>>()
            .join("/");
        format!("4:4:4 · {joined}")
    } else {
        "4:4:4 · QUIC".to_string()
    };
    widgets::paint_text(
        p,
        Pos2::new(rect.right() - 12.0, rect.bottom() - 10.0),
        Align2::RIGHT_BOTTOM,
        &meta,
        mono(11.0),
        TEXT_3(),
    );

    // 底部 1px 分割线
    p.line_segment(
        [rect.left_bottom(), rect.right_bottom()],
        Stroke::new(1.0_f32, BORDER()),
    );
}

fn compact_nat_label(nat: &str) -> String {
    let lower = nat.to_lowercase();
    if lower.contains("fullcone") || lower.contains("full cone") {
        "FullCone".to_string()
    } else if lower.contains("port") {
        "PortRestr".to_string()
    } else if lower.contains("restricted") {
        "Restricted".to_string()
    } else if lower.contains("sym") {
        "Symmetric".to_string()
    } else if lower.contains("open") {
        "OpenNAT".to_string()
    } else {
        nat.chars().take(12).collect()
    }
}
