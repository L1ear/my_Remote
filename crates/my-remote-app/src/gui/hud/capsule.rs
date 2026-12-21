//! 主悬浮控制胶囊：全屏贴顶唤醒条、展开控制中心、贴顶/角落收起胶囊、遥测簇与边缘磁吸拖拽。

use super::{hud_chip_btn, hud_v_divider, loss_color, snap_px};
use crate::gui::display_tabs::{self, TAB_HEIGHT};
use crate::gui::icons::{self, Icon};
use crate::gui::state::{HudDockEdge, HudPopover, SessionAction, UiLocalState};
use crate::gui::theme::*;
use crate::gui::widgets::{self, Btn};
use crate::engine::{ConnectedSessionInfo, EngineCommand, EngineHandle};
use egui::{
    epaint::Shadow, pos2, vec2, Color32, CursorIcon, Frame, Id, Margin, Order, Pos2, Rect,
    Response, Rounding, Sense, Stroke, Ui, Vec2,
};
use my_remote_proto::{ColorMode, InputEvent, PlatformOs};

#[allow(clippy::too_many_arguments)]
pub(super) fn render_main_capsule(
    ctx: &egui::Context,
    hud_id: Id,
    screen: Rect,
    work_screen: Rect,
    info: &ConnectedSessionInfo,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
    is_fullscreen: bool,
    can_pan: bool,
    link_short: &str,
    link_col: Color32,
    rtt_col: Color32,
    rtt_bars: u8,
    ppp: f32,
) -> Rect {
    let last_hud_rect: Option<Rect> = ctx.data(|d| d.get_temp(hud_id.with("rect")));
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
    let near_active_popover = ui_state.hud.open_popover.is_some_and(|pop| {
        let last_rect: Option<Rect> = ctx.data(|d| d.get_temp(pop.egui_id().with("rect")));
        pointer_pos
            .zip(last_rect)
            .map(|(pt, r)| r.expand(10.0).contains(pt))
            .unwrap_or(false)
    });

    let fullscreen_auto_hidden = is_fullscreen
        && ui_state.hud.auto_hide_fullscreen
        && !ui_state.hud.any_popover_open()
        && !ui_state.hud.dragging
        && !display_tabs::is_dragging(ctx)
        && !display_tabs::is_menu_open(ctx)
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
        return hud_rect;
    }

    let target_opacity = if ui_state.hud.pinned
        || ui_state.hud.any_popover_open()
        || ui_state.hud.dragging
        || near_hud
        || near_active_popover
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
                render_expanded_toolbar(
                    &mut prep.content_ui,
                    info,
                    ui_state,
                    engine,
                    is_fullscreen,
                    can_pan,
                    link_short,
                    link_col,
                    rtt_col,
                    rtt_bars,
                    &mut dragged_delta,
                    &mut drag_stopped,
                    &mut reset_pos_req,
                );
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
                crate::gui::theme::sheen((22.0 * opacity) as u8),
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
        let (snapped_pos, edge) = snap_hud_to_edge(work_screen, cur, hud_rect.size(), ppp);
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
    hud_rect
}

#[allow(clippy::too_many_arguments)]
fn render_expanded_toolbar(
    ui: &mut Ui,
    info: &ConnectedSessionInfo,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
    is_fullscreen: bool,
    can_pan: bool,
    link_short: &str,
    link_col: Color32,
    rtt_col: Color32,
    rtt_bars: u8,
    dragged_delta: &mut Option<Vec2>,
    drag_stopped: &mut bool,
    reset_pos_req: &mut bool,
) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;

        // ── 拖拽抓手（边缘磁吸，双击回正顶部居中） ──
        let grip_resp = paint_drag_grip(ui, ui_state.hud.dragging);
        if grip_resp.dragged() {
            *dragged_delta = Some(grip_resp.drag_delta());
        } else if grip_resp.drag_stopped() {
            *drag_stopped = true;
        }
        if grip_resp.double_clicked() {
            *reset_pos_req = true;
        }

        // 1. 遥测胶囊簇
        let stats_open = ui_state.hud.is_popover_open(HudPopover::Stats);
        let stats_btn = render_telemetry_cluster(
            ui,
            info,
            link_short,
            link_col,
            rtt_col,
            rtt_bars,
            stats_open,
        );
        if stats_btn.clicked() {
            ui_state.hud.toggle_popover(HudPopover::Stats);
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
            engine.send(EngineCommand::SetColorMode {
                session_id: info.session_id,
                mode: next_mode,
            });
        }
        widgets::tip(r_qual, q_tip, None);

        // 3. 显示 / 分辨率与码率帧率
        let scale_lbl = ui_state.scale_mode.short_label();
        let display_open = ui_state.hud.is_popover_open(HudPopover::Display);
        let r_disp = hud_chip_btn(
            ui,
            Icon::Fit,
            Some(&scale_lbl),
            display_open,
            display_open.then(ACCENT_TEXT),
        );
        if r_disp.clicked() {
            ui_state.hud.toggle_popover(HudPopover::Display);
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
                ui_state.pan_mode.then(AMBER),
            );
            if r_pan.clicked() {
                ui_state.pan_mode = !ui_state.pan_mode;
                engine.send_input(info.session_id, InputEvent::ReleaseAll);
            }
            widgets::tip(
                r_pan,
                "开启后可用方向键或鼠标中键拖拽平移放大画布",
                Some("ScrollLock"),
            );
        }

        // 4. 只读态醒目提示
        if info.view_only {
            let r_vo = hud_chip_btn(ui, Icon::Eye, Some("只读"), true, Some(AMBER()));
            if r_vo.clicked() {
                engine.send(EngineCommand::SetViewOnly {
                    session_id: info.session_id,
                    view_only: false,
                });
            }
            widgets::tip(r_vo, "当前为只读观看模式，点击立即恢复键鼠控制", None);
        }

        // 5. 全局快捷键透传开关
        if !info.view_only {
            let hook_blocked =
                cfg!(windows) && ui_state.capture_hotkeys && !ui_state.win_hook_installed;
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
                engine.send_input(info.session_id, InputEvent::ReleaseAll);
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
                "全局热键透传已开启：F1~F12 / Win / Alt+Tab 直达远端（点击暂停）".to_string()
            };
            widgets::tip(r_hk, &hk_tip, Some("Ctrl+Alt+Pause"));
        }

        // 5.5 远程音频（扬声器 / 被控端静音 / 麦克风透传）
        if info.supports_audio && !info.assisted {
            let audio_open = ui_state.hud.is_popover_open(HudPopover::Audio);
            let spk_on = info
                .audio_state
                .as_ref()
                .map_or(true, |a| a.speaker_streaming)
                && !info.local_audio.local_speaker_muted;
            let mic_on = info.local_audio.mic_enabled && !info.local_audio.mic_muted;
            let (aud_ic, aud_lbl, aud_bg, aud_col) = if mic_on {
                (Icon::MicOn, "通话", true, Some(GREEN()))
            } else if audio_open {
                (
                    if spk_on { Icon::VolumeOn } else { Icon::VolumeOff },
                    "音频",
                    true,
                    Some(ACCENT_TEXT()),
                )
            } else if spk_on {
                (Icon::VolumeOn, "音频", false, Some(CYAN()))
            } else {
                (Icon::VolumeOff, "静音", false, Some(TEXT_3()))
            };
            let r_aud = hud_chip_btn(ui, aud_ic, Some(aud_lbl), aud_bg, aud_col);
            if r_aud.clicked() {
                ui_state.hud.toggle_popover(HudPopover::Audio);
            }
            widgets::tip(
                r_aud,
                "远程音频控制：扬声器音量、被控端本机静音与本地麦克风透传",
                None,
            );
        }

        // 6. 文件传输直达
        if info.file_transfer.is_some() && !info.view_only && !info.assisted {
            let r_ft = hud_chip_btn(ui, Icon::Copy, Some("文件"), false, None);
            if r_ft.clicked() {
                ui_state.push_action(SessionAction::OpenFileTransfer);
            }
            widgets::tip(r_ft, "打开双向文件传输窗口（拖拽上传/下载）", None);
        }

        // 7. 远端隐私屏保与自动锁屏
        let host_supports_privacy =
            matches!(info.host_os, PlatformOs::Windows | PlatformOs::MacOs)
                || info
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
            let privacy_open = ui_state.hud.is_popover_open(HudPopover::Privacy);
            let (priv_ic, priv_lbl, priv_bg, priv_col) = if priv_curtain_on {
                (Icon::EyeOff, "隐私中", true, Some(GREEN()))
            } else if privacy_open {
                (Icon::ShieldCheck, "隐私", true, Some(ACCENT_TEXT()))
            } else if auto_lock_on {
                (Icon::Lock, "隐私", false, Some(CYAN()))
            } else {
                (Icon::Shield, "隐私", false, None)
            };
            let r_priv = hud_chip_btn(ui, priv_ic, Some(priv_lbl), priv_bg, priv_col);
            if r_priv.clicked() {
                ui_state.hud.toggle_popover(HudPopover::Privacy);
            }
            widgets::tip(
                r_priv,
                "远端隐私屏保（隐藏被控物理屏幕）与断开自动锁屏",
                None,
            );
        }

        // 8. 更多与工具
        let now = ui.input(|i| i.time);
        let flashed = now < ui_state.hud.release_flash_until;
        let more_open = ui_state.hud.is_popover_open(HudPopover::More);
        let more_active = more_open || flashed;
        let r_more = hud_chip_btn(
            ui,
            if flashed { Icon::Check } else { Icon::Sliders },
            Some(if flashed { "已释键" } else { "更多" }),
            more_active,
            if flashed {
                Some(GREEN())
            } else if more_open {
                Some(ACCENT_TEXT())
            } else {
                None
            },
        );
        if r_more.clicked() {
            ui_state.hud.toggle_popover(HudPopover::More);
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
            is_fullscreen.then(ACCENT_TEXT),
        );
        if r_fs.clicked() {
            ui_state.push_action(SessionAction::ToggleFullscreen);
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
            ui_state.push_action(SessionAction::Disconnect);
        }
    });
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

/// 贴左右侧边收起态：紧凑角落延迟胶囊（`● 8ms ▾`）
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

/// 贴顶 / 悬浮收起态：超薄 22px 胶囊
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

/// 精简遥测胶囊簇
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
        + 8.0
        + 6.0
        + link_g.size().x
        + 7.0
        + 14.0
        + 6.0
        + rtt_g.size().x
        + 7.0
        + fps_g.size().x
        + 6.0
        + 13.0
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
