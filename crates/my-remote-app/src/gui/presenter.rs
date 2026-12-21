//! 远控会话纯呈现逻辑与决策层 (`SessionPresenter`)。
//!
//! 本模块不依赖任何平台窗口或 `wgpu` 上下文，集中承担：
//! - 远端显示/虚拟屏/隐私通知的独立追踪、严重度分类、防抖冷却与队列同步（修复同帧通知互相吞没）；
//! - 自动独占虚拟屏（Auto-VDD）与「适配本机分辨率」路由判定；
//! - 远端可选分辨率列表构建（原生模式 + 虚拟屏高分预设合并）；
//! - 串流健康度诊断与通用格式化工具。

use super::state::UiLocalState;
use crate::engine::ConnectedSessionInfo;
use my_remote_proto::{
    LinkMode, NoticeSeverity, RemoteDisplayState, VirtualDisplayAction, VirtualDisplayMode,
};
use std::time::Duration;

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

/// 纯逻辑判定：连入远端设备且收到虚拟显示器状态后，是否应自动启用/适配高分虚拟屏并匹配主控端当前显示器物理像素分辨率：
/// 1. 若用户为该设备开启了「连接自动仅用虚拟屏」：物理屏在线 (`Off`) 时自动切入独占高分虚拟屏；
/// 2. 若远端无实体屏/物理关屏触发了无头自动虚拟屏 (`AutoFallback`，Parsec VDD 出厂默认 1080p)：
///    即使未勾选「连接自动仅用虚拟屏」，只要分辨率与主控端不一致也自动适配至主控端分辨率，避免停留在 1080p。
pub(crate) fn should_trigger_auto_exclusive_vdd(
    already_triggered: bool,
    is_primary_window: bool,
    info: &ConnectedSessionInfo,
    local_monitor_px: Option<(u32, u32)>,
) -> Option<(u32, u32)> {
    if already_triggered || !is_primary_window || info.assisted || info.view_only {
        return None;
    }
    let (mw, mh) = local_monitor_px?;
    if !(800..=7680).contains(&mw) || !(600..=4320).contains(&mh) {
        return None;
    }
    let vdd = info.virtual_display_state.as_ref()?;
    if !vdd.supported || !vdd.driver_ready || vdd.driver_installing {
        return None;
    }
    match vdd.mode {
        VirtualDisplayMode::Off if info.auto_exclusive_virtual_display => Some((mw, mh)),
        VirtualDisplayMode::AutoFallback if info.desktop_size != (mw, mh) => Some((mw, mh)),
        _ => None,
    }
}

/// 在渲染主窗时统一判定是否应自动发起独占虚拟屏适配，并维护 `ui_state.auto_vdd_triggered` 状态机。
pub(crate) fn evaluate_auto_vdd_action(
    ui_state: &mut UiLocalState,
    is_detached_window: bool,
    info: &ConnectedSessionInfo,
    local_monitor_px: Option<(u32, u32)>,
) -> Option<VirtualDisplayAction> {
    if ui_state.auto_vdd_triggered
        || ui_state.remote_monitor_id.is_some()
        || is_detached_window
        || local_monitor_px.is_none()
    {
        return None;
    }
    let vdd = info.virtual_display_state.as_ref()?;
    if let Some((mw, mh)) = should_trigger_auto_exclusive_vdd(false, true, info, local_monitor_px) {
        ui_state.auto_vdd_triggered = true;
        tracing::info!(
            "按设备偏好或无头自动虚拟屏适配本机分辨率 {}×{} (vdd_mode={:?})",
            mw,
            mh,
            vdd.mode
        );
        return Some(VirtualDisplayAction::EnableExclusive {
            width: Some(mw),
            height: Some(mh),
        });
    }
    if matches!(
        vdd.mode,
        VirtualDisplayMode::Exclusive | VirtualDisplayMode::Extended
    ) {
        // 已处于独占/扩展虚拟屏时不再重复自动触发；若当前仅为 Off 则保留未触发态，
        // 以便远端关屏检测 1.5~2.5s 后切入 AutoFallback 时仍能自动升至本机分辨率。
        ui_state.auto_vdd_triggered = true;
    }
    None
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

/// 在 Presenter 边界统一将远端通知文本映射为结构化 `NoticeSeverity`，避免各渲染子模块散落字符串匹配。
pub(crate) fn classify_notice_severity(msg: &str) -> NoticeSeverity {
    if msg.starts_with('⚠')
        || msg.contains("失败")
        || msg.contains("无法")
        || msg.contains("单一分辨率")
        || msg.contains("未安装")
        || (msg.contains("不支持") && !msg.contains("已自动切换至虚拟屏"))
    {
        NoticeSeverity::Warning
    } else if msg.contains("已自动切换")
        || msg.contains("已将")
        || msg.contains("已切换")
        || msg.contains("已开启")
        || msg.contains("已恢复")
    {
        NoticeSeverity::Success
    } else {
        NoticeSeverity::Info
    }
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

fn ingest_notice(
    ui_state: &mut UiLocalState,
    last_seen: Option<&String>,
    current: Option<&String>,
) -> Option<Option<String>> {
    if current == last_seen {
        return None;
    }
    let updated = current.cloned();
    if let Some(msg) = updated.as_ref() {
        let severity = classify_notice_severity(msg);
        let warn_like = matches!(severity, NoticeSeverity::Warning | NoticeSeverity::Error);
        if !warn_like || !should_suppress_warning_toast(ui_state, msg) {
            ui_state.push_session_toast(msg.clone(), severity);
        }
    }
    Some(updated)
}

/// 将远端下发的最新显示、虚拟屏与隐私状态提示各自独立地同步至会话提示队列。
///
/// 同帧内同时到达两条不同来源的通知时，两条均会进入有序队列，绝不互相覆盖或静默丢弃。
pub(crate) fn sync_session_notices(ui_state: &mut UiLocalState, info: &ConnectedSessionInfo) {
    let cur_disp = info
        .display_state
        .as_ref()
        .and_then(|d| d.last_notice.as_ref())
        .filter(|s| !s.trim().is_empty())
        .cloned();
    let cur_vdd = info
        .virtual_display_state
        .as_ref()
        .and_then(|v| v.last_notice.as_ref())
        .filter(|s| !s.trim().is_empty())
        .cloned();
    let cur_priv = info
        .privacy_state
        .as_ref()
        .and_then(|p| p.last_notice.as_ref())
        .filter(|s| !s.trim().is_empty())
        .cloned();

    let prev_disp = ui_state.last_seen_display_notice.clone();
    if let Some(next_disp) = ingest_notice(ui_state, prev_disp.as_ref(), cur_disp.as_ref()) {
        ui_state.last_seen_display_notice = next_disp;
    }

    let prev_vdd = ui_state.last_seen_vdd_notice.clone();
    if let Some(next_vdd) = ingest_notice(ui_state, prev_vdd.as_ref(), cur_vdd.as_ref()) {
        ui_state.last_seen_vdd_notice = next_vdd;
    }

    let prev_priv = ui_state.last_seen_privacy_notice.clone();
    if let Some(next_priv) = ingest_notice(ui_state, prev_priv.as_ref(), cur_priv.as_ref()) {
        ui_state.last_seen_privacy_notice = next_priv;
    }

    let cur_audio = info
        .audio_state
        .as_ref()
        .and_then(|a| a.last_notice.as_ref())
        .filter(|s| !s.trim().is_empty())
        .cloned();
    let prev_audio = ui_state.last_seen_audio_notice.clone();
    if let Some(next_audio) = ingest_notice(ui_state, prev_audio.as_ref(), cur_audio.as_ref()) {
        ui_state.last_seen_audio_notice = next_audio;
    }
}

pub(crate) fn format_short_bytes(bytes: u64) -> String {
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

pub(crate) fn format_compact_rate(mbps: f64) -> String {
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

pub(crate) fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// 串流健康度等级（与具体主题配色解耦）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StreamHealthSeverity {
    Good,
    Warning,
    Critical,
}

/// 仿 UU 远程实时网络与编解码健康诊断（纯逻辑输出等级、诊断文案及是否建议一键调画质）
pub(crate) fn diagnose_stream_health(
    link_mode: &LinkMode,
    rtt_ms: f64,
    jitter_ms: f64,
    loss_pct: f64,
    decode_ms: f64,
) -> (StreamHealthSeverity, String, bool) {
    if loss_pct >= 5.0 {
        (
            StreamHealthSeverity::Critical,
            format!("丢包严重（{loss_pct:.1}%），被控端上行带宽不足或网络拥堵，建议降低码率/帧率"),
            true,
        )
    } else if rtt_ms >= 150.0 {
        (
            StreamHealthSeverity::Critical,
            format!("网络延迟过高（{rtt_ms:.0}ms），建议切换更稳网络或调低码率保流畅"),
            true,
        )
    } else if decode_ms >= 30.0 {
        (
            StreamHealthSeverity::Critical,
            format!("帧解码偏慢（{decode_ms:.1}ms frm），建议降低分辨率或切至极速视频模式"),
            true,
        )
    } else if loss_pct >= 1.0 {
        (
            StreamHealthSeverity::Warning,
            format!("检测到轻微丢包（{loss_pct:.1}%），若画面发糊可适当下调目标码率"),
            true,
        )
    } else if matches!(link_mode, LinkMode::MeshRelay { .. } | LinkMode::CloudRelay { .. }) {
        (
            StreamHealthSeverity::Warning,
            format!("当前为中继转发（{rtt_ms:.0}ms），带宽受中继限制，可放行 UDP 改善直连"),
            false,
        )
    } else if rtt_ms >= 80.0 || jitter_ms >= 20.0 {
        (
            StreamHealthSeverity::Warning,
            format!("网络存在波动（延迟 {rtt_ms:.0}ms · 抖动 ±{jitter_ms:.1}ms），建议优先使用有线/5G Wi-Fi"),
            true,
        )
    } else if decode_ms >= 18.0 {
        (
            StreamHealthSeverity::Warning,
            format!("帧解码负载偏高（{decode_ms:.1}ms frm），如感掉帧可降低远端分辨率"),
            true,
        )
    } else {
        (
            StreamHealthSeverity::Good,
            "链路与编解码状态极佳 · 零丢包低延迟运行中".to_string(),
            false,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use crate::gui::state::{AppearanceState, ThemeMode};
    use crate::gui::theme::AccentPreset;
    use my_remote_media::cursor_capture::ResolvedCursor;
    use my_remote_proto::{
        ColorMode, PlatformOs, RemoteVirtualDisplayState, StandardCursor,
    };

    fn sample_info() -> ConnectedSessionInfo {
        ConnectedSessionInfo {
            session_id: 1,
            host_name: "HOST".into(),
            host_ip: "10.126.126.2".into(),
            host_os: PlatformOs::Windows,
            desktop_size: (1920, 1080),
            view_only: false,
            assisted: false,
            color_mode: ColorMode::BuildToLossless444,
            codec_label: "H.264".into(),
            rtt_ms: 5.0,
            fps: 60.0,
            mbps: 12.0,
            link_mode: LinkMode::P2pDirect,
            telemetry: Default::default(),
            display_state: Some(RemoteDisplayState {
                current_width: 1920,
                current_height: 1080,
                current_refresh_hz: 60,
                current_scale_percent: 100,
                original_width: 1920,
                original_height: 1080,
                original_scale_percent: 100,
                available_modes: vec![],
                available_scales: vec![100],
                restore_on_disconnect: true,
                supports_drag_wireframe: false,
                drag_wireframe: false,
                last_notice: None,
            }),
            privacy_state: None,
            virtual_display_state: Some(RemoteVirtualDisplayState {
                supported: true,
                driver_ready: true,
                driver_installing: false,
                driver_version: Some("v0.45".into()),
                mode: VirtualDisplayMode::Off,
                virtual_count: 0,
                max_virtual_displays: 3,
                can_install_driver: true,
                primary_is_hdr: false,
                last_notice: None,
            }),
            audio_state: None,
            local_audio: crate::engine::ViewerAudioUiState::default(),
            supports_audio: true,
            auto_exclusive_virtual_display: false,
            supports_secondary_resolution: true,
            monitors: vec![],
            display_streams: Default::default(),
            stream_qualities: None,
            remote_cursor: ResolvedCursor::Standard(StandardCursor::Default),
            clipboard_transfer: None,
            file_transfer: None,
        }
    }

    #[test]
    fn simultaneous_display_and_vdd_notices_are_both_preserved_in_queue() {
        let mut ui = UiLocalState::new_session(
            &AppConfig::default(),
            None,
            AppearanceState {
                theme_mode: ThemeMode::Dark,
                accent: AccentPreset::Blue,
                system_dark: true,
            },
        );
        let mut info = sample_info();
        info.display_state.as_mut().unwrap().last_notice =
            Some("已切换分辨率至 2560×1440".into());
        info.virtual_display_state.as_mut().unwrap().last_notice =
            Some("⚠ DXGI 降级告警".into());

        sync_session_notices(&mut ui, &info);

        // 第一条立即激活，第二条稳妥排队而非被静默吞没
        let first = ui.session_toast.as_ref().expect("first toast active");
        assert_eq!(first.message, "已切换分辨率至 2560×1440");
        assert_eq!(first.severity, NoticeSeverity::Success);
        assert_eq!(ui.pending_toasts.len(), 1);

        ui.expire_current_toast();
        let second = ui.session_toast.as_ref().expect("second toast promoted");
        assert_eq!(second.message, "⚠ DXGI 降级告警");
        assert_eq!(second.severity, NoticeSeverity::Warning);
        assert!(ui.pending_toasts.is_empty());
    }

    #[test]
    fn classify_notice_severity_distinguishes_warning_success_and_info() {
        assert_eq!(
            classify_notice_severity("⚠ 驱动异常"),
            NoticeSeverity::Warning
        );
        assert_eq!(
            classify_notice_severity("当前显示器不支持 4K，已自动切换至虚拟屏"),
            NoticeSeverity::Success
        );
        assert_eq!(
            classify_notice_severity("远端显示器不支持 8K"),
            NoticeSeverity::Warning
        );
        assert_eq!(
            classify_notice_severity("正在同步远端状态"),
            NoticeSeverity::Info
        );
    }
}
