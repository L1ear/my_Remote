//! 远控桌面悬浮控制胶囊与独立常驻网络状态浮窗（参照 UU 远程交互范式精简重构）
//!
//! 特性：
//! - **三形态主悬浮窗**：全屏贴顶极细唤醒条 ↔ 贴顶超薄胶囊 / 角落紧凑胶囊 ↔ 精简控制中心工具条
//! - **边缘磁吸与自由拖拽**：拖近顶/左/右边缘自动吸附贴边，双击回到顶部居中；低频控制项收归「更多与工具」面板
//! - **独立常驻网络监控 OSD**：仿 UU 远程在右下角纯叠加显示 `链路 | ms | ms frm | loss | FPS | Mbps`，100% 鼠标穿透不挡点击，划过自动淡出
//! - **专业级网络与串流诊断面板**：RTT + 码率/丢包双趋势图 + 2×4 核心指标网格 + 自动诊断与一键调画质入口
//! - 100% 键鼠事件隔离，绝不向远端桌面穿透

use super::display_tabs::TAB_HEIGHT;
use super::icons::{self, Icon};
use super::state::{
    HudDockEdge, UiLocalState, MAX_NET_OVERLAY_OPACITY_PCT, MIN_NET_OVERLAY_OPACITY_PCT,
};
use super::theme::*;
use super::widgets::{self, Btn, Lead};
use crate::config::ScaleMode;
use crate::engine::{ConnectedSessionInfo, EngineCommand, EngineHandle};
use egui::{
    epaint::{Mesh, Shadow},
    pos2, vec2, Align, Align2, Color32, CursorIcon, Frame, Id, Layout, Margin, Order, Pos2, Rect,
    Response, Rounding, Sense, Shape, Stroke, Ui, Vec2,
};
use my_remote_media::cursor_capture::ResolvedCursor;
use my_remote_proto::{
    ColorMode, InputEvent, LinkMode, PlatformOs, RemoteDisplayState, StandardCursor, StreamQuality,
    VirtualDisplayAction, VirtualDisplayMode,
};

/// 分辨率列表中可选择的条目（包含远端当前显示器原生模式 + 虚拟屏自动适配预设）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SelectableDisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    /// 当前显示器原生列表不支持该分辨率；点击后自动切换至虚拟屏并适配
    pub via_virtual_display: bool,
}

/// 远端是否具备「遇到不支持分辨率时自动切至虚拟屏」的能力
pub(crate) fn can_auto_switch_via_vdd(info: &ConnectedSessionInfo) -> bool {
    !info.assisted
        && !info.view_only
        && info
            .virtual_display_state
            .as_ref()
            .is_some_and(|v| v.supported && v.driver_ready && !v.driver_installing)
}

/// 组装 HUD 分辨率面板的可选条目：
/// - 保留远端当前显示器原生模式；
/// - 当远端虚拟屏驱动就绪时，自动补充本机分辨率与常用 4K / 2.5K(16:10) / 2K / 1200p / 1080p 预设，
///   标记 `via_virtual_display = true`，用户点击任意当前屏不支持的分辨率即可自动切虚拟屏适配并弹窗提示。
pub(crate) fn build_selectable_display_modes(
    ds: &RemoteDisplayState,
    local_monitor_px: Option<(u32, u32)>,
    vdd_can_auto_switch: bool,
) -> Vec<SelectableDisplayMode> {
    let mut modes: Vec<SelectableDisplayMode> = Vec::with_capacity(ds.available_modes.len() + 6);
    for m in &ds.available_modes {
        if let Some(existing) = modes
            .iter_mut()
            .find(|x| x.width == m.width && x.height == m.height)
        {
            if m.refresh_hz > existing.refresh_hz {
                existing.refresh_hz = m.refresh_hz;
            }
        } else {
            modes.push(SelectableDisplayMode {
                width: m.width,
                height: m.height,
                refresh_hz: m.refresh_hz,
                via_virtual_display: false,
            });
        }
    }

    if vdd_can_auto_switch {
        let mut virtual_presets: Vec<(u32, u32)> = Vec::with_capacity(6);
        if let Some((mw, mh)) = local_monitor_px {
            if (800..=7680).contains(&mw) && (600..=4320).contains(&mh) {
                virtual_presets.push((mw, mh));
            }
        }
        virtual_presets.extend_from_slice(&[
            (3840, 2160),
            (2560, 1600),
            (2560, 1440),
            (1920, 1200),
            (1920, 1080),
        ]);
        for (pw, ph) in virtual_presets {
            if !modes.iter().any(|m| m.width == pw && m.height == ph) {
                modes.push(SelectableDisplayMode {
                    width: pw,
                    height: ph,
                    refresh_hz: 60,
                    via_virtual_display: true,
                });
            }
        }
    }

    modes.sort_by(|a, b| {
        let area_a = u64::from(a.width) * u64::from(a.height);
        let area_b = u64::from(b.width) * u64::from(b.height);
        area_b
            .cmp(&area_a)
            .then_with(|| b.width.cmp(&a.width))
            .then_with(|| b.height.cmp(&a.height))
    });
    modes
}

fn is_warning_notice(msg: &str) -> bool {
    msg.starts_with('⚠')
        || msg.contains("失败")
        || msg.contains("无法")
        || msg.contains("单一分辨率")
        || msg.contains("未安装")
        || (msg.contains("不支持") && !msg.contains("已自动切换至虚拟屏"))
}

const WARNING_TOAST_REPEAT_COOLDOWN: Duration = Duration::from_secs(60);

fn should_suppress_warning_toast(ui_state: &UiLocalState, msg: &str) -> bool {
    if ui_state.dismissed_warning_toasts.contains(msg) {
        return true;
    }
    ui_state
        .last_warning_toast_shown
        .as_ref()
        .is_some_and(|(prev, shown_at)| {
            prev == msg && shown_at.elapsed() < WARNING_TOAST_REPEAT_COOLDOWN
        })
}

/// 将远端下发的最新分辨率/虚拟屏状态提示同步为会话悬浮弹窗，确保用户第一时间获知自动切虚拟屏或失败原因
pub(crate) fn sync_session_notices(ui_state: &mut UiLocalState, info: &ConnectedSessionInfo) {
    let cur_disp = info
        .display_state
        .as_ref()
        .and_then(|d| d.last_notice.clone())
        .filter(|s| !s.trim().is_empty());
    let cur_vdd = info
        .virtual_display_state
        .as_ref()
        .and_then(|v| v.last_notice.clone())
        .filter(|s| !s.trim().is_empty());

    if cur_disp != ui_state.last_seen_display_notice {
        ui_state.last_seen_display_notice = cur_disp.clone();
        if let Some(msg) = cur_disp {
            let warn = is_warning_notice(&msg);
            if !warn || !should_suppress_warning_toast(ui_state, &msg) {
                ui_state.push_session_toast(msg, warn);
            }
            if cur_vdd != ui_state.last_seen_vdd_notice {
                ui_state.last_seen_vdd_notice = cur_vdd;
            }
            return;
        }
    }

    if cur_vdd != ui_state.last_seen_vdd_notice {
        ui_state.last_seen_vdd_notice = cur_vdd.clone();
        if let Some(msg) = cur_vdd {
            let warn = is_warning_notice(&msg);
            if !warn || !should_suppress_warning_toast(ui_state, &msg) {
                ui_state.push_session_toast(msg, warn);
            }
        }
    }
}

/// 纯逻辑判定：在悬浮窗点击「适配本机 {mw}×{mh}」时，若远端当前显示器不支持该分辨率
/// 且远端虚拟显示器驱动已就绪，则直接路由至「仅用虚拟屏」精确适配，避免物理屏降级模糊。
pub(crate) fn should_route_match_local_via_vdd(
    info: &ConnectedSessionInfo,
    ds: &RemoteDisplayState,
    local_px: (u32, u32),
) -> bool {
    if !can_auto_switch_via_vdd(info) {
        return false;
    }
    let (mw, mh) = local_px;
    if !(800..=7680).contains(&mw) || !(600..=4320).contains(&mh) {
        return false;
    }
    let exact_supported = ds
        .available_modes
        .iter()
        .any(|m| m.width == mw && m.height == mh);
    !exact_supported
}
use std::time::Duration;

pub fn render_remote_hud(
    ctx: &egui::Context,
    info: &ConnectedSessionInfo,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
    is_fullscreen: bool,
    local_monitor_px: Option<(u32, u32)>,
    can_pan: bool,
) {
    ctx.memory_mut(|m| m.stop_text_input());
    ui_state.hud.record_telemetry(
        info.rtt_ms,
        info.mbps,
        info.telemetry.loss_rate_pct,
        info.telemetry.decode_ms,
    );

    let screen = ctx.screen_rect();
    let top_inset = if is_fullscreen {
        0.0
    } else {
        super::chrome::SESSION_BAR_H
    };
    let work_screen = Rect::from_min_max(
        Pos2::new(screen.left(), screen.top() + top_inset),
        screen.max,
    );
    let hud_id = Id::new("remote_floating_hud");
    let popover_id = Id::new("remote_hud_stats_popover");
    let display_pop_id = Id::new("remote_hud_display_popover");
    let privacy_pop_id = Id::new("remote_hud_privacy_popover");
    let more_pop_id = Id::new("remote_hud_more_popover");
    let net_overlay_id = Id::new("remote_hud_net_overlay");

    let last_hud_rect: Option<Rect> = ctx.data(|d| d.get_temp(hud_id.with("rect")));
    let last_pop_rect: Option<Rect> = ctx.data(|d| d.get_temp(popover_id.with("rect")));
    let last_disp_rect: Option<Rect> = ctx.data(|d| d.get_temp(display_pop_id.with("rect")));
    let last_priv_rect: Option<Rect> = ctx.data(|d| d.get_temp(privacy_pop_id.with("rect")));
    let last_more_rect: Option<Rect> = ctx.data(|d| d.get_temp(more_pop_id.with("rect")));
    let pointer_pos = ctx.input(|i| i.pointer.hover_pos().or(i.pointer.interact_pos()));

    let near_hud = pointer_pos
        .zip(last_hud_rect)
        .map(|(pt, r)| r.expand(14.0).contains(pt))
        .unwrap_or(false);
    let near_top_wake = is_fullscreen
        && pointer_pos
            .map(|pt| {
                pt.y <= work_screen.top() + 18.0
                    && (pt.x - work_screen.center().x).abs() <= 140.0
            })
            .unwrap_or(false);
    let near_pop = ui_state.hud.show_stats
        && pointer_pos
            .zip(last_pop_rect)
            .map(|(pt, r)| r.expand(10.0).contains(pt))
            .unwrap_or(false);
    let near_disp = ui_state.hud.show_display
        && pointer_pos
            .zip(last_disp_rect)
            .map(|(pt, r)| r.expand(10.0).contains(pt))
            .unwrap_or(false);
    let near_priv = ui_state.hud.show_privacy
        && pointer_pos
            .zip(last_priv_rect)
            .map(|(pt, r)| r.expand(10.0).contains(pt))
            .unwrap_or(false);
    let near_more = ui_state.hud.show_more
        && pointer_pos
            .zip(last_more_rect)
            .map(|(pt, r)| r.expand(10.0).contains(pt))
            .unwrap_or(false);

    let (link_short, link_full, link_col) = link_presentation(&info.link_mode);
    let rtt_col = rtt_color(info.rtt_ms);
    let rtt_bars = icons::rtt_level(Some(info.rtt_ms));
    let ppp = ctx.pixels_per_point().max(1.0);

    // UU 远程同款：全屏自动隐藏悬浮窗（仅保留顶边极细呼吸唤醒条，鼠标贴顶即丝滑呼出）
    let fullscreen_auto_hidden = is_fullscreen
        && ui_state.hud.auto_hide_fullscreen
        && !ui_state.hud.any_popover_open()
        && !ui_state.hud.dragging
        && !super::display_tabs::is_dragging(ctx)
        && !super::display_tabs::is_menu_open(ctx)
        && !near_hud
        && !near_top_wake;

    let mut hud_rect = Rect::from_min_size(
        Pos2::new(work_screen.center().x - 38.0, work_screen.top() + 3.0),
        vec2(76.0, 5.0),
    );

    if fullscreen_auto_hidden {
        let strip_w = 76.0;
        let strip_h = 5.0;
        let sx = snap_px(work_screen.center().x - strip_w * 0.5, ppp);
        let sy = snap_px(work_screen.top() + 3.0, ppp);
        let strip_pos = pos2(sx, sy);
        let strip_col = if info.telemetry.loss_rate_pct >= 3.0 || info.rtt_ms >= 120.0 {
            RED()
        } else if info.telemetry.loss_rate_pct >= 1.0 || info.rtt_ms >= 60.0 {
            AMBER()
        } else {
            link_col
        };
        egui::Area::new(hud_id)
            .order(Order::Foreground)
            .fixed_pos(strip_pos)
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vec2(strip_w, strip_h), Sense::click());
                let p = ui.painter();
                p.rect_filled(rect, Rounding::same(2.5), alpha(strip_col, 148));
                hud_rect = rect;
                if resp.clicked() {
                    ui_state.hud.expanded = true;
                }
            });
        ctx.data_mut(|d| d.insert_temp(hud_id.with("rect"), hud_rect));
    } else {
        let target_opacity = if ui_state.hud.pinned
            || ui_state.hud.any_popover_open()
            || ui_state.hud.dragging
            || near_hud
            || near_pop
            || near_disp
            || near_priv
            || near_more
            || near_top_wake
        {
            1.0
        } else if ui_state.hud.expanded {
            0.86
        } else {
            0.50
        };
        let opacity = ctx.animate_value_with_time(hud_id.with("opacity"), target_opacity, 0.18);

        let hud_size = ui_state.hud.last_size;
        let computed_pos = compute_hud_pos(
            work_screen,
            ui_state.hud.pos,
            ui_state.hud.dock_edge,
            ui_state.hud.expanded,
            hud_size,
            ppp,
        );
        if ui_state.hud.pos.is_some() {
            ui_state.hud.pos = Some(computed_pos);
        }

        let corner_docked = !ui_state.hud.expanded
            && matches!(ui_state.hud.dock_edge, HudDockEdge::Left | HudDockEdge::Right);
        let has_fs_tabs = ui_state.hud.expanded
            && is_fullscreen
            && ui_state
                .display_tabs
                .as_ref()
                .is_some_and(|t| t.visible(info));

        let mut dragged_delta: Option<Vec2> = None;
        let mut drag_stopped = false;
        let mut reset_pos_req = false;

        egui::Area::new(hud_id)
            .order(Order::Foreground)
            .fixed_pos(computed_pos)
            .show(ctx, |ui| {
                let radius = if has_fs_tabs {
                    16.0
                } else if ui_state.hud.expanded {
                    21.0
                } else {
                    13.0
                };
                let glass_fill = glass(if is_light() { 226 } else { 232 });
                let stroke_col = glass_stroke();
                let shadow = Shadow {
                    offset: vec2(0.0, 6.0),
                    blur: if corner_docked { 16.0 } else { 22.0 },
                    spread: 0.0,
                    color: Color32::from_black_alpha(shadow_alpha((108.0 * opacity) as u8)),
                };

                let margin = if ui_state.hud.expanded {
                    Margin::same(6.0)
                } else {
                    Margin::symmetric(6.0, 3.0)
                };

                let mut prep = Frame::none()
                    .fill(glass_fill)
                    .stroke(Stroke::new(1.0_f32, stroke_col))
                    .rounding(Rounding::same(radius))
                    .shadow(shadow)
                    .multiply_with_opacity(opacity)
                    .inner_margin(margin)
                    .begin(ui);

                prep.content_ui.set_opacity(opacity);

                if corner_docked {
                    let pill_resp = render_collapsed_corner_pill(
                        &mut prep.content_ui,
                        info,
                        link_col,
                        rtt_col,
                        ui_state.hud.dragging,
                    );
                    if pill_resp.dragged() {
                        dragged_delta = Some(pill_resp.drag_delta());
                    } else if pill_resp.drag_stopped() {
                        drag_stopped = true;
                    }
                    if pill_resp.double_clicked() {
                        reset_pos_req = true;
                    } else if pill_resp.clicked() {
                        ui_state.hud.expanded = true;
                    }
                } else if !ui_state.hud.expanded {
                    let pill_resp = render_collapsed_pill(
                        &mut prep.content_ui,
                        info,
                        link_short,
                        link_col,
                        rtt_col,
                        ui_state.hud.dragging,
                    );
                    if pill_resp.dragged() {
                        dragged_delta = Some(pill_resp.drag_delta());
                    } else if pill_resp.drag_stopped() {
                        drag_stopped = true;
                    }
                    if pill_resp.double_clicked() {
                        reset_pos_req = true;
                    } else if pill_resp.clicked() {
                        ui_state.hud.expanded = true;
                    }
                } else {
                    prep.content_ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;

                        // ── 拖拽抓手（边缘磁吸，双击回正顶部居中） ──
                        let grip_resp = paint_drag_grip(ui, ui_state.hud.dragging);
                        if grip_resp.dragged() {
                            dragged_delta = Some(grip_resp.drag_delta());
                        } else if grip_resp.drag_stopped() {
                            drag_stopped = true;
                        }
                        if grip_resp.double_clicked() {
                            reset_pos_req = true;
                        }

                        // 1. 遥测胶囊簇（链路光点 + 信号柱 + 延迟 + 丢包提示 + FPS + 展开监控浮层）
                        let stats_btn = render_telemetry_cluster(
                            ui,
                            info,
                            link_short,
                            link_col,
                            rtt_col,
                            rtt_bars,
                            ui_state.hud.show_stats,
                        );
                        if stats_btn.clicked() {
                            let next = !ui_state.hud.show_stats;
                            ui_state.hud.close_all_popovers();
                            ui_state.hud.show_stats = next;
                        }
                        widgets::tip(
                            stats_btn,
                            "查看实时网络监控、双曲线与延迟/丢包诊断（支持开启常驻浮条）",
                            None,
                        );

                        hud_v_divider(ui);

                        // 2. 画质模式（1 键循环切换）
                        let (q_lbl, q_bg, q_col, next_mode, q_tip) = match info.color_mode {
                            ColorMode::BuildToLossless444 => (
                                "极速 4:4:4",
                                true,
                                CYAN(),
                                ColorMode::Yuv444,
                                "当前：60fps 硬件 H.264 + 停稳 150ms 4:4:4 锐化（点击切纯无损 4:4:4）",
                            ),
                            ColorMode::Yuv444 => (
                                "纯无损 4:4:4",
                                true,
                                ACCENT_TEXT(),
                                ColorMode::Yuv420,
                                "当前：全程 100% 像素级无损 4:4:4（点击切极速视频 4:2:0）",
                            ),
                            ColorMode::Yuv420 => (
                                "极速视频",
                                true,
                                GREEN(),
                                ColorMode::BuildToLossless444,
                                "当前：纯 60fps 硬件 H.264 极速低码率（点击切回 60fps+4:4:4 混合锐化）",
                            ),
                        };
                        let r_qual = hud_chip_btn(ui, Icon::Bolt, Some(q_lbl), q_bg, Some(q_col));
                        if r_qual.clicked() {
                            engine.send(EngineCommand::SetColorMode(next_mode));
                        }
                        widgets::tip(r_qual, q_tip, None);

                        // 3. 显示 / 分辨率与码率帧率（点击展开综合显示浮层）
                        let scale_lbl = ui_state.scale_mode.short_label();
                        let r_disp = hud_chip_btn(
                            ui,
                            Icon::Fit,
                            Some(&scale_lbl),
                            ui_state.hud.show_display,
                            if ui_state.hud.show_display {
                                Some(ACCENT_TEXT())
                            } else {
                                None
                            },
                        );
                        if r_disp.clicked() {
                            let next = !ui_state.hud.show_display;
                            ui_state.hud.close_all_popovers();
                            ui_state.hud.show_display = next;
                        }
                        widgets::tip(
                            r_disp,
                            if info.assisted {
                                "调整本地画面缩放"
                            } else {
                                "调整目标码率、帧率上限、远端分辨率、DPI 与本地画面缩放"
                            },
                            Some(if ui_state.capture_hotkeys {
                                "Ctrl+Alt+F10"
                            } else {
                                "F10"
                            }),
                        );

                        // 3.5 画布平移（仅超屏时呈现）
                        if can_pan {
                            let pan_lbl = if ui_state.pan_mode { "平移中" } else { "平移" };
                            let r_pan = hud_chip_btn(
                                ui,
                                Icon::Pan,
                                Some(pan_lbl),
                                ui_state.pan_mode,
                                if ui_state.pan_mode { Some(AMBER()) } else { None },
                            );
                            if r_pan.clicked() {
                                ui_state.pan_mode = !ui_state.pan_mode;
                                engine.send_input(InputEvent::ReleaseAll);
                            }
                            widgets::tip(
                                r_pan,
                                "开启后可用方向键或鼠标中键拖拽平移放大画布",
                                Some("ScrollLock"),
                            );
                        }

                        // 4. 只读态醒目提示（仅处于只读模式时直接露出，一键恢复控制；正常控制态收归「更多」）
                        if info.view_only {
                            let r_vo = hud_chip_btn(ui, Icon::Eye, Some("只读"), true, Some(AMBER()));
                            if r_vo.clicked() {
                                engine.send(EngineCommand::SetViewOnly(false));
                            }
                            widgets::tip(r_vo, "当前为只读观看模式，点击立即恢复键鼠控制", None);
                        }

                        // 5. 全局快捷键透传开关
                        if !info.view_only {
                            let hook_blocked = cfg!(windows)
                                && ui_state.capture_hotkeys
                                && !ui_state.win_hook_installed;
                            let (hk_lbl, hk_bg, hk_col) = if !ui_state.capture_hotkeys {
                                ("热键关", false, Some(AMBER()))
                            } else if hook_blocked {
                                ("热键受限", true, Some(AMBER()))
                            } else {
                                ("热键", true, Some(ACCENT_TEXT()))
                            };
                            let r_hk = hud_chip_btn(ui, Icon::Keyboard, Some(hk_lbl), hk_bg, hk_col);
                            if r_hk.clicked() {
                                ui_state.capture_hotkeys = !ui_state.capture_hotkeys;
                                engine.send_input(InputEvent::ReleaseAll);
                            }
                            let hk_tip = if !ui_state.capture_hotkeys {
                                "全局热键透传已暂停：系统热键留给本机（点击开启透传）".to_string()
                            } else if hook_blocked {
                                let reason = ui_state
                                    .win_hook_error
                                    .as_deref()
                                    .unwrap_or("钩子未能安装");
                                format!(
                                    "Windows 底层键盘钩子未生效（{reason}），Alt+Tab 与本机截图热键仍由本机接管；请检查安全软件拦截或以管理员身份运行"
                                )
                            } else if cfg!(windows)
                                && ui_state.win_hook_leaked > 0
                                && ui_state.win_hook_intercepted == 0
                            {
                                "全局热键透传已开启，但按键被本机高权限工具或系统抢占（建议以管理员身份运行 Lucidesk，或在 PixPin 中忽略本程序）".to_string()
                            } else if cfg!(windows) {
                                format!(
                                    "全局热键透传已开启（底层钩子就绪，已拦截 {} 次）：F1~F12 / Win / Alt+Tab / 贴图热键直达远端（点击暂停）",
                                    ui_state.win_hook_intercepted
                                )
                            } else {
                                "全局热键透传已开启：F1~F12 / Win / Alt+Tab 直达远端（点击暂停）"
                                    .to_string()
                            };
                            widgets::tip(r_hk, &hk_tip, Some("Ctrl+Alt+Pause"));
                        }

                        // 6. 文件传输直达（对齐 UU 远程工具前置）
                        if info.file_transfer.is_some() && !info.view_only && !info.assisted {
                            let r_ft = hud_chip_btn(ui, Icon::Copy, Some("文件"), false, None);
                            if r_ft.clicked() {
                                ui_state.request_open_file_transfer = true;
                            }
                            widgets::tip(r_ft, "打开双向文件传输窗口（拖拽上传/下载）", None);
                        }

                        // 7. 远端隐私屏保与自动锁屏
                        let host_supports_privacy = matches!(
                            info.host_os,
                            PlatformOs::Windows | PlatformOs::MacOs
                        ) || info
                            .privacy_state
                            .as_ref()
                            .is_some_and(|p| p.supports_privacy_curtain || p.supports_auto_lock);
                        if host_supports_privacy && !info.view_only && !info.assisted {
                            let priv_curtain_on = info
                                .privacy_state
                                .as_ref()
                                .is_some_and(|p| p.privacy_curtain_enabled);
                            let auto_lock_on = info
                                .privacy_state
                                .as_ref()
                                .is_some_and(|p| p.auto_lock_on_disconnect);
                            let (priv_ic, priv_lbl, priv_bg, priv_col) = if priv_curtain_on {
                                (Icon::EyeOff, "隐私中", true, Some(GREEN()))
                            } else if ui_state.hud.show_privacy {
                                (Icon::ShieldCheck, "隐私", true, Some(ACCENT_TEXT()))
                            } else if auto_lock_on {
                                (Icon::Lock, "隐私", false, Some(CYAN()))
                            } else {
                                (Icon::Shield, "隐私", false, None)
                            };
                            let r_priv =
                                hud_chip_btn(ui, priv_ic, Some(priv_lbl), priv_bg, priv_col);
                            if r_priv.clicked() {
                                let next = !ui_state.hud.show_privacy;
                                ui_state.hud.close_all_popovers();
                                ui_state.hud.show_privacy = next;
                            }
                            widgets::tip(
                                r_priv,
                                "远端隐私屏保（隐藏被控物理屏幕）与断开自动锁屏",
                                None,
                            );
                        }

                        // 8. 更多与工具（UU 远程同款：收拢释键 / CAD / 只读 / 常驻网络状态 / 全屏自动隐藏 / 固定亮度）
                        let now = ui.input(|i| i.time);
                        let flashed = now < ui_state.hud.release_flash_until;
                        let more_active = ui_state.hud.show_more || flashed;
                        let r_more = hud_chip_btn(
                            ui,
                            if flashed { Icon::Check } else { Icon::Sliders },
                            Some(if flashed { "已释键" } else { "更多" }),
                            more_active,
                            if flashed {
                                Some(GREEN())
                            } else if ui_state.hud.show_more {
                                Some(ACCENT_TEXT())
                            } else {
                                None
                            },
                        );
                        if r_more.clicked() {
                            let next = !ui_state.hud.show_more;
                            ui_state.hud.close_all_popovers();
                            ui_state.hud.show_more = next;
                        }
                        widgets::tip(
                            r_more,
                            "控制与工具：常驻网络监控、全屏隐藏悬浮窗、释键、CAD 与只读切换",
                            None,
                        );

                        // 9. 全屏 & 收起图标按钮
                        let fs_ic = if is_fullscreen {
                            Icon::ExitFullscreen
                        } else {
                            Icon::Fullscreen
                        };
                        let r_fs = hud_chip_btn(
                            ui,
                            fs_ic,
                            None,
                            is_fullscreen,
                            if is_fullscreen { Some(ACCENT_TEXT()) } else { None },
                        );
                        if r_fs.clicked() {
                            ui_state.request_toggle_fullscreen = true;
                        }
                        widgets::tip(
                            r_fs,
                            if is_fullscreen { "退出全屏" } else { "无边框全屏" },
                            Some(if ui_state.capture_hotkeys {
                                "Ctrl+Alt+F11"
                            } else {
                                "F11"
                            }),
                        );

                        let r_min = hud_chip_btn(ui, Icon::ChevronUp, None, false, None);
                        if r_min.clicked() {
                            ui_state.hud.expanded = false;
                            ui_state.hud.close_all_popovers();
                        }
                        widgets::tip(r_min, "收起为极简贴边胶囊", None);

                        hud_v_divider(ui);

                        // 10. 实心红断开胶囊
                        if Btn::danger_solid("断开")
                            .icon(Icon::Power)
                            .pill()
                            .height(30.0)
                            .size(12.0)
                            .show(ui)
                            .on_hover_text("结束本次远控会话并返回设备中心")
                            .clicked()
                        {
                            ui_state.request_disconnect = true;
                        }
                    });
                }

                if let Some(tabs) = ui_state
                    .display_tabs
                    .as_ref()
                    .filter(|tabs| ui_state.hud.expanded && is_fullscreen && tabs.visible(info))
                {
                    prep.content_ui.add_space(4.0);
                    let width = tabs.strip_width(info, screen.width().min(390.0) - 24.0);
                    if width > 0.0 {
                        let (rect, _) = prep
                            .content_ui
                            .allocate_exact_size(vec2(width, TAB_HEIGHT), Sense::hover());
                        tabs.render_styled(
                            &mut prep.content_ui,
                            rect,
                            info,
                            &mut ui_state.display_tab_action,
                            !is_light(),
                        );
                    }
                }

                hud_rect = prep.end(ui).rect;

                let sheen_r = Rect::from_min_max(
                    Pos2::new(hud_rect.left() + radius, hud_rect.top() + 0.8),
                    Pos2::new(hud_rect.right() - radius, hud_rect.top() + 1.6),
                );
                ui.painter().rect_filled(
                    sheen_r,
                    Rounding::same(1.0),
                    super::theme::sheen((22.0 * opacity) as u8),
                );
            });

        if reset_pos_req {
            ui_state.hud.pos = None;
            ui_state.hud.dock_edge = HudDockEdge::Top;
            ui_state.hud.dragging = false;
        } else if let Some(delta) = dragged_delta {
            let base = ui_state.hud.pos.unwrap_or(computed_pos);
            let next = clamp_hud_pos(work_screen, base + delta, hud_rect.size(), ppp);
            ui_state.hud.pos = Some(next);
            ui_state.hud.dock_edge = HudDockEdge::Floating;
            ui_state.hud.dragging = true;
        } else if drag_stopped || ui_state.hud.dragging {
            let cur = ui_state.hud.pos.unwrap_or(computed_pos);
            let (snapped_pos, edge) =
                snap_hud_to_edge(work_screen, cur, hud_rect.size(), ppp);
            ui_state.hud.pos = snapped_pos;
            ui_state.hud.dock_edge = edge;
            ui_state.hud.dragging = false;
        }

        let measured = hud_rect.size();
        if (measured - ui_state.hud.last_size).length() > 1.5 {
            ui_state.hud.last_size = measured;
            ctx.request_repaint();
        }
        ctx.data_mut(|d| d.insert_temp(hud_id.with("rect"), hud_rect));
    }

    // 独立常驻网络与性能状态 OSD（UU 远程同款：右下角纯叠加、100% 鼠标穿透、透明度可调，不遮挡任何画面操作）
    if ui_state.hud.show_net_overlay {
        render_always_on_net_overlay(
            ctx,
            net_overlay_id,
            work_screen,
            info,
            link_short,
            ppp,
            f32::from(ui_state.hud.net_overlay_opacity_pct) / 100.0,
        );
    }

    // 实时网络与性能监控浮层
    if ui_state.hud.expanded && ui_state.hud.show_stats {
        render_stats_popover(
            ctx,
            popover_id,
            work_screen,
            hud_rect,
            info,
            link_full,
            link_col,
            rtt_col,
            ui_state,
        );
    }

    if ui_state.hud.expanded && ui_state.hud.show_display {
        render_display_popover(
            ctx,
            display_pop_id,
            work_screen,
            hud_rect,
            info,
            local_monitor_px,
            ui_state,
            engine,
        );
    }

    if ui_state.hud.expanded && ui_state.hud.show_privacy {
        render_privacy_popover(
            ctx,
            privacy_pop_id,
            work_screen,
            hud_rect,
            info,
            ui_state,
            engine,
        );
    }

    if ui_state.hud.expanded && ui_state.hud.show_more {
        render_more_popover(
            ctx,
            more_pop_id,
            work_screen,
            hud_rect,
            info,
            ui_state,
            engine,
        );
    }

    if let Some(prog) = &info.clipboard_transfer {
        let popover_open = ui_state.hud.any_popover_open();
        render_clipboard_progress_pill(ctx, work_screen, hud_rect, prog, popover_open, ppp);
    }

    sync_session_notices(ui_state, info);
    render_session_toast_pill(
        ctx,
        work_screen,
        hud_rect,
        ui_state,
        ui_state.hud.any_popover_open(),
        info.clipboard_transfer.is_some(),
        ppp,
    );

    apply_remote_cursor(ctx, info, ui_state);
}

const SESSION_TOAST_DURATION: Duration = Duration::from_millis(5500);
const SESSION_TOAST_FADE: Duration = Duration::from_millis(500);

fn render_session_toast_pill(
    ctx: &egui::Context,
    screen: Rect,
    hud_rect: Rect,
    ui_state: &mut UiLocalState,
    popover_open: bool,
    has_clipboard_pill: bool,
    ppp: f32,
) {
    let Some((msg, is_warning, created_at)) = ui_state.session_toast.clone() else {
        return;
    };
    let elapsed = created_at.elapsed();
    if elapsed >= SESSION_TOAST_DURATION {
        ui_state.session_toast = None;
        return;
    }
    let remaining = SESSION_TOAST_DURATION.saturating_sub(elapsed);
    let opacity = if remaining < SESSION_TOAST_FADE {
        ctx.request_repaint_after(Duration::from_millis(33));
        (remaining.as_secs_f32() / SESSION_TOAST_FADE.as_secs_f32()).clamp(0.0, 1.0)
    } else {
        // 小于 2s 以确保主事件循环的 next_repaint 定时器持续刷新直至自动淡出
        ctx.request_repaint_after(Duration::from_millis(250));
        1.0
    };

    let max_pill_w = 500.0_f32.min((screen.width() - 28.0).max(220.0));
    let toast_id = Id::new("remote_hud_session_toast");
    let prev_size = ctx
        .data(|d| d.get_temp::<Vec2>(toast_id.with("size")))
        .unwrap_or(vec2(max_pill_w.min(380.0), 40.0));
    let est_w = prev_size.x.min(max_pill_w);
    let est_h = prev_size.y.max(36.0);

    let px = snap_px(
        (screen.center().x - est_w * 0.5).clamp(
            screen.left() + 12.0,
            (screen.right() - est_w - 12.0).max(screen.left() + 12.0),
        ),
        ppp,
    );
    let bottom_offset = if has_clipboard_pill { 62.0 } else { 20.0 };
    let py = snap_px(
        if popover_open {
            (screen.bottom() - est_h - bottom_offset).max(screen.top() + 12.0)
        } else if hud_rect.bottom() + 10.0 + est_h <= screen.bottom() - 16.0
            && hud_rect.top() <= screen.top() + 96.0
        {
            hud_rect.bottom() + 10.0
        } else {
            (screen.top() + 18.0).min((screen.bottom() - est_h - 16.0).max(screen.top() + 10.0))
        },
        ppp,
    );

    let (lead_icon, tint) = if is_warning {
        (Icon::Alert, AMBER())
    } else if msg.contains("已自动切换") || msg.contains("已将") || msg.contains("已切换") {
        (Icon::Check, GREEN())
    } else {
        (Icon::Monitor, CYAN())
    };

    let mut dismiss = false;
    let mut measured_size = prev_size;
    egui::Area::new(toast_id)
        .order(Order::Tooltip)
        .fixed_pos(pos2(px, py))
        .show(ctx, |ui| {
            let fill = glass(if is_light() { 244 } else { 238 });
            let stroke = Stroke::new(1.0_f32, alpha(tint, 145));
            let shadow = Shadow {
                offset: vec2(0.0, 8.0),
                blur: 20.0,
                spread: 0.0,
                color: Color32::from_black_alpha(shadow_alpha((118.0 * opacity) as u8)),
            };
            let mut prep = Frame::none()
                .fill(fill)
                .stroke(stroke)
                .rounding(Rounding::same(13.0))
                .shadow(shadow)
                .multiply_with_opacity(opacity)
                .inner_margin(Margin::symmetric(12.0, 8.0))
                .begin(ui);

            prep.content_ui.set_opacity(opacity);
            prep.content_ui.set_max_width((max_pill_w - 24.0).max(180.0));
            prep.content_ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                widgets::icon_at(ui, lead_icon, 14.0, tint);
                let text_max_w = (max_pill_w - 24.0 - 14.0 - 20.0 - 16.0).max(120.0);
                ui.scope(|ui| {
                    ui.set_max_width(text_max_w);
                    let lbl = ui.add(
                        egui::Label::new(
                            egui::RichText::new(&msg)
                                .font(semibold(12.0))
                                .color(TEXT()),
                        )
                        .wrap(true)
                        .sense(Sense::click()),
                    );
                    if lbl.clicked() {
                        dismiss = true;
                    }
                });
                if widgets::icon_button(ui, Icon::Close, 18.0, TEXT_3(), false).clicked() {
                    dismiss = true;
                }
            });

            let resp = prep.end(ui);
            measured_size = resp.rect.size();
            if resp.clicked() {
                dismiss = true;
            }
        });

    if (measured_size - prev_size).length() > 1.5 {
        ctx.data_mut(|d| d.insert_temp(toast_id.with("size"), measured_size));
        ctx.request_repaint();
    }
    if dismiss {
        ui_state.dismiss_session_toast();
    }
}

fn format_short_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn render_clipboard_progress_pill(
    ctx: &egui::Context,
    screen: Rect,
    hud_rect: Rect,
    prog: &crate::clipboard::ClipboardTransferProgress,
    popover_open: bool,
    ppp: f32,
) {
    let pill_w = 312.0_f32.min((screen.width() - 20.0).max(200.0));
    let pill_h = 36.0;
    let ideal_x = if popover_open {
        screen.center().x - pill_w * 0.5
    } else {
        hud_rect.center().x - pill_w * 0.5
    };
    let px = snap_px(
        ideal_x.clamp(
            screen.left() + 8.0,
            (screen.right() - pill_w - 8.0).max(screen.left() + 8.0),
        ),
        ppp,
    );
    let py = snap_px(
        if popover_open {
            (screen.bottom() - pill_h - 14.0).max(screen.top() + 8.0)
        } else if hud_rect.bottom() + 8.0 + pill_h <= screen.bottom() - 8.0 {
            hud_rect.bottom() + 8.0
        } else {
            (hud_rect.top() - pill_h - 8.0).max(screen.top() + 8.0)
        },
        ppp,
    );

    let dir_prefix = match (prog.direction, prog.kind) {
        (crate::clipboard::TransferDirection::Upload, crate::clipboard::TransferKind::Image) => {
            "发送图片"
        }
        (crate::clipboard::TransferDirection::Upload, crate::clipboard::TransferKind::Files) => {
            "发送文件"
        }
        (crate::clipboard::TransferDirection::Download, crate::clipboard::TransferKind::Image) => {
            "接收图片"
        }
        (crate::clipboard::TransferDirection::Download, crate::clipboard::TransferKind::Files) => {
            "接收文件"
        }
    };
    let ratio = if prog.completed {
        1.0
    } else if prog.total_bytes > 0 {
        (prog.transferred_bytes as f32 / prog.total_bytes as f32).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let (ic, accent_col, right_txt) = if let Some(err) = &prog.error {
        (Icon::Alert, RED(), truncate_chars(err, 14))
    } else if prog.completed {
        (Icon::Check, GREEN(), "已同步 · 可粘贴".to_string())
    } else {
        let col = match prog.direction {
            crate::clipboard::TransferDirection::Upload => ACCENT(),
            crate::clipboard::TransferDirection::Download => CYAN(),
        };
        let pct = (ratio * 100.0).round() as u32;
        (
            Icon::Copy,
            col,
            format!("{} · {pct}%", format_short_bytes(prog.transferred_bytes)),
        )
    };

    let pill_id = Id::new("remote_hud_clipboard_pill");
    let anim_ratio = ctx.animate_value_with_time(
        pill_id.with(("ratio", prog.transfer_id)),
        ratio,
        0.08,
    );

    egui::Area::new(pill_id)
        .order(Order::Foreground)
        .fixed_pos(pos2(px, py))
        .interactable(false)
        .show(ctx, |ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(pill_w, pill_h), Sense::hover());
            let p = ui.painter();
            let shadow = Shadow {
                offset: vec2(0.0, 6.0),
                blur: 18.0,
                spread: 0.0,
                color: Color32::from_black_alpha(shadow_alpha(95)),
            };
            let rounding = Rounding::same(11.0);
            p.add(Shape::mesh(shadow.tessellate(rect, rounding)));
            p.rect(
                rect,
                rounding,
                glass(if is_light() { 236 } else { 234 }),
                Stroke::new(1.0_f32, glass_stroke()),
            );

            let top_cy = snap_px(rect.top() + 14.0, ppp);
            icons::paint(
                p,
                Rect::from_center_size(pos2(rect.left() + 16.0, top_cy), Vec2::splat(13.0)),
                ic,
                accent_col,
            );

            let right_font = if prog.completed || prog.error.is_some() {
                semibold(11.0)
            } else {
                mono(11.0)
            };
            let right_col = if prog.completed || prog.error.is_some() {
                accent_col
            } else {
                TEXT_2()
            };
            let rg = p.layout_no_wrap(right_txt, right_font, right_col);
            let rx = snap_px(rect.right() - 12.0 - rg.size().x, ppp);
            p.galley(
                pos2(rx, snap_px(top_cy - rg.size().y * 0.5, ppp)),
                rg.clone(),
                right_col,
            );

            let title_x = rect.left() + 28.0;
            let max_title_w = (rx - title_x - 8.0).max(40.0);
            let full_title = format!("{dir_prefix} · {}", prog.label);
            let tg = widgets::galley_truncated(p, &full_title, semibold(11.5), TEXT(), max_title_w);
            p.galley(
                pos2(snap_px(title_x, ppp), snap_px(top_cy - tg.size().y * 0.5, ppp)),
                tg,
                TEXT(),
            );

            // 底部 3px 丝滑进度条轨道
            let track = Rect::from_min_max(
                pos2(rect.left() + 12.0, rect.bottom() - 6.5),
                pos2(rect.right() - 12.0, rect.bottom() - 3.5),
            );
            p.rect_filled(track, Rounding::same(1.5), alpha(TEXT(), 26));
            let fill_w = (track.width() * anim_ratio.clamp(0.0, 1.0)).max(if anim_ratio > 0.01 {
                4.0
            } else {
                0.0
            });
            if fill_w > 0.0 {
                let fill_rect =
                    Rect::from_min_size(track.min, vec2(fill_w.min(track.width()), track.height()));
                p.rect_filled(fill_rect, Rounding::same(1.5), accent_col);
            }
        });
}

fn standard_cursor_to_egui(kind: StandardCursor) -> CursorIcon {
    match kind {
        StandardCursor::Default => CursorIcon::Default,
        StandardCursor::Text => CursorIcon::Text,
        StandardCursor::Pointer => CursorIcon::PointingHand,
        StandardCursor::Wait => CursorIcon::Wait,
        StandardCursor::Progress => CursorIcon::Progress,
        StandardCursor::Crosshair => CursorIcon::Crosshair,
        StandardCursor::Move => CursorIcon::Move,
        StandardCursor::NotAllowed => CursorIcon::NotAllowed,
        StandardCursor::Help => CursorIcon::Help,
        StandardCursor::ResizeEw => CursorIcon::ResizeHorizontal,
        StandardCursor::ResizeNs => CursorIcon::ResizeVertical,
        StandardCursor::ResizeNwse => CursorIcon::ResizeNwSe,
        StandardCursor::ResizeNesw => CursorIcon::ResizeNeSw,
        StandardCursor::Grab => CursorIcon::Grab,
        StandardCursor::Grabbing => CursorIcon::Grabbing,
        StandardCursor::VerticalText => CursorIcon::VerticalText,
        StandardCursor::AllScroll => CursorIcon::AllScroll,
        StandardCursor::ZoomIn => CursorIcon::ZoomIn,
        StandardCursor::ZoomOut => CursorIcon::ZoomOut,
    }
}

fn apply_remote_cursor(
    ctx: &egui::Context,
    info: &ConnectedSessionInfo,
    ui_state: &mut UiLocalState,
) {
    if ctx.is_pointer_over_area() || ui_state.hud.dragging {
        return;
    }

    if ui_state.pan_mode {
        ctx.set_cursor_icon(if ui_state.middle_dragging {
            CursorIcon::Grabbing
        } else {
            CursorIcon::Grab
        });
        return;
    }

    match &info.remote_cursor {
        ResolvedCursor::Standard(kind) => {
            ctx.set_cursor_icon(standard_cursor_to_egui(*kind));
        }
        ResolvedCursor::Hidden => {
            if info.host_os == PlatformOs::MacOs || !ui_state.focused || info.view_only {
                // 兼容尚未升级的旧版 macOS 被控端，并避免未聚焦/仅观看状态下本地指针在画布上消失
                ctx.set_cursor_icon(CursorIcon::Default);
            } else {
                ctx.set_cursor_icon(CursorIcon::None);
            }
        }
        ResolvedCursor::Custom(custom) => {
            let need_upload = ui_state
                .custom_cursor_tex
                .as_ref()
                .map(|(id, _)| *id != custom.id)
                .unwrap_or(true);
            if need_upload {
                let img = egui::ColorImage::from_rgba_unmultiplied(
                    [custom.width as usize, custom.height as usize],
                    &custom.rgba,
                );
                let tex = ctx.load_texture(
                    format!("remote_cursor_{:016x}", custom.id),
                    img,
                    egui::TextureOptions::LINEAR,
                );
                ui_state.custom_cursor_tex = Some((custom.id, tex));
            }
            let ppp = ctx.pixels_per_point().max(0.5);
            let pointer_pt = ui_state
                .pointer_px
                .map(|(px, py)| pos2(px as f32 / ppp, py as f32 / ppp))
                .or_else(|| ctx.input(|i| i.pointer.hover_pos()));
            let default_scale = if info.host_os == PlatformOs::MacOs && info.desktop_size.0 >= 2560 {
                2.0
            } else {
                1.0
            };
            let host_scale = info
                .display_state
                .as_ref()
                .map(|d| (d.current_scale_percent as f32 / 100.0).clamp(1.0, 3.0))
                .unwrap_or(default_scale);
            if let (Some((_, tex)), Some(pt), Some(([sw, sh], [hx, hy]))) = (
                &ui_state.custom_cursor_tex,
                pointer_pt,
                custom.logical_layout(host_scale),
            ) {
                ctx.set_cursor_icon(CursorIcon::None);
                let min_pos = pos2(
                    ((pt.x - hx) * ppp).round() / ppp,
                    ((pt.y - hy) * ppp).round() / ppp,
                );
                let rect = Rect::from_min_size(min_pos, vec2(sw, sh));
                let painter = ctx.layer_painter(egui::LayerId::new(
                    Order::Tooltip,
                    Id::new("remote_custom_cursor_overlay"),
                ));
                painter.image(
                    tex.id(),
                    rect,
                    Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            } else {
                ctx.set_cursor_icon(CursorIcon::Default);
            }
        }
    }
}

#[inline]
fn snap_px(v: f32, ppp: f32) -> f32 {
    (v * ppp).round() / ppp
}

fn compute_hud_pos(
    screen: Rect,
    custom: Option<Pos2>,
    dock_edge: HudDockEdge,
    expanded: bool,
    size: Vec2,
    ppp: f32,
) -> Pos2 {
    let top_gap = if expanded { 8.0 } else { 4.0 };
    let raw = match (custom, dock_edge) {
        (None, _) => Pos2::new(screen.center().x - size.x * 0.5, screen.top() + top_gap),
        (Some(p), HudDockEdge::Right) => Pos2::new(screen.right() - size.x - 6.0, p.y),
        (Some(p), HudDockEdge::Left) => Pos2::new(screen.left() + 6.0, p.y),
        (Some(p), HudDockEdge::Top) => Pos2::new(p.x, screen.top() + top_gap),
        (Some(p), HudDockEdge::Floating) => p,
    };
    clamp_hud_pos(screen, raw, size, ppp)
}

fn clamp_hud_pos(screen: Rect, pos: Pos2, size: Vec2, ppp: f32) -> Pos2 {
    let min_x = screen.left() + 6.0;
    let max_x = (screen.right() - size.x - 6.0).max(min_x);
    let min_y = screen.top() + 4.0;
    let max_y = (screen.bottom() - size.y - 6.0).max(min_y);
    Pos2::new(
        snap_px(pos.x.clamp(min_x, max_x), ppp),
        snap_px(pos.y.clamp(min_y, max_y), ppp),
    )
}

/// 拖拽松手后的边缘磁吸计算（贴顶自动居中/贴边，贴左/右自动切换紧凑角落停靠胶囊）
pub(crate) fn snap_hud_to_edge(
    screen: Rect,
    pos: Pos2,
    size: Vec2,
    ppp: f32,
) -> (Option<Pos2>, HudDockEdge) {
    const SNAP_THRESHOLD: f32 = 28.0;
    const TOP_CENTER_MAGNET: f32 = 72.0;

    let clamped = clamp_hud_pos(screen, pos, size, ppp);
    if clamped.y <= screen.top() + SNAP_THRESHOLD {
        let center_dx = ((clamped.x + size.x * 0.5) - screen.center().x).abs();
        if center_dx <= TOP_CENTER_MAGNET {
            return (None, HudDockEdge::Top);
        }
        return (
            Some(Pos2::new(clamped.x, snap_px(screen.top() + 4.0, ppp))),
            HudDockEdge::Top,
        );
    }
    if clamped.x <= screen.left() + SNAP_THRESHOLD {
        return (
            Some(Pos2::new(snap_px(screen.left() + 6.0, ppp), clamped.y)),
            HudDockEdge::Left,
        );
    }
    if clamped.x + size.x >= screen.right() - SNAP_THRESHOLD {
        return (
            Some(Pos2::new(
                snap_px((screen.right() - size.x - 6.0).max(screen.left() + 6.0), ppp),
                clamped.y,
            )),
            HudDockEdge::Right,
        );
    }
    (Some(clamped), HudDockEdge::Floating)
}

fn paint_drag_grip(ui: &mut Ui, dragging: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(18.0, 30.0), Sense::click_and_drag());
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        let col = if dragging {
            ACCENT_TEXT()
        } else if hovered {
            TEXT_2()
        } else {
            TEXT_3()
        };
        icons::paint(
            ui.painter(),
            Rect::from_center_size(rect.center(), Vec2::splat(14.0)),
            Icon::Grip,
            col,
        );
    }
    if dragging {
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
    } else if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::Grab);
    }
    resp.on_hover_text("拖拽自由移动并自动贴边吸附 · 双击回到顶部居中")
}

/// 贴左右侧边收起态：紧凑角落延迟胶囊（`● 8ms ▾`，取消原侧边圆形悬浮球）
fn render_collapsed_corner_pill(
    ui: &mut Ui,
    info: &ConnectedSessionInfo,
    link_col: Color32,
    rtt_col: Color32,
    dragging: bool,
) -> Response {
    let p = ui.painter();
    let rtt_g = p.layout_no_wrap(format!("{:.0}ms", info.rtt_ms), mono(11.0), rtt_col);
    let loss_g = (info.telemetry.loss_rate_pct >= 0.5).then(|| {
        p.layout_no_wrap(
            format!("{:.1}%", info.telemetry.loss_rate_pct),
            mono(10.5),
            loss_color(info.telemetry.loss_rate_pct),
        )
    });

    let mut w = 6.0 + 7.0 + 5.0 + rtt_g.size().x + 5.0 + 12.0 + 4.0;
    if let Some(lg) = &loss_g {
        w += 5.0 + lg.size().x;
    }

    let (rect, resp) = ui.allocate_exact_size(vec2(w, 20.0), Sense::click_and_drag());
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if hovered {
            p.rect_filled(rect, Rounding::same(10.0), hl(14));
        }
        let cy = rect.center().y;
        let mut x = rect.left() + 6.0;
        let dot_col = if info.telemetry.loss_rate_pct >= 3.0 {
            RED()
        } else if info.telemetry.loss_rate_pct >= 1.0 {
            AMBER()
        } else {
            link_col
        };
        widgets::glow_dot(ui, Pos2::new(x + 3.0, cy), 3.0, dot_col, false);
        x += 11.0;

        p.galley(Pos2::new(x, cy - rtt_g.size().y * 0.5), rtt_g.clone(), rtt_col);
        x += rtt_g.size().x;

        if let Some(lg) = loss_g {
            x += 5.0;
            let lc = loss_color(info.telemetry.loss_rate_pct);
            p.galley(Pos2::new(x, cy - lg.size().y * 0.5), lg.clone(), lc);
            x += lg.size().x;
        }

        icons::paint(
            p,
            Rect::from_center_size(Pos2::new(x + 11.0, cy), Vec2::splat(11.5)),
            Icon::ChevronDown,
            if hovered { rtt_col } else { TEXT_2() },
        );
    }
    if dragging {
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
    } else if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.on_hover_text("点击展开控制中心 · 拖拽可贴边停靠 · 双击回到顶部居中")
}

/// 贴顶 / 悬浮收起态：超薄 22px 胶囊（不遮挡浏览器标签页，整条可直接点击展开或拖拽贴边）
fn render_collapsed_pill(
    ui: &mut Ui,
    info: &ConnectedSessionInfo,
    link_short: &str,
    link_col: Color32,
    rtt_col: Color32,
    dragging: bool,
) -> Response {
    let p = ui.painter();
    let link_g = p.layout_no_wrap(link_short.to_string(), semibold(11.0), link_col);
    let rtt_g = p.layout_no_wrap(format!("{:.0}ms", info.rtt_ms), mono(11.0), rtt_col);
    let fps_g = p.layout_no_wrap(format!("{:.0}fps", info.fps), mono(11.0), TEXT_2());
    let loss_g = (info.telemetry.loss_rate_pct >= 0.5).then(|| {
        p.layout_no_wrap(
            format!("{:.1}%", info.telemetry.loss_rate_pct),
            mono(10.5),
            loss_color(info.telemetry.loss_rate_pct),
        )
    });

    let mut w = 8.0 + 7.0 + 5.0 + link_g.size().x + 6.0 + rtt_g.size().x + 6.0 + fps_g.size().x;
    if let Some(lg) = &loss_g {
        w += 6.0 + lg.size().x;
    }
    w += 5.0 + 12.0 + 4.0;

    let (rect, resp) = ui.allocate_exact_size(vec2(w, 20.0), Sense::click_and_drag());
    let hovered = resp.hovered();

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if hovered {
            p.rect_filled(rect, Rounding::same(10.0), hl(14));
        }
        let cy = rect.center().y;
        let mut x = rect.left() + 6.0;
        widgets::glow_dot(ui, Pos2::new(x + 3.0, cy), 3.0, link_col, false);
        x += 11.0;

        p.galley(Pos2::new(x, cy - link_g.size().y * 0.5), link_g.clone(), link_col);
        x += link_g.size().x + 6.0;

        p.galley(Pos2::new(x, cy - rtt_g.size().y * 0.5), rtt_g.clone(), rtt_col);
        x += rtt_g.size().x + 6.0;

        p.galley(Pos2::new(x, cy - fps_g.size().y * 0.5), fps_g.clone(), TEXT_2());
        x += fps_g.size().x;

        if let Some(lg) = loss_g {
            x += 6.0;
            let lc = loss_color(info.telemetry.loss_rate_pct);
            p.galley(Pos2::new(x, cy - lg.size().y * 0.5), lg.clone(), lc);
            x += lg.size().x;
        }

        icons::paint(
            p,
            Rect::from_center_size(Pos2::new(x + 11.0, cy), Vec2::splat(11.5)),
            Icon::ChevronDown,
            if hovered { rtt_col } else { TEXT_2() },
        );
    }
    if dragging {
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
    } else if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.on_hover_text("点击展开控制中心 · 拖拽可贴边停靠 · 双击回顶部居中")
}

/// 精简遥测胶囊簇（链路光点 + 链路简称 + 信号柱 + 延迟 + 异常丢包徽标 + 帧率 + 箭头）
fn render_telemetry_cluster(
    ui: &mut Ui,
    info: &ConnectedSessionInfo,
    link_short: &str,
    link_col: Color32,
    rtt_col: Color32,
    rtt_bars: u8,
    stats_open: bool,
) -> Response {
    let p = ui.painter();
    let link_g = p.layout_no_wrap(link_short.to_string(), semibold(11.5), link_col);
    let rtt_txt = format!("{:.1}ms", info.rtt_ms);
    let rtt_g = p.layout_no_wrap(rtt_txt, mono(11.5), rtt_col);
    let fps_txt = format!("{:.0} FPS", info.fps);
    let fps_g = p.layout_no_wrap(fps_txt, mono(11.5), TEXT_2());
    let loss_g = (info.telemetry.loss_rate_pct >= 0.5).then(|| {
        p.layout_no_wrap(
            format!("{:.1}%", info.telemetry.loss_rate_pct),
            mono(11.0),
            loss_color(info.telemetry.loss_rate_pct),
        )
    });

    let mut total_w = 10.0
        + 8.0 // dot
        + 6.0
        + link_g.size().x
        + 7.0
        + 14.0 // signal bars
        + 6.0
        + rtt_g.size().x
        + 7.0
        + fps_g.size().x
        + 6.0
        + 13.0 // chevron
        + 10.0;
    if let Some(lg) = &loss_g {
        total_w += 7.0 + lg.size().x;
    }

    let (rect, resp) = ui.allocate_exact_size(vec2(total_w, 30.0), Sense::click());
    let hovered = resp.hovered();
    let ht = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("tel_hov"), hovered, 0.12);

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let rest_a = if is_light() { 15.0 } else { 16.0 };
        let bg = if stats_open {
            alpha(TEXT(), (rest_a + 14.0) as u8)
        } else {
            alpha(TEXT(), (rest_a + 10.0 * ht) as u8)
        };
        p.rect_filled(rect, Rounding::same(15.0), bg);

        let cy = rect.center().y;
        let mut x = rect.left() + 10.0;

        widgets::glow_dot(ui, Pos2::new(x + 4.0, cy), 3.8, link_col, false);
        x += 14.0;

        p.galley(Pos2::new(x, cy - link_g.size().y * 0.5), link_g.clone(), link_col);
        x += link_g.size().x + 7.0;

        icons::signal_bars(
            p,
            Rect::from_min_size(Pos2::new(x, cy - 5.0), vec2(14.0, 10.0)),
            rtt_bars,
            link_col,
            alpha(link_col, 64),
        );
        x += 20.0;

        p.galley(Pos2::new(x, cy - rtt_g.size().y * 0.5), rtt_g.clone(), rtt_col);
        x += rtt_g.size().x + 7.0;

        if let Some(lg) = loss_g {
            let lc = loss_color(info.telemetry.loss_rate_pct);
            p.galley(Pos2::new(x, cy - lg.size().y * 0.5), lg.clone(), lc);
            x += lg.size().x + 7.0;
        }

        p.galley(Pos2::new(x, cy - fps_g.size().y * 0.5), fps_g.clone(), TEXT_2());
        x += fps_g.size().x + 6.0;

        icons::paint(
            p,
            Rect::from_center_size(Pos2::new(x + 6.5, cy), Vec2::splat(13.0)),
            if stats_open {
                Icon::ChevronUp
            } else {
                Icon::ChevronDown
            },
            TEXT_2(),
        );
    }

    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

/// 严格对齐 `.hc` / `.hc.q` / `.hc.ctl` / `.hc.ic`：30px 高、15px 圆角、无冗余描边
fn hud_chip_btn(
    ui: &mut Ui,
    icon: Icon,
    label: Option<&str>,
    tinted_bg: bool,
    fg_override: Option<Color32>,
) -> Response {
    let icon_sz = 14.0;
    let strong = tinted_bg || fg_override.is_some();
    let galley = label.map(|s| {
        ui.painter().layout_no_wrap(
            s.to_string(),
            if strong { semibold(12.0) } else { font(12.0) },
            Color32::PLACEHOLDER,
        )
    });
    let w = match &galley {
        Some(g) => 10.0 + icon_sz + 6.0 + g.size().x + 10.0,
        None => 30.0,
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 30.0), Sense::click());
    let hovered = resp.hovered();
    let ht = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("chip_hov"), hovered, 0.12);

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let rounding = Rounding::same(15.0);
        let base_fg = fg_override.unwrap_or_else(|| mix(TEXT_2(), TEXT(), ht));
        let fill = if tinted_bg {
            let tint = fg_override.unwrap_or(ACCENT_TEXT());
            alpha(tint, ((if is_light() { 28.0 } else { 32.0 }) + 16.0 * ht) as u8)
        } else {
            hl((ht * 16.0) as u8)
        };
        p.rect_filled(rect, rounding, fill);

        let cy = rect.center().y;
        if let Some(g) = galley {
            let x = rect.left() + 10.0;
            icons::paint(
                p,
                Rect::from_center_size(Pos2::new(x + icon_sz * 0.5, cy), Vec2::splat(icon_sz)),
                icon,
                base_fg,
            );
            p.galley(
                Pos2::new(x + icon_sz + 6.0, cy - g.size().y * 0.5),
                g,
                base_fg,
            );
        } else {
            icons::paint(
                p,
                Rect::from_center_size(rect.center(), Vec2::splat(icon_sz)),
                icon,
                base_fg,
            );
        }
    }

    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

fn hud_v_divider(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(9.0, 22.0), Sense::hover());
    let ppp = ui.ctx().pixels_per_point().max(1.0);
    let x = ((rect.center().x * ppp).floor() + 0.5) / ppp;
    ui.painter().line_segment(
        [
            Pos2::new(x, snap_px(rect.center().y - 9.0, ppp)),
            Pos2::new(x, snap_px(rect.center().y + 9.0, ppp)),
        ],
        Stroke::new(1.0 / ppp, BORDER()),
    );
}

/// 右下角网络 OSD 底部留白（避开远端 Windows 48px 任务栏/系统托盘/时钟区）
pub(crate) const NET_OVERLAY_BOTTOM_MARGIN: f32 = 56.0;

/// 计算右下角纯叠加网络状态 OSD 坐标（位于远端任务栏上方、贴近右缘，绝不挡时钟/托盘或顶部控制条）
pub(crate) fn compute_net_overlay_pos(
    screen: Rect,
    overlay_size: Vec2,
    ppp: f32,
) -> Pos2 {
    let min_x = screen.left() + 8.0;
    let max_x = (screen.right() - overlay_size.x - 10.0).max(min_x);
    let min_y = screen.top() + 8.0;
    let max_y = (screen.bottom() - overlay_size.y - NET_OVERLAY_BOTTOM_MARGIN).max(min_y);
    Pos2::new(snap_px(max_x, ppp), snap_px(max_y, ppp))
}

/// UU 远程同款：右下角任务栏上方超紧凑双行纯叠加（OSD）网络与性能监控角标
///
/// 通过 `ctx.layer_painter` 直接绘制，不创建任何 `egui::Area` 或交互热区：
/// - 超窄双行微缩排布，抬高 56px 完整避开远端任务栏与托盘时钟
/// - 默认 50% 柔烟磨砂半透底衬（支持 20%~80% 自定义调节）+ 11pt / 10pt 低饱和清晰字
/// - 100% 鼠标穿透（点击、拖拽、滚轮均直接作用于底层远端画面）
#[allow(clippy::too_many_arguments)]
fn render_always_on_net_overlay(
    ctx: &egui::Context,
    overlay_id: Id,
    screen: Rect,
    info: &ConnectedSessionInfo,
    link_short: &str,
    ppp: f32,
    scrim_ratio: f32,
) -> Rect {
    let p = ctx.layer_painter(egui::LayerId::new(Order::Foreground, overlay_id));
    paint_net_overlay_with_scrim(ctx, &p, overlay_id, screen, info, link_short, ppp, scrim_ratio)
}

#[allow(dead_code, clippy::too_many_arguments)]
pub(crate) fn paint_net_overlay_with_scrim(
    ctx: &egui::Context,
    p: &egui::Painter,
    overlay_id: Id,
    screen: Rect,
    info: &ConnectedSessionInfo,
    link_short: &str,
    ppp: f32,
    scrim_ratio: f32,
) -> Rect {
    let frm_ms = info.telemetry.decode_ms;
    let loss_pct = info.telemetry.loss_rate_pct;

    // 低饱和克制色板：健康态使用柔和白银 + 低饱和雾青/灰绿；仅明显波动或丢包时温和提示
    let osd_neutral = Color32::from_rgb(238, 242, 248);
    let osd_subtle = Color32::from_rgb(208, 216, 228);
    let osd_sage = Color32::from_rgb(154, 206, 186);
    let osd_slate_cyan = Color32::from_rgb(158, 206, 226);
    let osd_amber = Color32::from_rgb(228, 192, 128);
    let osd_coral = Color32::from_rgb(228, 146, 146);

    let osd_link_col = match info.link_mode {
        LinkMode::LanDirect => osd_slate_cyan,
        LinkMode::P2pDirect => osd_sage,
        LinkMode::MeshRelay { .. } | LinkMode::CloudRelay { .. } => osd_amber,
        LinkMode::Connecting => osd_subtle,
    };
    let osd_rtt_col = if info.rtt_ms < 60.0 {
        osd_neutral
    } else if info.rtt_ms < 100.0 {
        osd_amber
    } else {
        osd_coral
    };
    let osd_frm_col = if frm_ms < 18.0 {
        osd_subtle
    } else if frm_ms < 30.0 {
        osd_amber
    } else {
        osd_coral
    };
    let osd_loss_col = if loss_pct < 0.5 {
        osd_subtle
    } else if loss_pct < 3.0 {
        osd_amber
    } else {
        osd_coral
    };

    let rtt_txt = if info.rtt_ms < 10.0 {
        format!("{:.1}ms", info.rtt_ms)
    } else {
        format!("{:.0}ms", info.rtt_ms)
    };
    let row1: [(String, Color32, egui::FontId); 3] = [
        (link_short.to_string(), osd_link_col, semibold(11.0)),
        (rtt_txt, osd_rtt_col, mono(11.0)),
        (format!("{:.0}fps", info.fps), osd_neutral, mono(11.0)),
    ];

    let mut row2: Vec<(String, Color32, egui::FontId)> = Vec::with_capacity(3);
    row2.push((format!("解{:.1}ms", frm_ms), osd_frm_col, mono(10.0)));
    if loss_pct >= 0.5 {
        row2.push((format!("丢{:.1}%", loss_pct), osd_loss_col, mono(10.0)));
    }
    row2.push((format_compact_rate(info.mbps), osd_subtle, mono(10.0)));

    let pad_x = 8.0;
    let pad_y = 4.5;
    let gap_x = 6.5;
    let dot_slot = 10.0;
    let row_gap = 2.0;

    let measure_row = |items: &[(String, Color32, egui::FontId)]| -> (Vec<f32>, f32, f32) {
        let mut ws = Vec::with_capacity(items.len());
        let mut total = 0.0_f32;
        let mut max_h = 0.0_f32;
        for (i, (txt, col, f)) in items.iter().enumerate() {
            let g = p.layout_no_wrap(txt.clone(), f.clone(), *col);
            ws.push(g.size().x);
            total += g.size().x;
            max_h = max_h.max(g.size().y);
            if i > 0 {
                total += gap_x;
            }
        }
        (ws, total, max_h)
    };

    let (r1_ws, r1_w, r1_h) = measure_row(&row1);
    let (r2_ws, r2_w, r2_h) = measure_row(&row2);

    let content_w = (dot_slot + r1_w).max(r2_w);
    let size = vec2(
        (pad_x * 2.0 + content_w).ceil(),
        (pad_y * 2.0 + r1_h + row_gap + r2_h).ceil(),
    );
    let pos = compute_net_overlay_pos(screen, size, ppp);
    let rect = Rect::from_min_size(pos, size);

    // 恒定半透明柔烟质感（无需悬停才变透）；仅当指针正好落在角标内时再轻柔淡化便于看清下方点击点
    let pointer_over = ctx
        .input(|i| i.pointer.hover_pos())
        .map(|pt| rect.contains(pt))
        .unwrap_or(false);
    let vis = ctx.animate_value_with_time(
        overlay_id.with("osd_alpha"),
        if pointer_over { 0.42 } else { 1.0 },
        0.16,
    );

    let scale_c = |c: Color32, base_a: f32| -> Color32 {
        Color32::from_rgba_unmultiplied(
            c.r(),
            c.g(),
            c.b(),
            (base_a * vis).round().clamp(0.0, 255.0) as u8,
        )
    };

    // 柔烟磨砂半透底 + 极细淡边（底衬透明度按 scrim_ratio 线性调节）
    let ratio = scrim_ratio.clamp(0.0, 1.0);
    let scrim = Color32::from_rgba_unmultiplied(
        16,
        20,
        28,
        ((255.0 * ratio) * vis).round().clamp(0.0, 255.0) as u8,
    );
    let border_base = (38.0 * ratio).clamp(0.0, 32.0);
    let stroke_col = Color32::from_rgba_unmultiplied(
        255,
        255,
        255,
        (border_base * vis).round().clamp(0.0, 255.0) as u8,
    );
    p.rect(
        rect,
        Rounding::same(6.0),
        scrim,
        Stroke::new(1.0 / ppp, stroke_col),
    );

    let shadow_col = Color32::from_rgba_unmultiplied(
        8,
        10,
        16,
        (108.0 * vis).round().clamp(0.0, 255.0) as u8,
    );

    let paint_clean = |x: f32, cy: f32, txt: String, f: egui::FontId, fg: Color32| {
        let g = p.layout_no_wrap(txt.clone(), f.clone(), fg);
        let ty = cy - g.size().y * 0.5;
        let sg = p.layout_no_wrap(txt, f, shadow_col);
        p.galley(Pos2::new(x + 0.5, ty + 0.8), sg, shadow_col);
        p.galley(Pos2::new(x, ty), g, fg);
    };

    let fg1_a = 238.0;
    let fg2_a = 218.0;

    // 第一行（右对齐）：● LAN 1.8ms 60fps
    let r1_cy = rect.top() + pad_y + r1_h * 0.5;
    let mut x1 = rect.right() - pad_x - (dot_slot + r1_w);
    let dot_col = if loss_pct >= 3.0 || info.rtt_ms >= 120.0 {
        osd_coral
    } else if loss_pct >= 1.0 || info.rtt_ms >= 60.0 {
        osd_amber
    } else {
        osd_link_col
    };
    p.circle_filled(Pos2::new(x1 + 2.8, r1_cy), 2.4, scale_c(dot_col, fg1_a));
    x1 += dot_slot;

    for (i, ((txt, col, f), gw)) in row1.into_iter().zip(r1_ws).enumerate() {
        if i > 0 {
            x1 += gap_x;
        }
        paint_clean(x1, r1_cy, txt, f, scale_c(col, fg1_a));
        x1 += gw;
    }

    // 第二行（右对齐）：解2.1ms [丢1.2%] 38.4M
    let r2_cy = rect.top() + pad_y + r1_h + row_gap + r2_h * 0.5;
    let mut x2 = rect.right() - pad_x - r2_w;
    for (i, ((txt, col, f), gw)) in row2.into_iter().zip(r2_ws).enumerate() {
        if i > 0 {
            x2 += gap_x;
        }
        paint_clean(x2, r2_cy, txt, f, scale_c(col, fg2_a));
        x2 += gw;
    }

    rect
}

/// 实时网络与性能监控浮层（376px 宽：RTT + 码率/丢包双趋势图 + 2×4 核心指标 + 智能诊断与一键调画质）
#[allow(clippy::too_many_arguments)]
fn render_stats_popover(
    ctx: &egui::Context,
    popover_id: Id,
    screen: Rect,
    hud_rect: Rect,
    info: &ConnectedSessionInfo,
    link_full: &str,
    link_col: Color32,
    rtt_col: Color32,
    ui_state: &mut UiLocalState,
) {
    let pop_w = 376.0;
    let est_h = ctx
        .data(|d| d.get_temp::<Rect>(popover_id.with("rect")))
        .map(|r| r.height())
        .unwrap_or(420.0);
    let place_above = hud_rect.bottom() + 8.0 + est_h > screen.bottom() - 8.0
        && hud_rect.top() - 8.0 - est_h >= screen.top() + 6.0;
    let ppp = ctx.pixels_per_point().max(1.0);
    let ideal_x = if hud_rect.center().x > screen.center().x + 120.0 {
        hud_rect.right() - pop_w
    } else {
        hud_rect.left()
    };
    let px = snap_px(
        ideal_x.clamp(
            screen.left() + 8.0,
            (screen.right() - pop_w - 8.0).max(screen.left() + 8.0),
        ),
        ppp,
    );
    let py = snap_px(
        if place_above {
            (hud_rect.top() - est_h - 8.0).max(screen.top() + 6.0)
        } else {
            hud_rect.bottom() + 8.0
        },
        ppp,
    );

    let mut pop_rect = Rect::from_min_size(pos2(px, py), vec2(pop_w, est_h));

    egui::Area::new(popover_id)
        .order(Order::Foreground)
        .fixed_pos(pos2(px, py))
        .show(ctx, |ui| {
            let inner_w = pop_w - 28.0; // 348px
            let mut prep = Frame::none()
                .fill(SURFACE())
                .stroke(Stroke::new(1.0_f32, BORDER_STRONG()))
                .rounding(Rounding::same(14.0))
                .shadow(modal_shadow())
                .inner_margin(Margin::same(14.0))
                .begin(ui);

            prep.content_ui.set_width(inner_w);
            prep.content_ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = 9.0;

                // 页头：实时网络监控 + 链路胶囊 + 「常驻显示」快速开关 + 关闭
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if widgets::icon_button(ui, Icon::Close, 22.0, TEXT_3(), false).clicked() {
                            ui_state.hud.show_stats = false;
                        }
                        if compact_pill_btn(
                            ui,
                            if ui_state.hud.show_net_overlay {
                                "常驻已开"
                            } else {
                                "常驻浮条"
                            },
                            ui_state.hud.show_net_overlay,
                            CYAN(),
                        )
                        .on_hover_text("在画面右下角纯叠加显示极简网络状态（鼠标完全穿透，不遮挡操作）")
                        .clicked()
                        {
                            ui_state.hud.show_net_overlay = !ui_state.hud.show_net_overlay;
                            ui_state.hud.persist_prefs();
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            widgets::text(ui, "网络与性能监控", bold(13.0), TEXT());
                            widgets::badge(ui, Lead::Dot, link_full, link_col);
                        });
                    });
                });

                // 1. RTT 延迟面积折线图（含当前 / 峰值 / 抖动）
                paint_rtt_sparkline(
                    ui,
                    &ui_state.hud.rtt_history,
                    info.rtt_ms,
                    info.telemetry.jitter_ms,
                    link_col,
                );

                // 2. 码率 + 丢包联合迷你趋势图
                paint_bitrate_loss_chart(
                    ui,
                    &ui_state.hud.mbps_history,
                    &ui_state.hud.loss_history,
                    info.mbps,
                    info.telemetry.loss_rate_pct,
                );

                // 3. 2 列 × 4 行核心指标网格（全部为真实 QUIC / 解码测量值）
                let t = &info.telemetry;
                let loss_col = loss_color(t.loss_rate_pct);
                let frm_col = decode_color(t.decode_ms);
                let gap = 7.0;
                let tile_w = (inner_w - gap) * 0.5;
                let target_fps = info
                    .stream_qualities
                    .as_ref()
                    .and_then(|q| q.get(&ui_state.remote_monitor_id.unwrap_or(1)))
                    .map(|q| format!("上限 {} FPS", q.max_fps))
                    .unwrap_or_else(|| "VFR 自适应".to_string());

                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = gap;

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        stat_tile_rich(
                            ui,
                            tile_w,
                            "网络延迟 (RTT)",
                            &format!("{:.1} ms", info.rtt_ms),
                            &format!("抖动 ±{:.1}ms", t.jitter_ms),
                            rtt_col,
                            true,
                        );
                        stat_tile_rich(
                            ui,
                            tile_w,
                            "实时丢包 (Loss)",
                            &format!("{:.1}%", t.loss_rate_pct),
                            if t.host_loss_reported {
                                format!("双向 · 拥塞 {}", t.congestion_delta)
                            } else {
                                format!("拥塞事件 {}", t.congestion_delta)
                            }
                            .as_str(),
                            loss_col,
                            true,
                        );
                    });

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        stat_tile_rich(
                            ui,
                            tile_w,
                            "帧解码耗时 (Frm)",
                            &format!("{:.1} ms", t.decode_ms),
                            if t.decode_ms < 8.0 {
                                "硬件/无损顺畅"
                            } else if t.decode_ms < 20.0 {
                                "负载正常"
                            } else {
                                "解码偏重"
                            },
                            frm_col,
                            true,
                        );
                        stat_tile_rich(
                            ui,
                            tile_w,
                            "渲染帧率 (FPS)",
                            &format!("{:.0} FPS", info.fps),
                            &target_fps,
                            TEXT(),
                            true,
                        );
                    });

                    let up_str = if t.tx_kbps >= 1000.0 {
                        format!("↑ {:.2} Mbps", t.tx_kbps / 1000.0)
                    } else {
                        format!("↑ {:.0} Kbps", t.tx_kbps)
                    };
                    let total_traffic = format_short_bytes(t.total_rx_bytes.saturating_add(t.total_tx_bytes));
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        stat_tile_rich(
                            ui,
                            tile_w,
                            "实时速率",
                            &format!("↓ {:.2} Mbps", info.mbps.max(t.rx_total_mbps)),
                            &up_str,
                            TEXT(),
                            true,
                        );
                        stat_tile_rich(
                            ui,
                            tile_w,
                            "累计流量 / 时长",
                            &total_traffic,
                            &format_duration_hms(t.session_secs),
                            TEXT(),
                            true,
                        );
                    });

                    let res_str = format!("{}×{}", info.desktop_size.0, info.desktop_size.1);
                    let transport_sub = if t.mtu > 0 {
                        format!("MTU {} · {}K", t.mtu, t.cwnd_kb)
                    } else {
                        info.host_ip.clone()
                    };
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        stat_tile_rich(
                            ui,
                            tile_w,
                            "编解码管线",
                            &info.codec_label,
                            &transport_sub,
                            TEXT(),
                            false,
                        );
                        stat_tile_rich(
                            ui,
                            tile_w,
                            "远端分辨率 / 缩放",
                            &res_str,
                            &ui_state.scale_mode.short_label(),
                            TEXT(),
                            true,
                        );
                    });
                });

                // 4. 智能健康诊断条（仿 UU 远程异常排查提示 + 一键跳画质调节）
                let (sev_col, diag_msg, suggest_tune) = evaluate_stream_health(
                    &info.link_mode,
                    info.rtt_ms,
                    t.jitter_ms,
                    t.loss_rate_pct,
                    t.decode_ms,
                );
                Frame::none()
                    .fill(alpha(sev_col, if is_light() { 18 } else { 22 }))
                    .stroke(Stroke::new(1.0_f32, alpha(sev_col, 72)))
                    .rounding(Rounding::same(9.0))
                    .inner_margin(Margin::symmetric(10.0, 7.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if suggest_tune
                                    && compact_pill_btn(ui, "调画质", false, sev_col).clicked()
                                {
                                    ui_state.hud.close_all_popovers();
                                    ui_state.hud.show_display = true;
                                }
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    ui.spacing_mut().item_spacing.x = 7.0;
                                    let (dot_r, _) =
                                        ui.allocate_exact_size(vec2(10.0, 14.0), Sense::hover());
                                    widgets::glow_dot(ui, dot_r.center(), 3.2, sev_col, false);
                                    widgets::para(ui, &diag_msg, font(11.0), sev_col);
                                });
                            });
                        });
                    });
            });

            pop_rect = prep.end(ui).rect;
        });

    ctx.data_mut(|d| d.insert_temp(popover_id.with("rect"), pop_rect));
}

/// UU 远程风格「控制与工具」浮层面板（收纳低频操作与悬浮窗/网络监控持久化偏好）
#[allow(clippy::too_many_arguments)]
fn render_more_popover(
    ctx: &egui::Context,
    popover_id: Id,
    screen: Rect,
    hud_rect: Rect,
    info: &ConnectedSessionInfo,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    let pop_w = 348.0;
    let est_h = ctx
        .data(|d| d.get_temp::<Rect>(popover_id.with("rect")))
        .map(|r| r.height())
        .unwrap_or(360.0);
    let place_above = hud_rect.bottom() + 8.0 + est_h > screen.bottom() - 8.0
        && hud_rect.top() - 8.0 - est_h >= screen.top() + 6.0;
    let ppp = ctx.pixels_per_point().max(1.0);
    let ideal_x = hud_rect.right() - pop_w;
    let px = snap_px(
        ideal_x.clamp(
            screen.left() + 8.0,
            (screen.right() - pop_w - 8.0).max(screen.left() + 8.0),
        ),
        ppp,
    );
    let py = snap_px(
        if place_above {
            (hud_rect.top() - est_h - 8.0).max(screen.top() + 6.0)
        } else {
            hud_rect.bottom() + 8.0
        },
        ppp,
    );

    let mut pop_rect = Rect::from_min_size(pos2(px, py), vec2(pop_w, est_h));

    egui::Area::new(popover_id)
        .order(Order::Foreground)
        .fixed_pos(pos2(px, py))
        .show(ctx, |ui| {
            let inner_w = pop_w - 28.0;
            let mut prep = Frame::none()
                .fill(SURFACE())
                .stroke(Stroke::new(1.0_f32, BORDER_STRONG()))
                .rounding(Rounding::same(14.0))
                .shadow(modal_shadow())
                .inner_margin(Margin::same(14.0))
                .begin(ui);

            prep.content_ui.set_width(inner_w);
            prep.content_ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = 9.0;

                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if widgets::icon_button(ui, Icon::Close, 22.0, TEXT_3(), false).clicked() {
                            ui_state.hud.show_more = false;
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
                            engine.send_input(InputEvent::ReleaseAll);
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
                                engine.send_input(InputEvent::ReleaseAll);
                            }
                            engine.send(EngineCommand::SetViewOnly(next));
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
                            engine.send(EngineCommand::SendSecureAttentionSequence);
                            ui_state.hud.show_more = false;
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
                            ui_state.hud.show_more = false;
                            if can_file {
                                ui_state.request_open_file_transfer = true;
                            } else {
                                ui_state.hud.show_stats = true;
                            }
                        }
                    });
                });

                widgets::divider(ui, 1.0);

                // UU 远程同款悬浮窗与监控持久化开关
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
            });

            pop_rect = prep.end(ui).rect;
        });

    ctx.data_mut(|d| d.insert_temp(popover_id.with("rect"), pop_rect));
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

#[allow(clippy::too_many_arguments)]
fn render_display_popover(
    ctx: &egui::Context,
    popover_id: Id,
    screen: Rect,
    hud_rect: Rect,
    info: &ConnectedSessionInfo,
    local_monitor_px: Option<(u32, u32)>,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    let pop_w = 384.0;
    let est_h = ctx
        .data(|d| d.get_temp::<Rect>(popover_id.with("rect")))
        .map(|r| r.height())
        .unwrap_or(420.0);
    let place_above = hud_rect.bottom() + 8.0 + est_h > screen.bottom() - 8.0
        && hud_rect.top() - 8.0 - est_h >= screen.top() + 6.0;
    let ppp = ctx.pixels_per_point().max(1.0);
    let ideal_x = hud_rect.center().x - pop_w * 0.5;
    let px = snap_px(
        ideal_x.clamp(
            screen.left() + 8.0,
            (screen.right() - pop_w - 8.0).max(screen.left() + 8.0),
        ),
        ppp,
    );
    let py = snap_px(
        if place_above {
            (hud_rect.top() - est_h - 8.0).max(screen.top() + 6.0)
        } else {
            hud_rect.bottom() + 8.0
        },
        ppp,
    );

    let mut pop_rect = Rect::from_min_size(pos2(px, py), vec2(pop_w, est_h));

    egui::Area::new(popover_id)
        .order(Order::Foreground)
        .fixed_pos(pos2(px, py))
        .show(ctx, |ui| {
            let mut prep = Frame::none()
                .fill(SURFACE())
                .stroke(Stroke::new(1.0_f32, BORDER_STRONG()))
                .rounding(Rounding::same(14.0))
                .shadow(modal_shadow())
                .inner_margin(Margin::same(14.0))
                .begin(ui);

            prep.content_ui.set_width(pop_w - 28.0);
            prep.content_ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 10.0;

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
                            ui_state.hud.show_display = false;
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
                                    if compact_pill_btn(ui, &label, already, ACCENT_TEXT())
                                        .clicked()
                                        && !already
                                    {
                                        engine.send(
                                            EngineCommand::SetSecondaryDisplayResolution {
                                                display_id: sec_id,
                                                width: mw,
                                                height: mh,
                                            },
                                        );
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
                    let is_modified = ds.current_width != ds.original_width
                        || ds.current_height != ds.original_height
                        || ds.current_scale_percent != ds.original_scale_percent;

                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if is_modified {
                                if compact_pill_btn(ui, "恢复原设置", false, AMBER()).clicked() {
                                    engine.send(EngineCommand::RestoreRemoteDisplay);
                                }
                            }
                            if let Some((mw, mh)) = local_monitor_px {
                                let label = format!("适配本机 {mw}×{mh}");
                                let already = ds.current_width == mw && ds.current_height == mh;
                                let route_via_vdd =
                                    should_route_match_local_via_vdd(info, ds, (mw, mh));
                                let btn = compact_pill_btn(ui, &label, already, ACCENT_TEXT());
                                if btn.clicked() {
                                    if route_via_vdd {
                                        ui_state.push_session_toast(
                                            format!(
                                                "当前显示器不支持 {mw}×{mh}，正在自动切换至虚拟屏..."
                                            ),
                                            false,
                                        );
                                        engine.send(EngineCommand::VirtualDisplayCommand(
                                            VirtualDisplayAction::EnableExclusive {
                                                width: Some(mw),
                                                height: Some(mh),
                                            },
                                        ));
                                    } else {
                                        engine.send(EngineCommand::SetRemoteDisplayConfig {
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
                                        let active = m.width == ds.current_width
                                            && m.height == ds.current_height;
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
                                                    false,
                                                );
                                            }
                                            engine.send(EngineCommand::SetRemoteDisplayConfig {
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
                                VirtualDisplayMode::AutoFallback => {
                                    ("无头虚拟屏兜底".to_string(), CYAN())
                                }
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
                                    if compact_pill_btn(
                                        ui,
                                        label,
                                        !vdd.driver_installing,
                                        ACCENT_TEXT(),
                                    )
                                    .clicked()
                                    {
                                        engine.send(EngineCommand::VirtualDisplayCommand(
                                            VirtualDisplayAction::InstallDriver,
                                        ));
                                    }
                                });
                            }
                        } else {
                            let is_exclusive = vdd.mode == VirtualDisplayMode::Exclusive;
                            let can_add_ext = vdd.virtual_count < vdd.max_virtual_displays;
                            let has_removable_ext = (vdd.mode == VirtualDisplayMode::Extended
                                && vdd.virtual_count > 0)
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
                                        engine.send(EngineCommand::VirtualDisplayCommand(
                                            VirtualDisplayAction::DisableAll,
                                        ));
                                    } else {
                                        engine.send(EngineCommand::VirtualDisplayCommand(
                                            VirtualDisplayAction::EnableExclusive {
                                                width: local_monitor_px.map(|(w, _)| w),
                                                height: local_monitor_px.map(|(_, h)| h),
                                            },
                                        ));
                                    }
                                }
                                widgets::tip(
                                    r_excl,
                                    "独占干净 SDR 虚拟主屏并临时屏蔽原物理屏/旧屏，自动适配本机分辨率，断开自动恢复",
                                    None,
                                );

                                ui.add_enabled_ui(can_add_ext, |ui| {
                                    let r_add = compact_pill_btn(
                                        ui,
                                        "+ 虚拟副屏",
                                        false,
                                        CYAN(),
                                    );
                                    if r_add.clicked() {
                                        engine.send(EngineCommand::VirtualDisplayCommand(
                                            VirtualDisplayAction::AddExtendedDisplayWithSize {
                                                width: local_monitor_px.map(|(w, _)| w),
                                                height: local_monitor_px.map(|(_, h)| h),
                                            },
                                        ));
                                    }
                                    widgets::tip(
                                        r_add,
                                        "保留主屏不变，动态新增一块虚拟扩展副屏并自动适配本机分辨率（顶部多屏标签可切换或右键独立开窗）",
                                        None,
                                    );
                                });

                                if has_removable_ext {
                                    let r_rm = compact_pill_btn(ui, "移除副屏", false, TEXT_2());
                                    if r_rm.clicked() {
                                        engine.send(EngineCommand::VirtualDisplayCommand(
                                            VirtualDisplayAction::RemoveLastExtendedDisplay,
                                        ));
                                    }
                                }

                                if has_session_vdd {
                                    let r_off =
                                        compact_pill_btn(ui, "恢复原显示器", false, AMBER());
                                    if r_off.clicked() {
                                        engine.send(EngineCommand::VirtualDisplayCommand(
                                            VirtualDisplayAction::DisableAll,
                                        ));
                                    }
                                }

                                if vdd.can_install_driver {
                                    ui.add_enabled_ui(!vdd.driver_installing, |ui| {
                                        let label = if vdd.driver_installing {
                                            "重载驱动中..."
                                        } else {
                                            "修复/重载驱动"
                                        };
                                        let r_fix = compact_pill_btn(
                                            ui,
                                            label,
                                            vdd.driver_installing,
                                            ACCENT_TEXT(),
                                        );
                                        if r_fix.clicked() {
                                            engine.send(EngineCommand::VirtualDisplayCommand(
                                                VirtualDisplayAction::InstallDriver,
                                            ));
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
                                        enabled: auto_vdd,
                                        width: local_monitor_px.map(|(w, _)| w),
                                        height: local_monitor_px.map(|(_, h)| h),
                                    });
                                }
                            }
                        }

                        if let Some(notice) = &vdd.last_notice {
                            let is_warn = notice.starts_with('⚠');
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
                }

                widgets::divider(ui, 1.0);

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
            });

            pop_rect = prep.end(ui).rect;
        });

    ctx.data_mut(|d| d.insert_temp(popover_id.with("rect"), pop_rect));
}

fn render_privacy_popover(
    ctx: &egui::Context,
    popover_id: Id,
    screen: Rect,
    hud_rect: Rect,
    info: &ConnectedSessionInfo,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    let pop_w = 368.0;
    let est_h = ctx
        .data(|d| d.get_temp::<Rect>(popover_id.with("rect")))
        .map(|r| r.height())
        .unwrap_or(280.0);
    let place_above = hud_rect.bottom() + 8.0 + est_h > screen.bottom() - 8.0
        && hud_rect.top() - 8.0 - est_h >= screen.top() + 6.0;
    let ppp = ctx.pixels_per_point().max(1.0);
    let ideal_x = hud_rect.center().x - pop_w * 0.5;
    let px = snap_px(
        ideal_x.clamp(
            screen.left() + 8.0,
            (screen.right() - pop_w - 8.0).max(screen.left() + 8.0),
        ),
        ppp,
    );
    let py = snap_px(
        if place_above {
            (hud_rect.top() - est_h - 8.0).max(screen.top() + 6.0)
        } else {
            hud_rect.bottom() + 8.0
        },
        ppp,
    );

    let mut pop_rect = Rect::from_min_size(pos2(px, py), vec2(pop_w, est_h));

    egui::Area::new(popover_id)
        .order(Order::Foreground)
        .fixed_pos(pos2(px, py))
        .show(ctx, |ui| {
            let mut prep = Frame::none()
                .fill(SURFACE())
                .stroke(Stroke::new(1.0_f32, BORDER_STRONG()))
                .rounding(Rounding::same(14.0))
                .shadow(modal_shadow())
                .inner_margin(Margin::same(14.0))
                .begin(ui);

            prep.content_ui.set_width(pop_w - 28.0);
            prep.content_ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 10.0;

                let (badge_txt, badge_col) = match &info.privacy_state {
                    Some(ps) if ps.privacy_curtain_active => ("物理屏已遮挡", GREEN()),
                    Some(ps) if ps.privacy_curtain_enabled => ("遮罩待命", AMBER()),
                    Some(ps) if ps.auto_lock_on_disconnect => ("断连自动锁屏", CYAN()),
                    _ => ("标准共享", TEXT_3()),
                };

                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if widgets::icon_button(ui, Icon::Close, 22.0, TEXT_3(), false).clicked() {
                            ui_state.hud.show_privacy = false;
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
                                    ui_state.hud.show_privacy = false;
                                    ui_state.request_lock_and_disconnect = true;
                                }
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    widgets::text(
                                        ui,
                                        "离开座位一键收尾",
                                        font(11.5),
                                        TEXT_3(),
                                    );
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
            });

            pop_rect = prep.end(ui).rect;
        });

    ctx.data_mut(|d| d.insert_temp(popover_id.with("rect"), pop_rect));
}

fn compact_pill_btn(ui: &mut Ui, label: &str, active: bool, tint: Color32) -> Response {
    let g = ui.painter().layout_no_wrap(
        label.to_string(),
        if active { semibold(11.0) } else { font(11.0) },
        Color32::PLACEHOLDER,
    );
    let w = (g.size().x + 14.0).max(26.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 24.0), Sense::click());
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let (fill, stroke, txt) = if active {
            (
                alpha(tint, 38),
                Stroke::new(1.0_f32, alpha(tint, 110)),
                tint,
            )
        } else if hovered {
            (RAISED(), Stroke::new(1.0_f32, BORDER_STRONG()), TEXT())
        } else {
            (INSET(), Stroke::new(1.0_f32, BORDER()), TEXT_2())
        };
        p.rect(rect, Rounding::same(7.0), fill, stroke);
        p.galley(
            pos2(
                rect.center().x - g.size().x * 0.5,
                rect.center().y - g.size().y * 0.5,
            ),
            g,
            txt,
        );
    }
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

fn fixed_pill_btn(ui: &mut Ui, width: f32, label: &str, active: bool, tint: Color32) -> Response {
    let g = ui.painter().layout_no_wrap(
        label.to_string(),
        if active { semibold(11.5) } else { font(11.5) },
        Color32::PLACEHOLDER,
    );
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 26.0), Sense::click());
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let (fill, stroke, txt) = if active {
            (
                alpha(tint, 38),
                Stroke::new(1.0_f32, alpha(tint, 110)),
                tint,
            )
        } else if hovered {
            (RAISED(), Stroke::new(1.0_f32, BORDER_STRONG()), TEXT())
        } else {
            (INSET(), Stroke::new(1.0_f32, BORDER()), TEXT_2())
        };
        p.rect(rect, Rounding::same(8.0), fill, stroke);
        p.galley(
            pos2(
                rect.center().x - g.size().x * 0.5,
                rect.center().y - g.size().y * 0.5,
            ),
            g,
            txt,
        );
    }
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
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
                Stroke::new(1.0_f32, if via_vdd { alpha(CYAN(), 120) } else { BORDER_STRONG() }),
                TEXT(),
                if via_vdd { CYAN() } else { TEXT_2() },
            )
        } else {
            (
                INSET(),
                Stroke::new(1.0_f32, BORDER()),
                TEXT_2(),
                if via_vdd { alpha(CYAN(), 210) } else { TEXT_3() },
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

fn paint_rtt_sparkline(
    ui: &mut Ui,
    history: &std::collections::VecDeque<f32>,
    cur_rtt: f64,
    jitter_ms: f64,
    color: Color32,
) {
    let w = ui.available_width();
    let h = 60.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let p = ui.painter();

    p.rect(
        rect,
        Rounding::same(9.0),
        INSET(),
        Stroke::new(1.0_f32, BORDER()),
    );

    let plot = Rect::from_min_max(
        pos2(rect.left() + 2.0, rect.top() + 20.0),
        pos2(rect.right() - 2.0, rect.bottom() - 2.0),
    );

    let peak = history
        .iter()
        .copied()
        .fold(cur_rtt as f32, f32::max)
        .max(0.1);
    let avg = if history.is_empty() {
        cur_rtt as f32
    } else {
        history.iter().copied().sum::<f32>() / history.len() as f32
    };
    let max_val = (peak * 1.45).max(4.0);

    if history.len() >= 2 {
        let n = history.len();
        let pts: Vec<Pos2> = history
            .iter()
            .enumerate()
            .map(|(i, &val)| {
                let x = egui::lerp(plot.left()..=plot.right(), i as f32 / (n - 1) as f32);
                let norm = (val / max_val).clamp(0.0, 1.0);
                let y = egui::lerp(plot.bottom()..=plot.top(), norm);
                pos2(x, y)
            })
            .collect();

        let mut mesh = Mesh::default();
        let fill_top = alpha(color, 72);
        let fill_bot = alpha(color, 0);
        for seg in pts.windows(2) {
            let base = mesh.vertices.len() as u32;
            mesh.colored_vertex(seg[0], fill_top);
            mesh.colored_vertex(seg[1], fill_top);
            mesh.colored_vertex(pos2(seg[0].x, rect.bottom() - 1.0), fill_bot);
            mesh.colored_vertex(pos2(seg[1].x, rect.bottom() - 1.0), fill_bot);
            mesh.add_triangle(base, base + 1, base + 2);
            mesh.add_triangle(base + 1, base + 3, base + 2);
        }
        p.add(Shape::mesh(mesh));
        p.add(Shape::line(pts, Stroke::new(1.6_f32, color)));
    } else {
        let y = plot.center().y;
        p.line_segment(
            [pos2(plot.left(), y), pos2(plot.right(), y)],
            Stroke::new(1.6_f32, color),
        );
    }

    widgets::paint_text(
        p,
        pos2(rect.left() + 8.0, rect.top() + 5.0),
        Align2::LEFT_TOP,
        "RTT 延迟曲线",
        font(10.5),
        TEXT_3(),
    );
    widgets::paint_text(
        p,
        pos2(rect.right() - 8.0, rect.top() + 5.0),
        Align2::RIGHT_TOP,
        &format!("均值 {avg:.1} · 峰值 {peak:.1} · ±{jitter_ms:.1}ms"),
        mono(10.0),
        TEXT_3(),
    );
}

fn paint_bitrate_loss_chart(
    ui: &mut Ui,
    mbps_history: &std::collections::VecDeque<f32>,
    loss_history: &std::collections::VecDeque<f32>,
    cur_mbps: f64,
    cur_loss_pct: f64,
) {
    let w = ui.available_width();
    let h = 42.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let p = ui.painter();

    p.rect(
        rect,
        Rounding::same(9.0),
        INSET(),
        Stroke::new(1.0_f32, BORDER()),
    );

    let plot = Rect::from_min_max(
        pos2(rect.left() + 2.0, rect.top() + 18.0),
        pos2(rect.right() - 2.0, rect.bottom() - 2.0),
    );

    let peak_mbps = mbps_history
        .iter()
        .copied()
        .fold(cur_mbps as f32, f32::max)
        .max(0.5);
    let max_mbps = (peak_mbps * 1.35).max(2.0);
    let col = CYAN();

    if mbps_history.len() >= 2 {
        let n = mbps_history.len();
        let pts: Vec<Pos2> = mbps_history
            .iter()
            .enumerate()
            .map(|(i, &val)| {
                let x = egui::lerp(plot.left()..=plot.right(), i as f32 / (n - 1) as f32);
                let norm = (val / max_mbps).clamp(0.0, 1.0);
                let y = egui::lerp(plot.bottom()..=plot.top(), norm);
                pos2(x, y)
            })
            .collect();

        let mut mesh = Mesh::default();
        let fill_top = alpha(col, 56);
        let fill_bot = alpha(col, 0);
        for seg in pts.windows(2) {
            let base = mesh.vertices.len() as u32;
            mesh.colored_vertex(seg[0], fill_top);
            mesh.colored_vertex(seg[1], fill_top);
            mesh.colored_vertex(pos2(seg[0].x, rect.bottom() - 1.0), fill_bot);
            mesh.colored_vertex(pos2(seg[1].x, rect.bottom() - 1.0), fill_bot);
            mesh.add_triangle(base, base + 1, base + 2);
            mesh.add_triangle(base + 1, base + 3, base + 2);
        }
        p.add(Shape::mesh(mesh));
        p.add(Shape::line(pts, Stroke::new(1.4_f32, col)));

        // 在发生丢包的采样点叠画醒目红色竖标，一眼对齐掉帧与丢包时刻
        for (i, &loss) in loss_history.iter().enumerate() {
            if loss >= 0.5 && n > 1 {
                let x = egui::lerp(plot.left()..=plot.right(), i as f32 / (n - 1) as f32);
                let h_ratio = (loss / 10.0).clamp(0.25, 1.0);
                let top_y = egui::lerp(plot.bottom()..=plot.top(), h_ratio);
                p.line_segment(
                    [pos2(x, plot.bottom()), pos2(x, top_y)],
                    Stroke::new(2.0_f32, alpha(RED(), 210)),
                );
            }
        }
    }

    widgets::paint_text(
        p,
        pos2(rect.left() + 8.0, rect.top() + 4.0),
        Align2::LEFT_TOP,
        "码率 & 丢包趋势",
        font(10.5),
        TEXT_3(),
    );
    let right_txt = if cur_loss_pct >= 0.5 {
        format!("峰值 {peak_mbps:.1}M · 丢包 {cur_loss_pct:.1}%")
    } else {
        format!("峰值 {peak_mbps:.1} Mbps · 0 丢包")
    };
    widgets::paint_text(
        p,
        pos2(rect.right() - 8.0, rect.top() + 4.0),
        Align2::RIGHT_TOP,
        &right_txt,
        mono(10.0),
        if cur_loss_pct >= 1.0 {
            loss_color(cur_loss_pct)
        } else {
            TEXT_3()
        },
    );
}

fn stat_tile_rich(
    ui: &mut Ui,
    width: f32,
    label: &str,
    value: &str,
    sub: &str,
    color: Color32,
    is_mono: bool,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 50.0), Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        Rounding::same(9.0),
        INSET(),
        Stroke::new(1.0_f32, BORDER()),
    );
    let label_g = p.layout_no_wrap(label.to_string(), font(10.0), TEXT_3());
    let label_w = label_g.size().x;
    p.galley(pos2(rect.left() + 9.0, rect.top() + 5.0), label_g, TEXT_3());
    let sub_max_w = (width - 18.0 - label_w - 6.0).max(52.0);
    let sub_g = widgets::galley_truncated(p, sub, font(9.5), TEXT_3(), sub_max_w);
    p.galley(
        pos2(rect.right() - sub_g.size().x - 9.0, rect.top() + 5.5),
        sub_g,
        TEXT_3(),
    );
    let vf = if is_mono { mono(13.0) } else { semibold(11.5) };
    let vg = widgets::galley_truncated(p, value, vf, color, width - 18.0);
    p.galley(
        pos2(rect.left() + 9.0, rect.bottom() - vg.size().y - 7.0),
        vg,
        color,
    );
}

fn link_presentation(mode: &LinkMode) -> (&'static str, &'static str, Color32) {
    match mode {
        LinkMode::LanDirect => ("LAN", "局域网直连", CYAN()),
        LinkMode::P2pDirect => ("P2P", "P2P 直连", GREEN()),
        LinkMode::MeshRelay { .. } | LinkMode::CloudRelay { .. } => ("中继", "中继转发", AMBER()),
        LinkMode::Connecting => ("协商", "链路协商", ACCENT_TEXT()),
    }
}

fn rtt_color(rtt_ms: f64) -> Color32 {
    if rtt_ms < 25.0 {
        GREEN()
    } else if rtt_ms < 60.0 {
        CYAN()
    } else if rtt_ms < 100.0 {
        AMBER()
    } else {
        RED()
    }
}

fn loss_color(loss_pct: f64) -> Color32 {
    if loss_pct < 0.5 {
        GREEN()
    } else if loss_pct < 3.0 {
        AMBER()
    } else {
        RED()
    }
}

fn decode_color(decode_ms: f64) -> Color32 {
    if decode_ms < 8.0 {
        GREEN()
    } else if decode_ms < 18.0 {
        CYAN()
    } else if decode_ms < 30.0 {
        AMBER()
    } else {
        RED()
    }
}

fn format_compact_rate(mbps: f64) -> String {
    if mbps >= 1.0 {
        format!("{mbps:.1}M")
    } else {
        format!("{:.0}K", (mbps * 1000.0).max(0.0))
    }
}

pub(crate) fn format_duration_hms(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h:02}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// 仿 UU 远程实时网络与编解码健康诊断（结合链路、RTT、抖动、丢包与解码耗时输出可执行建议）
pub(crate) fn evaluate_stream_health(
    link_mode: &LinkMode,
    rtt_ms: f64,
    jitter_ms: f64,
    loss_pct: f64,
    decode_ms: f64,
) -> (Color32, String, bool) {
    if loss_pct >= 5.0 {
        (
            RED(),
            format!("丢包严重（{loss_pct:.1}%），被控端上行带宽不足或网络拥堵，建议降低码率/帧率"),
            true,
        )
    } else if rtt_ms >= 150.0 {
        (
            RED(),
            format!("网络延迟过高（{rtt_ms:.0}ms），建议切换更稳网络或调低码率保流畅"),
            true,
        )
    } else if decode_ms >= 30.0 {
        (
            RED(),
            format!("帧解码偏慢（{decode_ms:.1}ms frm），建议降低分辨率或切至极速视频模式"),
            true,
        )
    } else if loss_pct >= 1.0 {
        (
            AMBER(),
            format!("检测到轻微丢包（{loss_pct:.1}%），若画面发糊可适当下调目标码率"),
            true,
        )
    } else if matches!(link_mode, LinkMode::MeshRelay { .. } | LinkMode::CloudRelay { .. }) {
        (
            AMBER(),
            format!("当前为中继转发（{rtt_ms:.0}ms），带宽受中继限制，可放行 UDP 改善直连"),
            false,
        )
    } else if rtt_ms >= 80.0 || jitter_ms >= 20.0 {
        (
            AMBER(),
            format!("网络存在波动（延迟 {rtt_ms:.0}ms · 抖动 ±{jitter_ms:.1}ms），建议优先使用有线/5G Wi-Fi"),
            true,
        )
    } else if decode_ms >= 18.0 {
        (
            AMBER(),
            format!("帧解码负载偏高（{decode_ms:.1}ms frm），如感掉帧可降低远端分辨率"),
            true,
        )
    } else {
        (
            GREEN(),
            "链路与编解码状态极佳 · 零丢包低延迟运行中".to_string(),
            false,
        )
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
