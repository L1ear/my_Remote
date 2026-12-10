//! DXGI 采集健康度判定、软件光标烘焙检测与可恢复异常分类（纯逻辑层）

use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_INVALID_CALL, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE, DXGI_ERROR_SESSION_DISCONNECTED,
    DXGI_ERROR_UNSUPPORTED,
};

/// 基于 `DXGI_OUTDUPL_FRAME_INFO` 的软件光标烘焙检测状态机：
/// - 物理硬件光标正常时，`LastMouseUpdateTime != 0 && PointerPosition.Visible == true`，
///   光标不在桌面像素中，返回 `false`（控制端渲染 0ms 本机原生指针）；
/// - 当 IddCx 虚拟屏（如 ParsecVDA）或软渲染器启用软件光标时，Windows 直接把指针画入桌面纹理，
///   此时 `PointerPosition.Visible` 恒为 `false`，但系统光标 (`CURSOR_SHOWING`) 在当前输出矩形内移动并伴随 `LastPresentTime != 0`；
///   自动切入 `baked = true`，通知控制端隐藏重复本地指针，彻底消除双指针重叠！
#[derive(Debug, Default)]
pub(crate) struct BakedCursorDetector {
    is_virtual_or_software: bool,
    hw_pointer_visible: bool,
    ever_saw_hw_pointer: bool,
    last_cursor_pos: Option<(i32, i32)>,
    sw_cursor_move_hits: u8,
    baked: bool,
}

impl BakedCursorDetector {
    pub(crate) fn new(is_virtual_or_software: bool) -> Self {
        Self {
            is_virtual_or_software,
            ..Default::default()
        }
    }

    #[inline]
    pub(crate) fn is_baked(&self) -> bool {
        self.baked
    }

    pub(crate) fn on_frame(
        &mut self,
        last_present_time: i64,
        last_mouse_update_time: i64,
        pointer_visible: bool,
        os_cursor_in_output: Option<(i32, i32)>,
    ) -> bool {
        if last_mouse_update_time != 0 {
            self.hw_pointer_visible = pointer_visible;
            if pointer_visible {
                self.ever_saw_hw_pointer = true;
                self.sw_cursor_move_hits = 0;
                self.baked = false;
                return false;
            }
        }
        if !self.hw_pointer_visible && last_present_time != 0 {
            if let Some(pos) = os_cursor_in_output {
                if self.last_cursor_pos.is_some_and(|prev| prev != pos) {
                    self.sw_cursor_move_hits = self.sw_cursor_move_hits.saturating_add(1);
                }
                self.last_cursor_pos = Some(pos);
                let threshold = if self.is_virtual_or_software && !self.ever_saw_hw_pointer {
                    1
                } else {
                    2
                };
                if self.sw_cursor_move_hits >= threshold {
                    self.baked = true;
                }
            }
        }
        self.baked
    }
}

/// 纯逻辑输入：判定当前是否处于「物理显示器已关闭/息屏无输出，需要自动挂载 Parsec 虚拟屏」的停滞状态
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DisplayOffStallInput {
    pub is_primary: bool,
    pub auto_virtual_display: bool,
    pub has_vdd_guard: bool,
    pub already_on_parsec_vdd: bool,
    pub driver_reload_in_progress: bool,
    pub has_valid_cache: bool,
    pub dxgi_active: bool,
    pub desktop_accessible: bool,
    pub confirmed_default_desktop: bool,
    pub dxgi_awaiting_first_frame_ms: Option<u64>,
    pub dxgi_failed_on_default_ms: Option<u64>,
    pub blank_only_ms: Option<u64>,
    pub consecutive_blank_frames: u32,
    pub console_display_off_effective_ms: Option<u64>,
    pub since_last_real_frame_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DisplayOffStallReason {
    ConsoleDisplayOff,
    DxgiFirstFrameStall,
    ContinuousBlankFrames,
    DxgiInitFailedOnDefaultDesktop,
    GdiBlankOnlyStall,
}

impl DisplayOffStallReason {
    pub(crate) fn log_description(self) -> &'static str {
        match self {
            Self::ConsoleDisplayOff => {
                "Windows 报告显示器处于关闭/息屏态且唤醒无响应（可能物理关屏或合盖）"
            }
            Self::DxgiFirstFrameStall => {
                "DXGI 绑定主屏后持续 2.5 秒未产出任何有效画面（物理显示器可能已关闭或停止扫描输出）"
            }
            Self::ContinuousBlankFrames => {
                "DXGI 连续输出未初始化全黑空帧（物理显示器可能已关闭电源）"
            }
            Self::DxgiInitFailedOnDefaultDesktop => {
                "普通桌面下 DXGI 硬件采集持续初始化失败（物理显示器可能已关闭或进入低功耗断联态）"
            }
            Self::GdiBlankOnlyStall => {
                "GDI 兜底采集持续返回全黑空帧且无有效画面（物理显示器可能已关闭）"
            }
        }
    }
}

/// 纯逻辑判定：当远端物理显示器关闭（含 HDMI/DP 保持 EDID 握手导致仍挂在 CCD 上、或锁屏黑屏、或 DPMS 无法唤醒）时，
/// 精准识别“有输出壳但无画面”状态以自动触发 Parsec 虚拟屏兜底；同时严格防止在正常亮屏静态桌面或无权限锁屏下误触发。
pub(crate) fn detect_display_off_stall(
    input: DisplayOffStallInput,
) -> Option<DisplayOffStallReason> {
    if !input.is_primary
        || !input.auto_virtual_display
        || input.has_vdd_guard
        || input.already_on_parsec_vdd
        || input.driver_reload_in_progress
    {
        return None;
    }

    if input
        .console_display_off_effective_ms
        .is_some_and(|ms| ms >= 1500)
        && (!input.has_valid_cache
            || input.dxgi_awaiting_first_frame_ms.is_some()
            || input
                .since_last_real_frame_ms
                .is_some_and(|ms| ms >= 1500))
    {
        return Some(DisplayOffStallReason::ConsoleDisplayOff);
    }

    if input.dxgi_active
        && input
            .dxgi_awaiting_first_frame_ms
            .is_some_and(|ms| ms >= 2500)
    {
        return Some(DisplayOffStallReason::DxgiFirstFrameStall);
    }

    if input.dxgi_active
        && input.blank_only_ms.is_some_and(|ms| ms >= 1500)
        && input.consecutive_blank_frames >= 3
    {
        return Some(DisplayOffStallReason::ContinuousBlankFrames);
    }

    if !input.dxgi_active
        && input.confirmed_default_desktop
        && input
            .dxgi_failed_on_default_ms
            .is_some_and(|ms| ms >= 1500)
    {
        return Some(DisplayOffStallReason::DxgiInitFailedOnDefaultDesktop);
    }

    if !input.dxgi_active
        && input.desktop_accessible
        && !input.has_valid_cache
        && input.blank_only_ms.is_some_and(|ms| ms >= 1500)
        && input.consecutive_blank_frames >= 3
    {
        return Some(DisplayOffStallReason::GdiBlankOnlyStall);
    }

    None
}

/// 当 `(0, 0)` 主桌面坐标上存在多条克隆输出时，为候选输出打分（越高越优先）：
/// - 已挂载自动虚拟屏时 (`prefer_parsec = true`) 优先绑定 Parsec 虚拟屏；
/// - 始终将 Windows 模拟屏与第三方冲突虚拟屏排在最低优先级。
pub(crate) fn rank_primary_output_candidate(
    prefer_parsec: bool,
    is_parsec: bool,
    is_third_party_virtual: bool,
    is_simulated_headless: bool,
) -> u8 {
    if is_parsec {
        return if prefer_parsec { 4 } else { 3 };
    }
    if !is_simulated_headless && !is_third_party_virtual {
        return 3;
    }
    if is_third_party_virtual {
        return 1;
    }
    0
}

/// 刚退出安全桌面（或切换显示模式）后，允许对首帧僵死 DXGI 执行“GDI 补图 + 重建 DXGI”的最大重试次数。
pub(crate) const POST_UNLOCK_DXGI_MAX_RECOVERIES: u8 = 3;

/// 解锁/切屏过渡态 DXGI 首帧超时恢复的阶梯退避间隔（ms）：600 -> 1200 -> 2000。
pub(crate) fn post_unlock_dxgi_retry_backoff_ms(attempt_num: u8) -> u64 {
    match attempt_num {
        0 | 1 => 600,
        2 => 1_200,
        _ => 2_000,
    }
}

/// 纯逻辑判定：安全桌面（锁屏/UAC）期间是否应主动提前挂载 Parsec 无头虚拟屏
pub(crate) fn should_mount_vdd_on_secure_desktop(
    has_real_primary_output: bool,
    console_display_off: bool,
) -> bool {
    !has_real_primary_output || console_display_off
}

/// 纯逻辑判定：刚建立的 DXGI 主屏采集会话在长期未产出有效首帧时是否应判定为过渡僵死并切回 GDI 补图
pub(crate) fn should_recover_stalled_dxgi_first_frame(
    is_primary: bool,
    dxgi_first: bool,
    has_valid_cache: bool,
    awaiting_post_unlock_dxgi_frame: bool,
    post_unlock_dxgi_recoveries: u8,
    dxgi_first_poll_ms: u64,
    consecutive_blank_frames: u32,
) -> bool {
    if !is_primary || !dxgi_first {
        return false;
    }
    if consecutive_blank_frames >= 4 {
        return true;
    }
    if !has_valid_cache {
        return dxgi_first_poll_ms >= 900;
    }
    awaiting_post_unlock_dxgi_frame
        && post_unlock_dxgi_recoveries < POST_UNLOCK_DXGI_MAX_RECOVERIES
        && dxgi_first_poll_ms >= 900
}

/// 纯逻辑判定：主屏当前处于非安全桌面的 GDI 兜底时，是否应向用户弹出「DXGI 硬件采集暂不可用」告警
pub(crate) fn should_emit_dxgi_gdi_fallback_warning(
    is_primary: bool,
    dxgi_active: bool,
    on_secure_desktop: bool,
    driver_reload_in_progress: bool,
    in_default_desktop_grace: bool,
    has_dxgi_error: bool,
    dxgi_failed_on_default_ms: Option<u64>,
) -> bool {
    if !is_primary
        || dxgi_active
        || on_secure_desktop
        || driver_reload_in_progress
        || in_default_desktop_grace
        || !has_dxgi_error
    {
        return false;
    }
    dxgi_failed_on_default_ms.is_some_and(|ms| ms >= 4_000)
}

pub(super) fn is_recoverable_dxgi_error(code: windows::core::HRESULT) -> bool {
    code == DXGI_ERROR_ACCESS_LOST
        || code == DXGI_ERROR_INVALID_CALL
        || code == DXGI_ERROR_DEVICE_REMOVED
        || code == DXGI_ERROR_DEVICE_RESET
        || code == DXGI_ERROR_SESSION_DISCONNECTED
        || code == DXGI_ERROR_UNSUPPORTED
        || code == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
        || code == E_ACCESSDENIED
}

pub(super) fn is_recoverable_anyhow_dxgi_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<windows::core::Error>()
            .is_some_and(|we| is_recoverable_dxgi_error(we.code()))
    })
}
