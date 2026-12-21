//! 「分辨率与缩放」浮层面板（目标码率/帧率、主副屏分辨率、DPI、远端虚拟显示器与本地缩放）。

use super::popover_shell::{show_popover, PopoverAlign};
use super::{compact_pill_btn, fixed_pill_btn};
use crate::config::ScaleMode;
use crate::engine::{ConnectedSessionInfo, EngineCommand, EngineHandle};
use crate::gui::icons::{self, Icon};
use crate::gui::presenter::{
    build_selectable_display_modes, can_auto_switch_via_vdd, classify_notice_severity,
    should_route_match_local_via_vdd,
};
use crate::gui::state::{HudPopover, UiLocalState};
use crate::gui::theme::*;
use crate::gui::widgets::{self, Lead};
use egui::{
    pos2, vec2, Align, CursorIcon, Frame, Id, Layout, Margin, Rect, Response, Rounding, Sense,
    Stroke, Ui, Vec2,
};
use my_remote_proto::{NoticeSeverity, StreamQuality, VirtualDisplayAction, VirtualDisplayMode};

#[allow(clippy::too_many_arguments)]
pub(super) fn render_display_popover(
    ctx: &egui::Context,
    popover_id: Id,
    screen: Rect,
    hud_rect: Rect,
    info: &ConnectedSessionInfo,
    local_monitor_px: Option<(u32, u32)>,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    show_popover(
        ctx,
        popover_id,
        screen,
        hud_rect,
        384.0,
        420.0,
        PopoverAlign::Center,
        10.0,
        |ui, _inner_w| {
            let show_remote_settings = ui_state.remote_monitor_id.is_none() && !info.assisted;
            let display_state = info.display_state.as_ref().filter(|_| show_remote_settings);
            let cur_res_badge = if let Some(ds) = display_state {
                format!(
                    "{}×{} · {}Hz",
                    ds.current_width, ds.current_height, ds.current_refresh_hz
                )
            } else {
                format!("{}×{}", info.desktop_size.0, info.desktop_size.1)
            };

            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if widgets::icon_button(ui, Icon::Close, 22.0, TEXT_3(), false).clicked() {
                        ui_state.hud.set_popover(HudPopover::Display, false);
                    }
                    widgets::badge(ui, Lead::Dot, &cur_res_badge, CYAN());
                    if show_remote_settings
                        && info
                            .virtual_display_state
                            .as_ref()
                            .is_some_and(|v| v.primary_is_hdr)
                    {
                        let r_hdr = widgets::badge(ui, Lead::None, "HDR→SDR", GREEN());
                        widgets::tip(
                            r_hdr,
                            "检测到远端开启 HDR，已自动启用 FP16 → SDR 色调映射防止画面过亮",
                            None,
                        );
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        widgets::icon_at(ui, Icon::Monitor, 14.0, ACCENT_TEXT());
                        widgets::text(ui, "分辨率与缩放", bold(13.0), TEXT());
                    });
                });
            });

            widgets::divider(ui, 1.0);

            if let Some(qualities) = &info.stream_qualities {
                let display_id = ui_state.remote_monitor_id.unwrap_or(1);
                let current = qualities.get(&display_id).copied().unwrap_or_default();
                ui.horizontal_wrapped(|ui| {
                    widgets::text(ui, "H.264 目标码率", bold(12.0), TEXT());
                    for bitrate_mbps in StreamQuality::BITRATES_MBPS {
                        if compact_pill_btn(
                            ui,
                            &format!("{bitrate_mbps} Mbps"),
                            current.bitrate_mbps == bitrate_mbps,
                            ACCENT_TEXT(),
                        )
                        .clicked()
                        {
                            engine.send(EngineCommand::SetStreamQuality {
                                session_id: info.session_id,
                                display_id,
                                bitrate_mbps: Some(bitrate_mbps),
                                max_fps: None,
                            });
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    widgets::text(ui, "帧率上限", bold(12.0), TEXT());
                    for max_fps in StreamQuality::FRAME_RATES {
                        if compact_pill_btn(
                            ui,
                            &format!("{max_fps} FPS"),
                            current.max_fps == max_fps,
                            ACCENT_TEXT(),
                        )
                        .clicked()
                        {
                            engine.send(EngineCommand::SetStreamQuality {
                                session_id: info.session_id,
                                display_id,
                                bitrate_mbps: None,
                                max_fps: Some(max_fps),
                            });
                        }
                    }
                });
                if show_remote_settings
                    || (!info.assisted
                        && ui_state.remote_monitor_id.is_some()
                        && info.supports_secondary_resolution)
                {
                    widgets::divider(ui, 1.0);
                }
            }

            if let Some(sec_id) = ui_state.remote_monitor_id {
                if !info.assisted && info.supports_secondary_resolution {
                    let (cur_w, cur_h) = info.desktop_size;
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if let Some((mw, mh)) = local_monitor_px {
                                let label = format!("适配本机 {mw}×{mh}");
                                let already = cur_w == mw && cur_h == mh;
                                if compact_pill_btn(ui, &label, already, ACCENT_TEXT()).clicked()
                                    && !already
                                {
                                    engine.send(EngineCommand::SetSecondaryDisplayResolution {
                                        session_id: info.session_id,
                                        display_id: sec_id,
                                        width: mw,
                                        height: mh,
                                    });
                                }
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                widgets::text(
                                    ui,
                                    &format!("屏幕 {sec_id} 分辨率"),
                                    semibold(12.0),
                                    TEXT_2(),
                                );
                            });
                        });
                    });

                    const SEC_PRESETS: &[(u32, u32, &str)] = &[
                        (3840, 2160, "3840×2160"),
                        (2560, 1600, "2560×1600"),
                        (2560, 1440, "2560×1440"),
                        (1920, 1200, "1920×1200"),
                        (1920, 1080, "1920×1080"),
                        (1600, 900, "1600×900"),
                    ];
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
                        for &(pw, ph, lbl) in SEC_PRESETS {
                            let active = cur_w == pw && cur_h == ph;
                            if compact_pill_btn(ui, lbl, active, CYAN()).clicked() && !active {
                                engine.send(EngineCommand::SetSecondaryDisplayResolution {
                                    session_id: info.session_id,
                                    display_id: sec_id,
                                    width: pw,
                                    height: ph,
                                });
                            }
                        }
                    });
                }
            }

            if let Some(ds) = display_state {
                render_primary_display_section(ui, info, ds, local_monitor_px, ui_state, engine);
            } else if show_remote_settings {
                Frame::none()
                    .fill(INSET())
                    .stroke(Stroke::new(1.0_f32, BORDER()))
                    .rounding(Rounding::same(8.0))
                    .inner_margin(Margin::symmetric(10.0, 8.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        widgets::para(
                            ui,
                            "正在同步远端显示器分辨率与缩放列表...",
                            font(11.5),
                            TEXT_3(),
                        );
                    });
            }

            if !info.assisted {
                if let Some(vdd) = info.virtual_display_state.as_ref().filter(|v| v.supported) {
                    render_virtual_display_section(
                        ui,
                        info,
                        vdd,
                        local_monitor_px,
                        ui_state,
                        engine,
                    );
                }
            }

            widgets::divider(ui, 1.0);
            render_local_scale_section(ui, ui_state);
        },
    );
}

fn render_primary_display_section(
    ui: &mut Ui,
    info: &ConnectedSessionInfo,
    ds: &my_remote_proto::RemoteDisplayState,
    local_monitor_px: Option<(u32, u32)>,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    let is_modified = ds.current_width != ds.original_width
        || ds.current_height != ds.original_height
        || ds.current_scale_percent != ds.original_scale_percent;

    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            if is_modified && compact_pill_btn(ui, "恢复原设置", false, AMBER()).clicked() {
                engine.send(EngineCommand::RestoreRemoteDisplay(info.session_id));
            }
            if let Some((mw, mh)) = local_monitor_px {
                let label = format!("适配本机 {mw}×{mh}");
                let already = ds.current_width == mw && ds.current_height == mh;
                let route_via_vdd = should_route_match_local_via_vdd(info, ds, (mw, mh));
                let btn = compact_pill_btn(ui, &label, already, ACCENT_TEXT());
                if btn.clicked() {
                    if route_via_vdd {
                        ui_state.push_session_toast(
                            format!("当前显示器不支持 {mw}×{mh}，正在自动切换至虚拟屏..."),
                            NoticeSeverity::Info,
                        );
                        engine.send(EngineCommand::VirtualDisplayCommand {
                            session_id: info.session_id,
                            action: VirtualDisplayAction::EnableExclusive {
                                width: Some(mw),
                                height: Some(mh),
                            },
                        });
                    } else {
                        engine.send(EngineCommand::SetRemoteDisplayConfig {
                            session_id: info.session_id,
                            width: Some(mw),
                            height: Some(mh),
                            scale_percent: None,
                            restore_on_disconnect: None,
                            drag_wireframe: None,
                        });
                    }
                }
                let tip_text = if route_via_vdd {
                    format!(
                        "远端当前显示器不支持 {mw}×{mh}，点击将自动启用「仅用虚拟屏」精确适配（断开自动恢复原显示器）"
                    )
                } else {
                    format!("将远端主屏切换为本机分辨率 {mw}×{mh}")
                };
                widgets::tip(btn, &tip_text, None);
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                widgets::text(ui, "远端分辨率", semibold(12.0), TEXT_2());
            });
        });
    });

    let has_vdd_panel = info
        .virtual_display_state
        .as_ref()
        .is_some_and(|v| v.supported);
    let vdd_can_auto_switch = can_auto_switch_via_vdd(info);
    let selectable_modes =
        build_selectable_display_modes(ds, local_monitor_px, vdd_can_auto_switch);
    let inner_w = ui.available_width();
    let col_w = ((inner_w - 14.0) * 0.5).max(120.0);
    egui::ScrollArea::vertical()
        .id_source("hud_res_modes_scroll")
        .max_height(if has_vdd_panel { 104.0 } else { 132.0 })
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 5.0;
            for pair in selectable_modes.chunks(2) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    for m in pair {
                        let active = m.width == ds.current_width && m.height == ds.current_height;
                        let label = format!("{}×{}", m.width, m.height);
                        let sub = if m.via_virtual_display && !active {
                            "虚拟屏".to_string()
                        } else {
                            format!("{}Hz", m.refresh_hz)
                        };
                        let tile_resp = res_mode_tile(
                            ui,
                            col_w,
                            &label,
                            &sub,
                            active,
                            m.via_virtual_display && !active,
                        );
                        if tile_resp.clicked() && !active {
                            if m.via_virtual_display {
                                ui_state.push_session_toast(
                                    format!(
                                        "当前显示器不支持 {}×{}，正在自动切换至虚拟屏...",
                                        m.width, m.height
                                    ),
                                    NoticeSeverity::Info,
                                );
                            }
                            engine.send(EngineCommand::SetRemoteDisplayConfig {
                                session_id: info.session_id,
                                width: Some(m.width),
                                height: Some(m.height),
                                scale_percent: None,
                                restore_on_disconnect: None,
                                drag_wireframe: None,
                            });
                        }
                        if m.via_virtual_display && !active {
                            let tip = format!(
                                "当前显示器不支持 {}×{}，点击将自动切换至虚拟屏并适配（断开自动恢复原显示器）",
                                m.width, m.height
                            );
                            widgets::tip(tile_resp, &tip, None);
                        }
                    }
                });
            }
        });

    if !ds.available_scales.is_empty() {
        ui.horizontal(|ui| {
            widgets::text(ui, "远端系统 DPI 缩放", semibold(12.0), TEXT_2());
            widgets::text(
                ui,
                &format!("当前 {}%", ds.current_scale_percent),
                mono(11.0),
                CYAN(),
            );
        });
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
            for &sc in &ds.available_scales {
                let active = sc == ds.current_scale_percent;
                let txt = format!("{sc}%");
                if compact_pill_btn(ui, &txt, active, CYAN()).clicked() && !active {
                    engine.send(EngineCommand::SetRemoteDisplayConfig {
                        session_id: info.session_id,
                        width: None,
                        height: None,
                        scale_percent: Some(sc),
                        restore_on_disconnect: None,
                        drag_wireframe: None,
                    });
                }
            }
        });
    }

    let mut restore_flag = ds.restore_on_disconnect;
    let orig_sub = format!(
        "原设置：{}×{} · {}%",
        ds.original_width, ds.original_height, ds.original_scale_percent
    );
    if widgets::toggle_row(
        ui,
        Icon::Refresh,
        "断开连接时自动恢复原显示设置",
        Some(&orig_sub),
        &mut restore_flag,
    )
    .changed()
    {
        engine.send(EngineCommand::SetRemoteDisplayConfig {
            session_id: info.session_id,
            width: None,
            height: None,
            scale_percent: None,
            restore_on_disconnect: Some(restore_flag),
            drag_wireframe: None,
        });
    }

    if ds.supports_drag_wireframe {
        let mut wireframe_flag = ds.drag_wireframe;
        if widgets::toggle_row(
            ui,
            Icon::Bolt,
            "拖窗/缩放仅显示线框（流畅模式）",
            Some("拖动窗口极速丝滑，断开自动恢复"),
            &mut wireframe_flag,
        )
        .changed()
        {
            engine.send(EngineCommand::SetRemoteDisplayConfig {
                session_id: info.session_id,
                width: None,
                height: None,
                scale_percent: None,
                restore_on_disconnect: None,
                drag_wireframe: Some(wireframe_flag),
            });
        }
    }

    if let Some(notice) = &ds.last_notice {
        Frame::none()
            .fill(INSET())
            .stroke(Stroke::new(1.0_f32, alpha(AMBER(), 75)))
            .rounding(Rounding::same(8.0))
            .inner_margin(Margin::symmetric(9.0, 6.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                widgets::para(ui, notice, font(11.0), AMBER());
            });
    }
}

fn render_virtual_display_section(
    ui: &mut Ui,
    info: &ConnectedSessionInfo,
    vdd: &my_remote_proto::RemoteVirtualDisplayState,
    local_monitor_px: Option<(u32, u32)>,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    widgets::divider(ui, 1.0);
    let (vdd_badge, vdd_col) = if vdd.driver_installing {
        ("安装驱动中".to_string(), AMBER())
    } else if !vdd.driver_ready {
        ("未安装驱动".to_string(), AMBER())
    } else {
        match vdd.mode {
            VirtualDisplayMode::Exclusive => {
                let ext = vdd.virtual_count.saturating_sub(1);
                if ext > 0 {
                    (format!("独占虚拟屏 +{ext}副屏"), GREEN())
                } else {
                    ("独占虚拟屏".to_string(), GREEN())
                }
            }
            VirtualDisplayMode::Extended => {
                (format!("已扩展 {} 块副屏", vdd.virtual_count), CYAN())
            }
            VirtualDisplayMode::AutoFallback => ("无头虚拟屏兜底".to_string(), CYAN()),
            VirtualDisplayMode::Off => (
                vdd.driver_version
                    .clone()
                    .unwrap_or_else(|| "已就绪".to_string()),
                TEXT_3(),
            ),
        }
    };

    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            widgets::badge(ui, Lead::Dot, &vdd_badge, vdd_col);
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                widgets::text(ui, "远端虚拟显示器", semibold(12.0), TEXT_2());
            });
        });
    });

    if !vdd.driver_ready {
        widgets::para(
            ui,
            "安装 WHQL 虚拟屏驱动后，可一键切入干净 SDR 独占虚拟主屏（屏蔽物理屏/旧屏）或动态新增虚拟扩展副屏。",
            font(11.0),
            TEXT_3(),
        );
        if vdd.can_install_driver {
            ui.add_enabled_ui(!vdd.driver_installing, |ui| {
                let label = if vdd.driver_installing {
                    "正在远端下载并安装驱动..."
                } else {
                    "在远端一键安装虚拟屏驱动"
                };
                if compact_pill_btn(ui, label, !vdd.driver_installing, ACCENT_TEXT()).clicked() {
                    engine.send(EngineCommand::VirtualDisplayCommand {
                        session_id: info.session_id,
                        action: VirtualDisplayAction::InstallDriver,
                    });
                }
            });
        }
    } else {
        let is_exclusive = vdd.mode == VirtualDisplayMode::Exclusive;
        let can_add_ext = vdd.virtual_count < vdd.max_virtual_displays;
        let has_removable_ext = (vdd.mode == VirtualDisplayMode::Extended && vdd.virtual_count > 0)
            || (is_exclusive && vdd.virtual_count > 1);
        let has_session_vdd = matches!(
            vdd.mode,
            VirtualDisplayMode::Exclusive | VirtualDisplayMode::Extended
        );

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            let r_excl = compact_pill_btn(
                ui,
                if is_exclusive {
                    "仅用虚拟屏 · 已开启"
                } else {
                    "仅用虚拟屏"
                },
                is_exclusive,
                GREEN(),
            );
            if r_excl.clicked() {
                if is_exclusive {
                    engine.send(EngineCommand::VirtualDisplayCommand {
                        session_id: info.session_id,
                        action: VirtualDisplayAction::DisableAll,
                    });
                } else {
                    engine.send(EngineCommand::VirtualDisplayCommand {
                        session_id: info.session_id,
                        action: VirtualDisplayAction::EnableExclusive {
                            width: local_monitor_px.map(|(w, _)| w),
                            height: local_monitor_px.map(|(_, h)| h),
                        },
                    });
                }
            }
            widgets::tip(
                r_excl,
                "独占干净 SDR 虚拟主屏并临时屏蔽原物理屏/旧屏，自动适配本机分辨率，断开自动恢复",
                None,
            );

            ui.add_enabled_ui(can_add_ext, |ui| {
                let r_add = compact_pill_btn(ui, "+ 虚拟副屏", false, CYAN());
                if r_add.clicked() {
                    engine.send(EngineCommand::VirtualDisplayCommand {
                        session_id: info.session_id,
                        action: VirtualDisplayAction::AddExtendedDisplayWithSize {
                            width: local_monitor_px.map(|(w, _)| w),
                            height: local_monitor_px.map(|(_, h)| h),
                        },
                    });
                }
                widgets::tip(
                    r_add,
                    "保留主屏不变，动态新增一块虚拟扩展副屏并自动适配本机分辨率（顶部多屏标签可切换或右键独立开窗）",
                    None,
                );
            });

            if has_removable_ext && compact_pill_btn(ui, "移除副屏", false, TEXT_2()).clicked() {
                engine.send(EngineCommand::VirtualDisplayCommand {
                    session_id: info.session_id,
                    action: VirtualDisplayAction::RemoveLastExtendedDisplay,
                });
            }

            if has_session_vdd && compact_pill_btn(ui, "恢复原显示器", false, AMBER()).clicked() {
                engine.send(EngineCommand::VirtualDisplayCommand {
                    session_id: info.session_id,
                    action: VirtualDisplayAction::DisableAll,
                });
            }

            if vdd.can_install_driver {
                ui.add_enabled_ui(!vdd.driver_installing, |ui| {
                    let label = if vdd.driver_installing {
                        "重载驱动中..."
                    } else {
                        "修复/重载驱动"
                    };
                    let r_fix = compact_pill_btn(ui, label, vdd.driver_installing, ACCENT_TEXT());
                    if r_fix.clicked() {
                        engine.send(EngineCommand::VirtualDisplayCommand {
                            session_id: info.session_id,
                            action: VirtualDisplayAction::InstallDriver,
                        });
                    }
                    widgets::tip(
                        r_fix,
                        "向远端写入 2K/4K 预置分辨率、绑定物理独立显卡并完整重载 ParsecVDA 驱动（免重启解决卡顿与 1080p 限制）",
                        None,
                    );
                });
            }
        });

        if !info.view_only {
            let mut auto_vdd = info.auto_exclusive_virtual_display;
            if widgets::toggle_row(
                ui,
                Icon::Monitor,
                "连接时自动启用虚拟屏适配本机",
                Some("下次连入该设备自动开启「仅用虚拟屏」并匹配本机分辨率"),
                &mut auto_vdd,
            )
            .changed()
            {
                ui_state.auto_vdd_triggered = true;
                engine.send(EngineCommand::SetAutoExclusiveVirtualDisplay {
                    session_id: info.session_id,
                    enabled: auto_vdd,
                    width: local_monitor_px.map(|(w, _)| w),
                    height: local_monitor_px.map(|(_, h)| h),
                });
            }
        }
    }

    if let Some(notice) = &vdd.last_notice {
        let is_warn = matches!(
            classify_notice_severity(notice),
            NoticeSeverity::Warning | NoticeSeverity::Error
        );
        let border_col = if is_warn {
            alpha(AMBER(), 110)
        } else {
            alpha(CYAN(), 75)
        };
        Frame::none()
            .fill(INSET())
            .stroke(Stroke::new(1.0_f32, border_col))
            .rounding(Rounding::same(8.0))
            .inner_margin(Margin::symmetric(9.0, 6.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                widgets::para(
                    ui,
                    notice,
                    font(11.0),
                    if is_warn { AMBER() } else { TEXT_2() },
                );
            });
    }
}

fn render_local_scale_section(ui: &mut Ui, ui_state: &mut UiLocalState) {
    ui.horizontal(|ui| {
        widgets::text(ui, "本地画面缩放", semibold(12.0), TEXT_2());
        widgets::text(
            ui,
            &ui_state.scale_mode.short_label(),
            mono(11.0),
            ACCENT_TEXT(),
        );
    });

    let mode_w = ((ui.available_width() - 15.0) * 0.25).max(70.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        let modes: [(&str, bool, ScaleMode); 4] = [
            ("自适应", ui_state.scale_mode == ScaleMode::Fit, ScaleMode::Fit),
            (
                "铺满",
                ui_state.scale_mode == ScaleMode::Stretch,
                ScaleMode::Stretch,
            ),
            (
                "1:1 原画",
                ui_state.scale_mode == ScaleMode::OneToOne,
                ScaleMode::OneToOne,
            ),
            (
                "自由倍率",
                matches!(ui_state.scale_mode, ScaleMode::CustomPercent(_)),
                match ui_state.scale_mode {
                    ScaleMode::CustomPercent(p) => ScaleMode::CustomPercent(p),
                    _ => ScaleMode::CustomPercent(125),
                },
            ),
        ];
        for (lbl, active, target) in modes {
            if fixed_pill_btn(ui, mode_w, lbl, active, ACCENT_TEXT()).clicked() {
                ui_state.scale_mode = target;
                if !target.supports_pan() {
                    ui_state.pan_mode = false;
                }
            }
        }
    });

    let cur_pct = match ui_state.scale_mode {
        ScaleMode::CustomPercent(p) => p,
        _ => 100,
    };
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(4.5, 4.5);
        if compact_pill_btn(ui, "－", false, TEXT_2()).clicked() {
            let next = cur_pct.saturating_sub(10).clamp(25, 300);
            ui_state.scale_mode = ScaleMode::CustomPercent(next);
        }
        for pct in [50u16, 75, 100, 125, 150, 200] {
            let active = ui_state.scale_mode == ScaleMode::CustomPercent(pct);
            let lbl = format!("{pct}%");
            if compact_pill_btn(ui, &lbl, active, ACCENT_TEXT()).clicked() {
                ui_state.scale_mode = ScaleMode::CustomPercent(pct);
            }
        }
        if compact_pill_btn(ui, "＋", false, TEXT_2()).clicked() {
            let next = (cur_pct + 10).clamp(25, 300);
            ui_state.scale_mode = ScaleMode::CustomPercent(next);
        }
    });

    widgets::para(
        ui,
        "提示：F10 循环切换缩放 · 超屏时按 ScrollLock 可用方向键或中键拖拽平移",
        font(10.5),
        TEXT_3(),
    );
}

fn res_mode_tile(
    ui: &mut Ui,
    width: f32,
    res_label: &str,
    hz_label: &str,
    active: bool,
    via_vdd: bool,
) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click());
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let (fill, stroke, fg, sub_c) = if active {
            (
                alpha(ACCENT(), 38),
                Stroke::new(1.0_f32, alpha(ACCENT(), 120)),
                TEXT(),
                CYAN(),
            )
        } else if hovered {
            (
                RAISED(),
                Stroke::new(
                    1.0_f32,
                    if via_vdd {
                        alpha(CYAN(), 120)
                    } else {
                        BORDER_STRONG()
                    },
                ),
                TEXT(),
                if via_vdd { CYAN() } else { TEXT_2() },
            )
        } else {
            (
                INSET(),
                Stroke::new(1.0_f32, BORDER()),
                TEXT_2(),
                if via_vdd {
                    alpha(CYAN(), 210)
                } else {
                    TEXT_3()
                },
            )
        };
        p.rect(rect, Rounding::same(8.0), fill, stroke);
        let cy = rect.center().y;
        let x0 = if active {
            icons::paint(
                p,
                Rect::from_center_size(pos2(rect.left() + 13.0, cy), Vec2::splat(11.0)),
                Icon::Check,
                ACCENT_TEXT(),
            );
            rect.left() + 23.0
        } else {
            rect.left() + 10.0
        };
        let main_g = p.layout_no_wrap(res_label.to_string(), mono(11.5), fg);
        p.galley(pos2(x0, cy - main_g.size().y * 0.5), main_g, fg);
        let sub_font = if via_vdd { font(10.0) } else { mono(10.0) };
        let sub_g = p.layout_no_wrap(hz_label.to_string(), sub_font, sub_c);
        p.galley(
            pos2(rect.right() - sub_g.size().x - 9.0, cy - sub_g.size().y * 0.5),
            sub_g,
            sub_c,
        );
    }
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}
