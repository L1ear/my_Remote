//! 远控桌面悬浮控制胶囊（与 ui_preview.html `.hud` 及 `.pop` 1:1 像素级对齐）
//!
//! 特性：
//! - 42px 高玻璃胶囊顶栏：自由拖拽抓手 + 柔和底遥测簇 + 无描边清爽快捷按钮 + 实心红断开胶囊
//! - 双形态：收起态超薄半透明胶囊 ↔ 展开态一级直达工具条
//! - 智能自动淡化（未固定且鼠标移开时平滑降低透明度，悬停平滑高亮）
//! - 实时串流监控浮层（336px 宽，RTT 延迟面积折线图 + 2×3 核心指标网格，长编码名零截断）
//! - 分辨率与缩放综合浮层（远端热切分辨率 + 系统 DPI + 本地自由倍率）
//! - 100% 键鼠事件隔离，绝不向远端桌面穿透

use super::display_tabs::TAB_HEIGHT;
use super::icons::{self, Icon};
use super::state::UiLocalState;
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
use my_remote_proto::{ColorMode, InputEvent, LinkMode, PlatformOs, StandardCursor, StreamQuality};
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
    ui_state.hud.record_rtt(info.rtt_ms);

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

    let last_hud_rect: Option<Rect> = ctx.data(|d| d.get_temp(hud_id.with("rect")));
    let last_pop_rect: Option<Rect> = ctx.data(|d| d.get_temp(popover_id.with("rect")));
    let last_disp_rect: Option<Rect> = ctx.data(|d| d.get_temp(display_pop_id.with("rect")));
    let last_priv_rect: Option<Rect> = ctx.data(|d| d.get_temp(privacy_pop_id.with("rect")));
    let pointer_pos = ctx.input(|i| i.pointer.hover_pos().or(i.pointer.interact_pos()));

    let near_hud = pointer_pos
        .zip(last_hud_rect)
        .map(|(pt, r)| r.expand(12.0).contains(pt))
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

    let target_opacity = if ui_state.hud.pinned
        || ui_state.hud.show_stats
        || ui_state.hud.show_display
        || ui_state.hud.show_privacy
        || ui_state.hud.dragging
        || near_hud
        || near_pop
        || near_disp
        || near_priv
    {
        1.0
    } else if ui_state.hud.expanded {
        0.88
    } else {
        0.42
    };
    let opacity = ctx.animate_value_with_time(hud_id.with("opacity"), target_opacity, 0.20);

    let ppp = ctx.pixels_per_point().max(1.0);
    let hud_size = ui_state.hud.last_size;
    let computed_pos = compute_hud_pos(work_screen, ui_state.hud.pos, hud_size, ppp);
    if ui_state.hud.pos.is_some() {
        ui_state.hud.pos = Some(computed_pos);
    }

    let (link_short, link_full, link_col) = link_presentation(&info.link_mode);
    let rtt_col = rtt_color(info.rtt_ms);
    let rtt_bars = icons::rtt_level(Some(info.rtt_ms));

    let mut hud_rect = Rect::from_min_size(computed_pos, hud_size);

    egui::Area::new(hud_id)
        .order(Order::Foreground)
        .fixed_pos(computed_pos)
        .show(ctx, |ui| {
            let radius = if ui_state.hud.expanded { 21.0 } else { 15.0 };
            let glass_fill = glass(if is_light() { 224 } else { 230 });
            let stroke_col = glass_stroke();
            let shadow = Shadow {
                offset: vec2(0.0, 8.0),
                blur: 24.0,
                spread: 0.0,
                color: Color32::from_black_alpha(shadow_alpha((110.0 * opacity) as u8)),
            };

            let margin = if ui_state.hud.expanded {
                Margin {
                    left: 6.0,
                    right: 6.0,
                    top: 6.0,
                    bottom: 6.0,
                }
            } else {
                Margin::symmetric(8.0, 4.0)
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
            prep.content_ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;

                // ── 拖拽抓手（双击回正顶部居中） ──
                let grip_resp = paint_drag_grip(ui, ui_state.hud.dragging);
                if grip_resp.dragged() {
                    let base = ui_state.hud.pos.unwrap_or(computed_pos);
                    let next = base + grip_resp.drag_delta();
                    ui_state.hud.pos =
                        Some(clamp_hud_pos(work_screen, next, ui_state.hud.last_size, ppp));
                    ui_state.hud.dragging = true;
                } else {
                    ui_state.hud.dragging = false;
                }
                if grip_resp.double_clicked() {
                    ui_state.hud.pos = None;
                }

                if !ui_state.hud.expanded {
                    render_collapsed_pill(ui, info, link_short, link_col, rtt_col, ui_state);
                } else {
                    // 1. 遥测胶囊簇（严格匹配 `.hud .tele`：柔和底 + 光点 + 主机名 + 信号柱 + 绿延迟 + 帧率 + 箭头）
                    let stats_btn = render_telemetry_cluster(
                        ui,
                        info,
                        link_col,
                        rtt_col,
                        rtt_bars,
                        ui_state.hud.show_stats,
                    );
                    if stats_btn.clicked() {
                        ui_state.hud.show_stats = !ui_state.hud.show_stats;
                        if ui_state.hud.show_stats {
                            ui_state.hud.show_display = false;
                            ui_state.hud.show_privacy = false;
                        }
                    }
                    widgets::tip(stats_btn, "查看实时延迟曲线与串流监控", None);

                    hud_v_divider(ui);

                    // 2. 画质模式（严格匹配 `.hc.q`：青色文字 + 12% 青淡底，无生硬描边）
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

                    // 3. 缩放与远端分辨率（匹配 `[⛶ 自适应]`）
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
                        ui_state.hud.show_display = !ui_state.hud.show_display;
                        if ui_state.hud.show_display {
                            ui_state.hud.show_stats = false;
                            ui_state.hud.show_privacy = false;
                        }
                    }
                    widgets::tip(
                        r_disp,
                        if info.assisted {
                            "调整本地画面缩放"
                        } else {
                            "切换远端显示器分辨率、系统 DPI 与本地画面缩放"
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

                    // 4. 控制 / 只读切换（严格匹配 `.hc.ctl`：绿指针图标 + 绿字，无杂乱外框）
                    let (vo_ic, vo_lbl, vo_bg, vo_col) = if info.view_only {
                        (Icon::Eye, "只读", true, AMBER())
                    } else {
                        (Icon::Mouse, "控制", false, GREEN())
                    };
                    let r_vo = hud_chip_btn(ui, vo_ic, Some(vo_lbl), vo_bg, Some(vo_col));
                    if r_vo.clicked() {
                        let next = !info.view_only;
                        if next {
                            engine.send_input(InputEvent::ReleaseAll);
                        }
                        engine.send(EngineCommand::SetViewOnly(next));
                    }
                    widgets::tip(
                        r_vo,
                        if info.view_only {
                            "当前为纯观看只读模式，点击恢复键鼠控制"
                        } else {
                            "当前正在键鼠控制，点击切换为只读观看"
                        },
                        None,
                    );

                    // 5. 释放修饰键（匹配 `[⌨ 释键]`）
                    let now = ui.input(|i| i.time);
                    let flashed = now < ui_state.hud.release_flash_until;
                    let r_rel = hud_chip_btn(
                        ui,
                        if flashed { Icon::Check } else { Icon::Keyboard },
                        Some(if flashed { "已释键" } else { "释键" }),
                        flashed,
                        if flashed { Some(GREEN()) } else { None },
                    );
                    if r_rel.clicked() {
                        engine.send_input(InputEvent::ReleaseAll);
                        ui_state.hud.release_flash_until = now + 0.9;
                        ui.ctx().request_repaint_after(Duration::from_millis(950));
                    }
                    widgets::tip(r_rel, "释放远端所有可能卡住的按键与修饰键", None);

                    // 6. 远端隐私屏保与自动锁屏（`[👁 隐私]`，支持 Windows 与 macOS 被控端）及 Windows 原生 `[🔑 CAD]`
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
                        let r_priv = hud_chip_btn(ui, priv_ic, Some(priv_lbl), priv_bg, priv_col);
                        if r_priv.clicked() {
                            ui_state.hud.show_privacy = !ui_state.hud.show_privacy;
                            if ui_state.hud.show_privacy {
                                ui_state.hud.show_stats = false;
                                ui_state.hud.show_display = false;
                            }
                        }
                        widgets::tip(
                            r_priv,
                            "远端隐私屏保（隐藏被控物理屏幕）与断开自动锁屏",
                            None,
                        );
                    }

                    if info.host_os == PlatformOs::Windows && !info.view_only && !info.assisted {
                        let r_cad = hud_chip_btn(ui, Icon::Key, Some("CAD"), false, None);
                        if r_cad.clicked() {
                            engine.send(EngineCommand::SendSecureAttentionSequence);
                        }
                        widgets::tip(
                            r_cad,
                            "发送 Ctrl+Alt+Del（用于 Windows 锁屏解锁或安全界面）",
                            None,
                        );
                    }

                    // 6.5 全局快捷键透传开关（清晰区分开启/暂停/受限态，悬停展示钩子实时诊断）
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

                    // 7. 三个紧凑 30×30 图标按钮（全屏 / 固定亮度 / 收起，严格匹配 `.hc.ic`）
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

                    let r_pin = hud_chip_btn(
                        ui,
                        Icon::Pin,
                        None,
                        ui_state.hud.pinned,
                        if ui_state.hud.pinned {
                            Some(ACCENT_TEXT())
                        } else {
                            None
                        },
                    );
                    if r_pin.clicked() {
                        ui_state.hud.pinned = !ui_state.hud.pinned;
                    }
                    widgets::tip(
                        r_pin,
                        if ui_state.hud.pinned {
                            "已固定亮度（点击恢复自动淡出）"
                        } else {
                            "固定悬浮窗亮度"
                        },
                        None,
                    );

                    let r_min = hud_chip_btn(ui, Icon::ChevronUp, None, false, None);
                    if r_min.clicked() {
                        ui_state.hud.expanded = false;
                        ui_state.hud.show_stats = false;
                        ui_state.hud.show_display = false;
                        ui_state.hud.show_privacy = false;
                    }
                    widgets::tip(r_min, "收起为极简状态胶囊", None);

                    hud_v_divider(ui);

                    // 8. 实心红断开胶囊（严格匹配 `.hc.end`：30px 高实心红 + 纯白文字）
                    if Btn::danger_solid("断开")
                        .icon(Icon::Power)
                        .pill()
                        .height(30.0)
                        .size(12.0)
                        .show(ui)
                        .on_hover_text("结束本次远控会话并返回设备中心")
                        .clicked()
                    {
                        ui_state.request_exit_fullscreen = true;
                        engine.send(EngineCommand::CancelOrDisconnect);
                    }
                }
            });

            if let Some(tabs) = ui_state
                .display_tabs
                .as_ref()
                .filter(|tabs| is_fullscreen && tabs.visible(info))
            {
                let width = tabs.strip_width(info, screen.width().min(390.0) - 24.0);
                let (rect, _) = prep
                    .content_ui
                    .allocate_exact_size(vec2(width, TAB_HEIGHT), Sense::hover());
                tabs.render(
                    &mut prep.content_ui,
                    rect,
                    info,
                    &mut ui_state.display_tab_action,
                );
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

    let measured = hud_rect.size();
    if (measured - ui_state.hud.last_size).length() > 1.5 {
        ui_state.hud.last_size = measured;
        ctx.request_repaint();
    }
    ctx.data_mut(|d| d.insert_temp(hud_id.with("rect"), hud_rect));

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

    if let Some(prog) = &info.clipboard_transfer {
        let popover_open = ui_state.hud.expanded
            && (ui_state.hud.show_stats
                || ui_state.hud.show_display
                || ui_state.hud.show_privacy);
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
            if info.host_os == PlatformOs::MacOs {
                // 兼容尚未升级的旧版 macOS 被控端（避免 macOS 打字自动隐藏本地光标误把控制端指针藏没）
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

fn compute_hud_pos(screen: Rect, custom: Option<Pos2>, size: Vec2, ppp: f32) -> Pos2 {
    let raw = custom
        .unwrap_or_else(|| Pos2::new(screen.center().x - size.x * 0.5, screen.top() + 10.0));
    clamp_hud_pos(screen, raw, size, ppp)
}

fn clamp_hud_pos(screen: Rect, pos: Pos2, size: Vec2, ppp: f32) -> Pos2 {
    let min_x = screen.left() + 8.0;
    let max_x = (screen.right() - size.x - 8.0).max(min_x);
    let min_y = screen.top() + 6.0;
    let max_y = (screen.bottom() - size.y - 8.0).max(min_y);
    Pos2::new(
        snap_px(pos.x.clamp(min_x, max_x), ppp),
        snap_px(pos.y.clamp(min_y, max_y), ppp),
    )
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
    resp.on_hover_text("拖拽自由移动悬浮窗 · 双击回到顶部居中")
}

fn render_collapsed_pill(
    ui: &mut Ui,
    info: &ConnectedSessionInfo,
    link_short: &str,
    link_col: Color32,
    rtt_col: Color32,
    ui_state: &mut UiLocalState,
) {
    let label_str = format!(
        "{} · {} {:.1}ms · {:.0} FPS",
        truncate_chars(&info.host_name, 16),
        link_short,
        info.rtt_ms,
        info.fps
    );
    let g = ui
        .painter()
        .layout_no_wrap(label_str, semibold(12.0), TEXT());
    let w = 14.0 + g.size().x + 22.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 24.0), Sense::click());
    let hovered = resp.hovered();

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if hovered {
            p.rect_filled(rect, Rounding::same(12.0), hl(14));
        }
        widgets::glow_dot(
            ui,
            Pos2::new(rect.left() + 7.0, rect.center().y),
            3.2,
            link_col,
            false,
        );
        p.galley(
            Pos2::new(rect.left() + 16.0, rect.center().y - g.size().y * 0.5),
            g,
            if hovered { TEXT_STRONG() } else { TEXT() },
        );
        icons::paint(
            p,
            Rect::from_center_size(
                Pos2::new(rect.right() - 10.0, rect.center().y),
                Vec2::splat(12.0),
            ),
            Icon::ChevronDown,
            if hovered { rtt_col } else { TEXT_2() },
        );
    }
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    if resp.clicked() {
        ui_state.hud.expanded = true;
    }
    resp.on_hover_text("点击展开完整悬浮控制条");
}

/// 遥测簇（严格匹配 `.hud .tele`：30px 高、15px 圆角、常驻 6% 柔和胶囊底、无外描边）
fn render_telemetry_cluster(
    ui: &mut Ui,
    info: &ConnectedSessionInfo,
    link_col: Color32,
    rtt_col: Color32,
    rtt_bars: u8,
    stats_open: bool,
) -> Response {
    let p = ui.painter();
    let host_g = widgets::galley_truncated(p, &info.host_name, bold(12.5), TEXT(), 112.0);
    let rtt_txt = format!("{:.1}ms", info.rtt_ms);
    let rtt_g = p.layout_no_wrap(rtt_txt, mono(11.5), rtt_col);
    let fps_txt = format!("{:.0} FPS", info.fps);
    let fps_g = p.layout_no_wrap(fps_txt, mono(11.5), TEXT_2());

    let total_w = 10.0
        + 8.0 // dot
        + 7.0
        + host_g.size().x
        + 7.0
        + 14.0 // signal bars
        + 7.0
        + rtt_g.size().x
        + 7.0
        + fps_g.size().x
        + 6.0
        + 13.0 // chevron
        + 10.0;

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

        widgets::glow_dot(ui, Pos2::new(x + 4.0, cy), 4.0, link_col, false);
        x += 15.0;

        p.galley(Pos2::new(x, cy - host_g.size().y * 0.5), host_g.clone(), TEXT());
        x += host_g.size().x + 7.0;

        icons::signal_bars(
            p,
            Rect::from_min_size(Pos2::new(x, cy - 5.0), vec2(14.0, 10.0)),
            rtt_bars,
            link_col,
            alpha(link_col, 64),
        );
        x += 21.0;

        p.galley(Pos2::new(x, cy - rtt_g.size().y * 0.5), rtt_g.clone(), rtt_col);
        x += rtt_g.size().x + 7.0;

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

/// 实时串流监控浮层（严格匹配 ui_preview.html `.pop`：336px 宽 + 56px RTT 折线图 + 2×3 宽裕指标砖块）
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
    let pop_w = 336.0;
    let est_h = 268.0;
    let place_above = hud_rect.bottom() + 8.0 + est_h > screen.bottom() - 8.0
        && hud_rect.top() - 8.0 - est_h >= screen.top() + 6.0;
    let ppp = ctx.pixels_per_point().max(1.0);
    let px = snap_px(
        hud_rect.left().clamp(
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
            let inner_w = pop_w - 28.0; // 308px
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
                ui.spacing_mut().item_spacing.y = 10.0;

                // 页头：实时串流监控 + 无边框链路状态胶囊 + 右侧关闭
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if widgets::icon_button(ui, Icon::Close, 22.0, TEXT_3(), false).clicked() {
                            ui_state.hud.show_stats = false;
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            widgets::text(ui, "实时串流监控", bold(13.0), TEXT());
                            widgets::badge(ui, Lead::Dot, link_full, link_col);
                        });
                    });
                });

                // RTT 延迟曲线（`.spark`：56px 高）
                paint_rtt_sparkline(ui, &ui_state.hud.rtt_history, info.rtt_ms, link_col);

                // 2 列 × 3 行核心指标网格（`.tiles { grid-template-columns: 1fr 1fr; gap: 8px; }`）
                let gap = 8.0;
                let tile_w = (inner_w - gap) * 0.5;
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = gap;

                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        stat_tile(
                            ui,
                            tile_w,
                            "往返延迟",
                            &format!("{:.1} ms", info.rtt_ms),
                            rtt_col,
                            true,
                        );
                        stat_tile(
                            ui,
                            tile_w,
                            "渲染帧率",
                            &format!("{:.0} FPS", info.fps),
                            TEXT(),
                            true,
                        );
                    });

                    let res_str = format!("{}×{}", info.desktop_size.0, info.desktop_size.1);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        stat_tile(
                            ui,
                            tile_w,
                            "实时码率",
                            &format!("{:.2} Mbps", info.mbps),
                            TEXT(),
                            true,
                        );
                        stat_tile(ui, tile_w, "远端分辨率", &res_str, TEXT(), true);
                    });

                    let scale_str = ui_state.scale_mode.short_label();
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        stat_tile(ui, tile_w, "编解码管线", &info.codec_label, TEXT(), false);
                        stat_tile(ui, tile_w, "本地缩放", &scale_str, TEXT(), false);
                    });
                });
            });

            pop_rect = prep.end(ui).rect;
        });

    ctx.data_mut(|d| d.insert_temp(popover_id.with("rect"), pop_rect));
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
                    if show_remote_settings {
                        widgets::divider(ui, 1.0);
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
                                if compact_pill_btn(ui, &label, already, ACCENT_TEXT()).clicked() {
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
                                widgets::text(ui, "远端分辨率", semibold(12.0), TEXT_2());
                            });
                        });
                    });

                    let inner_w = ui.available_width();
                    let col_w = ((inner_w - 14.0) * 0.5).max(120.0);
                    egui::ScrollArea::vertical()
                        .id_source("hud_res_modes_scroll")
                        .max_height(132.0)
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
                                    ui_state.request_exit_fullscreen = true;
                                    engine.send(EngineCommand::LockAndDisconnectRemote);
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
            (RAISED(), Stroke::new(1.0_f32, BORDER_STRONG()), TEXT(), TEXT_2())
        } else {
            (INSET(), Stroke::new(1.0_f32, BORDER()), TEXT_2(), TEXT_3())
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
    history: &std::collections::VecDeque<f32>,
    cur_rtt: f64,
    color: Color32,
) {
    let w = ui.available_width();
    let h = 56.0;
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

    let peak = history
        .iter()
        .copied()
        .fold(cur_rtt as f32, f32::max)
        .max(0.1);
    let max_val = (peak * 1.55).max(4.0);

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
        &format!("峰值 {peak:.1}ms"),
        font(10.5),
        TEXT_3(),
    );
}

fn stat_tile(ui: &mut Ui, width: f32, label: &str, value: &str, color: Color32, is_mono: bool) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 44.0), Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        Rounding::same(9.0),
        INSET(),
        Stroke::new(1.0_f32, BORDER()),
    );
    widgets::paint_text(
        p,
        pos2(rect.left() + 10.0, rect.top() + 6.0),
        Align2::LEFT_TOP,
        label,
        font(10.5),
        TEXT_3(),
    );
    let vf = if is_mono { mono(13.0) } else { semibold(12.0) };
    let vg = widgets::galley_truncated(p, value, vf, color, width - 20.0);
    p.galley(
        pos2(rect.left() + 10.0, rect.bottom() - vg.size().y - 6.0),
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

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
