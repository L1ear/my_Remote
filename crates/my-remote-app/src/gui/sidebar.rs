//! 左侧导航栏（248px）：品牌标识、主导航项与底部「本机节点」状态控制卡片

use super::icons::{self, Icon};
use super::state::{NavTab, SettingsDraft, UiLocalState};
use super::theme::*;
use super::widgets::{self, Btn};
use crate::config::local_hostname;
use crate::engine::{EngineCommand, EngineHandle, EngineUiSnapshot, HostServiceStatus, MeshStatus};
use crate::updater::{self, UpdateStatus};
use egui::{
    epaint::Shadow, vec2, Align, Color32, CursorIcon, Frame, Layout, Margin, Pos2, Rect, Rounding,
    Sense, Shape, Stroke, Ui, Vec2,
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
                .fill(SIDEBAR)
                .inner_margin(Margin::symmetric(14.0, 16.0)),
        )
        .show(ctx, |ui| {
            // 右侧 1px 细分割线（替代生硬四周边框）
            let panel_rect = ui.max_rect().expand2(vec2(14.0, 16.0));
            ui.painter().line_segment(
                [
                    Pos2::new(panel_rect.right() - 0.5, panel_rect.top()),
                    Pos2::new(panel_rect.right() - 0.5, panel_rect.bottom()),
                ],
                Stroke::new(1.0_f32, BORDER),
            );

            // ── 1. 品牌区 ──
            render_brand_header(ui);

            ui.add_space(20.0);
            widgets::overline(ui, "工作台");
            ui.add_space(6.0);

            // ── 2. 导航项 ──
            let count_badge = if online_count > 0 {
                Some((format!("{online_count}"), GREEN))
            } else if total_count > 0 {
                Some((format!("{total_count}"), TEXT_3))
            } else {
                None
            };
            if nav_item(
                ui,
                "nav_devices",
                Icon::Monitor,
                "设备列表",
                ui_state.tab == NavTab::Devices,
                count_badge.as_ref().map(|(s, c)| (s.as_str(), *c)),
            ) {
                ui_state.tab = NavTab::Devices;
            }

            ui.add_space(4.0);

            let settings_badge = if ui_state.draft.dirty {
                Some(("未保存", AMBER))
            } else if !snap.config.has_network_credentials() {
                Some(("待配置", ACCENT_HI))
            } else if matches!(snap.update_status, UpdateStatus::Available(_)) {
                Some(("有更新", GREEN))
            } else {
                None
            };
            if nav_item(
                ui,
                "nav_settings",
                Icon::Gear,
                "网络与安全设置",
                ui_state.tab == NavTab::Settings,
                settings_badge,
            ) {
                if !ui_state.draft.dirty {
                    ui_state.draft = SettingsDraft::from_config(&snap.config);
                }
                ui_state.tab = NavTab::Settings;
            }

            // ── 3. 底部「本机节点」状态卡片 ──
            ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                render_local_node_card(ui, snap, ui_state, engine);
            });
        });
}

fn render_brand_header(ui: &mut Ui) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 11.0;

        let (logo_rect, _) = ui.allocate_exact_size(Vec2::splat(36.0), Sense::hover());
        icons::paint_logo(ui.painter(), logo_rect);

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0;
                widgets::text(ui, "my_Remote", bold(17.0), TEXT);

                // 精致 4:4:4 标签
                let g = ui
                    .painter()
                    .layout_no_wrap("4:4:4".to_string(), mono(10.0), ACCENT_HI);
                let (r, _) =
                    ui.allocate_exact_size(vec2(g.size().x + 10.0, 17.0), Sense::hover());
                ui.painter().rect(
                    r,
                    Rounding::same(5.0),
                    alpha(ACCENT, 30),
                    Stroke::new(1.0_f32, alpha(ACCENT, 80)),
                );
                ui.painter().galley(r.center() - g.size() * 0.5, g, ACCENT_HI);
            });
            widgets::text(
                ui,
                &format!("4:4:4 P2P · v{}", updater::CURRENT_VERSION),
                font(11.5),
                TEXT_3,
            );
        });
    });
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
    let h = 40.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    let hovered = resp.hovered();

    let id = ui.make_persistent_id(id_salt);
    let act_t = ui.ctx().animate_bool_with_time(id.with("act"), active, 0.16);
    let hov_t = ui.ctx().animate_bool_with_time(id.with("hov"), hovered, 0.12);

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let rounding = Rounding::same(10.0);

        let bg = if act_t > 0.01 {
            mix(alpha(Color32::WHITE, (hov_t * 10.0) as u8), alpha(ACCENT, 32), act_t)
        } else if hov_t > 0.01 {
            alpha(Color32::WHITE, (hov_t * 11.0) as u8)
        } else {
            Color32::TRANSPARENT
        };
        let border = if act_t > 0.01 {
            Stroke::new(1.0_f32, alpha(ACCENT, (78.0 * act_t) as u8))
        } else {
            Stroke::NONE
        };
        p.rect(rect, rounding, bg, border);

        // 左侧钴蓝高亮指示条（带微发光）
        if act_t > 0.02 {
            let bar_h = 18.0 * act_t;
            let bar = Rect::from_center_size(
                Pos2::new(rect.left() + 3.0, rect.center().y),
                vec2(3.0, bar_h),
            );
            let sh = Shadow {
                offset: Vec2::ZERO,
                blur: 10.0,
                spread: 0.0,
                color: alpha(ACCENT, (130.0 * act_t) as u8),
            };
            p.add(Shape::mesh(sh.tessellate(bar, Rounding::same(2.0))));
            p.rect_filled(bar, Rounding::same(2.0), ACCENT_HI);
        }

        // 图标
        let ic_col = mix(mix(TEXT_3, TEXT_2, hov_t), ACCENT_HI, act_t);
        icons::paint(
            p,
            Rect::from_center_size(Pos2::new(rect.left() + 21.0, rect.center().y), Vec2::splat(16.0)),
            icon,
            ic_col,
        );

        // 右侧胶囊徽章宽度预留
        let mut right_edge = rect.right() - 10.0;
        if let Some((txt, col)) = pill {
            let g = p.layout_no_wrap(txt.to_string(), bold(10.5), col);
            let pw = (g.size().x + 12.0).max(22.0);
            let ph = 19.0;
            let pr = Rect::from_min_size(
                Pos2::new(right_edge - pw, rect.center().y - ph * 0.5),
                vec2(pw, ph),
            );
            p.rect(
                pr,
                Rounding::same(ph * 0.5),
                alpha(col, 28),
                Stroke::new(1.0_f32, alpha(col, 68)),
            );
            p.galley(pr.center() - g.size() * 0.5, g, col);
            right_edge = pr.left() - 8.0;
        }

        // 标签文字
        let text_col = mix(mix(TEXT_2, TEXT, hov_t), TEXT, act_t);
        let fid = if active { bold(13.5) } else { font(13.5) };
        let tx = rect.left() + 38.0;
        let g = widgets::galley_truncated(p, label, fid, text_col, (right_edge - tx).max(20.0));
        p.galley(Pos2::new(tx, rect.center().y - g.size().y * 0.5), g, text_col);
    }

    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.clicked()
}

fn render_local_node_card(
    ui: &mut Ui,
    snap: &EngineUiSnapshot,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    let mut prep = Frame::none()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .rounding(Rounding::same(13.0))
        .inner_margin(Margin::same(13.0))
        .begin(ui);

    // 显式切回严格自上而下布局，绝不继承外层 bottom_up
    prep.content_ui
        .with_layout(Layout::top_down(Align::Min), |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 7.0;

            let (status_badge_txt, status_col, pulse, ip_display, copyable_ip) =
                match &snap.mesh_status {
                    MeshStatus::Stopped => (
                        "待机",
                        TEXT_3,
                        false,
                        "按需待机 · 自动拉起".to_string(),
                        None,
                    ),
                    MeshStatus::NeedsAdmin => (
                        "需提权",
                        AMBER,
                        false,
                        "需要管理员权限".to_string(),
                        None,
                    ),
                    MeshStatus::Starting(s) => ("启动中", ACCENT_HI, true, s.clone(), None),
                    MeshStatus::ExternalActive { virtual_ipv4 } => (
                        "外部组网",
                        CYAN,
                        false,
                        virtual_ipv4.clone(),
                        Some(virtual_ipv4.as_str()),
                    ),
                    MeshStatus::Running {
                        virtual_ipv4,
                        lazy_p2p,
                        ..
                    } => {
                        let mode = if *lazy_p2p { "按需" } else { "常驻" };
                        let txt = virtual_ipv4
                            .clone()
                            .unwrap_or_else(|| "分配虚拟 IP 中...".to_string());
                        (mode, GREEN, false, txt, virtual_ipv4.as_deref())
                    }
                    MeshStatus::Error(e) => ("异常", RED, false, format!("错误: {e}"), None),
                };

            // 头部行：本机节点 + 状态模式胶囊
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    widgets::badge(ui, widgets::Lead::Dot, status_badge_txt, status_col);
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        widgets::overline(ui, "本机节点");
                    });
                });
            });

            // 本机主机名 + 系统图标
            let host_name = match &snap.mesh_status {
                MeshStatus::Running { my_hostname, .. } if !my_hostname.is_empty() => {
                    my_hostname.clone()
                }
                _ => local_hostname(),
            };
            let current_os = format!("{:?}", my_remote_proto::PlatformOs::current());
            let (os_ic, os_col) = icons::os_icon(&current_os);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0;
                widgets::icon_at(ui, os_ic, 14.0, os_col);
                widgets::text(ui, &host_name, bold(13.5), TEXT);
            });

            // 内嵌虚拟 IP 条 + 一键复制
            Frame::none()
                .fill(INSET)
                .stroke(Stroke::new(1.0_f32, BORDER_SOFT))
                .rounding(Rounding::same(8.0))
                .inner_margin(Margin::symmetric(9.0, 5.0))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if let Some(ip) = copyable_ip {
                                widgets::copy_button(ui, "local_node_ip", ip, 22.0);
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 7.0;
                                let (dot_r, _) =
                                    ui.allocate_exact_size(vec2(10.0, 14.0), Sense::hover());
                                widgets::glow_dot(ui, dot_r.center(), 3.2, status_col, pulse);
                                let fid = if copyable_ip.is_some() {
                                    mono(12.5)
                                } else {
                                    font(11.5)
                                };
                                let col = if copyable_ip.is_some() {
                                    TEXT
                                } else {
                                    status_col
                                };
                                widgets::text(ui, &ip_display, fid, col);
                            });
                        });
                    });
                });

            // 被控端服务状态
            let (host_ic, host_txt, host_col) = match &snap.host_status {
                HostServiceStatus::Off => (Icon::Power, "被控端：已关闭".to_string(), TEXT_3),
                HostServiceStatus::WaitingForMesh => {
                    (Icon::Clock, "被控端：等待组网就绪".to_string(), AMBER)
                }
                HostServiceStatus::Listening {
                    require_password, ..
                } => (
                    if *require_password {
                        Icon::Lock
                    } else {
                        Icon::ShieldCheck
                    },
                    if *require_password {
                        "被控就绪 · 短密码校验".to_string()
                    } else {
                        "被控就绪 · 同网免密".to_string()
                    },
                    GREEN,
                ),
                HostServiceStatus::UnderControl { client_name, .. } => (
                    Icon::Monitor,
                    format!("正被 {client_name} 控制"),
                    ACCENT_HI,
                ),
                HostServiceStatus::SystemServiceManaged {
                    under_control_client: Some(client),
                    ..
                } => (
                    Icon::Monitor,
                    format!("服务托管 · 正被 {client} 控制"),
                    ACCENT_HI,
                ),
                HostServiceStatus::SystemServiceManaged { .. } => (
                    Icon::ShieldCheck,
                    "系统服务守护 · 支持锁屏/UAC".to_string(),
                    GREEN,
                ),
                HostServiceStatus::Error(e) => (Icon::Alert, format!("被控异常: {e}"), RED),
            };
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                widgets::icon_at(ui, host_ic, 13.0, host_col);
                widgets::text(ui, &host_txt, font(11.5), host_col);
            });

            widgets::divider(ui, 2.0);

            // 两个动画胶囊开关
            let mut allow_in = snap.config.allow_incoming;
            let r1 = widgets::toggle_row(ui, Icon::ShieldCheck, "允许被控", None, &mut allow_in)
                .on_hover_text(
                    "开启后保活轻量信令并在桌面端口接受同网免密/密码连接（空闲零打洞）",
                );
            if r1.changed() {
                engine.send(EngineCommand::ToggleAllowIncoming(allow_in));
            }

            let mut always_on = snap.config.always_on_mesh;
            let r2 = widgets::toggle_row(ui, Icon::Network, "手动常驻组网", None, &mut always_on)
                .on_hover_text(
                    "开启后在后台主动维持设备 P2P 隧道；关闭则仅在连接或被控时按需打洞",
                );
            if r2.changed() {
                engine.send(EngineCommand::ToggleAlwaysOnMesh(always_on));
            }

            ui.add_space(3.0);

            // 底部主动作按钮
            if snap.win_service_state.is_active() {
                if Btn::secondary("管理 Windows 系统服务")
                    .icon(Icon::ShieldCheck)
                    .tint(GREEN)
                    .full_width()
                    .height(32.0)
                    .size(12.0)
                    .show(ui)
                    .on_hover_text("已由 LocalSystem 系统服务守护，支持锁屏解锁、UAC 控制与开机无人值守")
                    .clicked()
                {
                    if !ui_state.draft.dirty {
                        ui_state.draft = SettingsDraft::from_config(&snap.config);
                    }
                    ui_state.tab = NavTab::Settings;
                }
            } else if matches!(snap.mesh_status, MeshStatus::NeedsAdmin)
                || (!snap.is_elevated && !snap.mesh_status.is_active())
            {
                if Btn::warning("管理员重启启用组网")
                    .icon(Icon::Shield)
                    .full_width()
                    .height(33.0)
                    .size(12.5)
                    .show(ui)
                    .clicked()
                {
                    ui_state.request_relaunch_admin = true;
                }
            } else if !snap.config.has_network_credentials() {
                if Btn::primary("配置私人网络")
                    .icon(Icon::Gear)
                    .full_width()
                    .height(32.0)
                    .size(12.5)
                    .show(ui)
                    .clicked()
                {
                    ui_state.draft = SettingsDraft::from_config(&snap.config);
                    ui_state.tab = NavTab::Settings;
                }
            } else if matches!(snap.mesh_status, MeshStatus::Stopped | MeshStatus::Error(_)) {
                if Btn::primary("立即拉起组网")
                    .icon(Icon::Bolt)
                    .full_width()
                    .height(32.0)
                    .size(12.5)
                    .show(ui)
                    .clicked()
                {
                    engine.send(EngineCommand::StartMeshNow);
                }
            } else if matches!(snap.mesh_status, MeshStatus::Running { .. }) {
                if Btn::secondary("断开本地组网")
                    .icon(Icon::Power)
                    .full_width()
                    .height(32.0)
                    .size(12.5)
                    .show(ui)
                    .clicked()
                {
                    engine.send(EngineCommand::StopMeshNow);
                }
            }
        });

    let outer = prep.end(ui).rect;

    // 卡片顶部微妙内高光线
    ui.painter().line_segment(
        [
            Pos2::new(outer.left() + 14.0, outer.top() + 1.0),
            Pos2::new(outer.right() - 14.0, outer.top() + 1.0),
        ],
        Stroke::new(1.0_f32, alpha(Color32::WHITE, 16)),
    );
}
