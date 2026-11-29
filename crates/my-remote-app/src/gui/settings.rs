//! 网络与安全设置页：结构化设置卡片、分段控件、显隐密码切换、未保存状态与底部操作栏

use super::icons::Icon;
use super::state::{NavTab, SettingsDraft, UiLocalState};
use super::theme::*;
use super::widgets::{self, Btn, FieldOpts, Lead};
use crate::config::{AppConfig, ScaleMode};
use crate::engine::{EngineCommand, EngineHandle, EngineUiSnapshot};
use crate::updater::{self, UpdateStatus};
use crate::win_service::WindowsServiceState;
use my_remote_proto::DESKTOP_PROTOCOL_VERSION;
use egui::{vec2, Align, Frame, Layout, Margin, Rounding, Stroke, Ui};

pub fn render_settings_tab(
    ui: &mut Ui,
    snap: &EngineUiSnapshot,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    let config_path_str = AppConfig::config_path().display().to_string();

    // ── 1. 页头 + 未保存状态胶囊（与窗口按钮同处一体化标题行） ──
    ui.horizontal(|ui| {
        ui.set_min_height(34.0);
        ui.spacing_mut().item_spacing.x = 12.0;
        widgets::text(ui, "网络与安全设置", bold(23.0), TEXT());
        if ui_state.draft.dirty {
            widgets::badge(ui, Lead::Dot, "有未保存更改", AMBER());
        } else {
            widgets::badge(ui, Lead::Icon(Icon::Check), "已同步", GREEN());
        }
    });

    ui.add_space(6.0);

    // 配置文件路径条 + 一键复制
    Frame::none()
        .fill(INSET())
        .stroke(Stroke::new(1.0_f32, BORDER_SOFT()))
        .rounding(Rounding::same(8.0))
        .inner_margin(Margin::symmetric(10.0, 4.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0;
                widgets::icon_at(ui, Icon::Info, 12.5, TEXT_3());
                widgets::text(ui, "配置文件", font(11.5), TEXT_3());
                widgets::text(ui, &config_path_str, mono(11.5), TEXT_2());
                widgets::copy_button(ui, "copy_cfg_path", &config_path_str, 20.0);
            });
        });

    ui.add_space(12.0);

    // ── 2. 滚动设置区（为底部固定操作栏预留 58px） ──
    let footer_reserve = 58.0;
    let scroll_h = (ui.available_height() - footer_reserve).max(160.0);

    egui::ScrollArea::vertical()
        .max_height(scroll_h)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let content_w = ui.available_width().min(820.0);
            ui.set_max_width(content_w);

            // 卡片 1：私人 P2P 虚拟局域网
            widgets::card().show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    widgets::section_header(
                        ui,
                        Icon::Network,
                        ACCENT(),
                        "私人 P2P 虚拟局域网",
                        "同一网络名称与密钥的设备会自动发现彼此并建立端到端加密隧道。",
                    );
                    ui.add_space(12.0);
                    widgets::divider(ui, 2.0);
                    ui.add_space(10.0);

                    form_row(ui, "网络名称", "network_name", |ui, fw| {
                        if widgets::text_field(
                            ui,
                            "cfg_net_name",
                            &mut ui_state.draft.network_name,
                            "例如 my_private_lan",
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

                    ui.add_space(10.0);

                    form_row(ui, "网络密钥", "network_secret", |ui, fw| {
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

                    ui.add_space(10.0);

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

                    ui.add_space(10.0);

                    form_row(ui, "引导节点", "每行一个 TCP/UDP 地址", |ui, fw| {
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
                });
            });

            ui.add_space(14.0);

            // 卡片 2：被控访问安全策略
            widgets::card().show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    widgets::section_header(
                        ui,
                        Icon::ShieldCheck,
                        GREEN(),
                        "被控访问安全策略",
                        "控制同私人网络内其他设备连接本机时的鉴权方式。",
                    );
                    ui.add_space(12.0);
                    widgets::divider(ui, 2.0);
                    ui.add_space(10.0);

                    form_row(ui, "连接鉴权", "按使用场景选择", |ui, fw| {
                        let seg_w = fw.min(390.0);
                        if widgets::segmented(
                            ui,
                            "seg_auth_policy",
                            &mut ui_state.draft.require_access_password,
                            &[
                                (false, Some(Icon::Bolt), "同网免密直连"),
                                (true, Some(Icon::Lock), "固定短密码"),
                            ],
                            seg_w,
                            36.0,
                        ) {
                            ui_state.draft.dirty = true;
                        }
                    });

                    ui.add_space(10.0);

                    // 策略说明条
                    let (note_col, note_txt) = if ui_state.draft.require_access_password {
                        (
                            AMBER(),
                            "已启用二次密码保护：同网络设备发起连接时需额外输入下方 6~8 位固定短密码，适合办公室或共享主机。",
                        )
                    } else {
                        (
                            ACCENT_HI(),
                            "推荐个人设备群使用：依托私人网络密钥端到端鉴权，同网设备一键免密直连，零配对码负担。",
                        )
                    };
                    Frame::none()
                        .fill(INSET())
                        .stroke(Stroke::new(1.0_f32, alpha(note_col, 60)))
                        .rounding(Rounding::same(9.0))
                        .inner_margin(Margin::symmetric(12.0, 8.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                widgets::icon_at(ui, Icon::Info, 14.0, note_col);
                                widgets::para(ui, note_txt, font(12.0), TEXT_2());
                            });
                        });

                    if ui_state.draft.require_access_password {
                        ui.add_space(12.0);
                        let empty_pw = ui_state.draft.access_password.trim().is_empty();
                        form_row(ui, "固定访问密码", "建议 6~8 位数字或字母", |ui, fw| {
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 5.0;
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
                                if empty_pw {
                                    widgets::text(
                                        ui,
                                        "提示：密码为空时将无法通过固定短密码校验",
                                        font(11.5),
                                        AMBER(),
                                    );
                                }
                            });
                        });
                    }
                });
            });

            ui.add_space(14.0);

            // 卡片 3：画面缩放与传输设置
            widgets::card().show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    widgets::section_header(
                        ui,
                        Icon::Monitor,
                        CYAN(),
                        "画面缩放与传输设置",
                        "2K/4K BGRA 4:4:4 无损文字渲染与底层 QUIC 传输监听参数。",
                    );
                    ui.add_space(12.0);
                    widgets::divider(ui, 2.0);
                    ui.add_space(10.0);

                    form_row(ui, "默认画面模式", "远控时可在悬浮窗自由缩放或按 F10 秒切", |ui, fw| {
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 6.0;
                            let seg_w = fw.min(430.0);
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
                                36.0,
                            ) {
                                ui_state.draft.dirty = true;
                            }
                            let desc = match ui_state.draft.default_scale_mode {
                                ScaleMode::Fit => {
                                    "等比完整显示远端桌面，自动适配不同分辨率与 DPI。"
                                }
                                ScaleMode::Stretch => {
                                    "拉伸铺满整个查看窗口，无黑边（适合比例接近的屏幕）。"
                                }
                                ScaleMode::OneToOne => {
                                    "逐像素 1:1 无损呈现，写代码极致锐利；超屏区域可用方向键或中键平移。"
                                }
                                ScaleMode::CustomPercent(pct) => {
                                    if pct >= 100 {
                                        "按自定义放大倍率显示，超屏区域可平移查看细节。"
                                    } else {
                                        "按自定义缩小倍率居中显示。"
                                    }
                                }
                            };
                            widgets::para(ui, desc, font(11.5), TEXT_3());
                        });
                    });

                    ui.add_space(10.0);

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
                        ui.add_space(10.0);
                        form_row(
                            ui,
                            "关闭按钮行为",
                            "隐藏到托盘时暂停 GPU 渲染并保持后台常驻",
                            |ui, fw| {
                                let seg_w = fw.min(380.0);
                                if widgets::segmented(
                                    ui,
                                    "seg_close_to_tray",
                                    &mut ui_state.draft.close_to_tray,
                                    &[
                                        (true, Some(Icon::EyeOff), "隐藏到系统托盘（推荐）"),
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
            });

            // 卡片 4：Windows LocalSystem 无人值守系统服务（锁屏解锁 / UAC 弹窗 / 开机直连）
            if snap.win_service_state != WindowsServiceState::Unsupported {
                ui.add_space(14.0);
                widgets::card().show(ui, |ui| {
                    ui.vertical(|ui| {
                        ui.set_width(ui.available_width());
                        let (badge_txt, badge_col) = match snap.win_service_state {
                            WindowsServiceState::Running => ("已运行 (SYSTEM)", GREEN()),
                            WindowsServiceState::Starting => ("启动中...", ACCENT_HI()),
                            WindowsServiceState::Stopping => ("停止中...", AMBER()),
                            WindowsServiceState::Stopped => ("已安装未运行", AMBER()),
                            WindowsServiceState::NotInstalled => ("便携模式（未安装服务）", TEXT_3()),
                            WindowsServiceState::Unsupported => ("不支持", TEXT_3()),
                        };

                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                widgets::badge(ui, Lead::Dot, badge_txt, badge_col);
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    widgets::section_header(
                                        ui,
                                        Icon::Shield,
                                        GREEN(),
                                        "Windows 锁屏控制与开机无人值守服务",
                                        "注册为 LocalSystem 后台服务后，支持 Win+L 锁屏输密码、UAC 管理员弹窗点击与开机未登录直连。",
                                    );
                                });
                            });
                        });

                        ui.add_space(12.0);
                        widgets::divider(ui, 2.0);
                        ui.add_space(10.0);

                        Frame::none()
                            .fill(INSET())
                            .stroke(Stroke::new(1.0_f32, BORDER_SOFT()))
                            .rounding(Rounding::same(9.0))
                            .inner_margin(Margin::symmetric(12.0, 9.0))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 4.0;
                                    widgets::para(
                                        ui,
                                        "• 正常使用桌面时自动走 60fps DXGI + 硬件 H.264 + 4:4:4 极速引擎；",
                                        font(12.0),
                                        TEXT_2(),
                                    );
                                    widgets::para(
                                        ui,
                                        "• 一旦锁屏 (Win+L) 或弹出 UAC，自动切入 Winlogon 安全桌面并切换 GDI 采集与键鼠穿透，解锁后秒回 60fps DXGI；",
                                        font(12.0),
                                        TEXT_2(),
                                    );
                                    widgets::para(
                                        ui,
                                        &format!(
                                            "• 服务配置同步路径：{}（保存上方设置会自动同步到服务）",
                                            AppConfig::service_config_path().display()
                                        ),
                                        font(11.5),
                                        TEXT_3(),
                                    );
                                });
                            });

                        ui.add_space(12.0);

                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;
                            if !snap.is_elevated {
                                if Btn::warning("先以管理员重启，再安装/管理服务")
                                    .icon(Icon::Shield)
                                    .height(34.0)
                                    .show(ui)
                                    .clicked()
                                {
                                    ui_state.request_relaunch_admin = true;
                                }
                            } else if snap.win_service_state.is_active() {
                                if Btn::secondary("更新服务路径并同步配置")
                                    .icon(Icon::Refresh)
                                    .tint(ACCENT_HI())
                                    .height(34.0)
                                    .show(ui)
                                    .on_hover_text("若将便携包移动到新目录，可一键更新系统服务指向当前 exe")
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
                                if Btn::primary("一键安装并启动系统服务")
                                    .icon(Icon::ShieldCheck)
                                    .height(34.0)
                                    .min_width(196.0)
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
                });
            }

            // 卡片 5：软件自动更新（GitHub Releases + Ed25519 验签 + 热替换与服务无缝重启）
            ui.add_space(14.0);
            widgets::card().show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    let has_pubkey = updater::embedded_signing_pubkey().is_some();
                    let (upd_badge_txt, upd_badge_col) = match &snap.update_status {
                        UpdateStatus::Checking => ("正在检查...".to_string(), ACCENT_HI()),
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
                            (format!("下载中 {pct:.0}%"), ACCENT_HI())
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
                                    "推送新 Tag 自动构建 Win / macOS / Linux 三端安装包，所有设备一键热更新并自动重启系统服务。",
                                );
                            });
                        });
                    });

                    ui.add_space(12.0);
                    widgets::divider(ui, 2.0);
                    ui.add_space(10.0);

                    if widgets::toggle_row(
                        ui,
                        Icon::Refresh,
                        "启动时自动检查新版本",
                        Some("每次打开客户端 3 秒后静默检查 GitHub Releases 最新版本（不阻塞组网与连接）"),
                        &mut ui_state.draft.auto_check_updates,
                    )
                    .changed()
                    {
                        ui_state.draft.dirty = true;
                    }

                    ui.add_space(10.0);

                    let baked_repo_hint = updater::BUILD_GITHUB_REPO
                        .filter(|s| !s.trim().is_empty())
                        .or(Some(updater::DEFAULT_GITHUB_REPO))
                        .map(|r| format!("留空默认：{r}"))
                        .unwrap_or_else(|| "例如 yourname/my_Remote（支持直接粘贴仓库网址）".to_string());
                    form_row(
                        ui,
                        "GitHub 更新仓库",
                        "格式 owner/repo；Actions 编译包会自动注入",
                        |ui, fw| {
                            if widgets::text_field(
                                ui,
                                "cfg_update_repo",
                                &mut ui_state.draft.update_repo,
                                &baked_repo_hint,
                                fw.min(390.0),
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
                        },
                    );

                    ui.add_space(10.0);

                    form_row(
                        ui,
                        "国内下载加速镜像",
                        "可选；优先走镜像，失败自动回退直连 GitHub",
                        |ui, fw| {
                            if widgets::text_field(
                                ui,
                                "cfg_update_mirror",
                                &mut ui_state.draft.update_mirror_prefix,
                                "留空直连 GitHub；可填如 https://gh-proxy.com/ 或自建反代",
                                fw.min(390.0),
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
                        },
                    );

                    ui.add_space(10.0);

                    let sec_note = if has_pubkey {
                        (
                            GREEN(),
                            format!(
                                "安全校验：已启用 SHA-256 + Ed25519 公钥强制验签（平台 {}），防篡改与降级。",
                                updater::current_platform_key()
                            ),
                        )
                    } else {
                        (
                            TEXT_2(),
                            format!(
                                "安全校验：当前为本地开发构建（SHA-256 校验，平台 {}）；通过 GitHub Actions 配置 MY_REMOTE_SIGNING_KEY 发布的正式包将自动启用 Ed25519 强制验签。",
                                updater::current_platform_key()
                            ),
                        )
                    };
                    Frame::none()
                        .fill(INSET())
                        .stroke(Stroke::new(1.0_f32, BORDER_SOFT()))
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
                            .tint(ACCENT_HI())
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
            });

            ui.add_space(16.0);
        });

    // ── 3. 底部固定保存操作栏 ──
    widgets::divider(ui, 4.0);
    ui.add_space(4.0);

    let bar_w = ui.available_width().min(820.0);
    ui.allocate_ui_with_layout(
        vec2(bar_w, 40.0),
        Layout::right_to_left(Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 10.0;

            if Btn::primary("保存并立即生效")
                .icon(Icon::Check)
                .height(36.0)
                .min_width(152.0)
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
                .icon(Icon::Refresh)
                .height(36.0)
                .min_width(88.0)
                .enabled(ui_state.draft.dirty)
                .show(ui)
                .clicked()
            {
                ui_state.draft = SettingsDraft::from_config(&snap.config);
            }

            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 7.0;
                if ui_state.draft.dirty {
                    widgets::icon_at(ui, Icon::Alert, 14.0, AMBER());
                    widgets::text(ui, "设置已修改，保存后将立即应用到本机网络与被控端", font(12.0), AMBER());
                } else {
                    widgets::icon_at(ui, Icon::Check, 14.0, TEXT_3());
                    widgets::text(ui, "当前设置无未保存改动", font(12.0), TEXT_3());
                }
            });
        },
    );
}

/// 统一左右分栏表单行（左侧 176px 标题 + 副标题，右侧控件区）
fn form_row(
    ui: &mut Ui,
    label: &str,
    sublabel: &str,
    add_field: impl FnOnce(&mut Ui, f32),
) {
    let total_w = ui.available_width();
    let label_w = if total_w >= 540.0 { 176.0 } else { 132.0 };
    let field_w = (total_w - label_w - 16.0).max(160.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 16.0;
        ui.allocate_ui_with_layout(
            vec2(label_w, 34.0),
            Layout::top_down(Align::Min),
            |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                widgets::text(ui, label, bold(13.0), TEXT());
                widgets::text(ui, sublabel, font(11.0), TEXT_3());
            },
        );
        ui.allocate_ui_with_layout(
            vec2(field_w, 34.0),
            Layout::top_down(Align::Min),
            |ui| {
                add_field(ui, field_w);
            },
        );
    });
}
