//! 远控桌面悬浮控制胶囊（UU 远程 × Parsec 融合玻璃拟态 HUD）
//!
//! 特性：
//! - 自由拖拽定位 + 视口安全钳制 + 双击抓手快速吸附回顶部居中
//! - 双形态：收起态超薄半透明胶囊（不遮挡 IDE/浏览器标签页） ↔ 展开态一级直达扁平工具条
//! - 智能自动淡化（未固定且鼠标移开时平滑降低透明度，悬停平滑高亮）
//! - 点击遥测区展开实时性能统计浮层（含 Parsec 风格 RTT 延迟曲线、FPS、码率、分辨率、BGRA 4:4:4、链路与缩放模式）
//! - 100% 键鼠事件隔离，绝不向远端桌面穿透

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
use my_remote_proto::{ColorMode, InputEvent, LinkMode, PlatformOs, StandardCursor};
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
    // 远控期间禁止任何残余焦点拦截键盘输入
    ctx.memory_mut(|m| m.stop_text_input());

    // 采样延迟曲线数据
    ui_state.hud.record_rtt(info.rtt_ms);

    let screen = ctx.screen_rect();
    let hud_id = Id::new("remote_floating_hud");
    let popover_id = Id::new("remote_hud_stats_popover");
    let display_pop_id = Id::new("remote_hud_display_popover");

    // 判断鼠标是否在悬浮窗（或统计/显示浮层）附近，驱动平滑淡入淡出
    let last_hud_rect: Option<Rect> = ctx.data(|d| d.get_temp(hud_id.with("rect")));
    let last_pop_rect: Option<Rect> = ctx.data(|d| d.get_temp(popover_id.with("rect")));
    let last_disp_rect: Option<Rect> = ctx.data(|d| d.get_temp(display_pop_id.with("rect")));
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

    let target_opacity = if ui_state.hud.pinned
        || ui_state.hud.show_stats
        || ui_state.hud.show_display
        || ui_state.hud.dragging
        || near_hud
        || near_pop
        || near_disp
    {
        1.0
    } else if ui_state.hud.expanded {
        0.84
    } else {
        0.40
    };
    let opacity = ctx.animate_value_with_time(hud_id.with("opacity"), target_opacity, 0.20);

    // 计算当前安全锚点坐标
    let hud_size = ui_state.hud.last_size;
    let computed_pos = compute_hud_pos(screen, ui_state.hud.pos, hud_size);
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
            let radius = if ui_state.hud.expanded { 20.0 } else { 15.0 };
            let glass_fill = Color32::from_rgba_unmultiplied(11, 15, 24, 232);
            let glass_stroke = Color32::from_rgba_unmultiplied(146, 178, 228, 62);
            let shadow = Shadow {
                offset: vec2(0.0, 8.0),
                blur: 24.0,
                spread: 0.0,
                color: Color32::from_black_alpha((125.0 * opacity) as u8),
            };

            let margin = if ui_state.hud.expanded {
                Margin::symmetric(10.0, 5.0)
            } else {
                Margin::symmetric(9.0, 4.0)
            };

            let mut prep = Frame::none()
                .fill(glass_fill)
                .stroke(Stroke::new(1.0_f32, glass_stroke))
                .rounding(Rounding::same(radius))
                .shadow(shadow)
                .multiply_with_opacity(opacity)
                .inner_margin(margin)
                .begin(ui);

            prep.content_ui.set_opacity(opacity);
            prep.content_ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;

                // ── 拖拽抓手（双击回正顶部居中） ──
                let grip_resp = paint_drag_grip(ui, ui_state.hud.dragging);
                if grip_resp.dragged() {
                    let base = ui_state.hud.pos.unwrap_or(computed_pos);
                    let next = base + grip_resp.drag_delta();
                    ui_state.hud.pos = Some(clamp_hud_pos(screen, next, ui_state.hud.last_size));
                    ui_state.hud.dragging = true;
                } else {
                    ui_state.hud.dragging = false;
                }
                if grip_resp.double_clicked() {
                    ui_state.hud.pos = None;
                }

                if !ui_state.hud.expanded {
                    // ── 收起态：超薄半透明胶囊标签 ──
                    render_collapsed_pill(ui, info, link_short, link_col, rtt_col, ui_state);
                } else {
                    // ── 展开态：完整一级扁平控制条 ──
                    // 1. 可点击遥测簇（切换性能统计浮层）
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
                        ui_state.hud.show_stats = !ui_state.hud.show_stats;
                        if ui_state.hud.show_stats {
                            ui_state.hud.show_display = false;
                        }
                    }
                    widgets::tip(stats_btn, "查看实时延迟曲线与串流参数", None);

                    hud_v_divider(ui);

                    // 2. 画质引擎切换（智能 60fps+4:4:4 / 纯无损 4:4:4 / 极速视频）
                    let (q_lbl, q_active, q_col, next_mode, q_tip) = match info.color_mode {
                        ColorMode::BuildToLossless444 => (
                            "极速4:4:4",
                            true,
                            CYAN,
                            ColorMode::Yuv444,
                            "当前：60fps 硬件 H.264 + 停稳 150ms 4:4:4 锐化（点击切纯无损 4:4:4）",
                        ),
                        ColorMode::Yuv444 => (
                            "纯无损",
                            true,
                            ACCENT_HI,
                            ColorMode::Yuv420,
                            "当前：全程 100% 像素级无损 4:4:4（点击切极速视频 4:2:0）",
                        ),
                        ColorMode::Yuv420 => (
                            "极速视频",
                            false,
                            GREEN,
                            ColorMode::BuildToLossless444,
                            "当前：纯 60fps 硬件 H.264 极速低码率（点击切回 60fps+4:4:4 混合锐化）",
                        ),
                    };
                    let r_qual = hud_chip_btn(ui, Icon::Bolt, Some(q_lbl), q_active, q_col);
                    if r_qual.clicked() {
                        engine.send(EngineCommand::SetColorMode(next_mode));
                    }
                    widgets::tip(r_qual, q_tip, None);

                    // 3. 分辨率与缩放综合控制（打开远端分辨率 + 系统 DPI + 本地自由缩放浮层）
                    let disp_lbl = format!("显示 · {}", ui_state.scale_mode.short_label());
                    let r_disp = hud_chip_btn(
                        ui,
                        Icon::Monitor,
                        Some(&disp_lbl),
                        ui_state.hud.show_display,
                        ACCENT_HI,
                    );
                    if r_disp.clicked() {
                        ui_state.hud.show_display = !ui_state.hud.show_display;
                        if ui_state.hud.show_display {
                            ui_state.hud.show_stats = false;
                        }
                    }
                    widgets::tip(
                        r_disp,
                        "自由切换远端显示器分辨率、系统 DPI 与本地画面缩放",
                        Some(if ui_state.capture_hotkeys {
                            "Ctrl+Alt+F10"
                        } else {
                            "F10"
                        }),
                    );

                    // 4. 画布平移（仅 1:1 或自由放大超屏时显示）
                    if can_pan {
                        let pan_lbl = if ui_state.pan_mode { "平移中" } else { "平移" };
                        let r_pan =
                            hud_chip_btn(ui, Icon::Pan, Some(pan_lbl), ui_state.pan_mode, AMBER);
                        if r_pan.clicked() {
                            ui_state.pan_mode = !ui_state.pan_mode;
                            engine.send_input(InputEvent::ReleaseAll);
                        }
                        widgets::tip(
                            r_pan,
                            "开启后可用方向键或中键拖拽平移放大后的画布",
                            Some("ScrollLock"),
                        );
                    }

                    // 4. 无边框全屏
                    let (fs_ic, fs_lbl) = if is_fullscreen {
                        (Icon::ExitFullscreen, "退出全屏")
                    } else {
                        (Icon::Fullscreen, "全屏")
                    };
                    let r_fs = hud_chip_btn(ui, fs_ic, Some(fs_lbl), is_fullscreen, ACCENT_HI);
                    if r_fs.clicked() {
                        ui_state.request_toggle_fullscreen = true;
                    }
                    widgets::tip(
                        r_fs,
                        "切换无边框全屏显示",
                        Some(if ui_state.capture_hotkeys {
                            "Ctrl+Alt+F11"
                        } else {
                            "F11"
                        }),
                    );

                    // 5. 控制 / 只读切换
                    let (vo_ic, vo_lbl, vo_active, vo_col) = if info.view_only {
                        (Icon::Eye, "只读", true, AMBER)
                    } else {
                        (Icon::Mouse, "控制", false, GREEN)
                    };
                    let r_vo = hud_chip_btn(ui, vo_ic, Some(vo_lbl), vo_active, vo_col);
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
                            "当前正在键鼠控制，点击切换为纯观看只读"
                        },
                        None,
                    );

                    // 5.5 全局快捷键透传开关（开启时 F1~F12 / Win+* / Alt+Tab 直达远端，不被本机 Snipaste/系统截胡）
                    if !info.view_only {
                        let hk_lbl = if ui_state.capture_hotkeys {
                            "热键透传"
                        } else {
                            "本地热键"
                        };
                        let r_hk = hud_chip_btn(
                            ui,
                            Icon::Keyboard,
                            Some(hk_lbl),
                            ui_state.capture_hotkeys,
                            if ui_state.capture_hotkeys { CYAN } else { TEXT_2 },
                        );
                        if r_hk.clicked() {
                            ui_state.capture_hotkeys = !ui_state.capture_hotkeys;
                            engine.send_input(InputEvent::ReleaseAll);
                        }
                        widgets::tip(
                            r_hk,
                            if ui_state.capture_hotkeys {
                                "已开启全局热键透传：F1~F12、Win 组合键、Alt+Tab 直达远端（本地全屏改用 Ctrl+Alt+F11）"
                            } else {
                                "已暂停全局热键透传：F1/F10/F11/Win 等由本机处理（点击恢复直达远端）"
                            },
                            Some("Ctrl+Alt+Pause"),
                        );
                    }

                    // 6. 释放修饰键（带短暂绿色反馈）
                    let now = ui.input(|i| i.time);
                    let flashed = now < ui_state.hud.release_flash_until;
                    let r_rel = hud_chip_btn(
                        ui,
                        if flashed { Icon::Check } else { Icon::Keyboard },
                        Some(if flashed { "已释键" } else { "释键" }),
                        flashed,
                        if flashed { GREEN } else { TEXT_2 },
                    );
                    if r_rel.clicked() {
                        engine.send_input(InputEvent::ReleaseAll);
                        ui_state.hud.release_flash_until = now + 0.9;
                        ui.ctx().request_repaint_after(Duration::from_millis(950));
                    }
                    widgets::tip(r_rel, "释放远端所有可能卡住的按键与修饰键", None);

                    // 6.5 发送 Windows 原生 Ctrl+Alt+Del (SAS，用于锁屏/登录页解锁)
                    if info.host_os == PlatformOs::Windows && !info.view_only {
                        let r_cad = hud_chip_btn(ui, Icon::Key, Some("CAD"), false, AMBER);
                        if r_cad.clicked() {
                            engine.send(EngineCommand::SendSecureAttentionSequence);
                        }
                        widgets::tip(
                            r_cad,
                            "发送 Ctrl+Alt+Del（用于 Windows 锁屏解锁或安全界面，需被控端开启系统服务）",
                            None,
                        );
                    }

                    // 7. 固定亮度 / 自动淡出
                    let r_pin = hud_chip_btn(ui, Icon::Pin, None, ui_state.hud.pinned, ACCENT_HI);
                    if r_pin.clicked() {
                        ui_state.hud.pinned = !ui_state.hud.pinned;
                    }
                    widgets::tip(
                        r_pin,
                        if ui_state.hud.pinned {
                            "已固定亮度（点击恢复鼠标移开自动淡化）"
                        } else {
                            "固定悬浮窗亮度，不自动淡出"
                        },
                        None,
                    );

                    // 8. 收起为超薄胶囊
                    let r_min = hud_chip_btn(ui, Icon::ChevronUp, None, false, TEXT_2);
                    if r_min.clicked() {
                        ui_state.hud.expanded = false;
                        ui_state.hud.show_stats = false;
                        ui_state.hud.show_display = false;
                    }
                    widgets::tip(r_min, "收起为极简状态胶囊", None);

                    hud_v_divider(ui);

                    // 9. 断开红色胶囊按钮
                    if Btn::danger("断开")
                        .icon(Icon::Power)
                        .pill()
                        .height(28.0)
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

            hud_rect = prep.end(ui).rect;

            // 顶部细微玻璃反光边缘
            let sheen = Rect::from_min_max(
                Pos2::new(hud_rect.left() + radius, hud_rect.top() + 1.0),
                Pos2::new(hud_rect.right() - radius, hud_rect.top() + 1.8),
            );
            ui.painter().rect_filled(
                sheen,
                Rounding::same(1.0),
                alpha(Color32::WHITE, (28.0 * opacity) as u8),
            );
        });

    // 记录真实测量尺寸；如果形态切换导致尺寸骤变，立即补绘一帧精准居中和钳制
    let measured = hud_rect.size();
    if (measured - ui_state.hud.last_size).length() > 1.5 {
        ui_state.hud.last_size = measured;
        ctx.request_repaint();
    }
    ctx.data_mut(|d| d.insert_temp(hud_id.with("rect"), hud_rect));

    // ── 实时性能统计浮层（点击遥测区开关） ──
    if ui_state.hud.expanded && ui_state.hud.show_stats {
        render_stats_popover(
            ctx,
            popover_id,
            screen,
            hud_rect,
            info,
            link_full,
            link_col,
            rtt_col,
            rtt_bars,
            ui_state,
        );
    }

    // ── 分辨率与缩放综合浮层（点击「显示」按钮开关） ──
    if ui_state.hud.expanded && ui_state.hud.show_display {
        render_display_popover(
            ctx,
            display_pop_id,
            screen,
            hud_rect,
            info,
            local_monitor_px,
            ui_state,
            engine,
        );
    }

    // ── 远端鼠标光标形态同步（悬停在悬浮窗/浮层上时优先保持本地 UI 光标，移回桌面立刻切换远端光标） ──
    apply_remote_cursor(ctx, info, ui_state);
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
    // 鼠标在本地悬浮窗或弹窗上时，保持 egui 自己的交互光标，绝不隐藏或覆盖
    if ctx.is_pointer_over_area() || ui_state.hud.dragging {
        return;
    }

    // 本地画布平移态优先显示抓手光标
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
            ctx.set_cursor_icon(CursorIcon::None);
        }
        ResolvedCursor::Custom(custom) => {
            // 仅在光标内容哈希变化时上传一次 GPU 纹理，之后零拷贝复用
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
            ctx.set_cursor_icon(CursorIcon::None);
            let ppp = ctx.pixels_per_point().max(0.5);
            // 优先使用 winit 实时同步的物理指针坐标，确保拖拽期间持续跟手且移出窗口立刻隐藏无残影
            let pointer_pt = ui_state
                .pointer_px
                .map(|(px, py)| pos2(px as f32 / ppp, py as f32 / ppp))
                .or_else(|| ctx.input(|i| i.pointer.hover_pos()));
            if let (Some((_, tex)), Some(pt)) = (&ui_state.custom_cursor_tex, pointer_pt) {
                let host_scale = info
                    .display_state
                    .as_ref()
                    .map(|d| (d.current_scale_percent as f32 / 100.0).clamp(1.0, 3.0))
                    .unwrap_or(1.0);
                // 使用内容自适应逻辑尺寸计算，彻底杜绝切换分辨率/DPI 后或至安盾等 VDI 软件中
                // 自定义光标突然变成 2× 巨大或 0.5× 极小的问题
                let Some(([sw, sh], [hx, hy])) = custom.logical_layout(host_scale) else {
                    return;
                };
                // 对齐本机物理像素网格，避免 1px 细线光标（如 I 型文字光标）半像素发虚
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
            }
        }
    }
}

fn compute_hud_pos(screen: Rect, custom: Option<Pos2>, size: Vec2) -> Pos2 {
    let raw = custom.unwrap_or_else(|| {
        Pos2::new(screen.center().x - size.x * 0.5, screen.top() + 10.0)
    });
    clamp_hud_pos(screen, raw, size)
}

fn clamp_hud_pos(screen: Rect, pos: Pos2, size: Vec2) -> Pos2 {
    let min_x = screen.left() + 8.0;
    let max_x = (screen.right() - size.x - 8.0).max(min_x);
    let min_y = screen.top() + 6.0;
    let max_y = (screen.bottom() - size.y - 8.0).max(min_y);
    Pos2::new(pos.x.clamp(min_x, max_x), pos.y.clamp(min_y, max_y))
}

fn paint_drag_grip(ui: &mut Ui, dragging: bool) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(16.0, 26.0), Sense::click_and_drag());
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        let col = if dragging {
            ACCENT_HI
        } else if hovered {
            TEXT_2
        } else {
            TEXT_3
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
        "{}  ·  {} {:.1}ms  ·  {:.0} FPS",
        truncate_chars(&info.host_name, 16),
        link_short,
        info.rtt_ms,
        info.fps
    );
    let g = ui
        .painter()
        .layout_no_wrap(label_str, font(12.0), TEXT);
    let w = 14.0 + g.size().x + 22.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 24.0), Sense::click());
    let hovered = resp.hovered();

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if hovered {
            p.rect_filled(rect, Rounding::same(12.0), alpha(Color32::WHITE, 14));
        }
        widgets::glow_dot(ui, Pos2::new(rect.left() + 7.0, rect.center().y), 3.2, link_col, false);

        // 主机名 + 遥测精简信息
        let x0 = rect.left() + 16.0;
        p.galley(
            Pos2::new(x0, rect.center().y - g.size().y * 0.5),
            g,
            if hovered { Color32::WHITE } else { TEXT },
        );

        // 右侧展开箭头
        icons::paint(
            p,
            Rect::from_center_size(Pos2::new(rect.right() - 10.0, rect.center().y), Vec2::splat(12.0)),
            Icon::ChevronDown,
            if hovered { rtt_col } else { TEXT_2 },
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
    let host_g = widgets::galley_truncated(p, &info.host_name, bold(12.5), TEXT, 112.0);
    let rtt_txt = format!("{} {:.1}ms", link_short, info.rtt_ms);
    let rtt_g = p.layout_no_wrap(rtt_txt, mono(11.5), rtt_col);
    let fps_txt = format!("{:.0} FPS", info.fps);
    let fps_g = p.layout_no_wrap(fps_txt, mono(11.5), TEXT_2);

    let total_w = 10.0 // left pad
        + 10.0 // dot
        + 6.0
        + host_g.size().x
        + 10.0
        + 12.0 // signal bars
        + 5.0
        + rtt_g.size().x
        + 8.0
        + fps_g.size().x
        + 6.0
        + 12.0 // chevron
        + 8.0; // right pad

    let (rect, resp) = ui.allocate_exact_size(vec2(total_w, 28.0), Sense::click());
    let hovered = resp.hovered();
    let ht = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("tel_hov"), hovered, 0.12);

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if stats_open {
            alpha(ACCENT, 36)
        } else {
            alpha(Color32::WHITE, (ht * 14.0) as u8)
        };
        let stroke = if stats_open {
            Stroke::new(1.0_f32, alpha(ACCENT_HI, 110))
        } else {
            Stroke::NONE
        };
        p.rect(rect, Rounding::same(14.0), bg, stroke);

        let cy = rect.center().y;
        let mut x = rect.left() + 10.0;

        widgets::glow_dot(ui, Pos2::new(x + 4.0, cy), 3.3, link_col, false);
        x += 16.0;

        p.galley(Pos2::new(x, cy - host_g.size().y * 0.5), host_g.clone(), TEXT);
        x += host_g.size().x + 10.0;

        icons::signal_bars(
            p,
            Rect::from_min_size(Pos2::new(x, cy - 5.0), vec2(12.0, 9.5)),
            rtt_bars,
            rtt_col,
            alpha(rtt_col, 55),
        );
        x += 17.0;

        p.galley(Pos2::new(x, cy - rtt_g.size().y * 0.5), rtt_g.clone(), rtt_col);
        x += rtt_g.size().x + 8.0;

        p.galley(Pos2::new(x, cy - fps_g.size().y * 0.5), fps_g.clone(), TEXT_2);
        x += fps_g.size().x + 6.0;

        icons::paint(
            p,
            Rect::from_center_size(Pos2::new(x + 6.0, cy), Vec2::splat(11.0)),
            if stats_open {
                Icon::ChevronUp
            } else {
                Icon::ChevronDown
            },
            if stats_open { ACCENT_HI } else { TEXT_3 },
        );
    }

    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

fn hud_chip_btn(
    ui: &mut Ui,
    icon: Icon,
    label: Option<&str>,
    active: bool,
    tint: Color32,
) -> Response {
    let icon_sz = 14.0;
    let galley = label.map(|s| {
        ui.painter().layout_no_wrap(
            s.to_string(),
            if active { bold(12.0) } else { font(12.0) },
            Color32::PLACEHOLDER,
        )
    });
    let w = match &galley {
        Some(g) => 9.0 + icon_sz + 5.0 + g.size().x + 9.0,
        None => 28.0,
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 28.0), Sense::click());
    let hovered = resp.hovered();
    let ht = ui
        .ctx()
        .animate_bool_with_time(resp.id.with("chip_hov"), hovered, 0.12);

    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let rounding = Rounding::same(14.0);
        let (fill, stroke, ic_col, txt_col) = if active {
            (
                alpha(tint, (38.0 + 18.0 * ht) as u8),
                Stroke::new(1.0_f32, alpha(tint, 125)),
                mix(tint, Color32::WHITE, 0.2),
                mix(tint, Color32::WHITE, 0.35),
            )
        } else {
            (
                alpha(Color32::WHITE, (ht * 16.0) as u8),
                Stroke::NONE,
                mix(tint, Color32::WHITE, ht * 0.45),
                mix(TEXT_2, TEXT, ht),
            )
        };
        p.rect(rect, rounding, fill, stroke);

        let cy = rect.center().y;
        if let Some(g) = galley {
            let x = rect.left() + 9.0;
            icons::paint(
                p,
                Rect::from_center_size(Pos2::new(x + icon_sz * 0.5, cy), Vec2::splat(icon_sz)),
                icon,
                ic_col,
            );
            p.galley(
                Pos2::new(x + icon_sz + 5.0, cy - g.size().y * 0.5),
                g,
                txt_col,
            );
        } else {
            icons::paint(
                p,
                Rect::from_center_size(rect.center(), Vec2::splat(icon_sz)),
                icon,
                ic_col,
            );
        }
    }

    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    resp
}

fn hud_v_divider(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(4.0, 22.0), Sense::hover());
    ui.painter().line_segment(
        [
            Pos2::new(rect.center().x, rect.top() + 3.0),
            Pos2::new(rect.center().x, rect.bottom() - 3.0),
        ],
        Stroke::new(1.0_f32, alpha(Color32::WHITE, 26)),
    );
}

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
    rtt_bars: u8,
    ui_state: &mut UiLocalState,
) {
    let pop_w = 336.0;
    let est_h = 258.0;
    let place_above = hud_rect.bottom() + 8.0 + est_h > screen.bottom() - 8.0
        && hud_rect.top() - 8.0 - est_h >= screen.top() + 6.0;
    let px = hud_rect
        .left()
        .clamp(screen.left() + 8.0, (screen.right() - pop_w - 8.0).max(screen.left() + 8.0));
    let py = if place_above {
        (hud_rect.top() - est_h - 8.0).max(screen.top() + 6.0)
    } else {
        hud_rect.bottom() + 8.0
    };

    let mut pop_rect = Rect::from_min_size(pos2(px, py), vec2(pop_w, est_h));

    egui::Area::new(popover_id)
        .order(Order::Foreground)
        .fixed_pos(pos2(px, py))
        .show(ctx, |ui| {
            let mut prep = Frame::none()
                .fill(Color32::from_rgba_unmultiplied(13, 18, 29, 245))
                .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                .rounding(Rounding::same(14.0))
                .shadow(soft_shadow())
                .inner_margin(Margin::same(14.0))
                .begin(ui);

            prep.content_ui.set_width(pop_w - 28.0);
            prep.content_ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 10.0;

                // 页头：实时串流监控 + 链路状态徽章 + 关闭
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if widgets::icon_button(ui, Icon::Close, 22.0, TEXT_3, false).clicked() {
                            ui_state.hud.show_stats = false;
                        }
                        widgets::badge(ui, Lead::Bars(rtt_bars), link_full, link_col);
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            widgets::icon_at(ui, Icon::Pulse, 14.0, ACCENT_HI);
                            widgets::text(ui, "实时串流监控", bold(13.0), TEXT);
                        });
                    });
                });

                // Parsec 风格实时 RTT 延迟折线图
                paint_rtt_sparkline(ui, &ui_state.hud.rtt_history, info.rtt_ms, rtt_col);

                // 2 × 3 核心指标网格
                let tile_w = (ui.available_width() - 12.0) / 3.0;
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    stat_tile(ui, tile_w, "往返延迟", &format!("{:.1} ms", info.rtt_ms), rtt_col);
                    stat_tile(ui, tile_w, "渲染帧率", &format!("{:.0} FPS", info.fps), TEXT);
                    stat_tile(ui, tile_w, "实时码率", &format!("{:.2} Mbps", info.mbps), CYAN);
                });

                let scale_str = ui_state.scale_mode.short_label();
                let res_str = if let Some(ds) = &info.display_state {
                    format!(
                        "{}×{} ({}%)",
                        info.desktop_size.0, info.desktop_size.1, ds.current_scale_percent
                    )
                } else {
                    format!("{}×{}", info.desktop_size.0, info.desktop_size.1)
                };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    stat_tile(ui, tile_w, "远端分辨率", &res_str, TEXT);
                    stat_tile(ui, tile_w, "编解码管线", &info.codec_label, ACCENT_HI);
                    stat_tile(ui, tile_w, "本地缩放", &scale_str, TEXT_2);
                });

                widgets::divider(ui, 1.0);

                // 底部主机虚拟 IP + 键鼠状态
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if info.view_only {
                            widgets::badge(ui, Lead::Icon(Icon::Eye), "只读观看", AMBER);
                        } else {
                            widgets::badge(ui, Lead::Icon(Icon::Mouse), "键鼠控制", GREEN);
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            widgets::text(ui, &info.host_ip, mono(11.5), TEXT_2);
                            widgets::copy_button(ui, "hud_host_ip", &info.host_ip, 20.0);
                        });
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
    let ideal_x = hud_rect.center().x - pop_w * 0.5;
    let px = ideal_x.clamp(
        screen.left() + 8.0,
        (screen.right() - pop_w - 8.0).max(screen.left() + 8.0),
    );
    let py = if place_above {
        (hud_rect.top() - est_h - 8.0).max(screen.top() + 6.0)
    } else {
        hud_rect.bottom() + 8.0
    };

    let mut pop_rect = Rect::from_min_size(pos2(px, py), vec2(pop_w, est_h));

    egui::Area::new(popover_id)
        .order(Order::Foreground)
        .fixed_pos(pos2(px, py))
        .show(ctx, |ui| {
            let mut prep = Frame::none()
                .fill(Color32::from_rgba_unmultiplied(13, 18, 29, 248))
                .stroke(Stroke::new(1.0_f32, BORDER_STRONG))
                .rounding(Rounding::same(14.0))
                .shadow(soft_shadow())
                .inner_margin(Margin::same(14.0))
                .begin(ui);

            prep.content_ui.set_width(pop_w - 28.0);
            prep.content_ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 10.0;

                // ── 页头：分辨率与缩放 + 当前状态徽章 + 关闭 ──
                let cur_res_badge = if let Some(ds) = &info.display_state {
                    format!(
                        "{}×{} · {}Hz",
                        ds.current_width, ds.current_height, ds.current_refresh_hz
                    )
                } else {
                    format!("{}×{}", info.desktop_size.0, info.desktop_size.1)
                };
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if widgets::icon_button(ui, Icon::Close, 22.0, TEXT_3, false).clicked() {
                            ui_state.hud.show_display = false;
                        }
                        widgets::badge(ui, Lead::Dot, &cur_res_badge, CYAN);
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            widgets::icon_at(ui, Icon::Monitor, 14.0, ACCENT_HI);
                            widgets::text(ui, "分辨率与缩放", bold(13.0), TEXT);
                        });
                    });
                });

                widgets::divider(ui, 1.0);

                // ══════════════════════════════════════════════
                // 1. 远端显示器分辨率（无断连热切换）
                // ══════════════════════════════════════════════
                if let Some(ds) = &info.display_state {
                    let is_modified = ds.current_width != ds.original_width
                        || ds.current_height != ds.original_height
                        || ds.current_scale_percent != ds.original_scale_percent;

                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if is_modified {
                                if compact_pill_btn(ui, "恢复原设置", false, AMBER).clicked() {
                                    engine.send(EngineCommand::RestoreRemoteDisplay);
                                }
                            }
                            if let Some((mw, mh)) = local_monitor_px {
                                let label = format!("适配本机 {mw}×{mh}");
                                let already = ds.current_width == mw && ds.current_height == mh;
                                if compact_pill_btn(ui, &label, already, ACCENT_HI).clicked() {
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
                                widgets::text(ui, "远端分辨率", bold(12.0), TEXT_2);
                            });
                        });
                    });

                    // 可滚动 2 列分辨率网格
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

                    // ══════════════════════════════════════════════
                    // 2. 远端系统 DPI 缩放（Windows CCD 免注销秒切）
                    // ══════════════════════════════════════════════
                    if !ds.available_scales.is_empty() {
                        ui.horizontal(|ui| {
                            widgets::text(ui, "远端系统 DPI 缩放", bold(12.0), TEXT_2);
                            widgets::text(
                                ui,
                                &format!("当前 {}%", ds.current_scale_percent),
                                mono(11.0),
                                CYAN,
                            );
                        });
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
                            for &sc in &ds.available_scales {
                                let active = sc == ds.current_scale_percent;
                                let txt = format!("{sc}%");
                                if compact_pill_btn(ui, &txt, active, CYAN).clicked() && !active {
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

                    // 断连自动恢复原设置开关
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

                    // 拖窗/缩放线框流畅模式开关（Windows 原生 SPI_SETDRAGFULLWINDOWS，不写注册表，断连必定自动恢复）
                    if ds.supports_drag_wireframe {
                        let mut wireframe_flag = ds.drag_wireframe;
                        if widgets::toggle_row(
                            ui,
                            Icon::Bolt,
                            "拖窗/缩放仅显示线框（流畅模式）",
                            Some("拖动 Antigravity / VS Code / Chrome 极速丝滑，断开自动恢复"),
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
                            .fill(INSET)
                            .stroke(Stroke::new(1.0_f32, alpha(AMBER, 75)))
                            .rounding(Rounding::same(8.0))
                            .inner_margin(Margin::symmetric(9.0, 6.0))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                widgets::para(ui, notice, font(11.0), AMBER);
                            });
                    }
                } else {
                    Frame::none()
                        .fill(INSET)
                        .stroke(Stroke::new(1.0_f32, BORDER_SOFT))
                        .rounding(Rounding::same(8.0))
                        .inner_margin(Margin::symmetric(10.0, 8.0))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            widgets::para(
                                ui,
                                "正在同步远端显示器分辨率与缩放列表...",
                                font(11.5),
                                TEXT_3,
                            );
                        });
                }

                widgets::divider(ui, 1.0);

                // ══════════════════════════════════════════════
                // 3. 本地查看器画面缩放（自适应 / 铺满 / 1:1 / 自由倍率）
                // ══════════════════════════════════════════════
                ui.horizontal(|ui| {
                    widgets::text(ui, "本地画面缩放", bold(12.0), TEXT_2);
                    widgets::text(ui, &ui_state.scale_mode.short_label(), mono(11.0), ACCENT_HI);
                });

                // 4 档主视图模式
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
                        if fixed_pill_btn(ui, mode_w, lbl, active, ACCENT_HI).clicked() {
                            ui_state.scale_mode = target;
                            if !target.supports_pan() {
                                ui_state.pan_mode = false;
                            }
                        }
                    }
                });

                // 自由缩放常用档位 + -/+ 微调步进（25%~300%）
                let cur_pct = match ui_state.scale_mode {
                    ScaleMode::CustomPercent(p) => p,
                    ScaleMode::OneToOne => 100,
                    _ => 100,
                };
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(4.5, 4.5);
                    if compact_pill_btn(ui, "－", false, TEXT_2).clicked() {
                        let next = cur_pct.saturating_sub(10).clamp(25, 300);
                        ui_state.scale_mode = ScaleMode::CustomPercent(next);
                    }
                    for pct in [50u16, 75, 100, 125, 150, 200] {
                        let active = ui_state.scale_mode == ScaleMode::CustomPercent(pct);
                        let lbl = format!("{pct}%");
                        if compact_pill_btn(ui, &lbl, active, ACCENT_HI).clicked() {
                            ui_state.scale_mode = ScaleMode::CustomPercent(pct);
                        }
                    }
                    if compact_pill_btn(ui, "＋", false, TEXT_2).clicked() {
                        let next = (cur_pct + 10).clamp(25, 300);
                        ui_state.scale_mode = ScaleMode::CustomPercent(next);
                    }
                });

                widgets::para(
                    ui,
                    "提示：F10 循环切换模式 · 画面超屏时点击「平移」或按 ScrollLock 可用方向键 / 中键拖拽",
                    font(10.5),
                    TEXT_3,
                );
            });

            pop_rect = prep.end(ui).rect;
        });

    ctx.data_mut(|d| d.insert_temp(popover_id.with("rect"), pop_rect));
}

fn compact_pill_btn(ui: &mut Ui, label: &str, active: bool, tint: Color32) -> Response {
    let g = ui.painter().layout_no_wrap(
        label.to_string(),
        if active { bold(11.0) } else { font(11.0) },
        Color32::PLACEHOLDER,
    );
    let w = (g.size().x + 14.0).max(26.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 24.0), Sense::click());
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let (fill, stroke, txt) = if active {
            (
                alpha(tint, 44),
                Stroke::new(1.0_f32, alpha(tint, 140)),
                mix(tint, Color32::WHITE, 0.35),
            )
        } else if hovered {
            (
                RAISED,
                Stroke::new(1.0_f32, BORDER_STRONG),
                Color32::WHITE,
            )
        } else {
            (INSET, Stroke::new(1.0_f32, BORDER_SOFT), TEXT_2)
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
        if active { bold(11.5) } else { font(11.5) },
        Color32::PLACEHOLDER,
    );
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 26.0), Sense::click());
    let hovered = resp.hovered();
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let (fill, stroke, txt) = if active {
            (
                alpha(tint, 44),
                Stroke::new(1.0_f32, alpha(tint, 145)),
                mix(tint, Color32::WHITE, 0.35),
            )
        } else if hovered {
            (RAISED, Stroke::new(1.0_f32, BORDER_STRONG), Color32::WHITE)
        } else {
            (INSET, Stroke::new(1.0_f32, BORDER_SOFT), TEXT_2)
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
                alpha(ACCENT, 44),
                Stroke::new(1.0_f32, alpha(ACCENT_HI, 150)),
                Color32::WHITE,
                CYAN,
            )
        } else if hovered {
            (RAISED, Stroke::new(1.0_f32, BORDER_STRONG), TEXT, TEXT_2)
        } else {
            (INSET, Stroke::new(1.0_f32, BORDER_SOFT), TEXT_2, TEXT_3)
        };
        p.rect(rect, Rounding::same(8.0), fill, stroke);
        let cy = rect.center().y;
        let x0 = if active {
            icons::paint(
                p,
                Rect::from_center_size(pos2(rect.left() + 13.0, cy), Vec2::splat(11.0)),
                Icon::Check,
                ACCENT_HI,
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
    let h = 54.0;
    let (rect, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
    let p = ui.painter();

    p.rect(
        rect,
        Rounding::same(9.0),
        INSET,
        Stroke::new(1.0_f32, BORDER_SOFT),
    );

    let plot = rect.shrink2(vec2(10.0, 9.0));
    // 两条水平参考网格线
    for f in [0.33_f32, 0.67] {
        let y = egui::lerp(plot.top()..=plot.bottom(), f);
        p.line_segment(
            [pos2(plot.left(), y), pos2(plot.right(), y)],
            Stroke::new(1.0_f32, alpha(BORDER_SOFT, 160)),
        );
    }

    let max_val = history
        .iter()
        .copied()
        .fold(cur_rtt as f32, f32::max)
        .max(12.0)
        * 1.2;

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

        // 曲线下方半透明渐变填充（逐段四边形三角剖分，兼容凹轮廓）
        let mut mesh = Mesh::default();
        let fill_top = alpha(color, 52);
        let fill_bot = alpha(color, 0);
        for seg in pts.windows(2) {
            let base = mesh.vertices.len() as u32;
            mesh.colored_vertex(seg[0], fill_top);
            mesh.colored_vertex(seg[1], fill_top);
            mesh.colored_vertex(pos2(seg[0].x, plot.bottom()), fill_bot);
            mesh.colored_vertex(pos2(seg[1].x, plot.bottom()), fill_bot);
            mesh.add_triangle(base, base + 1, base + 2);
            mesh.add_triangle(base + 1, base + 3, base + 2);
        }
        p.add(Shape::mesh(mesh));
        p.add(Shape::line(pts.clone(), Stroke::new(1.7_f32, color)));

        if let Some(&last) = pts.last() {
            p.circle_filled(last, 5.5, alpha(color, 55));
            p.circle_filled(last, 2.8, color);
        }
    } else {
        let y = plot.center().y;
        p.line_segment(
            [pos2(plot.left(), y), pos2(plot.right(), y)],
            Stroke::new(1.5_f32, alpha(color, 150)),
        );
    }

    // 左上角标题 + 右上角峰值标注
    widgets::paint_text(
        p,
        pos2(rect.left() + 8.0, rect.top() + 5.0),
        Align2::LEFT_TOP,
        "RTT 延迟曲线",
        font(10.0),
        TEXT_3,
    );
    widgets::paint_text(
        p,
        pos2(rect.right() - 8.0, rect.top() + 5.0),
        Align2::RIGHT_TOP,
        &format!("峰值 {:.0}ms", max_val / 1.2),
        mono(10.0),
        TEXT_3,
    );
}

fn stat_tile(ui: &mut Ui, width: f32, label: &str, value: &str, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(width, 44.0), Sense::hover());
    let p = ui.painter();
    p.rect(
        rect,
        Rounding::same(8.0),
        INSET,
        Stroke::new(1.0_f32, BORDER_SOFT),
    );
    widgets::paint_text(
        p,
        pos2(rect.left() + 8.0, rect.top() + 7.0),
        Align2::LEFT_TOP,
        label,
        font(10.5),
        TEXT_3,
    );
    let vg = widgets::galley_truncated(p, value, mono(12.0), color, width - 16.0);
    p.galley(pos2(rect.left() + 8.0, rect.bottom() - vg.size().y - 7.0), vg, color);
}

fn link_presentation(mode: &LinkMode) -> (&'static str, &'static str, Color32) {
    match mode {
        LinkMode::LanDirect => ("LAN", "局域网直连", CYAN),
        LinkMode::P2pDirect => ("P2P", "P2P 直连", GREEN),
        LinkMode::MeshRelay { .. } | LinkMode::CloudRelay { .. } => ("中继", "中继转发", AMBER),
        LinkMode::Connecting => ("协商", "链路协商", ACCENT_HI),
    }
}

fn rtt_color(rtt_ms: f64) -> Color32 {
    if rtt_ms < 15.0 {
        GREEN
    } else if rtt_ms < 50.0 {
        CYAN
    } else if rtt_ms < 100.0 {
        AMBER
    } else {
        RED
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
