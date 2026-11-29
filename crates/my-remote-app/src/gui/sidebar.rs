//! 左侧导航栏（248px）：品牌标识、主导航项与底部「本机」状态控制卡片 + 带图标三段主题切换
//! 与 ui_preview.html 设计稿 1:1 像素级对齐。

use super::chrome;
use super::icons::{self, Icon};
use super::state::{NavTab, SettingsDraft, SettingsTab, ThemeMode, UiLocalState};
use super::theme::*;
use super::widgets::{self, Btn};
use crate::config::local_hostname;
use crate::engine::{EngineCommand, EngineHandle, EngineUiSnapshot, HostServiceStatus, MeshStatus};
use crate::updater::{self, UpdateStatus};
use egui::{
    epaint::Shadow, pos2, vec2, Align, Color32, CursorIcon, Frame, Layout, Margin, Pos2, Rect,
    Rounding, Sense, Shape, Stroke, Ui, Vec2,
};

pub fn render_sidebar(
    ctx: &egui::Context,
    snap: &EngineUiSnapshot,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    let online_count = snap.peers.iter().filter(|p| p.online).count();
    let total_count = snap.peers.len();

    egui::SidePanel::left("sidebar")
        .exact_width(SIDEBAR_WIDTH)
        .resizable(false)
        .frame(
            Frame::none()
                .fill(SIDEBAR())
                .inner_margin(Margin {
                    left: 14.0,
                    right: 14.0,
                    top: 0.0,
                    bottom: 14.0,
                }),
        )
        .show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;

            // 右侧 1px 细分割线，从窗口最顶部贯通到底部
            let max = ui.max_rect();
            let screen = ui.ctx().screen_rect();
            ui.painter().line_segment(
                [
                    Pos2::new(max.right() + 14.0 - 0.5, screen.top()),
                    Pos2::new(max.right() + 14.0 - 0.5, screen.bottom()),
                ],
                Stroke::new(1.0_f32, BORDER()),
            );

            // 一体化标题栏：侧栏顶部即窗口拖拽区（macOS 额外为红黄绿按钮留位）
            let top_inset = chrome::sidebar_top_inset();
            let drag_rect = Rect::from_min_max(
                Pos2::new(max.left() - 14.0, screen.top()),
                Pos2::new(max.right() + 14.0, screen.top() + top_inset + chrome::TITLEBAR_H),
            );
            chrome::drag_region(ui, drag_rect, "sidebar", ui_state);
            if top_inset > 0.0 {
                ui.add_space(top_inset);
            }

            // ── 1. 品牌区（52px 行高，与右侧工具栏精确齐平） ──
            render_brand_header(ui);

            ui.add_space(6.0);
            // `.overline { padding: 6px 8px; }`
            let (ov_rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
            let g_ov = ui
                .painter()
                .layout_no_wrap("工作台".to_string(), bold(11.0), TEXT_3());
            ui.painter().galley(
                pos2(ov_rect.left() + 8.0, ov_rect.center().y - g_ov.size().y * 0.5),
                g_ov,
                TEXT_3(),
            );

            // ── 2. 导航项（设备 / 设置，38px 高） ──
            let count_badge = if online_count > 0 {
                Some((format!("{online_count} 在线"), GREEN()))
            } else if total_count > 0 {
                Some((format!("{total_count} 台"), TEXT_3()))
            } else {
                None
            };
            if nav_item(
                ui,
                "nav_devices",
                Icon::Monitor,
                "设备",
                ui_state.tab == NavTab::Devices,
                count_badge.as_ref().map(|(s, c)| (s.as_str(), *c)),
            ) {
                ui_state.tab = NavTab::Devices;
            }

            let settings_badge = if ui_state.draft.dirty {
                Some(("未保存", AMBER()))
            } else if !snap.config.has_network_credentials() {
                Some(("待配置", ACCENT_TEXT()))
            } else if matches!(snap.update_status, UpdateStatus::Available(_)) {
                Some(("有更新", GREEN()))
            } else {
                None
            };
            if nav_item(
                ui,
                "nav_settings",
                Icon::Sliders,
                "设置",
                ui_state.tab == NavTab::Settings,
                settings_badge,
            ) {
                if !ui_state.draft.dirty {
                    ui_state.draft = SettingsDraft::from_config(&snap.config);
                }
                ui_state.tab = NavTab::Settings;
            }

            // ── 3. 底部「本机」卡片 + 带图标三段主题切换（贴底布局） ──
            let h_id = ui.id().with("node_card_h");
            let card_h = ui.ctx().data(|d| d.get_temp::<f32>(h_id)).unwrap_or(178.0);
            let gap = ui.spacing().item_spacing.y;
            let spacer = (ui.available_height() - card_h - 30.0 - 10.0 - gap * 2.0).max(8.0);
            ui.add_space(spacer);
            let top = ui.cursor().top();
            render_local_node_card(ui, snap, ui_state, engine);
            let measured = (ui.cursor().top() - top - gap).max(0.0);
            if (measured - card_h).abs() > 0.5 {
                ui.ctx().data_mut(|d| d.insert_temp(h_id, measured));
                ui.ctx().request_repaint();
            }
            ui.add_space(6.0);
            render_theme_switch(ui, ui_state);
        });
}

/// 侧栏底部「☀ 浅色 / ☾ 深色 / ◐ 跟随」三段式主题切换（与 ui_preview.html `.theme-sw` 1:1 一致）
fn render_theme_switch(ui: &mut Ui, ui_state: &mut UiLocalState) {
    let w = ui.available_width();
    let h = 30.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        Rounding::same(9.0),
        INSET(),
        Stroke::new(1.0_f32, inset_border()),
    );
    let opts = [
        (ThemeMode::Light, Icon::Sun, "浅色"),
        (ThemeMode::Dark, Icon::Moon, "深色"),
        (ThemeMode::System, Icon::AutoTheme, "跟随"),
    ];
    let seg_w = (rect.width() - 4.0) / opts.len() as f32;
    for (i, (mode, ic, label)) in opts.into_iter().enumerate() {
        let seg = Rect::from_min_size(
            Pos2::new(rect.left() + 2.0 + seg_w * i as f32, rect.top() + 2.0),
            vec2(seg_w, h - 4.0),
        );
        let resp = ui.interact(seg, ui.id().with(("theme_seg", i)), Sense::click());
        let active = ui_state.theme_mode == mode;
        let p = ui.painter();
        if active {
            let sh = Shadow {
                offset: vec2(0.0, 1.0),
                blur: 2.0,
                spread: 0.0,
                color: Color32::from_black_alpha(shadow_alpha(38)),
            };
            p.add(Shape::mesh(sh.tessellate(seg, Rounding::same(7.0))));
            p.rect(
                seg,
                Rounding::same(7.0),
                SURFACE(),
                Stroke::new(1.0_f32, inset_border()),
            );
        } else if resp.hovered() {
            p.rect_filled(seg, Rounding::same(7.0), hl(10));
        }
        let col = if active { TEXT() } else { TEXT_3() };
        let fid = if active { semibold(11.5) } else { font(11.5) };
        let g = p.layout_no_wrap(label.to_string(), fid, col);
        let ic_sz = 13.0;
        let gap = 5.0;
        let cw = ic_sz + gap + g.size().x;
        let sx = seg.center().x - cw * 0.5;
        icons::paint(
            p,
            Rect::from_center_size(Pos2::new(sx + ic_sz * 0.5, seg.center().y), Vec2::splat(ic_sz)),
            ic,
            col,
        );
        p.galley(
            Pos2::new(sx + ic_sz + gap, seg.center().y - g.size().y * 0.5),
            g,
            col,
        );
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if resp.clicked() {
            ui_state.set_theme_mode(mode);
        }
    }
}

/// 品牌区（52px 高）：高清预过滤双屏图标 + 基线对齐的 `Lucidesk 澄屏` + 紧凑副标题
fn render_brand_header(ui: &mut Ui) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, chrome::TITLEBAR_H), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    let cy = rect.center().y;

    let logo_rect = Rect::from_center_size(pos2(rect.left() + 4.0 + 15.0, cy), Vec2::splat(30.0));
    icons::paint_logo(p, logo_rect);

    let tx = logo_rect.right() + 10.0;
    let g_en = p.layout_no_wrap("Lucidesk".to_string(), bold(15.5), TEXT());
    let g_cn = p.layout_no_wrap("澄屏".to_string(), semibold(12.0), TEXT_2());
    let subtitle = format!("4:4:4 P2P 远程桌面 · v{}", updater::CURRENT_VERSION);
    let g_sub = p.layout_no_wrap(subtitle, font(11.0), TEXT_3());

    let total_h = g_en.size().y + g_sub.size().y - 1.0;
    let top_y = cy - total_h * 0.5;

    p.galley(pos2(tx, top_y), g_en.clone(), TEXT());
    // 精确基线对齐（align-items: baseline）
    let cn_y = top_y + g_en.size().y - g_cn.size().y - 1.0;
    p.galley(pos2(tx + g_en.size().x + 6.0, cn_y), g_cn, TEXT_2());
    p.galley(pos2(tx, top_y + g_en.size().y - 1.0), g_sub, TEXT_3());
}

fn nav_item(
    ui: &mut Ui,
    id_salt: &str,
    icon: Icon,
    label: &str,
    active: bool,
    pill: Option<(&str, Color32)>,
) -> bool {
    let w = ui.available_width();
    let h = 38.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    let hovered = resp.hovered();

    let id = ui.make_persistent_id(id_salt);
    let act_t = ui.ctx().animate_bool_with_time(id.with("act"), active, 0.15);
    let hov_t = ui.ctx().animate_bool_with_time(id.with("hov"), hovered, 0.12);

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let rounding = Rounding::same(10.0);

        let act_alpha = if is_light() { 26 } else { 33 };
        let border_alpha = if is_light() { 64.0 } else { 76.0 };
        let bg = if act_t > 0.01 {
            mix(hl((hov_t * 10.0) as u8), alpha(ACCENT(), act_alpha), act_t)
        } else if hov_t > 0.01 {
            hl((hov_t * 11.0) as u8)
        } else {
            Color32::TRANSPARENT
        };
        let border = if act_t > 0.01 {
            Stroke::new(1.0_f32, alpha(ACCENT(), (border_alpha * act_t) as u8))
        } else {
            Stroke::NONE
        };
        p.rect(rect, rounding, bg, border);

        // 左侧强调色指示条（与设计稿 `.nav.on::before { left: -1px; width: 3px; height: 18px }` 一致）
        if act_t > 0.02 {
            let bar_h = 18.0 * act_t;
            let bar = Rect::from_center_size(
                Pos2::new(rect.left() + 0.5, rect.center().y),
                vec2(3.0, bar_h),
            );
            p.rect_filled(bar, Rounding::same(2.0), ACCENT_HI());
        }

        // 图标与文字（选中态均为 `--text`，字重 600，与设计稿一致）
        let fg_col = mix(mix(TEXT_2(), TEXT(), hov_t), TEXT(), act_t);
        icons::paint(
            p,
            Rect::from_center_size(
                Pos2::new(rect.left() + 18.0, rect.center().y),
                Vec2::splat(16.0),
            ),
            icon,
            fg_col,
        );

        // 右侧无边框胶囊徽章
        let mut right_edge = rect.right() - 10.0;
        if let Some((txt, col)) = pill {
            let g = p.layout_no_wrap(txt.to_string(), semibold(11.5), col);
            let pw = (g.size().x + 18.0).max(24.0);
            let ph = 22.0;
            let pr = Rect::from_min_size(
                Pos2::new(right_edge - pw, rect.center().y - ph * 0.5),
                vec2(pw, ph),
            );
            p.rect_filled(
                pr,
                Rounding::same(ph * 0.5),
                alpha(col, if is_light() { 28 } else { 36 }),
            );
            p.galley(pr.center() - g.size() * 0.5, g, col);
            right_edge = pr.left() - 8.0;
        }

        let fid = if active { semibold(13.5) } else { font(13.5) };
        let tx = rect.left() + 36.0;
        let g = widgets::galley_truncated(p, label, fid, fg_col, (right_edge - tx).max(20.0));
        p.galley(Pos2::new(tx, rect.center().y - g.size().y * 0.5), g, fg_col);
    }

    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

/// 底部「本机」状态卡片（与 ui_preview.html `.node` 1:1 对齐：清爽紧凑）
fn render_local_node_card(
    ui: &mut Ui,
    snap: &EngineUiSnapshot,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    let mut prep = Frame::none()
        .fill(SURFACE())
        .stroke(Stroke::new(1.0_f32, BORDER()))
        .shadow(card_resting_shadow())
        .rounding(Rounding::same(13.0))
        .inner_margin(Margin::same(12.0))
        .begin(ui);

    prep.content_ui
        .with_layout(Layout::top_down(Align::Min), |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 9.0;

            let (status_badge_txt, status_col, pulse, ip_display, copyable_ip) =
                match &snap.mesh_status {
                    MeshStatus::Stopped => (
                        "按需待机",
                        TEXT_3(),
                        false,
                        "空闲待机 · 连时唤醒".to_string(),
                        None,
                    ),
                    MeshStatus::NeedsAdmin => (
                        "服务未启",
                        AMBER(),
                        false,
                        "系统守护服务未运行".to_string(),
                        None,
                    ),
                    MeshStatus::Starting(s) => ("启动中", ACCENT_TEXT(), true, s.clone(), None),
                    MeshStatus::ExternalActive { virtual_ipv4 } => (
                        "外部组网",
                        CYAN(),
                        false,
                        virtual_ipv4.clone(),
                        Some(virtual_ipv4.as_str()),
                    ),
                    MeshStatus::Running {
                        virtual_ipv4,
                        lazy_p2p,
                        ..
                    } => {
                        let mode = if snap.win_service_state.is_active() {
                            "服务守护"
                        } else if *lazy_p2p {
                            "P2P 就绪"
                        } else {
                            "常驻组网"
                        };
                        let txt = virtual_ipv4
                            .clone()
                            .unwrap_or_else(|| "分配虚拟 IP 中...".to_string());
                        (mode, GREEN(), false, txt, virtual_ipv4.as_deref())
                    }
                    MeshStatus::Error(e) => ("异常", RED(), false, format!("错误: {e}"), None),
                };

            // 头部行：本机 + 无边框状态胶囊
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let b = widgets::badge(ui, widgets::Lead::Dot, status_badge_txt, status_col);
                    if snap.win_service_state.is_active() {
                        let b = b.on_hover_text(format!(
                            "已由{}守护，点击管理",
                            crate::win_service::platform_service_label()
                        ));
                        if b.interact(Sense::click()).clicked() {
                            if !ui_state.draft.dirty {
                                ui_state.draft = SettingsDraft::from_config(&snap.config);
                            }
                            ui_state.settings_tab = SettingsTab::Service;
                            ui_state.tab = NavTab::Settings;
                        }
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        widgets::overline(ui, "本机");
                    });
                });
            });

            // 本机主机名 + 系统图标（`.node .host`）
            let host_name = match &snap.mesh_status {
                MeshStatus::Running { my_hostname, .. } if !my_hostname.is_empty() => {
                    my_hostname.clone()
                }
                _ => local_hostname(),
            };
            let current_os = format!("{:?}", my_remote_proto::PlatformOs::current());
            let (os_ic, os_col) = icons::os_icon(&current_os);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                widgets::icon_at(ui, os_ic, 15.0, os_col);
                widgets::text(ui, &host_name, semibold(13.0), TEXT());
            });

            // 内嵌虚拟 IP 条（精确 32px 高，与设计稿 `.strip` 一致）
            let strip_w = ui.available_width();
            let (strip_rect, _) = ui.allocate_exact_size(vec2(strip_w, 32.0), Sense::hover());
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
                let mut row = ui.child_ui(inner, Layout::right_to_left(Align::Center));
                if let Some(ip) = copyable_ip {
                    widgets::copy_button(&mut row, "local_node_ip", ip, 22.0);
                }
                row.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let (dot_r, _) = ui.allocate_exact_size(vec2(8.0, 14.0), Sense::hover());
                    widgets::glow_dot(ui, dot_r.center(), 3.0, status_col, pulse);
                    let fid = if copyable_ip.is_some() {
                        mono(12.5)
                    } else {
                        font(11.5)
                    };
                    let col = if copyable_ip.is_some() {
                        TEXT()
                    } else {
                        TEXT_2()
                    };
                    widgets::text(ui, &ip_display, fid, col);
                });
            }

            // 正在被控制或被控异常时显示紧凑提示
            match &snap.host_status {
                HostServiceStatus::UnderControl { client_name, .. }
                | HostServiceStatus::SystemServiceManaged {
                    under_control_client: Some(client_name),
                    ..
                } => {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        widgets::icon_at(ui, Icon::Monitor, 13.0, ACCENT_TEXT());
                        widgets::text(
                            ui,
                            &format!("正被 {client_name} 控制"),
                            font(11.5),
                            ACCENT_TEXT(),
                        );
                    });
                }
                HostServiceStatus::Error(e) => {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        widgets::icon_at(ui, Icon::Alert, 13.0, RED());
                        widgets::text(ui, &format!("被控异常: {e}"), font(11.5), RED());
                    });
                }
                _ => {}
            }

            // 两个简洁无图标开关（严格对齐 ui_preview.html `.trow`）
            let mut allow_in = snap.config.allow_incoming;
            let r1 = widgets::simple_toggle_row(ui, "trow_allow_in", "允许被控", &mut allow_in)
                .on_hover_text("开启后保活轻量信令并在桌面端口接受同网连接（空闲零打洞）");
            if r1.changed() {
                engine.send(EngineCommand::ToggleAllowIncoming(allow_in));
            }

            let mut always_on = snap.config.always_on_mesh;
            let r2 = widgets::simple_toggle_row(ui, "trow_always_on", "后台常驻组网", &mut always_on)
                .on_hover_text("开启后后台主动维持设备 P2P 隧道；关闭则按需零打洞待机、一键连接自动唤醒");
            if r2.changed() {
                engine.send(EngineCommand::ToggleAlwaysOnMesh(always_on));
            }

            // 仅在系统服务尚未运行或出现组网异常时呈现一键操作按钮
            if !snap.win_service_state.is_active()
                && !matches!(snap.mesh_status, MeshStatus::ExternalActive { .. })
            {
                let label = if snap.win_service_state.is_installed() {
                    "启动系统守护服务"
                } else {
                    "安装并启动系统服务"
                };
                if Btn::warning(label)
                    .icon(Icon::Shield)
                    .full_width()
                    .height(28.0)
                    .size(12.0)
                    .show(ui)
                    .clicked()
                {
                    engine.send(EngineCommand::InstallWindowsService);
                }
            } else if snap.config.has_network_credentials()
                && matches!(snap.mesh_status, MeshStatus::Error(_))
            {
                if Btn::secondary("重启系统服务")
                    .icon(Icon::Refresh)
                    .full_width()
                    .height(28.0)
                    .size(12.0)
                    .show(ui)
                    .clicked()
                {
                    engine.send(EngineCommand::InstallWindowsService);
                }
            }
        });

    let outer = prep.end(ui).rect;
    ui.painter().line_segment(
        [
            Pos2::new(outer.left() + 13.0, outer.top() + 0.8),
            Pos2::new(outer.right() - 13.0, outer.top() + 0.8),
        ],
        Stroke::new(1.0_f32, sheen(15)),
    );
}
