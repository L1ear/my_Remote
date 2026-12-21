//! 远控桌面悬浮控制胶囊与常驻网络状态浮窗模块 (`gui/hud/`)。
//!
//! 职责拆分：
//! - `mod.rs`：总入口 `render_remote_hud`、远端软件/标准光标渲染与通用胶囊微组件；
//! - `popover_shell.rs`：统一的浮层定位、越界折返与毛玻璃壳体（消除 4 处重复实现）；
//! - `capsule.rs`：全屏贴顶唤醒条、展开工具条、收起胶囊/角落胶囊与边缘磁吸拖拽；
//! - `net_overlay.rs`：右下角 100% 鼠标穿透的纯叠加网络 OSD；
//! - `stats_popover.rs`：RTT/码率/丢包双曲线与 2×4 实时性能诊断面板；
//! - `display_popover.rs`：码率/帧率、主副屏分辨率、DPI、虚拟屏与本地缩放面板；
//! - `privacy_popover.rs`：远端隐私屏保与自动锁屏安全面板；
//! - `more_popover.rs`：释放卡键 / CAD / 只读 / 悬浮窗偏好面板；
//! - `toast.rs`：基于结构化 `NoticeSeverity` 的会话提示气泡与剪贴板传输进度胶囊。

mod audio_popover;
mod capsule;
mod display_popover;
mod more_popover;
mod net_overlay;
mod popover_shell;
mod privacy_popover;
mod stats_popover;
mod toast;

#[cfg(test)]
pub(crate) use capsule::snap_hud_to_edge;
#[cfg(test)]
pub(crate) use net_overlay::{
    compute_net_overlay_pos, paint_net_overlay_with_scrim, NET_OVERLAY_BOTTOM_MARGIN,
};
#[cfg(test)]
pub(crate) use stats_popover::evaluate_stream_health;
#[cfg(test)]
pub(crate) use super::presenter::{
    build_selectable_display_modes, format_duration_hms, should_route_match_local_via_vdd,
    sync_session_notices,
};

use super::icons::{self, Icon};
use super::presenter::sync_session_notices as presenter_sync_notices;
use super::state::{HudPopover, UiLocalState};
use super::theme::*;
use crate::engine::{ConnectedSessionInfo, EngineHandle};
use egui::{
    pos2, vec2, Color32, CursorIcon, Id, Order, Pos2, Rect, Response, Rounding, Sense, Stroke, Ui,
    Vec2,
};
use my_remote_media::cursor_capture::ResolvedCursor;
use my_remote_proto::{LinkMode, PlatformOs, StandardCursor};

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
    let net_overlay_id = Id::new("remote_hud_net_overlay");

    let (link_short, link_full, link_col) = link_presentation(&info.link_mode);
    let rtt_col = rtt_color(info.rtt_ms);
    let rtt_bars = icons::rtt_level(Some(info.rtt_ms));
    let ppp = ctx.pixels_per_point().max(1.0);

    let hud_rect = capsule::render_main_capsule(
        ctx,
        hud_id,
        screen,
        work_screen,
        info,
        ui_state,
        engine,
        is_fullscreen,
        can_pan,
        link_short,
        link_col,
        rtt_col,
        rtt_bars,
        ppp,
    );

    // 独立常驻网络与性能状态 OSD（右下角纯叠加、100% 鼠标穿透、透明度可调）
    if ui_state.hud.show_net_overlay {
        net_overlay::render_always_on_net_overlay(
            ctx,
            net_overlay_id,
            work_screen,
            info,
            link_short,
            ppp,
            f32::from(ui_state.hud.net_overlay_opacity_pct) / 100.0,
        );
    }

    // 单一互斥浮层分发
    if ui_state.hud.expanded {
        if let Some(popover) = ui_state.hud.open_popover {
            let pop_id = popover.egui_id();
            match popover {
                HudPopover::Stats => stats_popover::render_stats_popover(
                    ctx,
                    pop_id,
                    work_screen,
                    hud_rect,
                    info,
                    link_full,
                    link_col,
                    rtt_col,
                    ui_state,
                ),
                HudPopover::Display => display_popover::render_display_popover(
                    ctx,
                    pop_id,
                    work_screen,
                    hud_rect,
                    info,
                    local_monitor_px,
                    ui_state,
                    engine,
                ),
                HudPopover::Audio => audio_popover::render_audio_popover(
                    ctx,
                    pop_id,
                    work_screen,
                    hud_rect,
                    info,
                    ui_state,
                    engine,
                ),
                HudPopover::Privacy => privacy_popover::render_privacy_popover(
                    ctx,
                    pop_id,
                    work_screen,
                    hud_rect,
                    info,
                    ui_state,
                    engine,
                ),
                HudPopover::More => more_popover::render_more_popover(
                    ctx,
                    pop_id,
                    work_screen,
                    hud_rect,
                    info,
                    ui_state,
                    engine,
                ),
            }
        }
    }

    if let Some(prog) = &info.clipboard_transfer {
        toast::render_clipboard_progress_pill(
            ctx,
            work_screen,
            hud_rect,
            prog,
            ui_state.hud.any_popover_open(),
            ppp,
        );
    }

    presenter_sync_notices(ui_state, info);
    toast::render_session_toast_pill(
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

#[inline]
pub(super) fn snap_px(v: f32, ppp: f32) -> f32 {
    (v * ppp).round() / ppp
}

pub(super) fn hud_chip_btn(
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

pub(super) fn hud_v_divider(ui: &mut Ui) {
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

pub(super) fn compact_pill_btn(ui: &mut Ui, label: &str, active: bool, tint: Color32) -> Response {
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

pub(super) fn fixed_pill_btn(
    ui: &mut Ui,
    width: f32,
    label: &str,
    active: bool,
    tint: Color32,
) -> Response {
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

pub(super) fn link_presentation(mode: &LinkMode) -> (&'static str, &'static str, Color32) {
    match mode {
        LinkMode::LanDirect => ("LAN", "局域网直连", CYAN()),
        LinkMode::P2pDirect => ("P2P", "P2P 直连", GREEN()),
        LinkMode::MeshRelay { .. } | LinkMode::CloudRelay { .. } => ("中继", "中继转发", AMBER()),
        LinkMode::Connecting => ("协商", "链路协商", ACCENT_TEXT()),
    }
}

pub(super) fn rtt_color(rtt_ms: f64) -> Color32 {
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

pub(super) fn loss_color(loss_pct: f64) -> Color32 {
    if loss_pct < 0.5 {
        GREEN()
    } else if loss_pct < 3.0 {
        AMBER()
    } else {
        RED()
    }
}

pub(super) fn decode_color(decode_ms: f64) -> Color32 {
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
    ui_state.has_custom_cursor = matches!(info.remote_cursor, ResolvedCursor::Custom(_));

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
