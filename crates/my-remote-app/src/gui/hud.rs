//! 远控桌面灵动岛悬浮控制胶囊（HUD）、深色液态玻璃控制中心与常驻网络状态 OSD。
//!
//! 特性：
//! - **三形态主悬浮窗**：全屏贴顶极细微光条 ↔ 贴顶/角落紧凑胶囊 ↔ 灵动岛展开控制条（取消侧边圆形悬浮球）
//! - **边缘磁吸与自由拖拽**：拖近顶/左/右边缘自动吸附贴边，双击回到顶部居中
//! - **统一深色液态玻璃浮窗**：会话内所有浮层（控制中心 / 显示 / 网络与性能 / 隐私安全）始终采用高对比深色玻璃材质
//! - **常驻网络监控 OSD**：右下角纯叠加、100% 鼠标穿透，支持「单行分段胶囊（默认）」与「双行紧凑卡片（带实时曲线）」切换，严重丢包/高延迟时自动在上方弹出红色原因气泡

use super::display_tabs::TAB_HEIGHT;
use super::icons::{self, Icon};
use super::state::{
    HudDockEdge, UiLocalState, MAX_NET_OVERLAY_OPACITY_PCT, MIN_NET_OVERLAY_OPACITY_PCT,
};
use super::theme::*;
use super::widgets::{self, Lead};
use crate::config::ScaleMode;
use crate::engine::{ConnectedSessionInfo, EngineCommand, EngineHandle};
use egui::{
    epaint::{Mesh, Shadow},
    pos2, vec2, Align, Align2, Color32, CursorIcon, Frame, Id, Layout, Margin, Order, Pos2, Rect,
    Response, Rounding, Sense, Shape, Stroke, Ui, Vec2,
};
use my_remote_media::cursor_capture::ResolvedCursor;
use my_remote_proto::{
    ColorMode, InputEvent, LinkMode, PlatformOs, StandardCursor, StreamQuality,
    VirtualDisplayAction, VirtualDisplayMode,
};
use std::collections::VecDeque;
use std::time::Duration;

// Apple 深色液态玻璃专用语义常量（与宿主明暗主题解耦，保证任意远端画面下均清晰锐利）
const APPLE_GREEN: Color32 = Color32::from_rgb(48, 209, 88);   // #30D158
const APPLE_CYAN: Color32 = Color32::from_rgb(90, 200, 250);   // #5AC8FA
const APPLE_BLUE: Color32 = Color32::from_rgb(10, 132, 255);   // #0A84FF
const APPLE_ORANGE: Color32 = Color32::from_rgb(255, 159, 10); // #FF9F0A
const APPLE_RED: Color32 = Color32::from_rgb(255, 69, 58);     // #FF453A
const APPLE_RED_HI: Color32 = Color32::from_rgb(255, 94, 85);
const APPLE_RED_LO: Color32 = Color32::from_rgb(220, 48, 38);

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
                    && (pt.x - work_screen.center().x).abs() <= 160.0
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
    let ppp = ctx.pixels_per_point().max(1.0);

    // 全屏自动隐藏：仅留顶边 120×4px 微光指示条，鼠标贴顶即呼出
    let fullscreen_auto_hidden = is_fullscreen
        && ui_state.hud.auto_hide_fullscreen
        && !ui_state.hud.any_popover_open()
        && !ui_state.hud.dragging
        && !super::display_tabs::is_dragging(ctx)
        && !super::display_tabs::is_menu_open(ctx)
        && !near_hud
        && !near_top_wake;

    let mut hud_rect = Rect::from_min_size(
        Pos2::new(work_screen.center().x - 60.0, work_screen.top()),
        vec2(120.0, 4.0),
    );

    if fullscreen_auto_hidden {
        let strip_w = 120.0;
        let strip_h = 4.0;
        let sx = snap_px(work_screen.center().x - strip_w * 0.5, ppp);
        let sy = snap_px(work_screen.top(), ppp);
        let strip_col = if info.telemetry.loss_rate_pct >= 3.0 || info.rtt_ms >= 120.0 {
            APPLE_RED
        } else if info.telemetry.loss_rate_pct >= 1.0 || info.rtt_ms >= 60.0 {
            APPLE_ORANGE
        } else {
            Color32::WHITE
        };
        egui::Area::new(hud_id)
            .order(Order::Foreground)
            .fixed_pos(pos2(sx, sy))
            .show(ctx, |ui| {
                let (rect, resp) = ui.allocate_exact_size(vec2(strip_w, strip_h), Sense::click());
                let p = ui.painter();
                let rounding = Rounding {
                    nw: 0.0,
                    ne: 0.0,
                    sw: 4.0,
                    se: 4.0,
                };
                p.rect_filled(rect.expand2(vec2(3.0, 2.0)), rounding, alpha(strip_col, 42));
                p.rect_filled(rect, rounding, alpha(strip_col, 175));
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
            0.90
        } else {
            0.66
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
                let radius = if !ui_state.hud.expanded {
                    15.0
                } else if has_fs_tabs {
                    16.0
                } else {
                    22.0
                };
                let shadow = Shadow {
                    offset: vec2(0.0, 10.0),
                    blur: 32.0,
                    spread: 0.0,
                    color: Color32::from_black_alpha((128.0 * opacity) as u8),
                };
                let margin = if !ui_state.hud.expanded {
                    Margin::symmetric(5.0, 3.0)
                } else {
                    Margin::same(6.0)
                };

                let mut prep = Frame::none()
                    .fill(glass(228))
                    .stroke(Stroke::new(1.0_f32, glass_stroke()))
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
                        ui.spacing_mut().item_spacing.x = 3.0;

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

                        // 1. 灵动岛遥测读数簇（状态点 + 延迟 + 实时迷你曲线 + 帧率）
                        let stats_btn = render_telemetry_cluster(
                            ui,
                            info,
                            &ui_state.hud.rtt_history,
                            link_col,
                            rtt_col,
                            ui_state.hud.show_stats,
                        );
                        if stats_btn.clicked() {
                            let next = !ui_state.hud.show_stats;
                            ui_state.hud.close_all_popovers();
                            ui_state.hud.show_stats = next;
                        }
                        widgets::tip(
                            stats_btn,
                            "网络与性能监控：延迟/码率趋势曲线、实时诊断与右下角常驻浮条设置",
                            None,
                        );

                        hud_v_divider(ui);

                        // 2. 画质模式一键循环
                        let (q_lbl, q_col, next_mode, q_tip) = match info.color_mode {
                            ColorMode::BuildToLossless444 => (
                                "混合 4:4:4",
                                APPLE_CYAN,
                                ColorMode::Yuv444,
                                "当前：60fps 硬件 H.264 + 停稳 150ms 4:4:4 锐化（点击切纯无损 4:4:4）",
                            ),
                            ColorMode::Yuv444 => (
                                "纯无损",
                                APPLE_BLUE,
                                ColorMode::Yuv420,
                                "当前：全程 100% 像素级无损 4:4:4（点击切极速视频 4:2:0）",
                            ),
                            ColorMode::Yuv420 => (
                                "极速视频",
                                APPLE_GREEN,
                                ColorMode::BuildToLossless444,
                                "当前：纯 60fps 硬件 H.264 极速低码率（点击切回混合锐化）",
                            ),
                        };
                        let r_qual = hud_island_btn(ui, Icon::Bolt, Some(q_lbl), false, Some(q_col));
                        if r_qual.clicked() {
                            engine.send(EngineCommand::SetColorMode(next_mode));
                        }
                        widgets::tip(r_qual, q_tip, None);

                        // 3. 显示 / 分辨率与虚拟屏浮层
                        let r_disp = hud_island_btn(
                            ui,
                            Icon::Monitor,
                            None,
                            ui_state.hud.show_display,
                            None,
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
                                "显示设置：分辨率、DPI 缩放、虚拟屏与码率帧率"
                            },
                            Some(if ui_state.capture_hotkeys {
                                "Ctrl+Alt+F10"
                            } else {
                                "F10"
                            }),
                        );

                        // 4. 控制中心（释键 / CAD / 只读 / 画质 / 悬浮窗偏好）
                        let now = ui.input(|i| i.time);
                        let flashed = now < ui_state.hud.release_flash_until;
                        let r_more = hud_island_btn(
                            ui,
                            if flashed { Icon::Check } else { Icon::Sliders },
                            if flashed { Some("已释键") } else { None },
                            ui_state.hud.show_more,
                            if flashed { Some(APPLE_GREEN) } else { None },
                        );
                        if r_more.clicked() {
                            let next = !ui_state.hud.show_more;
                            ui_state.hud.close_all_popovers();
                            ui_state.hud.show_more = next;
                        }
                        widgets::tip(
                            r_more,
                            "控制中心：键鼠/只读、热键透传、释键、Ctrl+Alt+Del 与悬浮窗偏好",
                            None,
                        );

                        // 5. 画布平移（仅超屏时呈现）
                        if can_pan {
                            let r_pan = hud_island_btn(
                                ui,
                                Icon::Pan,
                                if ui_state.pan_mode { Some("平移") } else { None },
                                ui_state.pan_mode,
                                if ui_state.pan_mode { Some(APPLE_ORANGE) } else { None },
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

                        // 6. 只读态醒目提示（仅只读时露出，一键恢复控制）
                        if info.view_only {
                            let r_vo = hud_island_btn(
                                ui,
                                Icon::Eye,
                                Some("只读"),
                                true,
                                Some(APPLE_ORANGE),
                            );
                            if r_vo.clicked() {
                                engine.send(EngineCommand::SetViewOnly(false));
                            }
                            widgets::tip(r_vo, "当前为只读观看模式，点击立即恢复键鼠控制", None);
                        }

                        // 7. 全局热键透传指示
                        if !info.view_only {
                            let hook_blocked = cfg!(windows)
                                && ui_state.capture_hotkeys
                                && !ui_state.win_hook_installed;
                            let (hk_on, hk_col) = if !ui_state.capture_hotkeys {
                                (false, Some(hud_text_3()))
                            } else if hook_blocked {
                                (true, Some(APPLE_ORANGE))
                            } else {
                                (false, Some(APPLE_BLUE))
                            };
                            let r_hk = hud_island_btn(ui, Icon::Keyboard, None, hk_on, hk_col);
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
                                "全局热键透传已开启，但按键被本机高权限工具或系统抢占（建议以管理员身份运行 Lucidesk）".to_string()
                            } else if cfg!(windows) {
                                format!(
                                    "全局热键透传已开启（已拦截 {} 次）：F1~F12 / Win / Alt+Tab 直达远端（点击暂停）",
                                    ui_state.win_hook_intercepted
                                )
                            } else {
                                "全局热键透传已开启：F1~F12 / Win / Alt+Tab 直达远端（点击暂停）"
                                    .to_string()
                            };
                            widgets::tip(r_hk, &hk_tip, Some("Ctrl+Alt+Pause"));
                        }

                        // 8. 文件传输直达
                        if info.file_transfer.is_some() && !info.view_only && !info.assisted {
                            let r_ft = hud_island_btn(ui, Icon::Copy, None, false, None);
                            if r_ft.clicked() {
                                ui_state.request_open_file_transfer = true;
                            }
                            widgets::tip(r_ft, "打开双向文件传输窗口", None);
                        }

                        // 9. 远端隐私屏保与自动锁屏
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
                            let (priv_ic, priv_on, priv_col) = if priv_curtain_on {
                                (Icon::EyeOff, ui_state.hud.show_privacy, Some(APPLE_ORANGE))
                            } else if ui_state.hud.show_privacy {
                                (Icon::ShieldCheck, true, None)
                            } else if auto_lock_on {
                                (Icon::Lock, false, Some(APPLE_CYAN))
                            } else {
                                (Icon::Shield, false, None)
                            };
                            let r_priv = hud_island_btn(ui, priv_ic, None, priv_on, priv_col);
                            if r_priv.clicked() {
                                let next = !ui_state.hud.show_privacy;
                                ui_state.hud.close_all_popovers();
                                ui_state.hud.show_privacy = next;
                            }
                            widgets::tip(
                                r_priv,
                                if priv_curtain_on {
                                    "隐私屏保已开启 · 点击管理隐私与断连自动锁屏"
                                } else {
                                    "远端隐私屏保（隐藏被控物理屏幕）与断开自动锁屏"
                                },
                                None,
                            );
                        }

                        // 10. 全屏 & 收起胶囊
                        let fs_ic = if is_fullscreen {
                            Icon::ExitFullscreen
                        } else {
                            Icon::Fullscreen
                        };
                        let r_fs = hud_island_btn(ui, fs_ic, None, is_fullscreen, None);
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

                        let r_min = hud_island_btn(ui, Icon::ChevronUp, None, false, None);
                        if r_min.clicked() {
                            ui_state.hud.expanded = false;
                            ui_state.hud.close_all_popovers();
                        }
                        widgets::tip(r_min, "收起为紧凑胶囊", None);

                        hud_v_divider(ui);

                        // 11. Apple 实心红断开胶囊
                        if hud_disconnect_pill(ui)
                            .on_hover_text("结束本次远控会话并返回设备中心")
                            .clicked()
                        {
                            ui_state.request_exit_fullscreen = true;
                            engine.send(EngineCommand::CancelOrDisconnect);
                        }
                    });
                }

                if let Some(tabs) = ui_state
                    .display_tabs
                    .as_ref()
                    .filter(|tabs| ui_state.hud.expanded && is_fullscreen && tabs.visible(info))
                {
                    prep.content_ui.add_space(4.0);
                    let width = tabs.strip_width(info, screen.width().min(400.0) - 24.0);
                    if width > 0.0 {
                        let (rect, _) = prep
                            .content_ui
                            .allocate_exact_size(vec2(width, TAB_HEIGHT), Sense::hover());
                        tabs.render_styled(
                            &mut prep.content_ui,
                            rect,
                            info,
                            &mut ui_state.display_tab_action,
                            true,
                        );
                    }
                }

                hud_rect = prep.end(ui).rect;

                // 顶部 1px 液态玻璃镜面高光
                let sheen_r = Rect::from_min_max(
                    Pos2::new(hud_rect.left() + radius, hud_rect.top() + 0.7),
                    Pos2::new(hud_rect.right() - radius, hud_rect.top() + 1.5),
                );
                if sheen_r.width() > 4.0 {
                    ui.painter().rect_filled(
                        sheen_r,
                        Rounding::same(1.0),
                        Color32::from_white_alpha((34.0 * opacity) as u8),
                    );
                }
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

    // 独立常驻网络与性能状态 OSD（右下角任务栏上方纯叠加、100% 鼠标穿透、支持单行胶囊 / 双行紧凑卡片）
    if ui_state.hud.show_net_overlay {
        render_always_on_net_overlay(
            ctx,
            net_overlay_id,
            work_screen,
            info,
            link_short,
            ppp,
            f32::from(ui_state.hud.net_overlay_opacity_pct) / 100.0,
            ui_state.hud.net_overlay_compact_card,
            &ui_state.hud.rtt_history,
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

    apply_remote_cursor(ctx, info, ui_state);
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
    let pill_w = 316.0_f32.min((screen.width() - 20.0).max(200.0));
    let pill_h = 38.0;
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
        (Icon::Alert, APPLE_RED, truncate_chars(err, 14))
    } else if prog.completed {
        (Icon::Check, APPLE_GREEN, "已同步 · 可粘贴".to_string())
    } else {
        let col = match prog.direction {
            crate::clipboard::TransferDirection::Upload => APPLE_BLUE,
            crate::clipboard::TransferDirection::Download => APPLE_CYAN,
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
                offset: vec2(0.0, 10.0),
                blur: 28.0,
                spread: 0.0,
                color: Color32::from_black_alpha(120),
            };
            let rounding = Rounding::same(16.0);
            p.add(Shape::mesh(shadow.tessellate(rect, rounding)));
            p.rect(
                rect,
                rounding,
                glass(234),
                Stroke::new(1.0_f32, glass_stroke()),
            );
            p.line_segment(
                [
                    pos2(rect.left() + 16.0, rect.top() + 1.0),
                    pos2(rect.right() - 16.0, rect.top() + 1.0),
                ],
                Stroke::new(1.0_f32, glass_top_sheen()),
            );

            let top_cy = snap_px(rect.top() + 15.0, ppp);
            p.circle_filled(pos2(rect.left() + 18.0, top_cy), 9.0, alpha(accent_col, 50));
            icons::paint(
                p,
                Rect::from_center_size(pos2(rect.left() + 18.0, top_cy), Vec2::splat(11.5)),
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
                hud_text_2()
            };
            let rg = p.layout_no_wrap(right_txt, right_font, right_col);
            let rx = snap_px(rect.right() - 13.0 - rg.size().x, ppp);
            p.galley(
                pos2(rx, snap_px(top_cy - rg.size().y * 0.5, ppp)),
                rg.clone(),
                right_col,
            );

            let title_x = rect.left() + 34.0;
            let max_title_w = (rx - title_x - 8.0).max(40.0);
            let full_title = format!("{dir_prefix} · {}", prog.label);
            let tg =
                widgets::galley_truncated(p, &full_title, semibold(11.5), hud_text(), max_title_w);
            p.galley(
                pos2(snap_px(title_x, ppp), snap_px(top_cy - tg.size().y * 0.5, ppp)),
                tg,
                hud_text(),
            );

            let track = Rect::from_min_max(
                pos2(rect.left() + 14.0, rect.bottom() - 6.5),
                pos2(rect.right() - 14.0, rect.bottom() - 3.5),
            );
            p.rect_filled(track, Rounding::same(1.5), Color32::from_white_alpha(32));
            let fill_w = (track.width() * anim_ratio.clamp(0.0, 1.0)).max(if anim_ratio > 0.01 {
                4.0
            } else {
                0.0
            });
            if fill_w > 0.0 {
                let fill_rect = Rect::from_min_size(
                    track.min,
                    vec2(fill_w.min(track.width()), track.height()),
                );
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
    let top_gap = if expanded { 10.0 } else { 8.0 };
    let raw = match (custom, dock_edge) {
        (None, _) => Pos2::new(screen.center().x - size.x * 0.5, screen.top() + top_gap),
        (Some(p), HudDockEdge::Right) => Pos2::new(screen.right() - size.x - 10.0, p.y),
        (Some(p), HudDockEdge::Left) => Pos2::new(screen.left() + 10.0, p.y),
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
    let (rect, resp) = ui.allocate_exact_size(vec2(16.0, 32.0), Sense::click_and_drag());
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        let col = if dragging {
            APPLE_BLUE
        } else if hovered {
            hud_text_2()
        } else {
            hud_text_3()
        };
        icons::paint(
            ui.painter(),
            Rect::from_center_size(rect.center(), Vec2::splat(13.0)),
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

/// 贴左右侧边收起态：Apple 角落停靠极简延迟胶囊（`● 8ms ▾`，彻底取代旧侧边圆形悬浮球）
fn render_collapsed_corner_pill(
    ui: &mut Ui,
    info: &ConnectedSessionInfo,
    link_col: Color32,
    rtt_col: Color32,
    dragging: bool,
) -> Response {
    let p = ui.painter();
    let rtt_txt = format!("{:.0}ms", info.rtt_ms);
    let rtt_g = p.layout_no_wrap(rtt_txt, semibold(11.5), rtt_col);
    let loss_g = (info.telemetry.loss_rate_pct >= 0.5).then(|| {
        p.layout_no_wrap(
            format!("{:.1}%", info.telemetry.loss_rate_pct),
            mono(10.5),
            loss_color(info.telemetry.loss_rate_pct),
        )
    });

    let mut w = 8.0 + 7.0 + 6.0 + rtt_g.size().x + 6.0 + 13.0 + 5.0;
    if let Some(lg) = &loss_g {
        w += 5.0 + lg.size().x;
    }

    let (rect, resp) = ui.allocate_exact_size(vec2(w, 24.0), Sense::click_and_drag());
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if hovered {
            p.rect_filled(rect, Rounding::same(12.0), hud_tile_bg());
        }
        let cy = rect.center().y;
        let mut x = rect.left() + 6.0;
        let dot_col = if info.telemetry.loss_rate_pct >= 3.0 {
            APPLE_RED
        } else if info.telemetry.loss_rate_pct >= 1.0 {
            APPLE_ORANGE
        } else {
            link_col
        };
        widgets::glow_dot(ui, pos2(x + 3.5, cy), 3.2, dot_col, false);
        x += 12.0;

        p.galley(pos2(x, cy - rtt_g.size().y * 0.5), rtt_g.clone(), rtt_col);
        x += rtt_g.size().x;

        if let Some(lg) = loss_g {
            x += 5.0;
            let lc = loss_color(info.telemetry.loss_rate_pct);
            p.galley(pos2(x, cy - lg.size().y * 0.5), lg.clone(), lc);
            x += lg.size().x;
        }

        icons::paint(
            p,
            Rect::from_center_size(pos2(x + 11.0, cy), Vec2::splat(12.0)),
            Icon::ChevronDown,
            if hovered { Color32::WHITE } else { hud_text_2() },
        );
    }
    if dragging {
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
    } else if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.on_hover_text("点击展开灵动岛控制条 · 拖拽可贴边停靠 · 双击回到顶部居中")
}

/// 贴顶 / 悬浮收起态：30px 灵动岛迷你胶囊（`● HOSTNAME  8ms  ▾`）
fn render_collapsed_pill(
    ui: &mut Ui,
    info: &ConnectedSessionInfo,
    link_col: Color32,
    rtt_col: Color32,
    dragging: bool,
) -> Response {
    let p = ui.painter();
    let host_short = truncate_chars(&info.host_name, 18);
    let host_g = p.layout_no_wrap(host_short, semibold(11.5), hud_text());
    let rtt_g = p.layout_no_wrap(format!("{:.0}ms", info.rtt_ms), semibold(11.0), rtt_col);
    let loss_g = (info.telemetry.loss_rate_pct >= 0.5).then(|| {
        p.layout_no_wrap(
            format!("{:.1}%", info.telemetry.loss_rate_pct),
            mono(10.5),
            loss_color(info.telemetry.loss_rate_pct),
        )
    });

    let mut w = 8.0 + 7.0 + 6.0 + host_g.size().x + 8.0 + rtt_g.size().x;
    if let Some(lg) = &loss_g {
        w += 6.0 + lg.size().x;
    }
    w += 6.0 + 13.0 + 5.0;

    let (rect, resp) = ui.allocate_exact_size(vec2(w, 24.0), Sense::click_and_drag());
    let hovered = resp.hovered();

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if hovered {
            p.rect_filled(rect, Rounding::same(12.0), hud_tile_bg());
        }
        let cy = rect.center().y;
        let mut x = rect.left() + 6.0;
        widgets::glow_dot(ui, pos2(x + 3.5, cy), 3.2, link_col, false);
        x += 12.0;

        p.galley(pos2(x, cy - host_g.size().y * 0.5), host_g.clone(), hud_text());
        x += host_g.size().x + 8.0;

        p.galley(pos2(x, cy - rtt_g.size().y * 0.5), rtt_g.clone(), rtt_col);
        x += rtt_g.size().x;

        if let Some(lg) = loss_g {
            x += 6.0;
            let lc = loss_color(info.telemetry.loss_rate_pct);
            p.galley(pos2(x, cy - lg.size().y * 0.5), lg.clone(), lc);
            x += lg.size().x;
        }

        icons::paint(
            p,
            Rect::from_center_size(pos2(x + 11.0, cy), Vec2::splat(12.0)),
            Icon::ChevronDown,
            if hovered { Color32::WHITE } else { hud_text_2() },
        );
    }
    if dragging {
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
    } else if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp.on_hover_text("点击展开灵动岛控制条 · 拖拽至左/右边缘可角落停靠 · 双击回顶部居中")
}

/// 灵动岛遥测胶囊簇（状态点 + 延迟读数 + 迷你 RTT 折线 + 帧率）
fn render_telemetry_cluster(
    ui: &mut Ui,
    info: &ConnectedSessionInfo,
    rtt_history: &VecDeque<f32>,
    link_col: Color32,
    rtt_col: Color32,
    stats_open: bool,
) -> Response {
    let p = ui.painter();
    let rtt_txt = if info.rtt_ms < 10.0 {
        format!("{:.1} ms", info.rtt_ms)
    } else {
        format!("{:.0} ms", info.rtt_ms)
    };
    let rtt_g = p.layout_no_wrap(rtt_txt, semibold(12.0), rtt_col);
    let fps_g = p.layout_no_wrap(format!("{:.0} fps", info.fps), font(11.5), hud_text_2());
    let loss_g = (info.telemetry.loss_rate_pct >= 0.5).then(|| {
        p.layout_no_wrap(
            format!("{:.1}%", info.telemetry.loss_rate_pct),
            mono(11.0),
            loss_color(info.telemetry.loss_rate_pct),
        )
    });

    let spark_w = 34.0;
    let mut total_w = 9.0 + 8.0 + 6.0 + rtt_g.size().x + 7.0 + spark_w + 7.0 + fps_g.size().x + 9.0;
    if let Some(lg) = &loss_g {
        total_w += 6.0 + lg.size().x;
    }

    let (rect, resp) = ui.allocate_exact_size(vec2(total_w, 32.0), Sense::click());
    let hovered = resp.hovered();
    let ht = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("tel_hov"), hovered, 0.12);

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if stats_open {
            p.rect_filled(rect, Rounding::same(16.0), Color32::from_rgb(54, 54, 60));
        } else if ht > 0.01 {
            p.rect_filled(
                rect,
                Rounding::same(16.0),
                Color32::from_rgba_premultiplied(
                    (28.0 * ht) as u8,
                    (28.0 * ht) as u8,
                    (32.0 * ht) as u8,
                    (28.0 * ht) as u8,
                ),
            );
        }

        let cy = rect.center().y;
        let mut x = rect.left() + 9.0;

        widgets::glow_dot(ui, pos2(x + 3.5, cy), 3.4, link_col, false);
        x += 13.0;

        p.galley(pos2(x, cy - rtt_g.size().y * 0.5), rtt_g.clone(), rtt_col);
        x += rtt_g.size().x + 7.0;

        let spark_r = Rect::from_min_size(pos2(x, cy - 7.0), vec2(spark_w, 14.0));
        paint_mini_sparkline(p, spark_r, rtt_history, info.rtt_ms as f32, rtt_col);
        x += spark_w + 7.0;

        if let Some(lg) = loss_g {
            let lc = loss_color(info.telemetry.loss_rate_pct);
            p.galley(pos2(x, cy - lg.size().y * 0.5), lg.clone(), lc);
            x += lg.size().x + 6.0;
        }

        p.galley(pos2(x, cy - fps_g.size().y * 0.5), fps_g, hud_text_2());
    }

    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

fn paint_mini_sparkline(
    p: &egui::Painter,
    rect: Rect,
    history: &VecDeque<f32>,
    cur_val: f32,
    color: Color32,
) {
    if history.len() >= 2 {
        let peak = history.iter().copied().fold(cur_val, f32::max).max(4.0);
        let max_v = (peak * 1.35).max(8.0);
        let n = history.len();
        let take_n = n.min(18);
        let start = n - take_n;
        let pts: Vec<Pos2> = history
            .iter()
            .skip(start)
            .enumerate()
            .map(|(i, &val)| {
                let x = egui::lerp(
                    rect.left()..=rect.right(),
                    i as f32 / (take_n - 1).max(1) as f32,
                );
                let norm = (val / max_v).clamp(0.08, 0.92);
                let y = egui::lerp(rect.bottom()..=rect.top(), norm);
                pos2(x, y)
            })
            .collect();
        p.add(Shape::line(pts, Stroke::new(1.5_f32, color)));
    } else {
        let y = rect.center().y;
        p.line_segment(
            [pos2(rect.left(), y), pos2(rect.right(), y)],
            Stroke::new(1.4_f32, alpha(color, 180)),
        );
    }
}

/// 灵动岛内图标/胶囊按钮（32px 高、16px 圆角）
fn hud_island_btn(
    ui: &mut Ui,
    icon: Icon,
    label: Option<&str>,
    active: bool,
    fg_override: Option<Color32>,
) -> Response {
    let icon_sz = 15.0;
    let galley = label.map(|s| {
        ui.painter()
            .layout_no_wrap(s.to_string(), semibold(11.5), Color32::PLACEHOLDER)
    });
    let w = match &galley {
        Some(g) => 9.0 + icon_sz + 5.0 + g.size().x + 10.0,
        None => 32.0,
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 32.0), Sense::click());
    let hovered = resp.hovered();
    let ht = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("ib_hov"), hovered, 0.12);

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let rounding = Rounding::same(16.0);
        let fill = if active {
            if let Some(tint) = fg_override {
                alpha(tint, (44.0 + 16.0 * ht) as u8)
            } else {
                Color32::from_rgb(60, 60, 66)
            }
        } else if ht > 0.01 {
            Color32::from_rgba_premultiplied(
                (30.0 * ht) as u8,
                (30.0 * ht) as u8,
                (34.0 * ht) as u8,
                (30.0 * ht) as u8,
            )
        } else {
            Color32::TRANSPARENT
        };
        if fill != Color32::TRANSPARENT {
            p.rect_filled(rect, rounding, fill);
        }

        let fg = fg_override.unwrap_or_else(|| {
            if active {
                Color32::WHITE
            } else {
                mix(Color32::from_white_alpha(220), Color32::WHITE, ht)
            }
        });
        let cy = rect.center().y;
        if let Some(g) = galley {
            let x = rect.left() + 9.0;
            icons::paint(
                p,
                Rect::from_center_size(pos2(x + icon_sz * 0.5, cy), Vec2::splat(icon_sz)),
                icon,
                fg,
            );
            p.galley(pos2(x + icon_sz + 5.0, cy - g.size().y * 0.5), g, fg);
        } else {
            icons::paint(
                p,
                Rect::from_center_size(rect.center(), Vec2::splat(icon_sz)),
                icon,
                fg,
            );
        }
    }

    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

fn hud_disconnect_pill(ui: &mut Ui) -> Response {
    let g = ui
        .painter()
        .layout_no_wrap("断开".to_string(), semibold(12.0), Color32::WHITE);
    let w = g.size().x + 24.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 32.0), Sense::click());
    let hovered = resp.hovered();
    let pressed = resp.is_pointer_button_down_on();
    if ui.is_rect_visible(rect) {
        let fill = if pressed {
            APPLE_RED_LO
        } else if hovered {
            APPLE_RED_HI
        } else {
            APPLE_RED
        };
        ui.painter()
            .rect_filled(rect, Rounding::same(16.0), fill);
        ui.painter().galley(
            pos2(
                rect.center().x - g.size().x * 0.5,
                rect.center().y - g.size().y * 0.5,
            ),
            g,
            Color32::WHITE,
        );
    }
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

fn hud_v_divider(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(8.0, 22.0), Sense::hover());
    let ppp = ui.ctx().pixels_per_point().max(1.0);
    let x = ((rect.center().x * ppp).floor() + 0.5) / ppp;
    ui.painter().line_segment(
        [
            pos2(x, snap_px(rect.center().y - 9.0, ppp)),
            pos2(x, snap_px(rect.center().y + 9.0, ppp)),
        ],
        Stroke::new(1.0 / ppp, Color32::from_white_alpha(46)),
    );
}

// ───────────────────── 独立常驻网络监控 OSD ─────────────────────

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

#[allow(clippy::too_many_arguments)]
fn render_always_on_net_overlay(
    ctx: &egui::Context,
    overlay_id: Id,
    screen: Rect,
    info: &ConnectedSessionInfo,
    link_short: &str,
    ppp: f32,
    scrim_ratio: f32,
    compact_card: bool,
    rtt_history: &VecDeque<f32>,
) -> Rect {
    let p = ctx.layer_painter(egui::LayerId::new(Order::Foreground, overlay_id));
    paint_net_overlay_styled(
        ctx,
        &p,
        overlay_id,
        screen,
        info,
        link_short,
        ppp,
        scrim_ratio,
        compact_card,
        Some(rtt_history),
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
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
    paint_net_overlay_styled(
        ctx,
        p,
        overlay_id,
        screen,
        info,
        link_short,
        ppp,
        scrim_ratio,
        false,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_net_overlay_styled(
    ctx: &egui::Context,
    p: &egui::Painter,
    overlay_id: Id,
    screen: Rect,
    info: &ConnectedSessionInfo,
    _link_short: &str,
    ppp: f32,
    scrim_ratio: f32,
    compact_card: bool,
    rtt_history: Option<&VecDeque<f32>>,
) -> Rect {
    let loss_pct = info.telemetry.loss_rate_pct;
    let decode_ms = info.telemetry.decode_ms;

    let (lk_icon, lk_text_short, lk_text_full, lk_col) = match info.link_mode {
        LinkMode::P2pDirect => (Icon::Bolt, "直连", "P2P 直连", APPLE_GREEN),
        LinkMode::LanDirect => (Icon::Network, "局域网", "局域网直连", APPLE_GREEN),
        LinkMode::MeshRelay { .. } | LinkMode::CloudRelay { .. } => {
            (Icon::Refresh, "中继", "中继转发", APPLE_ORANGE)
        }
        LinkMode::Connecting => (Icon::Link, "协商", "链路协商", APPLE_CYAN),
    };

    let severe_reason: Option<&'static str> = if loss_pct >= 3.0 {
        Some("丢包严重，建议降低码率")
    } else if info.rtt_ms >= 120.0 {
        Some("网络延迟过高，画面可能卡顿")
    } else if decode_ms >= 30.0 {
        Some("帧解码偏慢，建议降低分辨率")
    } else {
        None
    };

    let val_rtt_col = if info.rtt_ms < 40.0 {
        APPLE_GREEN
    } else if info.rtt_ms < 100.0 {
        APPLE_ORANGE
    } else {
        APPLE_RED
    };
    let val_loss_col = if loss_pct < 0.5 {
        Color32::WHITE
    } else if loss_pct < 3.0 {
        APPLE_ORANGE
    } else {
        APPLE_RED
    };
    let val_fps_col = if info.fps >= 45.0 {
        Color32::WHITE
    } else if info.fps >= 25.0 {
        APPLE_ORANGE
    } else {
        APPLE_RED
    };

    let rtt_val = if info.rtt_ms < 10.0 {
        format!("{:.1}", info.rtt_ms)
    } else {
        format!("{:.0}", info.rtt_ms)
    };
    let loss_val = format!("{:.1}", loss_pct);
    let fps_val = format!("{:.0}", info.fps);
    let (rate_val, rate_unit) = if info.mbps >= 1.0 {
        (format!("{:.1}", info.mbps), "Mbps")
    } else {
        (format!("{:.0}", (info.mbps * 1000.0).max(0.0)), "Kbps")
    };

    let metrics: [(&str, &str, Color32); 4] = [
        (&rtt_val, "ms", val_rtt_col),
        (&loss_val, "%", val_loss_col),
        (&fps_val, "fps", val_fps_col),
        (&rate_val, rate_unit, Color32::WHITE),
    ];

    let unit_col = Color32::from_rgba_unmultiplied(255, 255, 255, 162);
    let metric_pad = 5.5;
    let mut m_widths = [0.0_f32; 4];
    let mut m_val_ws = [0.0_f32; 4];
    let mut total_m_w = 0.0_f32;
    for (i, &(val, unit, col)) in metrics.iter().enumerate() {
        let vg = p.layout_no_wrap(val.to_string(), mono(11.0), col);
        let ug = p.layout_no_wrap(unit.to_string(), font(10.0), unit_col);
        m_val_ws[i] = vg.size().x;
        m_widths[i] = metric_pad + vg.size().x + 1.5 + ug.size().x + metric_pad;
        total_m_w += m_widths[i];
    }

    let lk_label = if compact_card { lk_text_full } else { lk_text_short };
    let lk_g = p.layout_no_wrap(lk_label.to_string(), semibold(10.5), lk_col);
    let lk_w = 6.0 + 10.0 + 3.5 + lk_g.size().x + 6.5;

    let size = if compact_card {
        let row1_w = lk_w + 10.0 + 60.0;
        let inner_w = row1_w.max(total_m_w);
        vec2((inner_w + 12.0).ceil(), 46.0)
    } else {
        vec2((4.0 + lk_w + 3.0 + total_m_w + 4.0).ceil(), 24.0)
    };

    let pos = compute_net_overlay_pos(screen, size, ppp);
    let rect = Rect::from_min_size(pos, size);

    // 悬停其上时柔和淡化，同时 100% 鼠标穿透（不创建 Area）
    let pointer_over = ctx
        .input(|i| i.pointer.hover_pos())
        .map(|pt| rect.contains(pt))
        .unwrap_or(false);
    let vis = ctx.animate_value_with_time(
        overlay_id.with("osd_alpha"),
        if pointer_over { 0.36 } else { 1.0 },
        0.16,
    );
    let sc = |c: Color32, a: f32| -> Color32 {
        Color32::from_rgba_unmultiplied(
            c.r(),
            c.g(),
            c.b(),
            (a * vis).round().clamp(0.0, 255.0) as u8,
        )
    };

    let ratio = scrim_ratio.clamp(0.0, 1.0);
    let bg_alpha = (255.0 * ratio).clamp(48.0, 228.0);
    let scrim = Color32::from_rgba_premultiplied(
        (14.0 * (bg_alpha / 255.0) * vis).round() as u8,
        (14.0 * (bg_alpha / 255.0) * vis).round() as u8,
        (18.0 * (bg_alpha / 255.0) * vis).round() as u8,
        (bg_alpha * vis).round().clamp(0.0, 255.0) as u8,
    );
    let border_col = if severe_reason.is_some() {
        sc(APPLE_RED, 130.0)
    } else {
        Color32::from_white_alpha(((24.0 * ratio).clamp(10.0, 24.0) * vis).round() as u8)
    };

    p.rect(
        rect,
        Rounding::same(12.0),
        scrim,
        Stroke::new(1.0 / ppp, border_col),
    );
    p.line_segment(
        [
            pos2(rect.left() + 12.0, rect.top() + 0.8),
            pos2(rect.right() - 12.0, rect.top() + 0.8),
        ],
        Stroke::new(1.0 / ppp, Color32::from_white_alpha((26.0 * vis).round() as u8)),
    );

    let paint_link_badge = |min_pos: Pos2| {
        let badge_r = Rect::from_min_size(min_pos, vec2(lk_w, 18.0));
        let ba = (34.0 * vis).round() as u8;
        let bf = Color32::from_rgba_premultiplied(
            ((lk_col.r() as f32) * (ba as f32 / 255.0)).round() as u8,
            ((lk_col.g() as f32) * (ba as f32 / 255.0)).round() as u8,
            ((lk_col.b() as f32) * (ba as f32 / 255.0)).round() as u8,
            ba,
        );
        p.rect_filled(badge_r, Rounding::same(9.0), bf);
        icons::paint(
            p,
            Rect::from_center_size(pos2(badge_r.left() + 11.0, badge_r.center().y), Vec2::splat(10.0)),
            lk_icon,
            sc(lk_col, 248.0),
        );
        let g = p.layout_no_wrap(lk_label.to_string(), semibold(10.5), sc(lk_col, 248.0));
        p.galley(
            pos2(badge_r.left() + 19.5, badge_r.center().y - g.size().y * 0.5),
            g,
            sc(lk_col, 248.0),
        );
    };

    let paint_metrics_row = |start_x: f32, cy: f32| {
        let mut mx = start_x;
        let sep_col = Color32::from_white_alpha((32.0 * vis).round() as u8);
        for (i, &(val, unit, col)) in metrics.iter().enumerate() {
            if i > 0 {
                let lx = snap_px(mx, ppp);
                p.line_segment(
                    [pos2(lx, cy - 5.0), pos2(lx, cy + 5.0)],
                    Stroke::new(1.0 / ppp, sep_col),
                );
            }
            let fg_v = sc(col, 244.0);
            let fg_u = sc(Color32::WHITE, 162.0);
            let vg = p.layout_no_wrap(val.to_string(), mono(11.0), fg_v);
            let ug = p.layout_no_wrap(unit.to_string(), font(10.0), fg_u);
            let vx = mx + metric_pad;
            p.galley(pos2(vx, cy - vg.size().y * 0.5), vg, fg_v);
            p.galley(pos2(vx + m_val_ws[i] + 1.5, cy - ug.size().y * 0.5 + 0.5), ug, fg_u);
            mx += m_widths[i];
        }
    };

    if compact_card {
        // 第 1 行：链路徽标 + 实时延迟迷你曲线
        paint_link_badge(pos2(rect.left() + 6.0, rect.top() + 5.0));
        let spark_r = Rect::from_min_size(pos2(rect.right() - 66.0, rect.top() + 6.0), vec2(58.0, 16.0));
        let fallback_hist = VecDeque::new();
        paint_mini_sparkline(
            p,
            spark_r,
            rtt_history.unwrap_or(&fallback_hist),
            info.rtt_ms as f32,
            sc(val_rtt_col, 240.0),
        );
        // 第 2 行：四项分段指标
        let row2_x = rect.right() - 6.0 - total_m_w;
        paint_metrics_row(row2_x, rect.bottom() - 11.5);
    } else {
        paint_link_badge(pos2(rect.left() + 3.0, rect.center().y - 9.0));
        paint_metrics_row(rect.left() + 3.0 + lk_w + 2.0, rect.center().y);
    }

    // 严重丢包 / 高延迟 / 解码偏慢时，在胶囊上方弹出红色原因气泡
    if let Some(reason) = severe_reason {
        let rg = p.layout_no_wrap(reason.to_string(), semibold(10.5), sc(Color32::WHITE, 250.0));
        let tip_w = 8.0 + 11.0 + 5.0 + rg.size().x + 9.0;
        let tip_h = 22.0;
        let tip_r = Rect::from_min_size(
            pos2(
                snap_px((rect.right() - tip_w).max(screen.left() + 8.0), ppp),
                snap_px((rect.top() - tip_h - 6.0).max(screen.top() + 6.0), ppp),
            ),
            vec2(tip_w, tip_h),
        );
        p.rect(
            tip_r,
            Rounding::same(11.0),
            sc(APPLE_RED, 218.0),
            Stroke::new(1.0 / ppp, sc(Color32::WHITE, 64.0)),
        );
        icons::paint(
            p,
            Rect::from_center_size(pos2(tip_r.left() + 13.5, tip_r.center().y), Vec2::splat(11.0)),
            Icon::Alert,
            sc(Color32::WHITE, 250.0),
        );
        p.galley(
            pos2(tip_r.left() + 24.0, tip_r.center().y - rg.size().y * 0.5),
            rg,
            sc(Color32::WHITE, 250.0),
        );
    }

    rect
}

// ───────────────────── 深色液态玻璃浮层通用组件 ─────────────────────

fn popover_origin(
    ctx: &egui::Context,
    popover_id: Id,
    screen: Rect,
    hud_rect: Rect,
    pop_w: f32,
    default_h: f32,
    align_right: bool,
) -> (f32, f32, f32) {
    let est_h = ctx
        .data(|d| d.get_temp::<Rect>(popover_id.with("rect")))
        .map(|r| r.height())
        .unwrap_or(default_h);
    let place_above = hud_rect.bottom() + 10.0 + est_h > screen.bottom() - 8.0
        && hud_rect.top() - 10.0 - est_h >= screen.top() + 6.0;
    let ppp = ctx.pixels_per_point().max(1.0);
    let ideal_x = if align_right {
        hud_rect.right() - pop_w
    } else if hud_rect.center().x > screen.center().x + 120.0 {
        hud_rect.right() - pop_w
    } else {
        hud_rect.center().x - pop_w * 0.5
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
            (hud_rect.top() - est_h - 10.0).max(screen.top() + 6.0)
        } else {
            hud_rect.bottom() + 10.0
        },
        ppp,
    );
    (px, py, est_h)
}

fn hud_popover_frame() -> Frame {
    Frame::none()
        .fill(glass(236))
        .stroke(Stroke::new(1.0_f32, glass_stroke()))
        .rounding(Rounding::same(R_PANEL))
        .shadow(Shadow {
            offset: vec2(0.0, 20.0),
            blur: 52.0,
            spread: 2.0,
            color: Color32::from_black_alpha(150),
        })
        .inner_margin(Margin::same(14.0))
}

fn paint_popover_sheen(p: &egui::Painter, rect: Rect) {
    p.line_segment(
        [
            pos2(rect.left() + R_PANEL, rect.top() + 0.9),
            pos2(rect.right() - R_PANEL, rect.top() + 0.9),
        ],
        Stroke::new(1.0_f32, glass_top_sheen()),
    );
}

fn hud_close_btn(ui: &mut Ui) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::click());
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.circle_filled(
            rect.center(),
            12.0,
            if hovered {
                hud_tile_hover()
            } else {
                hud_tile_bg()
            },
        );
        icons::paint(
            p,
            Rect::from_center_size(rect.center(), Vec2::splat(11.0)),
            Icon::Close,
            if hovered { Color32::WHITE } else { hud_text_2() },
        );
    }
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

fn hud_divider(ui: &mut Ui) {
    let w = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(w, 5.0), Sense::hover());
    ui.painter().line_segment(
        [
            pos2(rect.left() + 2.0, rect.center().y),
            pos2(rect.right() - 2.0, rect.center().y),
        ],
        Stroke::new(1.0_f32, Color32::from_white_alpha(28)),
    );
}

fn hud_badge(ui: &mut Ui, lead: Lead, s: &str, color: Color32) -> Response {
    let h = 22.0;
    let g = ui
        .painter()
        .layout_no_wrap(s.to_string(), semibold(11.0), color);
    let lead_w = match lead {
        Lead::None => 0.0,
        Lead::Dot => 11.0,
        Lead::Icon(_) => 16.0,
        Lead::Bars(_) => 18.0,
    };
    let w = g.size().x + lead_w + 16.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, Rounding::same(h * 0.5), alpha(color, 44));
        let mut x = rect.left() + 8.0;
        let cy = rect.center().y;
        match lead {
            Lead::None => {}
            Lead::Dot => {
                p.circle_filled(pos2(x + 3.0, cy), 3.0, color);
                x += 11.0;
            }
            Lead::Icon(ic) => {
                icons::paint(
                    p,
                    Rect::from_center_size(pos2(x + 6.0, cy), Vec2::splat(11.5)),
                    ic,
                    color,
                );
                x += 16.0;
            }
            Lead::Bars(level) => {
                icons::signal_bars(
                    p,
                    Rect::from_min_size(pos2(x, cy - 4.5), vec2(12.0, 9.0)),
                    level,
                    color,
                    alpha(color, 64),
                );
                x += 18.0;
            }
        }
        p.galley(pos2(x, cy - g.size().y * 0.5), g, color);
    }
    resp
}

fn hud_switch(ui: &Ui, rect: Rect, id: Id, on: bool, hovered: bool) {
    let t = ui.ctx().animate_bool_with_time(id, on, 0.15);
    let p = ui.painter();
    let r = rect.height() * 0.5;
    let off_col = if hovered {
        Color32::from_white_alpha(72)
    } else {
        Color32::from_white_alpha(52)
    };
    let on_col = APPLE_GREEN;
    p.rect_filled(rect, Rounding::same(r), mix(off_col, on_col, t));
    let knob_r = (r - 2.0).max(5.0);
    let kx = egui::lerp((rect.left() + r)..=(rect.right() - r), t);
    let c = pos2(kx, rect.center().y);
    p.circle_filled(c + vec2(0.0, 1.0), knob_r, Color32::from_black_alpha(64));
    p.circle_filled(c, knob_r, Color32::WHITE);
}

fn hud_toggle_row(
    ui: &mut Ui,
    icon: Icon,
    title: &str,
    subtitle: Option<&str>,
    on: &mut bool,
) -> Response {
    let h = if subtitle.is_some() { 40.0 } else { 32.0 };
    let w = ui.available_width();
    let (rect, mut resp) = ui.allocate_exact_size(vec2(w, h), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let p = ui.painter();
        if hovered {
            p.rect_filled(rect.expand2(vec2(4.0, 1.0)), Rounding::same(11.0), Color32::from_white_alpha(20));
        }
        icons::paint(
            p,
            Rect::from_center_size(pos2(rect.left() + 10.0, rect.center().y), Vec2::splat(15.0)),
            icon,
            if *on { Color32::WHITE } else { hud_text_2() },
        );
        let tx = rect.left() + 26.0;
        let toggle_rect = Rect::from_center_size(
            pos2(rect.right() - 18.0, rect.center().y),
            vec2(36.0, 21.0),
        );
        let max_w = (toggle_rect.left() - tx - 10.0).max(40.0);
        let tg = widgets::galley_truncated(p, title, semibold(12.5), hud_text(), max_w);
        if let Some(sub) = subtitle {
            let sg = widgets::galley_truncated(p, sub, font(10.5), hud_text_3(), max_w);
            let total = tg.size().y + sg.size().y + 1.5;
            let top = rect.center().y - total * 0.5;
            p.galley(pos2(tx, top), tg.clone(), hud_text());
            p.galley(pos2(tx, top + tg.size().y + 1.5), sg, hud_text_3());
        } else {
            p.galley(pos2(tx, rect.center().y - tg.size().y * 0.5), tg, hud_text());
        }
        hud_switch(ui, toggle_rect, resp.id.with("sw"), *on, hovered);
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

/// Apple 深色分段选择器（返回被点击的下标）
fn hud_segmented_control(
    ui: &mut Ui,
    width: f32,
    height: f32,
    items: &[(&str, Option<&str>)],
    selected: usize,
) -> Option<usize> {
    if items.is_empty() {
        return None;
    }
    let (track, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let p = ui.painter();
    p.rect_filled(track, Rounding::same(11.0), Color32::from_rgb(18, 18, 21));

    let pad = 3.0;
    let gap = 2.0;
    let n = items.len();
    let seg_w = ((track.width() - pad * 2.0 - gap * (n.saturating_sub(1)) as f32) / n as f32).max(20.0);
    let seg_h = (track.height() - pad * 2.0).max(16.0);
    let mut clicked_idx = None;

    for (i, &(label, sub)) in items.iter().enumerate() {
        let r = Rect::from_min_size(
            pos2(track.left() + pad + i as f32 * (seg_w + gap), track.top() + pad),
            vec2(seg_w, seg_h),
        );
        let resp = ui.interact(r, ui.make_persistent_id(("hud_seg", label, i)), Sense::click());
        let is_on = i == selected;
        if is_on {
            p.rect(
                r,
                Rounding::same(8.5),
                Color32::from_rgb(66, 66, 72),
                Stroke::new(0.8_f32, Color32::from_rgba_premultiplied(40, 40, 44, 40)),
            );
        } else if resp.hovered() {
            p.rect_filled(r, Rounding::same(8.5), Color32::from_rgb(34, 34, 38));
        }
        let fg = if is_on { Color32::WHITE } else { hud_text_2() };
        let lg = widgets::galley_truncated(
            p,
            label,
            if is_on { semibold(11.5) } else { font(11.5) },
            fg,
            seg_w - 6.0,
        );
        if let Some(sub_txt) = sub {
            let sg = widgets::galley_truncated(p, sub_txt, font(9.5), hud_text_3(), seg_w - 6.0);
            let total = lg.size().y + sg.size().y + 1.0;
            let top = r.center().y - total * 0.5;
            p.galley(pos2(r.center().x - lg.size().x * 0.5, top), lg.clone(), fg);
            p.galley(pos2(r.center().x - sg.size().x * 0.5, top + lg.size().y + 1.0), sg, hud_text_3());
        } else {
            p.galley(
                pos2(r.center().x - lg.size().x * 0.5, r.center().y - lg.size().y * 0.5),
                lg,
                fg,
            );
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
        if resp.clicked() {
            clicked_idx = Some(i);
        }
    }
    clicked_idx
}

/// Apple 控制中心 16px 圆角瓷砖（带圆形图标徽标，开启时徽标变白底彩色图标）
#[allow(clippy::too_many_arguments)]
fn hud_cc_tile(
    ui: &mut Ui,
    width: f32,
    height: f32,
    icon: Icon,
    title: &str,
    subtitle: Option<&str>,
    active: bool,
    accent: Color32,
    enabled: bool,
    horizontal: bool,
) -> Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(width, height), sense);
    let hovered = enabled && resp.hovered();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if !enabled {
            Color32::from_white_alpha(12)
        } else if active {
            alpha(accent, if hovered { 72 } else { 56 })
        } else if hovered {
            hud_tile_hover()
        } else {
            hud_tile_bg()
        };
        let stroke = if active && enabled {
            Stroke::new(1.0_f32, alpha(accent, 115))
        } else {
            Stroke::new(0.8_f32, Color32::from_rgba_premultiplied(28, 28, 32, 28))
        };
        p.rect(rect, Rounding::same(R_TILE), bg, stroke);

        let fg = if !enabled { hud_text_3() } else { hud_text() };
        let (ic_bg, ic_fg) = if !enabled {
            (Color32::from_rgb(50, 50, 54), hud_text_3())
        } else if active {
            (Color32::WHITE, accent)
        } else {
            (Color32::from_rgb(66, 66, 72), Color32::WHITE)
        };

        if horizontal {
            let ic_c = pos2(rect.left() + 24.0, rect.center().y);
            p.circle_filled(ic_c, 14.5, ic_bg);
            icons::paint(p, Rect::from_center_size(ic_c, Vec2::splat(15.0)), icon, ic_fg);
            let tx = rect.left() + 46.0;
            let max_w = (rect.right() - tx - 10.0).max(32.0);
            let tg = widgets::galley_truncated(p, title, semibold(12.0), fg, max_w);
            if let Some(sub) = subtitle {
                let sg = widgets::galley_truncated(p, sub, font(10.5), hud_text_2(), max_w);
                let total = tg.size().y + sg.size().y + 1.0;
                let top = rect.center().y - total * 0.5;
                p.galley(pos2(tx, top), tg.clone(), fg);
                p.galley(pos2(tx, top + tg.size().y + 1.0), sg, hud_text_2());
            } else {
                p.galley(pos2(tx, rect.center().y - tg.size().y * 0.5), tg, fg);
            }
        } else {
            let ic_c = pos2(rect.left() + 21.0, rect.top() + 21.0);
            p.circle_filled(ic_c, 13.0, ic_bg);
            icons::paint(p, Rect::from_center_size(ic_c, Vec2::splat(13.5)), icon, ic_fg);
            let pad_l = 8.0;
            let max_w = (rect.width() - pad_l * 2.0).max(32.0);
            let tf = if title.len() > 10 { semibold(10.0) } else { semibold(11.0) };
            let tg = widgets::galley_truncated(p, title, tf, fg, max_w);
            if let Some(sub) = subtitle {
                let sg = widgets::galley_truncated(p, sub, font(10.0), hud_text_2(), max_w);
                let bot = rect.bottom() - 9.0;
                p.galley(pos2(rect.left() + pad_l, bot - sg.size().y), sg.clone(), hud_text_2());
                p.galley(
                    pos2(rect.left() + pad_l, bot - sg.size().y - tg.size().y - 1.5),
                    tg,
                    fg,
                );
            } else {
                p.galley(
                    pos2(rect.left() + pad_l, rect.bottom() - tg.size().y - 9.0),
                    tg,
                    fg,
                );
            }
        }
    }
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

// ───────────────────── 1. 网络与性能监控浮层 ─────────────────────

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
    let pop_w = 408.0;
    let (px, py, est_h) = popover_origin(ctx, popover_id, screen, hud_rect, pop_w, 460.0, false);
    let mut pop_rect = Rect::from_min_size(pos2(px, py), vec2(pop_w, est_h));

    egui::Area::new(popover_id)
        .order(Order::Foreground)
        .fixed_pos(pos2(px, py))
        .show(ctx, |ui| {
            let inner_w = pop_w - 28.0;
            let mut prep = hud_popover_frame().begin(ui);

            prep.content_ui.set_width(inner_w);
            prep.content_ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = 9.0;

                // 页头：网络与性能 + 链路胶囊 + 关闭
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if hud_close_btn(ui).clicked() {
                            ui_state.hud.show_stats = false;
                        }
                        hud_badge(ui, Lead::Dot, link_full, link_col);
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            widgets::icon_at(ui, Icon::Pulse, 15.0, APPLE_GREEN);
                            widgets::text(ui, "网络与性能", bold(13.5), hud_text());
                        });
                    });
                });

                // 1. 顶部 4 列主指标卡（Apple 大数字风格）
                let t = &info.telemetry;
                let loss_col = loss_color(t.loss_rate_pct);
                let frm_col = decode_color(t.decode_ms);
                let gap = 7.0;
                let col4_w = (inner_w - gap * 3.0) * 0.25;
                let target_fps = info
                    .stream_qualities
                    .as_ref()
                    .and_then(|q| q.get(&ui_state.remote_monitor_id.unwrap_or(1)))
                    .map(|q| format!("上限 {}", q.max_fps))
                    .unwrap_or_else(|| "自适应".to_string());

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    let rtt_v = if info.rtt_ms < 10.0 {
                        format!("{:.1}", info.rtt_ms)
                    } else {
                        format!("{:.0}", info.rtt_ms)
                    };
                    hero_stat_card(
                        ui,
                        col4_w,
                        "延迟",
                        &rtt_v,
                        "ms",
                        &format!("±{:.1} ms", t.jitter_ms),
                        rtt_col,
                    );
                    let loss_sub = if t.host_loss_reported {
                        format!("双向 · 拥塞 {}", t.congestion_delta)
                    } else {
                        format!("拥塞 {}", t.congestion_delta)
                    };
                    hero_stat_card(
                        ui,
                        col4_w,
                        "丢包",
                        &format!("{:.1}", t.loss_rate_pct),
                        "%",
                        &loss_sub,
                        if t.loss_rate_pct >= 0.5 { loss_col } else { hud_text() },
                    );
                    hero_stat_card(
                        ui,
                        col4_w,
                        "帧率",
                        &format!("{:.0}", info.fps),
                        "fps",
                        &target_fps,
                        hud_text(),
                    );
                    hero_stat_card(
                        ui,
                        col4_w,
                        "解码",
                        &format!("{:.1}", t.decode_ms),
                        "ms",
                        if t.decode_ms < 8.0 { "顺畅" } else if t.decode_ms < 20.0 { "正常" } else { "偏重" },
                        if t.decode_ms >= 18.0 { frm_col } else { hud_text() },
                    );
                });

                // 2. RTT 延迟曲线 + 码率/丢包双趋势图
                paint_rtt_sparkline(
                    ui,
                    &ui_state.hud.rtt_history,
                    info.rtt_ms,
                    t.jitter_ms,
                    link_col,
                );
                paint_bitrate_loss_chart(
                    ui,
                    &ui_state.hud.mbps_history,
                    &ui_state.hud.loss_history,
                    info.mbps,
                    t.loss_rate_pct,
                );

                // 3. 2×2 次级链路与编解码信息卡
                let col2_w = (inner_w - gap) * 0.5;
                let up_str = if t.tx_kbps >= 1000.0 {
                    format!("↑ {:.2} Mbps", t.tx_kbps / 1000.0)
                } else {
                    format!("↑ {:.0} Kbps", t.tx_kbps)
                };
                let total_traffic =
                    format_short_bytes(t.total_rx_bytes.saturating_add(t.total_tx_bytes));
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
                        col2_w,
                        "实时速率",
                        &format!("↓ {:.2} Mbps", info.mbps.max(t.rx_total_mbps)),
                        &up_str,
                        hud_text(),
                        true,
                    );
                    stat_tile_rich(
                        ui,
                        col2_w,
                        "累计流量 / 时长",
                        &total_traffic,
                        &format_duration_hms(t.session_secs),
                        hud_text(),
                        true,
                    );
                });
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    stat_tile_rich(
                        ui,
                        col2_w,
                        "编解码管线",
                        &info.codec_label,
                        &transport_sub,
                        hud_text(),
                        false,
                    );
                    stat_tile_rich(
                        ui,
                        col2_w,
                        "分辨率 / 缩放",
                        &res_str,
                        &ui_state.scale_mode.short_label(),
                        hud_text(),
                        true,
                    );
                });

                // 4. 智能健康诊断条
                let (sev_col, diag_msg, suggest_tune) = evaluate_stream_health(
                    &info.link_mode,
                    info.rtt_ms,
                    t.jitter_ms,
                    t.loss_rate_pct,
                    t.decode_ms,
                );
                Frame::none()
                    .fill(alpha(sev_col, 34))
                    .stroke(Stroke::new(0.8_f32, alpha(sev_col, 86)))
                    .rounding(Rounding::same(14.0))
                    .inner_margin(Margin::symmetric(10.0, 8.0))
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
                                    ui.spacing_mut().item_spacing.x = 8.0;
                                    let (ic_r, _) =
                                        ui.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
                                    ui.painter().circle_filled(ic_r.center(), 11.0, sev_col);
                                    icons::paint(
                                        ui.painter(),
                                        Rect::from_center_size(ic_r.center(), Vec2::splat(12.0)),
                                        if suggest_tune { Icon::Alert } else { Icon::Check },
                                        Color32::WHITE,
                                    );
                                    widgets::para(ui, &diag_msg, font(11.5), hud_text());
                                });
                            });
                        });
                    });

                // 5. 右下角常驻网络浮条开关、样式（单行胶囊 / 双行卡片）与底衬透明度
                hud_divider(ui);
                let mut osd_changed = false;
                if hud_toggle_row(
                    ui,
                    Icon::Pin,
                    "右下角常驻网络浮条",
                    None,
                    &mut ui_state.hud.show_net_overlay,
                )
                .changed()
                {
                    osd_changed = true;
                }
                if ui_state.hud.show_net_overlay {
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let cur_idx = usize::from(ui_state.hud.net_overlay_compact_card);
                            if let Some(next_idx) = hud_segmented_control(
                                ui,
                                164.0,
                                28.0,
                                &[("单行胶囊", None), ("双行卡片", None)],
                                cur_idx,
                            ) {
                                let next_card = next_idx == 1;
                                if next_card != ui_state.hud.net_overlay_compact_card {
                                    ui_state.hud.net_overlay_compact_card = next_card;
                                    osd_changed = true;
                                }
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.add_space(26.0);
                                widgets::text(ui, "浮条样式", font(11.5), hud_text_2());
                            });
                        });
                    });

                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            let cur = ui_state.hud.net_overlay_opacity_pct;
                            if compact_pill_btn(ui, "＋", false, hud_text_2()).clicked() {
                                ui_state.hud.net_overlay_opacity_pct =
                                    cur.saturating_add(5).min(MAX_NET_OVERLAY_OPACITY_PCT);
                                osd_changed = true;
                            }
                            widgets::text(ui, &format!("{cur}%"), mono(11.0), hud_text());
                            if compact_pill_btn(ui, "－", false, hud_text_2()).clicked() {
                                ui_state.hud.net_overlay_opacity_pct =
                                    cur.saturating_sub(5).max(MIN_NET_OVERLAY_OPACITY_PCT);
                                osd_changed = true;
                            }
                            for preset in [65u8, 50, 35] {
                                if compact_pill_btn(
                                    ui,
                                    &format!("{preset}%"),
                                    cur == preset,
                                    APPLE_BLUE,
                                )
                                .clicked()
                                {
                                    ui_state.hud.net_overlay_opacity_pct = preset;
                                    osd_changed = true;
                                }
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.add_space(26.0);
                                widgets::text(ui, "底衬透明度", font(11.5), hud_text_2());
                            });
                        });
                    });
                }
                if osd_changed {
                    ui_state.hud.persist_prefs();
                }
            });

            pop_rect = prep.end(ui).rect;
            paint_popover_sheen(ui.painter(), pop_rect);
        });

    ctx.data_mut(|d| d.insert_temp(popover_id.with("rect"), pop_rect));
}

fn hero_stat_card(
    ui: &mut Ui,
    width: f32,
    label: &str,
    value: &str,
    unit: &str,
    sub: &str,
    val_col: Color32,
) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 64.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, Rounding::same(14.0), hud_tile_bg());

    let lg = p.layout_no_wrap(label.to_string(), font(10.5), hud_text_2());
    p.galley(pos2(rect.left() + 10.0, rect.top() + 7.0), lg, hud_text_2());

    let vg = p.layout_no_wrap(value.to_string(), bold(17.5), val_col);
    let ug = p.layout_no_wrap(unit.to_string(), font(10.5), hud_text_3());
    let vy = rect.top() + 23.0;
    let vw = vg.size().x;
    let vh = vg.size().y;
    p.galley(pos2(rect.left() + 10.0, vy), vg, val_col);
    p.galley(
        pos2(rect.left() + 10.0 + vw + 2.0, vy + vh - ug.size().y - 2.0),
        ug,
        hud_text_3(),
    );

    let sg = widgets::galley_truncated(p, sub, font(10.0), hud_text_3(), width - 18.0);
    p.galley(
        pos2(rect.left() + 10.0, rect.bottom() - sg.size().y - 6.0),
        sg,
        hud_text_3(),
    );
}

// ───────────────────── 2. 控制中心浮层（Apple Control Center） ─────────────────────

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
    let pop_w = 356.0;
    let (px, py, est_h) = popover_origin(ctx, popover_id, screen, hud_rect, pop_w, 420.0, true);
    let mut pop_rect = Rect::from_min_size(pos2(px, py), vec2(pop_w, est_h));

    egui::Area::new(popover_id)
        .order(Order::Foreground)
        .fixed_pos(pos2(px, py))
        .show(ctx, |ui| {
            let inner_w = pop_w - 28.0;
            let mut prep = hud_popover_frame().begin(ui);

            prep.content_ui.set_width(inner_w);
            prep.content_ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = 8.0;

                // 页头
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if hud_close_btn(ui).clicked() {
                            ui_state.hud.show_more = false;
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            widgets::icon_at(ui, Icon::Sliders, 15.0, APPLE_BLUE);
                            widgets::text(ui, "控制中心", bold(13.5), hud_text());
                        });
                    });
                });

                let gap = 8.0;
                let w2 = (inner_w - gap) * 0.5;
                let w4 = (inner_w - gap * 3.0) * 0.25;
                let now = ui.input(|i| i.time);
                let flashed = now < ui_state.hud.release_flash_until;

                // 第一行：2 个宽瓷砖（键鼠控制/只读 + 隐私屏保/热键透传）
                let host_supports_privacy = matches!(
                    info.host_os,
                    PlatformOs::Windows | PlatformOs::MacOs
                ) || info
                    .privacy_state
                    .as_ref()
                    .is_some_and(|p| p.supports_privacy_curtain || p.supports_auto_lock);
                let priv_curtain_on = info
                    .privacy_state
                    .as_ref()
                    .is_some_and(|p| p.privacy_curtain_enabled);

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    if hud_cc_tile(
                        ui,
                        w2,
                        52.0,
                        if info.view_only { Icon::Eye } else { Icon::Mouse },
                        if info.view_only { "只读观看" } else { "键鼠控制" },
                        Some(if info.view_only { "点击恢复控制" } else { "点击切只读" }),
                        !info.view_only,
                        if info.view_only { APPLE_ORANGE } else { APPLE_BLUE },
                        true,
                        true,
                    )
                    .clicked()
                    {
                        let next = !info.view_only;
                        if next {
                            engine.send_input(InputEvent::ReleaseAll);
                        }
                        engine.send(EngineCommand::SetViewOnly(next));
                    }

                    if host_supports_privacy && !info.view_only && !info.assisted {
                        if hud_cc_tile(
                            ui,
                            w2,
                            52.0,
                            if priv_curtain_on { Icon::EyeOff } else { Icon::Shield },
                            "隐私屏保",
                            Some(if priv_curtain_on { "物理屏已遮挡" } else { "点击管理" }),
                            priv_curtain_on,
                            APPLE_ORANGE,
                            true,
                            true,
                        )
                        .clicked()
                        {
                            ui_state.hud.close_all_popovers();
                            ui_state.hud.show_privacy = true;
                        }
                    } else {
                        if hud_cc_tile(
                            ui,
                            w2,
                            52.0,
                            Icon::Keyboard,
                            "热键透传",
                            Some(if ui_state.capture_hotkeys { "直达远端" } else { "已暂停" }),
                            ui_state.capture_hotkeys && !info.view_only,
                            APPLE_BLUE,
                            !info.view_only,
                            true,
                        )
                        .clicked()
                        {
                            ui_state.capture_hotkeys = !ui_state.capture_hotkeys;
                            engine.send_input(InputEvent::ReleaseAll);
                        }
                    }
                });

                // 第二行：4 个方形快捷瓷砖
                let can_cad =
                    info.host_os == PlatformOs::Windows && !info.view_only && !info.assisted;
                let can_file =
                    info.file_transfer.is_some() && !info.view_only && !info.assisted;
                let can_lock = info
                    .privacy_state
                    .as_ref()
                    .is_some_and(|p| p.supports_auto_lock)
                    && !info.view_only
                    && !info.assisted;

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    if hud_cc_tile(
                        ui,
                        w4,
                        68.0,
                        Icon::Keyboard,
                        "热键透传",
                        None,
                        ui_state.capture_hotkeys && !info.view_only,
                        APPLE_BLUE,
                        !info.view_only,
                        false,
                    )
                    .on_hover_text("开启后 F1~F12 / Win / Alt+Tab 直达远端")
                    .clicked()
                    {
                        ui_state.capture_hotkeys = !ui_state.capture_hotkeys;
                        engine.send_input(InputEvent::ReleaseAll);
                    }

                    if hud_cc_tile(
                        ui,
                        w4,
                        68.0,
                        if flashed { Icon::Check } else { Icon::Key },
                        if flashed { "已释键" } else { "释放卡键" },
                        None,
                        flashed,
                        APPLE_GREEN,
                        true,
                        false,
                    )
                    .on_hover_text("释放远端所有可能卡住的修饰键与按键")
                    .clicked()
                    {
                        engine.send_input(InputEvent::ReleaseAll);
                        ui_state.hud.release_flash_until = now + 0.9;
                        ui.ctx().request_repaint_after(Duration::from_millis(950));
                    }

                    if hud_cc_tile(
                        ui,
                        w4,
                        68.0,
                        Icon::Shield,
                        "发送 CAD",
                        None,
                        false,
                        APPLE_BLUE,
                        can_cad,
                        false,
                    )
                    .on_hover_text(if can_cad {
                        "向远端 Windows 发送 Ctrl+Alt+Del 安全注意序列 (SAS)"
                    } else {
                        "仅支持控制中的 Windows 被控端"
                    })
                    .clicked()
                        && can_cad
                    {
                        engine.send(EngineCommand::SendSecureAttentionSequence);
                        ui_state.hud.show_more = false;
                    }

                    if can_lock {
                        if hud_cc_tile(
                            ui,
                            w4,
                            68.0,
                            Icon::Lock,
                            "锁屏断开",
                            None,
                            false,
                            APPLE_RED,
                            true,
                            false,
                        )
                        .on_hover_text("立即锁定远端系统屏幕并结束本次远控")
                        .clicked()
                        {
                            ui_state.hud.show_more = false;
                            ui_state.request_exit_fullscreen = true;
                            engine.send(EngineCommand::LockAndDisconnectRemote);
                        }
                    } else if hud_cc_tile(
                        ui,
                        w4,
                        68.0,
                        if can_file { Icon::Copy } else { Icon::Pulse },
                        if can_file { "文件传输" } else { "网络监控" },
                        None,
                        false,
                        APPLE_CYAN,
                        true,
                        false,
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

                // 第三行：画质模式 Apple 分段瓷砖
                Frame::none()
                    .fill(hud_tile_bg())
                    .stroke(Stroke::new(0.8_f32, Color32::from_white_alpha(24)))
                    .rounding(Rounding::same(R_TILE))
                    .inner_margin(Margin::same(10.0))
                    .show(ui, |ui| {
                        ui.set_width(inner_w - 20.0);
                        ui.spacing_mut().item_spacing.y = 7.0;
                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                widgets::text(ui, "F10 切换缩放", font(10.5), hud_text_3());
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    widgets::text(ui, "画质模式", semibold(11.5), hud_text());
                                });
                            });
                        });
                        let cur_cm = match info.color_mode {
                            ColorMode::Yuv420 => 0,
                            ColorMode::BuildToLossless444 => 1,
                            ColorMode::Yuv444 => 2,
                        };
                        if let Some(sel) = hud_segmented_control(
                            ui,
                            ui.available_width(),
                            42.0,
                            &[
                                ("极速视频", Some("4:2:0")),
                                ("混合锐化", Some("静止 4:4:4")),
                                ("纯无损", Some("4:4:4")),
                            ],
                            cur_cm,
                        ) {
                            let target = match sel {
                                0 => ColorMode::Yuv420,
                                2 => ColorMode::Yuv444,
                                _ => ColorMode::BuildToLossless444,
                            };
                            engine.send(EngineCommand::SetColorMode(target));
                        }
                    });

                hud_divider(ui);

                // 悬浮窗与网络监控持久化开关
                let mut changed = false;
                if hud_toggle_row(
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
                if hud_toggle_row(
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
                if hud_toggle_row(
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
                if hud_toggle_row(
                    ui,
                    Icon::ChevronUp,
                    "新会话默认收起悬浮窗",
                    Some("连接后以极简胶囊进入，不遮挡顶栏标签"),
                    &mut ui_state.hud.start_collapsed,
                )
                .changed()
                {
                    changed = true;
                }
                if changed {
                    ui_state.hud.persist_prefs();
                }

                hud_divider(ui);

                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if compact_pill_btn(ui, "复位位置", false, hud_text_2()).clicked() {
                            ui_state.hud.pos = None;
                            ui_state.hud.dock_edge = HudDockEdge::Top;
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            widgets::text(
                                ui,
                                "提示：拖动悬浮窗靠边缘可自动贴边",
                                font(10.5),
                                hud_text_3(),
                            );
                        });
                    });
                });
            });

            pop_rect = prep.end(ui).rect;
            paint_popover_sheen(ui.painter(), pop_rect);
        });

    ctx.data_mut(|d| d.insert_temp(popover_id.with("rect"), pop_rect));
}

// ───────────────────── 3. 显示与分辨率浮层 ─────────────────────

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
    let pop_w = 400.0;
    let (px, py, est_h) = popover_origin(ctx, popover_id, screen, hud_rect, pop_w, 440.0, false);
    let mut pop_rect = Rect::from_min_size(pos2(px, py), vec2(pop_w, est_h));

    egui::Area::new(popover_id)
        .order(Order::Foreground)
        .fixed_pos(pos2(px, py))
        .show(ctx, |ui| {
            let inner_w = pop_w - 28.0;
            let mut prep = hud_popover_frame().begin(ui);

            prep.content_ui.set_width(inner_w);
            prep.content_ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = 9.0;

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
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if hud_close_btn(ui).clicked() {
                            ui_state.hud.show_display = false;
                        }
                        hud_badge(ui, Lead::Dot, &cur_res_badge, APPLE_CYAN);
                        if show_remote_settings
                            && info
                                .virtual_display_state
                                .as_ref()
                                .is_some_and(|v| v.primary_is_hdr)
                        {
                            let r_hdr = hud_badge(ui, Lead::None, "HDR→SDR", APPLE_GREEN);
                            widgets::tip(
                                r_hdr,
                                "检测到远端开启 HDR，已自动启用 FP16 → SDR 色调映射防止画面过亮",
                                None,
                            );
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            widgets::icon_at(ui, Icon::Monitor, 15.0, APPLE_BLUE);
                            widgets::text(ui, "显示与分辨率", bold(13.5), hud_text());
                        });
                    });
                });

                hud_divider(ui);

                if let Some(qualities) = &info.stream_qualities {
                    let display_id = ui_state.remote_monitor_id.unwrap_or(1);
                    let current = qualities.get(&display_id).copied().unwrap_or_default();
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
                        widgets::text(ui, "H.264 目标码率", semibold(11.5), hud_text_2());
                        for bitrate_mbps in StreamQuality::BITRATES_MBPS {
                            if compact_pill_btn(
                                ui,
                                &format!("{bitrate_mbps} Mbps"),
                                current.bitrate_mbps == bitrate_mbps,
                                APPLE_BLUE,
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
                        ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
                        widgets::text(ui, "帧率上限", semibold(11.5), hud_text_2());
                        for max_fps in StreamQuality::FRAME_RATES {
                            if compact_pill_btn(
                                ui,
                                &format!("{max_fps} FPS"),
                                current.max_fps == max_fps,
                                APPLE_BLUE,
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
                        hud_divider(ui);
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
                                    if compact_pill_btn(ui, &label, already, APPLE_BLUE).clicked()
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
                                        hud_text_2(),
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
                                if compact_pill_btn(ui, lbl, active, APPLE_CYAN).clicked() && !active
                                {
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
                                if compact_pill_btn(ui, "恢复原设置", false, APPLE_ORANGE).clicked()
                                {
                                    engine.send(EngineCommand::RestoreRemoteDisplay);
                                }
                            }
                            if let Some((mw, mh)) = local_monitor_px {
                                let label = format!("适配本机 {mw}×{mh}");
                                let already = ds.current_width == mw && ds.current_height == mh;
                                if compact_pill_btn(ui, &label, already, APPLE_BLUE).clicked() {
                                    engine.send(EngineCommand::SetRemoteDisplayConfig {
                                        width: Some(mw),
                                        height: Some(mh),
                                        scale_percent: None,
                                        restore_on_disconnect: None,
                                        drag_wireframe: None,
                                    });
                                }
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                widgets::text(ui, "远端分辨率", semibold(12.0), hud_text_2());
                            });
                        });
                    });

                    let has_vdd_panel = info
                        .virtual_display_state
                        .as_ref()
                        .is_some_and(|v| v.supported);
                    let col_w = ((inner_w - 14.0) * 0.5).max(120.0);
                    egui::ScrollArea::vertical()
                        .id_source("hud_res_modes_scroll")
                        .max_height(if has_vdd_panel { 104.0 } else { 132.0 })
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 5.0;
                            for pair in ds.available_modes.chunks(2) {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    for m in pair {
                                        let active = m.width == ds.current_width
                                            && m.height == ds.current_height;
                                        let label = format!("{}×{}", m.width, m.height);
                                        let sub = format!("{}Hz", m.refresh_hz);
                                        if res_mode_tile(ui, col_w, &label, &sub, active).clicked()
                                            && !active
                                        {
                                            engine.send(EngineCommand::SetRemoteDisplayConfig {
                                                width: Some(m.width),
                                                height: Some(m.height),
                                                scale_percent: None,
                                                restore_on_disconnect: None,
                                                drag_wireframe: None,
                                            });
                                        }
                                    }
                                });
                            }
                        });

                    if !ds.available_scales.is_empty() {
                        ui.horizontal(|ui| {
                            widgets::text(ui, "远端系统 DPI 缩放", semibold(11.5), hud_text_2());
                            widgets::text(
                                ui,
                                &format!("当前 {}%", ds.current_scale_percent),
                                mono(11.0),
                                APPLE_CYAN,
                            );
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
                            for &sc in &ds.available_scales {
                                let active = sc == ds.current_scale_percent;
                                let txt = format!("{sc}%");
                                if compact_pill_btn(ui, &txt, active, APPLE_CYAN).clicked()
                                    && !active
                                {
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
                    if hud_toggle_row(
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
                        if hud_toggle_row(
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
                            .fill(alpha(APPLE_ORANGE, 28))
                            .stroke(Stroke::new(0.8_f32, alpha(APPLE_ORANGE, 85)))
                            .rounding(Rounding::same(10.0))
                            .inner_margin(Margin::symmetric(10.0, 6.0))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                widgets::para(ui, notice, font(11.0), APPLE_ORANGE);
                            });
                    }
                } else if show_remote_settings {
                    Frame::none()
                        .fill(hud_tile_bg())
                        .rounding(Rounding::same(10.0))
                        .inner_margin(Margin::symmetric(10.0, 8.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            widgets::para(
                                ui,
                                "正在同步远端显示器分辨率与缩放列表...",
                                font(11.5),
                                hud_text_3(),
                            );
                        });
                }

                if !info.assisted {
                    if let Some(vdd) = info.virtual_display_state.as_ref().filter(|v| v.supported) {
                        hud_divider(ui);
                        let (vdd_badge, vdd_col) = if vdd.driver_installing {
                            ("安装驱动中".to_string(), APPLE_ORANGE)
                        } else if !vdd.driver_ready {
                            ("未安装驱动".to_string(), APPLE_ORANGE)
                        } else {
                            match vdd.mode {
                                VirtualDisplayMode::Exclusive => {
                                    let ext = vdd.virtual_count.saturating_sub(1);
                                    if ext > 0 {
                                        (format!("独占虚拟屏 +{ext}副屏"), APPLE_GREEN)
                                    } else {
                                        ("独占虚拟屏".to_string(), APPLE_GREEN)
                                    }
                                }
                                VirtualDisplayMode::Extended => {
                                    (format!("已扩展 {} 块副屏", vdd.virtual_count), APPLE_CYAN)
                                }
                                VirtualDisplayMode::AutoFallback => {
                                    ("无头虚拟屏兜底".to_string(), APPLE_CYAN)
                                }
                                VirtualDisplayMode::Off => (
                                    vdd.driver_version
                                        .clone()
                                        .unwrap_or_else(|| "已就绪".to_string()),
                                    hud_text_2(),
                                ),
                            }
                        };

                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                hud_badge(ui, Lead::Dot, &vdd_badge, vdd_col);
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    widgets::text(ui, "远端虚拟显示器", semibold(12.0), hud_text_2());
                                });
                            });
                        });

                        if !vdd.driver_ready {
                            widgets::para(
                                ui,
                                "安装 WHQL 虚拟屏驱动后，可一键切入干净 SDR 独占虚拟主屏（屏蔽物理屏/旧屏）或动态新增虚拟扩展副屏。",
                                font(11.0),
                                hud_text_3(),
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
                                        APPLE_BLUE,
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
                                    APPLE_GREEN,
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
                                        APPLE_CYAN,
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
                                        "保留主屏不变，动态新增一块虚拟扩展副屏并自动适配本机分辨率",
                                        None,
                                    );
                                });

                                if has_removable_ext {
                                    let r_rm = compact_pill_btn(ui, "移除副屏", false, hud_text_2());
                                    if r_rm.clicked() {
                                        engine.send(EngineCommand::VirtualDisplayCommand(
                                            VirtualDisplayAction::RemoveLastExtendedDisplay,
                                        ));
                                    }
                                }

                                if has_session_vdd {
                                    let r_off =
                                        compact_pill_btn(ui, "恢复原显示器", false, APPLE_ORANGE);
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
                                            APPLE_BLUE,
                                        );
                                        if r_fix.clicked() {
                                            engine.send(EngineCommand::VirtualDisplayCommand(
                                                VirtualDisplayAction::InstallDriver,
                                            ));
                                        }
                                        widgets::tip(
                                            r_fix,
                                            "向远端写入 2K/4K 预置分辨率、绑定物理独立显卡并完整重载 ParsecVDA 驱动",
                                            None,
                                        );
                                    });
                                }
                            });
                        }

                        if let Some(notice) = &vdd.last_notice {
                            let is_warn = notice.starts_with('⚠');
                            let col = if is_warn { APPLE_ORANGE } else { APPLE_CYAN };
                            Frame::none()
                                .fill(alpha(col, 24))
                                .stroke(Stroke::new(0.8_f32, alpha(col, 75)))
                                .rounding(Rounding::same(10.0))
                                .inner_margin(Margin::symmetric(9.0, 6.0))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    widgets::para(
                                        ui,
                                        notice,
                                        font(11.0),
                                        if is_warn { APPLE_ORANGE } else { hud_text_2() },
                                    );
                                });
                        }
                    }
                }

                hud_divider(ui);

                ui.horizontal(|ui| {
                    widgets::text(ui, "本地画面缩放", semibold(11.5), hud_text_2());
                    widgets::text(
                        ui,
                        &ui_state.scale_mode.short_label(),
                        mono(11.0),
                        APPLE_BLUE,
                    );
                });

                let cur_scale_idx = match ui_state.scale_mode {
                    ScaleMode::Fit => 0,
                    ScaleMode::Stretch => 1,
                    ScaleMode::OneToOne => 2,
                    ScaleMode::CustomPercent(_) => 3,
                };
                if let Some(sel) = hud_segmented_control(
                    ui,
                    inner_w,
                    32.0,
                    &[
                        ("自适应", None),
                        ("铺满", None),
                        ("1:1 原画", None),
                        ("自由倍率", None),
                    ],
                    cur_scale_idx,
                ) {
                    let target = match sel {
                        0 => ScaleMode::Fit,
                        1 => ScaleMode::Stretch,
                        2 => ScaleMode::OneToOne,
                        _ => match ui_state.scale_mode {
                            ScaleMode::CustomPercent(p) => ScaleMode::CustomPercent(p),
                            _ => ScaleMode::CustomPercent(125),
                        },
                    };
                    ui_state.scale_mode = target;
                    if !target.supports_pan() {
                        ui_state.pan_mode = false;
                    }
                }

                let cur_pct = match ui_state.scale_mode {
                    ScaleMode::CustomPercent(p) => p,
                    _ => 100,
                };
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(4.5, 4.5);
                    if compact_pill_btn(ui, "－", false, hud_text_2()).clicked() {
                        let next = cur_pct.saturating_sub(10).clamp(25, 300);
                        ui_state.scale_mode = ScaleMode::CustomPercent(next);
                    }
                    for pct in [50u16, 75, 100, 125, 150, 200] {
                        let active = ui_state.scale_mode == ScaleMode::CustomPercent(pct);
                        let lbl = format!("{pct}%");
                        if compact_pill_btn(ui, &lbl, active, APPLE_BLUE).clicked() {
                            ui_state.scale_mode = ScaleMode::CustomPercent(pct);
                        }
                    }
                    if compact_pill_btn(ui, "＋", false, hud_text_2()).clicked() {
                        let next = (cur_pct + 10).clamp(25, 300);
                        ui_state.scale_mode = ScaleMode::CustomPercent(next);
                    }
                });

                widgets::para(
                    ui,
                    "提示：F10 循环切换缩放 · 超屏时按 ScrollLock 可用方向键或中键拖拽平移",
                    font(10.5),
                    hud_text_3(),
                );
            });

            pop_rect = prep.end(ui).rect;
            paint_popover_sheen(ui.painter(), pop_rect);
        });

    ctx.data_mut(|d| d.insert_temp(popover_id.with("rect"), pop_rect));
}

// ───────────────────── 4. 远端隐私与安全浮层 ─────────────────────

fn render_privacy_popover(
    ctx: &egui::Context,
    popover_id: Id,
    screen: Rect,
    hud_rect: Rect,
    info: &ConnectedSessionInfo,
    ui_state: &mut UiLocalState,
    engine: &EngineHandle,
) {
    let pop_w = 344.0;
    let (px, py, est_h) = popover_origin(ctx, popover_id, screen, hud_rect, pop_w, 276.0, false);
    let mut pop_rect = Rect::from_min_size(pos2(px, py), vec2(pop_w, est_h));

    egui::Area::new(popover_id)
        .order(Order::Foreground)
        .fixed_pos(pos2(px, py))
        .show(ctx, |ui| {
            let inner_w = pop_w - 28.0;
            let mut prep = hud_popover_frame().begin(ui);

            prep.content_ui.set_width(inner_w);
            prep.content_ui.vertical(|ui| {
                ui.set_width(inner_w);
                ui.spacing_mut().item_spacing.y = 10.0;

                let (badge_txt, badge_col) = match &info.privacy_state {
                    Some(ps) if ps.privacy_curtain_active => ("物理屏已遮挡", APPLE_ORANGE),
                    Some(ps) if ps.privacy_curtain_enabled => ("遮罩待命", APPLE_ORANGE),
                    Some(ps) if ps.auto_lock_on_disconnect => ("断连自动锁屏", APPLE_CYAN),
                    _ => ("标准共享", hud_text_3()),
                };

                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if hud_close_btn(ui).clicked() {
                            ui_state.hud.show_privacy = false;
                        }
                        hud_badge(ui, Lead::Dot, badge_txt, badge_col);
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            widgets::icon_at(ui, Icon::ShieldCheck, 15.0, APPLE_BLUE);
                            widgets::text(ui, "远端隐私与安全", bold(13.5), hud_text());
                        });
                    });
                });

                if let Some(ps) = &info.privacy_state {
                    let is_mac_host = info.host_os == PlatformOs::MacOs;
                    let gap = 8.0;
                    let tile_w = (inner_w - gap) * 0.5;

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        let curtain_sub = if !ps.supports_privacy_curtain {
                            if is_mac_host { "需屏幕录制权限" } else { "需 Win10 2004+" }
                        } else if ps.privacy_curtain_active {
                            "物理屏已遮挡"
                        } else if ps.privacy_curtain_enabled {
                            "遮罩待命"
                        } else {
                            "防现场窥屏误触"
                        };
                        if hud_cc_tile(
                            ui,
                            tile_w,
                            92.0,
                            Icon::EyeOff,
                            "隐私屏保",
                            Some(curtain_sub),
                            ps.privacy_curtain_enabled,
                            APPLE_ORANGE,
                            true,
                            false,
                        )
                        .clicked()
                        {
                            engine.send(EngineCommand::SetRemotePrivacyConfig {
                                privacy_curtain: Some(!ps.privacy_curtain_enabled),
                                auto_lock_on_disconnect: None,
                            });
                        }

                        if hud_cc_tile(
                            ui,
                            tile_w,
                            92.0,
                            Icon::Lock,
                            "断连自动锁屏",
                            Some(if ps.auto_lock_on_disconnect {
                                "任何断开均锁屏"
                            } else {
                                "未启用"
                            }),
                            ps.auto_lock_on_disconnect,
                            APPLE_BLUE,
                            true,
                            false,
                        )
                        .clicked()
                        {
                            engine.send(EngineCommand::SetRemotePrivacyConfig {
                                privacy_curtain: None,
                                auto_lock_on_disconnect: Some(!ps.auto_lock_on_disconnect),
                            });
                        }
                    });

                    let esc_hint = if is_mac_host {
                        "现场按 Ctrl+Option+Esc 可立即退出隐私遮挡并恢复本机控制。"
                    } else {
                        "现场按 Ctrl+Alt+End 可立即退出隐私遮挡并锁屏。"
                    };
                    widgets::para(ui, esc_hint, font(11.0), hud_text_3());

                    if let Some(notice) = &ps.last_notice {
                        let col = if ps.privacy_curtain_active {
                            APPLE_CYAN
                        } else {
                            APPLE_ORANGE
                        };
                        Frame::none()
                            .fill(alpha(col, 24))
                            .stroke(Stroke::new(0.8_f32, alpha(col, 76)))
                            .rounding(Rounding::same(10.0))
                            .inner_margin(Margin::symmetric(9.0, 6.0))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                widgets::para(ui, notice, font(11.0), col);
                            });
                    }

                    if ps.supports_auto_lock {
                        hud_divider(ui);
                        let (btn_r, resp) =
                            ui.allocate_exact_size(vec2(inner_w, 36.0), Sense::click());
                        let hov = resp.hovered();
                        let p = ui.painter();
                        p.rect(
                            btn_r,
                            Rounding::same(12.0),
                            alpha(APPLE_RED, if hov { 72 } else { 52 }),
                            Stroke::new(0.8_f32, alpha(APPLE_RED, 110)),
                        );
                        let lbl = p.layout_no_wrap(
                            "立即锁屏并断开".to_string(),
                            semibold(12.5),
                            Color32::from_rgb(255, 118, 110),
                        );
                        let total_w = 14.0 + 6.0 + lbl.size().x;
                        let sx = btn_r.center().x - total_w * 0.5;
                        icons::paint(
                            p,
                            Rect::from_center_size(pos2(sx + 7.0, btn_r.center().y), Vec2::splat(14.0)),
                            Icon::Lock,
                            Color32::from_rgb(255, 118, 110),
                        );
                        p.galley(
                            pos2(sx + 20.0, btn_r.center().y - lbl.size().y * 0.5),
                            lbl,
                            Color32::from_rgb(255, 118, 110),
                        );
                        if hov {
                            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
                        }
                        if resp
                            .on_hover_text("立即锁定远端系统屏幕并结束本次远控")
                            .clicked()
                        {
                            ui_state.hud.show_privacy = false;
                            ui_state.request_exit_fullscreen = true;
                            engine.send(EngineCommand::LockAndDisconnectRemote);
                        }
                    }
                } else {
                    Frame::none()
                        .fill(hud_tile_bg())
                        .rounding(Rounding::same(12.0))
                        .inner_margin(Margin::symmetric(12.0, 10.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            widgets::para(
                                ui,
                                "正在同步远端隐私与锁屏能力...",
                                font(11.5),
                                hud_text_3(),
                            );
                        });
                }
            });

            pop_rect = prep.end(ui).rect;
            paint_popover_sheen(ui.painter(), pop_rect);
        });

    ctx.data_mut(|d| d.insert_temp(popover_id.with("rect"), pop_rect));
}

// ───────────────────── 浮层内部微件 ─────────────────────

fn compact_pill_btn(ui: &mut Ui, label: &str, active: bool, tint: Color32) -> Response {
    let g = ui.painter().layout_no_wrap(
        label.to_string(),
        if active { semibold(11.0) } else { font(11.0) },
        Color32::PLACEHOLDER,
    );
    let w = (g.size().x + 16.0).max(26.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 25.0), Sense::click());
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let (fill, stroke, txt) = if active {
            if tint == APPLE_BLUE || tint == APPLE_CYAN {
                (Color32::WHITE, Stroke::NONE, Color32::from_rgb(28, 28, 30))
            } else {
                (
                    alpha(tint, 52),
                    Stroke::new(1.0_f32, alpha(tint, 130)),
                    Color32::WHITE,
                )
            }
        } else if hovered {
            (hud_tile_hover(), Stroke::NONE, Color32::WHITE)
        } else {
            (hud_tile_bg(), Stroke::NONE, hud_text_2())
        };
        p.rect(rect, Rounding::same(12.5), fill, stroke);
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
) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 28.0), Sense::click());
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let (fill, stroke, fg, sub_c) = if active {
            (
                alpha(APPLE_BLUE, 68),
                Stroke::new(1.0_f32, alpha(APPLE_BLUE, 180)),
                Color32::WHITE,
                APPLE_CYAN,
            )
        } else if hovered {
            (hud_tile_hover(), Stroke::NONE, Color32::WHITE, hud_text_2())
        } else {
            (hud_tile_bg(), Stroke::NONE, hud_text(), hud_text_3())
        };
        p.rect(rect, Rounding::same(9.0), fill, stroke);
        let cy = rect.center().y;
        let x0 = if active {
            icons::paint(
                p,
                Rect::from_center_size(pos2(rect.left() + 13.0, cy), Vec2::splat(11.0)),
                Icon::Check,
                Color32::WHITE,
            );
            rect.left() + 23.0
        } else {
            rect.left() + 10.0
        };
        let main_g = p.layout_no_wrap(res_label.to_string(), mono(11.5), fg);
        p.galley(pos2(x0, cy - main_g.size().y * 0.5), main_g, fg);
        let sub_g = p.layout_no_wrap(hz_label.to_string(), mono(10.0), sub_c);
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
    history: &VecDeque<f32>,
    cur_rtt: f64,
    jitter_ms: f64,
    color: Color32,
) {
    let w = ui.available_width();
    let h = 60.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let p = ui.painter();

    p.rect_filled(rect, Rounding::same(14.0), Color32::from_rgb(35, 35, 39));

    let plot = Rect::from_min_max(
        pos2(rect.left() + 4.0, rect.top() + 22.0),
        pos2(rect.right() - 4.0, rect.bottom() - 4.0),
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
        let fill_top = alpha(color, 84);
        let fill_bot = alpha(color, 0);
        for seg in pts.windows(2) {
            let base = mesh.vertices.len() as u32;
            mesh.colored_vertex(seg[0], fill_top);
            mesh.colored_vertex(seg[1], fill_top);
            mesh.colored_vertex(pos2(seg[0].x, rect.bottom() - 3.0), fill_bot);
            mesh.colored_vertex(pos2(seg[1].x, rect.bottom() - 3.0), fill_bot);
            mesh.add_triangle(base, base + 1, base + 2);
            mesh.add_triangle(base + 1, base + 3, base + 2);
        }
        p.add(Shape::mesh(mesh));
        p.add(Shape::line(pts, Stroke::new(1.8_f32, color)));
    } else {
        let y = plot.center().y;
        p.line_segment(
            [pos2(plot.left(), y), pos2(plot.right(), y)],
            Stroke::new(1.6_f32, color),
        );
    }

    widgets::paint_text(
        p,
        pos2(rect.left() + 10.0, rect.top() + 6.0),
        Align2::LEFT_TOP,
        "延迟 RTT",
        font(10.5),
        hud_text_2(),
    );
    widgets::paint_text(
        p,
        pos2(rect.right() - 10.0, rect.top() + 6.0),
        Align2::RIGHT_TOP,
        &format!("均值 {avg:.1} · 峰值 {peak:.1} · ±{jitter_ms:.1}ms"),
        mono(10.0),
        hud_text_3(),
    );
}

fn paint_bitrate_loss_chart(
    ui: &mut Ui,
    mbps_history: &VecDeque<f32>,
    loss_history: &VecDeque<f32>,
    cur_mbps: f64,
    cur_loss_pct: f64,
) {
    let w = ui.available_width();
    let h = 48.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let p = ui.painter();

    p.rect_filled(rect, Rounding::same(14.0), Color32::from_rgb(35, 35, 39));

    let plot = Rect::from_min_max(
        pos2(rect.left() + 4.0, rect.top() + 20.0),
        pos2(rect.right() - 4.0, rect.bottom() - 4.0),
    );

    let peak_mbps = mbps_history
        .iter()
        .copied()
        .fold(cur_mbps as f32, f32::max)
        .max(0.5);
    let max_mbps = (peak_mbps * 1.35).max(2.0);
    let col = APPLE_BLUE;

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
        let fill_top = alpha(col, 68);
        let fill_bot = alpha(col, 0);
        for seg in pts.windows(2) {
            let base = mesh.vertices.len() as u32;
            mesh.colored_vertex(seg[0], fill_top);
            mesh.colored_vertex(seg[1], fill_top);
            mesh.colored_vertex(pos2(seg[0].x, rect.bottom() - 3.0), fill_bot);
            mesh.colored_vertex(pos2(seg[1].x, rect.bottom() - 3.0), fill_bot);
            mesh.add_triangle(base, base + 1, base + 2);
            mesh.add_triangle(base + 1, base + 3, base + 2);
        }
        p.add(Shape::mesh(mesh));
        p.add(Shape::line(pts, Stroke::new(1.6_f32, col)));

        for (i, &loss) in loss_history.iter().enumerate() {
            if loss >= 0.5 && n > 1 {
                let x = egui::lerp(plot.left()..=plot.right(), i as f32 / (n - 1) as f32);
                let h_ratio = (loss / 10.0).clamp(0.25, 1.0);
                let top_y = egui::lerp(plot.bottom()..=plot.top(), h_ratio);
                p.line_segment(
                    [pos2(x, plot.bottom()), pos2(x, top_y)],
                    Stroke::new(2.2_f32, alpha(APPLE_ORANGE, 225)),
                );
            }
        }
    }

    widgets::paint_text(
        p,
        pos2(rect.left() + 10.0, rect.top() + 5.0),
        Align2::LEFT_TOP,
        "码率 & 丢包",
        font(10.5),
        hud_text_2(),
    );
    let right_txt = if cur_loss_pct >= 0.5 {
        format!("实时 {cur_mbps:.1}M · 丢包 {cur_loss_pct:.1}%")
    } else {
        format!("实时 {cur_mbps:.1} Mbps · 峰值 {peak_mbps:.1}")
    };
    widgets::paint_text(
        p,
        pos2(rect.right() - 10.0, rect.top() + 5.0),
        Align2::RIGHT_TOP,
        &right_txt,
        mono(10.0),
        if cur_loss_pct >= 1.0 {
            loss_color(cur_loss_pct)
        } else {
            hud_text_3()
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
    let (rect, _) = ui.allocate_exact_size(vec2(width, 46.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, Rounding::same(12.0), hud_tile_bg());
    let label_g = p.layout_no_wrap(label.to_string(), font(10.0), hud_text_3());
    let label_w = label_g.size().x;
    p.galley(pos2(rect.left() + 10.0, rect.top() + 5.0), label_g, hud_text_3());
    let sub_max_w = (width - 20.0 - label_w - 6.0).max(52.0);
    let sub_g = widgets::galley_truncated(p, sub, font(9.5), hud_text_3(), sub_max_w);
    p.galley(
        pos2(rect.right() - sub_g.size().x - 10.0, rect.top() + 5.5),
        sub_g,
        hud_text_3(),
    );
    let vf = if is_mono { mono(12.5) } else { semibold(11.5) };
    let vg = widgets::galley_truncated(p, value, vf, color, width - 20.0);
    p.galley(
        pos2(rect.left() + 10.0, rect.bottom() - vg.size().y - 6.0),
        vg,
        color,
    );
}

fn link_presentation(mode: &LinkMode) -> (&'static str, &'static str, Color32) {
    match mode {
        LinkMode::LanDirect => ("LAN", "局域网直连", APPLE_GREEN),
        LinkMode::P2pDirect => ("P2P", "P2P 直连", APPLE_GREEN),
        LinkMode::MeshRelay { .. } | LinkMode::CloudRelay { .. } => ("中继", "中继转发", APPLE_ORANGE),
        LinkMode::Connecting => ("协商", "链路协商", APPLE_CYAN),
    }
}

fn rtt_color(rtt_ms: f64) -> Color32 {
    if rtt_ms < 25.0 {
        APPLE_GREEN
    } else if rtt_ms < 60.0 {
        APPLE_CYAN
    } else if rtt_ms < 100.0 {
        APPLE_ORANGE
    } else {
        APPLE_RED
    }
}

fn loss_color(loss_pct: f64) -> Color32 {
    if loss_pct < 0.5 {
        APPLE_GREEN
    } else if loss_pct < 3.0 {
        APPLE_ORANGE
    } else {
        APPLE_RED
    }
}

fn decode_color(decode_ms: f64) -> Color32 {
    if decode_ms < 8.0 {
        APPLE_GREEN
    } else if decode_ms < 18.0 {
        APPLE_CYAN
    } else if decode_ms < 30.0 {
        APPLE_ORANGE
    } else {
        APPLE_RED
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

/// 实时网络与编解码健康诊断（结合链路、RTT、抖动、丢包与解码耗时输出可执行建议）
pub(crate) fn evaluate_stream_health(
    link_mode: &LinkMode,
    rtt_ms: f64,
    jitter_ms: f64,
    loss_pct: f64,
    decode_ms: f64,
) -> (Color32, String, bool) {
    if loss_pct >= 5.0 {
        (
            APPLE_RED,
            format!("丢包严重（{loss_pct:.1}%），被控端上行带宽不足或网络拥堵，建议降低码率/帧率"),
            true,
        )
    } else if rtt_ms >= 150.0 {
        (
            APPLE_RED,
            format!("网络延迟过高（{rtt_ms:.0}ms），建议切换更稳网络或调低码率保流畅"),
            true,
        )
    } else if decode_ms >= 30.0 {
        (
            APPLE_RED,
            format!("帧解码偏慢（{decode_ms:.1}ms frm），建议降低分辨率或切至极速视频模式"),
            true,
        )
    } else if loss_pct >= 1.0 {
        (
            APPLE_ORANGE,
            format!("检测到轻微丢包（{loss_pct:.1}%），若画面发糊可适当下调目标码率"),
            true,
        )
    } else if matches!(link_mode, LinkMode::MeshRelay { .. } | LinkMode::CloudRelay { .. }) {
        (
            APPLE_ORANGE,
            format!("当前为中继转发（{rtt_ms:.0}ms），带宽受中继限制，可放行 UDP 改善直连"),
            false,
        )
    } else if rtt_ms >= 80.0 || jitter_ms >= 20.0 {
        (
            APPLE_ORANGE,
            format!("网络存在波动（延迟 {rtt_ms:.0}ms · 抖动 ±{jitter_ms:.1}ms），建议优先使用有线/5G Wi-Fi"),
            true,
        )
    } else if decode_ms >= 18.0 {
        (
            APPLE_ORANGE,
            format!("帧解码负载偏高（{decode_ms:.1}ms frm），如感掉帧可降低远端分辨率"),
            true,
        )
    } else {
        (
            APPLE_GREEN,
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
