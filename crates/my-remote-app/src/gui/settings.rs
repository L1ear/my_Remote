//! 设置页：一体化 52px 顶栏 + 6 分类横向子标签（私人网络 / 访问安全 / 画面与传输 / 系统服务 / 更新 / 外观）
//! + 可视化深浅色主题预览卡与 5 色强调色选择器（与 ui_preview.html 设计稿 1:1 像素级对齐）。

use super::chrome;
use super::icons::{self, Icon};
use super::state::{NavTab, SettingsDraft, SettingsTab, ThemeMode, UiLocalState};
use super::theme::*;
use super::widgets::{self, Btn, FieldOpts, Lead};
use crate::config::{AppConfig, ScaleMode};
use crate::engine::{EngineCommand, EngineHandle, EngineUiSnapshot};
use crate::updater::{self, UpdateStatus};
use crate::win_service::{self, WindowsServiceState};
use egui::{
    pos2, vec2, Align, Color32, CursorIcon, Frame, Layout, Margin, Pos2, Rect, Rounding, Sense,
    Stroke, Ui, Vec2,
};
use my_remote_proto::DESKTOP_PROTOCOL_VERSION;

const MAX_SCARD_W: f32 = 820.0;

pub fn render_settings_tab(
    ui: &mut Ui,
    snap: &EngineUiSnapshot,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    ui.spacing_mut().item_spacing.y = 0.0;

    let has_service_tab = snap.win_service_state != WindowsServiceState::Unsupported;
    if !has_service_tab && ui_state.settings_tab == SettingsTab::Service {
        ui_state.settings_tab = SettingsTab::Network;
    }

    // ── 1. 一体化 52px 顶部标题行（与侧栏品牌区严格齐平） ──
    let bar_w = ui.available_width();
    ui.allocate_ui_with_layout(
        vec2(bar_w, chrome::TITLEBAR_H),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_height(chrome::TITLEBAR_H);
            ui.spacing_mut().item_spacing.x = 10.0;
            widgets::text(ui, "设置", bold(16.0), TEXT());
            if ui_state.draft.dirty {
                widgets::badge(ui, Lead::Dot, "有未保存更改", AMBER());
            } else {
                widgets::badge(ui, Lead::Icon(Icon::Check), "已同步", GREEN());
            }
        },
    );

    // ── 2. 6 分类横向子标签栏（.subnav） ──
    render_settings_subnav(ui, ui_state, has_service_tab);

    ui.add_space(14.0);

    // ── 3. 滚动内容区（外框宽度精确锁定 <= 820px，与底部 .footer 右边缘严丝合缝） ──
    let footer_reserve = 50.0;
    let scroll_h = (ui.available_height() - footer_reserve).max(180.0);

    egui::ScrollArea::vertical()
        .max_height(scroll_h)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 14.0;
            let outer_w = ui.available_width().min(MAX_SCARD_W);
            let inner_w = (outer_w - 36.0).max(220.0);

            match ui_state.settings_tab {
                SettingsTab::Network => render_network_card(ui, inner_w, snap, ui_state, engine),
                SettingsTab::Security => render_security_card(ui, inner_w, ui_state),
                SettingsTab::Display => render_display_card(ui, inner_w, ui_state),
                SettingsTab::Service => render_service_card(ui, inner_w, snap, ui_state, engine),
                SettingsTab::Updates => render_updates_card(ui, inner_w, snap, ui_state, engine),
                SettingsTab::Appearance => {
                    render_appearance_card(ui, inner_w, ui_state);
                    // 与 ui_preview.html 设置页一致：在外观下方同时提供快捷私人网络卡片（一屏直观完备）
                    render_network_quick_card(ui, inner_w, ui_state);
                }
            }

            ui.add_space(4.0);
        });

    // 贴底弹性间距，保证 .footer 始终锚定在底部且宽度与 .scard 完全一致（820px）
    let rem = (ui.available_height() - 47.0).max(0.0);
    if rem > 0.0 {
        ui.add_space(rem);
    }

    // ── 4. 底部固定操作栏（.footer） ──
    let footer_w = ui.available_width().min(MAX_SCARD_W);
    let (sep_r, _) = ui.allocate_exact_size(vec2(footer_w, 1.0), Sense::hover());
    ui.painter().line_segment(
        [sep_r.left_center(), sep_r.right_center()],
        Stroke::new(1.0_f32, BORDER()),
    );
    ui.add_space(12.0);

    ui.allocate_ui_with_layout(
        vec2(footer_w, 34.0),
        Layout::right_to_left(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;

            if Btn::primary("保存并生效")
                .icon(Icon::Check)
                .height(34.0)
                .show(ui)
                .clicked()
            {
                let updated = ui_state.draft.apply_into(&snap.config);
                ui_state.scale_mode = updated.default_scale_mode;
                ui_state.draft.dirty = false;
                engine.send(EngineCommand::SaveConfig(updated));
                ui_state.tab = NavTab::Devices;
            }

            if Btn::secondary("重置")
                .height(34.0)
                .enabled(ui_state.draft.dirty)
                .show(ui)
                .clicked()
            {
                ui_state.draft = SettingsDraft::from_config(&snap.config);
            }

            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if ui_state.draft.dirty {
                    widgets::icon_at(ui, Icon::Alert, 14.0, AMBER());
                    widgets::text(
                        ui,
                        "设置已修改，保存后立即应用到本机网络与被控端",
                        font(12.0),
                        AMBER(),
                    );
                } else if ui_state.settings_tab == SettingsTab::Appearance {
                    widgets::icon_at(ui, Icon::Check, 14.0, GREEN());
                    widgets::text(
                        ui,
                        "外观主题与强调色即时生效并自动保存",
                        font(12.0),
                        TEXT_3(),
                    );
                } else {
                    widgets::icon_at(ui, Icon::Check, 14.0, TEXT_3());
                    widgets::text(ui, "当前设置已同步生效", font(12.0), TEXT_3());
                }
            });
        },
    );
}

fn scard(ui: &mut Ui, inner_w: f32, add_contents: impl FnOnce(&mut Ui)) {
    let mut prep = widgets::card().begin(ui);
    prep.content_ui.set_width(inner_w);
    prep.content_ui.set_max_width(inner_w);
    prep.content_ui.vertical(|ui| {
        ui.set_width(inner_w);
        ui.spacing_mut().item_spacing.y = 0.0;
        add_contents(ui);
    });
    let outer = prep.end(ui).rect;
    ui.painter().line_segment(
        [
            Pos2::new(outer.left() + 14.0, outer.top() + 0.8),
            Pos2::new(outer.right() - 14.0, outer.top() + 0.8),
        ],
        Stroke::new(1.0_f32, sheen(15)),
    );
}

fn scard_header(ui: &mut Ui, icon: Icon, color: Color32, title: &str, subtitle: &str) {
    widgets::section_header(ui, icon, color, title, subtitle);
    ui.add_space(14.0);
    let w = ui.available_width();
    let (r, _) = ui.allocate_exact_size(vec2(w, 1.0), Sense::hover());
    ui.painter()
        .line_segment([r.left_center(), r.right_center()], Stroke::new(1.0_f32, BORDER()));
    ui.add_space(6.0);
}

fn render_settings_subnav(ui: &mut Ui, ui_state: &mut UiLocalState, has_service_tab: bool) {
    let mut tabs: Vec<(SettingsTab, &str)> = vec![
        (SettingsTab::Network, "私人网络"),
        (SettingsTab::Security, "访问安全"),
        (SettingsTab::Display, "画面与传输"),
    ];
    if has_service_tab {
        tabs.push((SettingsTab::Service, "系统服务"));
    }
    tabs.push((SettingsTab::Updates, "更新"));
    tabs.push((SettingsTab::Appearance, "外观"));

    let total_w = ui.available_width();
    let (bar_rect, _) = ui.allocate_exact_size(vec2(total_w, 35.0), Sense::hover());

    ui.painter().line_segment(
        [
            Pos2::new(bar_rect.left(), bar_rect.bottom() - 0.5),
            Pos2::new(bar_rect.right(), bar_rect.bottom() - 0.5),
        ],
        Stroke::new(1.0_f32, BORDER()),
    );

    let mut x = bar_rect.left();
    for (tab, label) in tabs {
        let active = ui_state.settings_tab == tab;
        let fid = if active { semibold(13.0) } else { font(13.0) };
        let g = ui
            .painter()
            .layout_no_wrap(label.to_string(), fid, Color32::PLACEHOLDER);
        let tw = g.size().x + 24.0;
        let tr = Rect::from_min_size(Pos2::new(x, bar_rect.top()), vec2(tw, bar_rect.height()));
        let resp = ui.interact(
            tr,
            ui.id().with(("settings_subnav", tab as u8)),
            Sense::click(),
        );
        let hovered = resp.hovered();
        if hovered {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if resp.clicked() {
            ui_state.settings_tab = tab;
        }

        let col = if active || hovered { TEXT() } else { TEXT_2() };
        ui.painter()
            .galley(tr.center() - g.size() * 0.5 - vec2(0.0, 1.0), g, col);

        if active {
            let ind = Rect::from_min_max(
                Pos2::new(tr.left() + 10.0, bar_rect.bottom() - 2.0),
                Pos2::new(tr.right() - 10.0, bar_rect.bottom()),
            );
            ui.painter()
                .rect_filled(ind, Rounding::same(2.0), ACCENT_HI());
        }
        x += tw + 4.0;
    }
}

// ───────────────────────────── 子页 1：私人网络 ─────────────────────────────

fn render_network_card(
    ui: &mut Ui,
    inner_w: f32,
    snap: &EngineUiSnapshot,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    let config_path_str = AppConfig::config_path().display().to_string();

    scard(ui, inner_w, |ui| {
        scard_header(
            ui,
            Icon::Network,
            ACCENT_TEXT(),
            "私人 P2P 虚拟局域网",
            "填写相同网络名称与密钥的设备会自动发现彼此，并建立端到端加密隧道。",
        );

        form_row(ui, "网络名称", "", |ui, fw| {
            if widgets::text_field(
                ui,
                "cfg_net_name",
                &mut ui_state.draft.network_name,
                "例如 mayn_private_lan",
                fw,
                FieldOpts {
                    icon: Some(Icon::Globe),
                    ..Default::default()
                },
            )
            .changed()
            {
                ui_state.draft.dirty = true;
            }
        });

        form_row(ui, "网络密钥", "", |ui, fw| {
            if widgets::text_field(
                ui,
                "cfg_net_secret",
                &mut ui_state.draft.network_secret,
                "自定义高强度共享密钥",
                fw,
                FieldOpts {
                    icon: Some(Icon::Key),
                    password: true,
                    reveal: Some(&mut ui_state.draft.show_secret),
                    ..Default::default()
                },
            )
            .changed()
            {
                ui_state.draft.dirty = true;
            }
        });

        form_row(ui, "本机虚拟 IP", "可选，留空自动 DHCP", |ui, fw| {
            if widgets::text_field(
                ui,
                "cfg_vip",
                &mut ui_state.draft.virtual_ipv4,
                "留空自动分配，或填 10.126.126.2/24",
                fw,
                FieldOpts {
                    mono: true,
                    ..Default::default()
                },
            )
            .changed()
            {
                ui_state.draft.dirty = true;
            }
        });

        form_row_multiline(ui, "引导节点", "每行一个 TCP/UDP 地址", 54.0, |ui, fw| {
            if widgets::text_field(
                ui,
                "cfg_peers",
                &mut ui_state.draft.bootstrap_peers_text,
                "tcp://dreamlife.indevs.in:11010",
                fw,
                FieldOpts {
                    mono: true,
                    rows: 2,
                    ..Default::default()
                },
            )
            .changed()
            {
                ui_state.draft.dirty = true;
            }
        });

        ui.add_space(8.0);
        Frame::none()
            .fill(INSET())
            .stroke(Stroke::new(1.0_f32, BORDER()))
            .rounding(Rounding::same(8.0))
            .inner_margin(Margin::symmetric(10.0, 6.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        widgets::copy_button(ui, "copy_cfg_path", &config_path_str, 20.0);
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            widgets::icon_at(ui, Icon::Info, 13.0, TEXT_3());
                            widgets::text(ui, "配置文件", font(11.5), TEXT_3());
                            widgets::text(ui, &config_path_str, mono(11.5), TEXT_2());
                        });
                    });
                });
            });

        if !snap.win_service_state.is_active() && snap.config.has_network_credentials() {
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if Btn::secondary("一键启用系统组网服务")
                        .icon(Icon::Bolt)
                        .tint(ACCENT_TEXT())
                        .height(30.0)
                        .size(12.0)
                        .show(ui)
                        .clicked()
                    {
                        engine.send(EngineCommand::InstallWindowsService);
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        widgets::text(
                            ui,
                            "系统守护服务尚未运行，安装后可自动托管虚拟网卡与后台组网。",
                            font(11.5),
                            TEXT_3(),
                        );
                    });
                });
            });
        }
    });
}

/// 外观页下方的精简私人网络快捷卡（与 ui_preview.html 设置页双卡片布局一致）
fn render_network_quick_card(ui: &mut Ui, inner_w: f32, ui_state: &mut UiLocalState) {
    scard(ui, inner_w, |ui| {
        scard_header(
            ui,
            Icon::Network,
            ACCENT_TEXT(),
            "私人 P2P 虚拟局域网",
            "填写相同网络名称与密钥的设备会自动发现彼此，并建立端到端加密隧道。",
        );

        form_row(ui, "网络名称", "", |ui, fw| {
            if widgets::text_field(
                ui,
                "cfg_net_name_quick",
                &mut ui_state.draft.network_name,
                "例如 mayn_private_lan",
                fw,
                FieldOpts {
                    icon: Some(Icon::Globe),
                    ..Default::default()
                },
            )
            .changed()
            {
                ui_state.draft.dirty = true;
            }
        });

        form_row(ui, "网络密钥", "", |ui, fw| {
            if widgets::text_field(
                ui,
                "cfg_net_secret_quick",
                &mut ui_state.draft.network_secret,
                "自定义高强度共享密钥",
                fw,
                FieldOpts {
                    icon: Some(Icon::Key),
                    password: true,
                    reveal: Some(&mut ui_state.draft.show_secret),
                    ..Default::default()
                },
            )
            .changed()
            {
                ui_state.draft.dirty = true;
            }
        });
    });
}

// ───────────────────────────── 子页 2：访问安全 ─────────────────────────────

fn render_security_card(ui: &mut Ui, inner_w: f32, ui_state: &mut UiLocalState) {
    scard(ui, inner_w, |ui| {
        scard_header(
            ui,
            Icon::ShieldCheck,
            GREEN(),
            "被控访问安全策略",
            "控制同私人网络内其他设备连接本机时的鉴权方式。",
        );

        form_row(ui, "连接鉴权", "按使用场景选择", |ui, fw| {
            let seg_w = fw.min(360.0);
            if widgets::segmented(
                ui,
                "seg_auth_policy",
                &mut ui_state.draft.require_access_password,
                &[
                    (false, Some(Icon::Bolt), "同网免密直连"),
                    (true, Some(Icon::Lock), "固定短密码"),
                ],
                seg_w,
                34.0,
            ) {
                ui_state.draft.dirty = true;
            }
        });

        ui.add_space(6.0);

        let (note_col, note_txt) = if ui_state.draft.require_access_password {
            (
                AMBER(),
                "已启用二次密码保护：同网络设备发起连接时需额外输入下方 6~8 位固定短密码，适合办公室或共享主机。",
            )
        } else {
            (
                ACCENT_TEXT(),
                "推荐个人设备群使用：依托私人网络密钥端到端鉴权，同网设备一键免密直连，零配对码负担。",
            )
        };
        Frame::none()
            .fill(INSET())
            .stroke(Stroke::new(1.0_f32, inset_border()))
            .rounding(Rounding::same(9.0))
            .inner_margin(Margin::symmetric(12.0, 9.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    widgets::icon_at(ui, Icon::Info, 14.0, note_col);
                    widgets::para(ui, note_txt, font(12.0), TEXT_2());
                });
            });

        if ui_state.draft.require_access_password {
            ui.add_space(6.0);
            let empty_pw = ui_state.draft.access_password.trim().is_empty();
            form_row(ui, "固定访问密码", "建议 6~8 位数字或字母", |ui, fw| {
                if widgets::text_field(
                    ui,
                    "cfg_access_pw",
                    &mut ui_state.draft.access_password,
                    "设置本机固定访问密码",
                    fw.min(300.0),
                    FieldOpts {
                        icon: Some(Icon::Lock),
                        password: true,
                        reveal: Some(&mut ui_state.draft.show_access_password),
                        invalid: empty_pw,
                        ..Default::default()
                    },
                )
                .changed()
                {
                    ui_state.draft.dirty = true;
                }
            });
            if empty_pw {
                ui.add_space(2.0);
                widgets::text(
                    ui,
                    "提示：密码为空时将无法通过固定短密码校验",
                    font(11.5),
                    AMBER(),
                );
            }
        }
    });
}

// ───────────────────────────── 子页 3：画面与传输 ─────────────────────────────

fn render_display_card(ui: &mut Ui, inner_w: f32, ui_state: &mut UiLocalState) {
    scard(ui, inner_w, |ui| {
        scard_header(
            ui,
            Icon::Monitor,
            CYAN(),
            "画面缩放与传输设置",
            "2K/4K BGRA 4:4:4 无损文字渲染与底层 QUIC 传输监听参数。",
        );

        form_row(
            ui,
            "默认画面模式",
            "远控时可按 F10 秒切",
            |ui, fw| {
                let seg_w = fw.min(420.0);
                if widgets::segmented(
                    ui,
                    "seg_scale_mode",
                    &mut ui_state.draft.default_scale_mode,
                    &[
                        (ScaleMode::Fit, Some(Icon::Fit), "自适应（推荐）"),
                        (ScaleMode::Stretch, Some(Icon::Fullscreen), "铺满窗口"),
                        (ScaleMode::OneToOne, Some(Icon::OneToOne), "1:1 原画"),
                    ],
                    seg_w,
                    34.0,
                ) {
                    ui_state.draft.dirty = true;
                }
            },
        );

        let port_ok = ui_state.draft.port_valid();
        form_row(ui, "QUIC 监听端口", "本机被控服务端口", |ui, _| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                if widgets::text_field(
                    ui,
                    "cfg_quic_port",
                    &mut ui_state.draft.desktop_port_text,
                    "21180",
                    120.0,
                    FieldOpts {
                        mono: true,
                        invalid: !port_ok,
                        ..Default::default()
                    },
                )
                .changed()
                {
                    ui_state.draft.dirty = true;
                }
                widgets::tag(ui, "默认 21180");
                if !port_ok {
                    widgets::text(ui, "请输入 1~65535 有效端口", font(11.5), RED());
                }
            });
        });

        #[cfg(windows)]
        {
            form_row(
                ui,
                "关闭按钮行为",
                "隐藏托盘时保持零渲染待机",
                |ui, fw| {
                    let seg_w = fw.min(380.0);
                    if widgets::segmented(
                        ui,
                        "seg_close_to_tray",
                        &mut ui_state.draft.close_to_tray,
                        &[
                            (true, Some(Icon::EyeOff), "隐藏到系统托盘"),
                            (false, Some(Icon::Power), "直接退出程序"),
                        ],
                        seg_w,
                        34.0,
                    ) {
                        ui_state.draft.dirty = true;
                    }
                },
            );
        }
    });
}

// ───────────────────────────── 子页 4：系统服务 ─────────────────────────────

fn render_service_card(
    ui: &mut Ui,
    inner_w: f32,
    snap: &EngineUiSnapshot,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    scard(ui, inner_w, |ui| {
        let (badge_txt, badge_col) = match snap.win_service_state {
            WindowsServiceState::Running => (win_service::platform_service_short_badge(), GREEN()),
            WindowsServiceState::Starting => ("启动中...", ACCENT_TEXT()),
            WindowsServiceState::Stopping => ("停止中...", AMBER()),
            WindowsServiceState::Stopped => ("已安装未运行", AMBER()),
            WindowsServiceState::NotInstalled => ("未安装服务", RED()),
            WindowsServiceState::Unsupported => ("不支持", TEXT_3()),
        };

        let (title, subtitle, bullet_1, bullet_2) = if cfg!(windows) {
            (
                "Windows 锁屏控制与开机无人值守服务",
                "由 LocalSystem 后台服务独占 Wintun 虚拟网卡与被控助手，支持 Win+L 锁屏输密码、UAC 管理员弹窗点击与开机未登录直连。",
                "• 正常使用桌面时自动走 60fps DXGI + 硬件 H.264 + 4:4:4 极速引擎，桌面 GUI 无需管理员权限启动；",
                "• 一旦锁屏 (Win+L) 或弹出 UAC，自动切入 Winlogon 安全桌面并切换 GDI 采集与键鼠穿透，解锁后秒回 60fps DXGI；",
            )
        } else if cfg!(target_os = "macos") {
            (
                "macOS LaunchDaemon 系统后台组网服务",
                "由 root LaunchDaemon 守护进程独占创建 utun 虚拟网卡与 EasyTier P2P 组网，桌面 App 保持普通用户身份运行。",
                "• 彻底避免以 root 启动图形界面，完整保留当前用户的屏幕录制、辅助功能 (TCC)、剪贴板与托盘权限；",
                "• 开机自动就绪并自动同步配置，双击打开应用即可免密码直接发起远控或接受同网连接；",
            )
        } else {
            (
                "Linux systemd 系统后台组网服务",
                "由 root systemd 守护服务独占创建 tun 虚拟网卡与 EasyTier P2P 组网，桌面端保持普通图形用户会话运行。",
                "• 桌面端无需 sudo 即可直接访问 X11 / Wayland 截屏与键鼠注入，并复用系统服务建好的 P2P 隧道；",
                "• 开机自启并自动热重载网络配置，更新程序时自动停止、替换并健康校验重启服务；",
            )
        };

        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                widgets::badge(ui, Lead::Dot, badge_txt, badge_col);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    widgets::section_header(ui, Icon::Shield, GREEN(), title, subtitle);
                });
            });
        });
        ui.add_space(14.0);
        let w = ui.available_width();
        let (r, _) = ui.allocate_exact_size(vec2(w, 1.0), Sense::hover());
        ui.painter()
            .line_segment([r.left_center(), r.right_center()], Stroke::new(1.0_f32, BORDER()));
        ui.add_space(12.0);

        Frame::none()
            .fill(INSET())
            .stroke(Stroke::new(1.0_f32, BORDER()))
            .rounding(Rounding::same(9.0))
            .inner_margin(Margin::symmetric(12.0, 10.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 5.0;
                    widgets::para(ui, bullet_1, font(12.0), TEXT_2());
                    widgets::para(ui, bullet_2, font(12.0), TEXT_2());
                    widgets::para(
                        ui,
                        &format!(
                            "• 机器级服务配置：{}（保存设置自动热同步）",
                            AppConfig::service_config_path().display()
                        ),
                        font(11.5),
                        TEXT_3(),
                    );
                    widgets::para(
                        ui,
                        &format!(
                            "• 守护服务日志：{}",
                            AppConfig::service_log_path().display()
                        ),
                        font(11.5),
                        TEXT_3(),
                    );
                });
            });

        ui.add_space(14.0);

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            if snap.win_service_state.is_active() {
                if Btn::secondary("重新同步配置并重启服务")
                    .icon(Icon::Refresh)
                    .height(34.0)
                    .show(ui)
                    .on_hover_text("重新对齐服务可执行文件路径、同步当前网络配置并重启守护进程")
                    .clicked()
                {
                    if ui_state.draft.dirty {
                        let updated = ui_state.draft.apply_into(&snap.config);
                        ui_state.draft.dirty = false;
                        engine.send(EngineCommand::SaveConfig(updated));
                    }
                    engine.send(EngineCommand::InstallWindowsService);
                }
                if Btn::danger("停止并卸载系统服务")
                    .icon(Icon::Power)
                    .height(34.0)
                    .show(ui)
                    .clicked()
                {
                    engine.send(EngineCommand::UninstallWindowsService);
                }
            } else {
                let primary_lbl = if snap.win_service_state.is_installed() {
                    "启动并修复系统服务"
                } else {
                    "一键安装并启动系统服务"
                };
                if Btn::primary(primary_lbl)
                    .icon(Icon::ShieldCheck)
                    .height(34.0)
                    .show(ui)
                    .clicked()
                {
                    if ui_state.draft.dirty {
                        let updated = ui_state.draft.apply_into(&snap.config);
                        ui_state.draft.dirty = false;
                        engine.send(EngineCommand::SaveConfig(updated));
                    }
                    engine.send(EngineCommand::InstallWindowsService);
                }
                if snap.win_service_state.is_installed() {
                    if Btn::danger("卸载残留服务")
                        .icon(Icon::Close)
                        .height(34.0)
                        .show(ui)
                        .clicked()
                    {
                        engine.send(EngineCommand::UninstallWindowsService);
                    }
                }
            }
        });
    });
}

// ───────────────────────────── 子页 5：更新 ─────────────────────────────

fn render_updates_card(
    ui: &mut Ui,
    inner_w: f32,
    snap: &EngineUiSnapshot,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    scard(ui, inner_w, |ui| {
        let has_pubkey = updater::embedded_signing_pubkey().is_some();
        let (upd_badge_txt, upd_badge_col) = match &snap.update_status {
            UpdateStatus::Checking => ("正在检查...".to_string(), ACCENT_TEXT()),
            UpdateStatus::UpToDate { checked_version } => {
                (format!("已是最新 v{checked_version}"), GREEN())
            }
            UpdateStatus::Available(u) => (format!("可升级 v{}", u.version), CYAN()),
            UpdateStatus::Downloading {
                downloaded, total, ..
            } => {
                let pct = if *total > 0 {
                    (*downloaded as f64 / *total as f64 * 100.0).clamp(0.0, 100.0)
                } else {
                    0.0
                };
                (format!("下载中 {pct:.0}%"), ACCENT_TEXT())
            }
            UpdateStatus::Installing { .. } => ("正在安装...".to_string(), GREEN()),
            UpdateStatus::Error(_) => ("检查/更新失败".to_string(), RED()),
            UpdateStatus::Idle => (
                format!(
                    "v{} · 协议 v{}",
                    updater::CURRENT_VERSION,
                    DESKTOP_PROTOCOL_VERSION
                ),
                TEXT_2(),
            ),
        };

        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                widgets::badge(ui, Lead::Dot, &upd_badge_txt, upd_badge_col);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    widgets::section_header(
                        ui,
                        Icon::Bolt,
                        CYAN(),
                        "软件自动更新（GitHub Releases）",
                        "推送新 Tag 自动构建三端安装包，一键热更新并自动重启系统服务。",
                    );
                });
            });
        });
        ui.add_space(14.0);
        let w = ui.available_width();
        let (r, _) = ui.allocate_exact_size(vec2(w, 1.0), Sense::hover());
        ui.painter()
            .line_segment([r.left_center(), r.right_center()], Stroke::new(1.0_f32, BORDER()));
        ui.add_space(10.0);

        if widgets::toggle_row(
            ui,
            Icon::Refresh,
            "启动时自动检查新版本",
            Some("每次打开客户端 3 秒后静默检查 GitHub Releases 最新版本"),
            &mut ui_state.draft.auto_check_updates,
        )
        .changed()
        {
            ui_state.draft.dirty = true;
        }

        ui.add_space(4.0);

        let baked_repo_hint = updater::BUILD_GITHUB_REPO
            .filter(|s| !s.trim().is_empty())
            .or(Some(updater::DEFAULT_GITHUB_REPO))
            .map(|r| format!("留空默认：{r}"))
            .unwrap_or_else(|| "例如 owner/my_Remote".to_string());
        form_row(ui, "GitHub 更新仓库", "格式 owner/repo", |ui, fw| {
            if widgets::text_field(
                ui,
                "cfg_update_repo",
                &mut ui_state.draft.update_repo,
                &baked_repo_hint,
                fw,
                FieldOpts {
                    icon: Some(Icon::Link),
                    mono: true,
                    ..Default::default()
                },
            )
            .changed()
            {
                ui_state.draft.dirty = true;
            }
        });

        form_row(ui, "国内下载镜像", "可选，失败回退直连", |ui, fw| {
            if widgets::text_field(
                ui,
                "cfg_update_mirror",
                &mut ui_state.draft.update_mirror_prefix,
                "留空直连 GitHub；可填如 https://gh-proxy.com/",
                fw,
                FieldOpts {
                    icon: Some(Icon::Globe),
                    mono: true,
                    ..Default::default()
                },
            )
            .changed()
            {
                ui_state.draft.dirty = true;
            }
        });

        ui.add_space(6.0);

        let sec_note = if has_pubkey {
            (
                GREEN(),
                format!(
                    "安全校验：已启用 SHA-256 + Ed25519 公钥强制验签（平台 {}）。",
                    updater::current_platform_key()
                ),
            )
        } else {
            (
                TEXT_2(),
                format!(
                    "安全校验：当前为本地构建（SHA-256 校验，平台 {}）；配置 MY_REMOTE_SIGNING_KEY 发布的正式包自动启用 Ed25519 强制验签。",
                    updater::current_platform_key()
                ),
            )
        };
        Frame::none()
            .fill(INSET())
            .stroke(Stroke::new(1.0_f32, BORDER()))
            .rounding(Rounding::same(9.0))
            .inner_margin(Margin::symmetric(12.0, 8.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    widgets::icon_at(ui, Icon::ShieldCheck, 14.0, sec_note.0);
                    widgets::para(ui, &sec_note.1, font(11.5), TEXT_2());
                });
            });

        if let UpdateStatus::Error(err_msg) = &snap.update_status {
            ui.add_space(8.0);
            widgets::para(ui, err_msg, font(11.5), RED());
        }

        ui.add_space(12.0);

        let is_busy = matches!(
            snap.update_status,
            UpdateStatus::Checking
                | UpdateStatus::Downloading { .. }
                | UpdateStatus::Installing { .. }
        );
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            if Btn::secondary("立即检查更新")
                .icon(Icon::Refresh)
                .height(34.0)
                .enabled(!is_busy)
                .show(ui)
                .clicked()
            {
                if ui_state.draft.dirty {
                    let updated = ui_state.draft.apply_into(&snap.config);
                    ui_state.draft.dirty = false;
                    engine.send(EngineCommand::SaveConfig(updated));
                }
                ui_state.dismissed_update_version = None;
                engine.send(EngineCommand::CheckForUpdates { manual: true });
            }
            if let UpdateStatus::Available(upd) = &snap.update_status {
                if Btn::primary(&format!("一键下载并升级到 v{}", upd.version))
                    .icon(Icon::Bolt)
                    .height(34.0)
                    .show(ui)
                    .clicked()
                {
                    engine.send(EngineCommand::InstallAvailableUpdate);
                }
            }
        });
    });
}

// ───────────────────────────── 子页 6：外观（1:1 匹配 ui_preview.html） ─────────────────────────────

fn render_appearance_card(ui: &mut Ui, inner_w: f32, ui_state: &mut UiLocalState) {
    scard(ui, inner_w, |ui| {
        scard_header(
            ui,
            Icon::Sun,
            ACCENT_TEXT(),
            "外观",
            "深色 / 浅色界面，或跟随操作系统自动切换。",
        );

        ui.add_space(4.0);

        // 行 1：3 张可视化迷你界面缩略预览卡（.themes / .tcard）
        form_row_tall(ui, "界面主题", "即时生效，无需重启", |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                let accent_c = ui_state.accent.swatch();
                for (mode, icon, label) in [
                    (ThemeMode::Dark, Icon::Moon, "深色"),
                    (ThemeMode::Light, Icon::Sun, "浅色"),
                    (ThemeMode::System, Icon::AutoTheme, "跟随系统"),
                ] {
                    let selected = ui_state.theme_mode == mode;
                    if paint_theme_preview_card(ui, mode, icon, label, accent_c, selected) {
                        ui_state.set_theme_mode(mode);
                    }
                }
            });
        });

        ui.add_space(6.0);

        // 行 2：5 枚 22px 强调色圆点选择器（与 ui_preview.html line 401 完全一致）
        form_row(ui, "强调色", "", |ui, _| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                for preset in AccentPreset::ALL {
                    let col = preset.swatch();
                    let selected = ui_state.accent == preset;
                    let (r, resp) = ui.allocate_exact_size(Vec2::splat(28.0), Sense::click());
                    let hovered = resp.hovered();
                    let p = ui.painter();
                    if selected {
                        // CSS: box-shadow: 0 0 0 2px var(--surface), 0 0 0 4px color
                        p.circle_filled(r.center(), 15.0, col);
                        p.circle_filled(r.center(), 13.0, SURFACE());
                    } else if hovered {
                        p.circle_stroke(r.center(), 13.0, Stroke::new(1.5_f32, BORDER_STRONG()));
                    }
                    p.circle_filled(r.center(), 11.0, col);
                    if hovered {
                        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                    }
                    if resp.on_hover_text(preset.label()).clicked() {
                        ui_state.set_accent(preset);
                    }
                }
            });
        });
    });
}

fn paint_theme_preview_card(
    ui: &mut Ui,
    mode: ThemeMode,
    icon: Icon,
    label: &str,
    accent_c: Color32,
    selected: bool,
) -> bool {
    let w = 150.0;
    let h = 106.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    let hovered = resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let p = ui.painter();

    // 先画外扩 3px 柔和光环，再画卡片底色，绝不污染内侧边框（box-shadow: 0 0 0 3px accent@20%）
    if selected {
        p.rect_filled(
            rect.expand(3.0),
            Rounding::same(14.0),
            alpha(ACCENT(), 50),
        );
    }

    let border_col = if selected {
        ACCENT()
    } else if hovered {
        BORDER_STRONG()
    } else {
        BORDER()
    };
    p.rect(
        rect,
        Rounding::same(11.0),
        INSET(),
        Stroke::new(1.5_f32, border_col),
    );

    // 上半部 72px 迷你界面预览画布（.tcard .pv）
    let pv = Rect::from_min_size(rect.min + vec2(6.0, 6.0), vec2(w - 12.0, 72.0));
    let pv_r = Rounding::same(7.0);
    match mode {
        ThemeMode::Dark => {
            paint_mini_window(
                p,
                pv,
                pv_r,
                Color32::from_rgb(9, 12, 18),
                Color32::from_rgb(14, 19, 29),
                Color32::from_rgb(19, 26, 38),
                Color32::from_rgb(31, 41, 59),
                Color32::from_rgb(236, 241, 248),
                accent_c,
            );
        }
        ThemeMode::Light => {
            paint_mini_window(
                p,
                pv,
                pv_r,
                Color32::from_rgb(245, 247, 250),
                Color32::from_rgb(236, 239, 244),
                Color32::WHITE,
                Color32::from_rgb(226, 231, 238),
                Color32::from_rgb(11, 18, 32),
                accent_c,
            );
        }
        ThemeMode::System => {
            // 严格对齐 ui_preview.html line 399: linear-gradient(90deg, #090C12 50%, #F5F7FA 50%)
            let mid = pv.center().x;
            let left_r = Rect::from_min_max(pv.min, Pos2::new(mid, pv.max.y));
            let right_r = Rect::from_min_max(Pos2::new(mid, pv.min.y), pv.max);
            p.rect_filled(
                left_r,
                Rounding {
                    nw: 7.0,
                    sw: 7.0,
                    ne: 0.0,
                    se: 0.0,
                },
                Color32::from_rgb(9, 12, 18),
            );
            p.rect_filled(
                right_r,
                Rounding {
                    nw: 0.0,
                    sw: 0.0,
                    ne: 7.0,
                    se: 7.0,
                },
                Color32::from_rgb(245, 247, 250),
            );
            p.rect_stroke(pv, pv_r, Stroke::new(1.0_f32, BORDER()));
        }
    }

    // 底部图标 + 标题（.tcard .cap）
    let cap_y = pv.bottom() + 14.0;
    let ic_col = if selected { TEXT() } else { TEXT_2() };
    icons::paint(
        p,
        Rect::from_center_size(pos2(rect.left() + 16.5, cap_y), Vec2::splat(13.0)),
        icon,
        ic_col,
    );
    let g = p.layout_no_wrap(label.to_string(), semibold(12.0), TEXT());
    p.galley(pos2(rect.left() + 29.0, cap_y - g.size().y * 0.5), g, TEXT());

    resp.clicked()
}

#[allow(clippy::too_many_arguments)]
fn paint_mini_window(
    p: &egui::Painter,
    pv: Rect,
    r: Rounding,
    canvas: Color32,
    sidebar: Color32,
    surface: Color32,
    border: Color32,
    text: Color32,
    accent: Color32,
) {
    p.rect_filled(pv, r, canvas);
    let sb_w = pv.width() * 0.34;
    let sb = Rect::from_min_size(pv.min, vec2(sb_w, pv.height()));
    p.rect_filled(
        sb,
        Rounding {
            nw: r.nw,
            sw: r.sw,
            ne: 0.0,
            se: 0.0,
        },
        sidebar,
    );
    p.line_segment([sb.right_top(), sb.right_bottom()], Stroke::new(1.0_f32, border));

    let mx = sb.right() + 8.0;
    let mw = pv.right() - mx - 8.0;
    p.rect_filled(
        Rect::from_min_size(Pos2::new(mx, pv.top() + 10.0), vec2(mw * 0.6, 8.0)),
        Rounding::same(3.0),
        alpha(text, 204),
    );
    let mc = Rect::from_min_size(Pos2::new(mx, pv.top() + 26.0), vec2(mw, 22.0));
    p.rect(mc, Rounding::same(5.0), surface, Stroke::new(1.0_f32, border));
    p.rect_filled(
        Rect::from_min_size(Pos2::new(mx, pv.top() + 54.0), vec2(mw * 0.40, 6.0)),
        Rounding::same(3.0),
        accent,
    );
    p.rect_stroke(pv, r, Stroke::new(1.0_f32, border));
}

/// 统一左右分栏表单行（严格对齐 `.frow`：左侧 176px 垂直居中标题 + 可选副标题，右侧控件区）
fn form_row(ui: &mut Ui, label: &str, sublabel: &str, add_field: impl FnOnce(&mut Ui, f32)) {
    ui.add_space(10.0);
    let total_w = ui.available_width();
    let label_w = if total_w >= 520.0 { 176.0 } else { 132.0 };
    let field_w = (total_w - label_w - 16.0).max(160.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 16.0;
        let (lbl_rect, _) = ui.allocate_exact_size(vec2(label_w, 34.0), Sense::hover());
        {
            let p = ui.painter();
            let gl = p.layout_no_wrap(label.to_string(), semibold(13.0), TEXT());
            if sublabel.is_empty() {
                p.galley(
                    pos2(lbl_rect.left(), lbl_rect.center().y - gl.size().y * 0.5),
                    gl,
                    TEXT(),
                );
            } else {
                let gs = p.layout_no_wrap(sublabel.to_string(), font(11.0), TEXT_3());
                let th = gl.size().y + gs.size().y + 1.0;
                let y0 = lbl_rect.center().y - th * 0.5;
                p.galley(pos2(lbl_rect.left(), y0), gl.clone(), TEXT());
                p.galley(pos2(lbl_rect.left(), y0 + gl.size().y + 1.0), gs, TEXT_3());
            }
        }
        ui.allocate_ui_with_layout(vec2(field_w, 34.0), Layout::left_to_right(Align::Center), |ui| {
            add_field(ui, field_w);
        });
    });
    ui.add_space(4.0);
}

fn form_row_multiline(
    ui: &mut Ui,
    label: &str,
    sublabel: &str,
    row_h: f32,
    add_field: impl FnOnce(&mut Ui, f32),
) {
    ui.add_space(10.0);
    let total_w = ui.available_width();
    let label_w = if total_w >= 520.0 { 176.0 } else { 132.0 };
    let field_w = (total_w - label_w - 16.0).max(160.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 16.0;
        let (lbl_rect, _) = ui.allocate_exact_size(vec2(label_w, row_h), Sense::hover());
        {
            let p = ui.painter();
            let gl = p.layout_no_wrap(label.to_string(), semibold(13.0), TEXT());
            let gs = p.layout_no_wrap(sublabel.to_string(), font(11.0), TEXT_3());
            let th = gl.size().y + gs.size().y + 1.0;
            let y0 = lbl_rect.center().y - th * 0.5;
            p.galley(pos2(lbl_rect.left(), y0), gl.clone(), TEXT());
            p.galley(pos2(lbl_rect.left(), y0 + gl.size().y + 1.0), gs, TEXT_3());
        }
        ui.allocate_ui_with_layout(vec2(field_w, row_h), Layout::top_down(Align::Min), |ui| {
            add_field(ui, field_w);
        });
    });
    ui.add_space(4.0);
}

fn form_row_tall(ui: &mut Ui, label: &str, sublabel: &str, add_field: impl FnOnce(&mut Ui)) {
    ui.add_space(6.0);
    let total_w = ui.available_width();
    let label_w = if total_w >= 520.0 { 176.0 } else { 132.0 };
    let field_w = (total_w - label_w - 16.0).max(160.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 16.0;
        let (lbl_rect, _) = ui.allocate_exact_size(vec2(label_w, 106.0), Sense::hover());
        {
            let p = ui.painter();
            let gl = p.layout_no_wrap(label.to_string(), semibold(13.0), TEXT());
            let gs = p.layout_no_wrap(sublabel.to_string(), font(11.0), TEXT_3());
            let th = gl.size().y + gs.size().y + 2.0;
            let y0 = lbl_rect.center().y - th * 0.5;
            p.galley(pos2(lbl_rect.left(), y0), gl.clone(), TEXT());
            p.galley(pos2(lbl_rect.left(), y0 + gl.size().y + 2.0), gs, TEXT_3());
        }
        ui.allocate_ui_with_layout(vec2(field_w, 106.0), Layout::left_to_right(Align::Center), |ui| {
            add_field(ui);
        });
    });
    ui.add_space(4.0);
}
