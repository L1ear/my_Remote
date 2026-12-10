//! 独立纯净 OS 采集线程 (`lucidesk-win-capture`) 主状态机与恢复循环
//!
//! 关键架构收口（Phase 1）：
//! - **零私有 `VirtualDisplayGuard`**：不再自行挂载或持有任何 Parsec 虚拟屏句柄；
//! - **零全局 `AtomicUsize`**：所有自动虚拟屏挂载、驱动重载感知、安全桌面进入/退出解锁恢复、陈旧守卫回收均委托给
//!   [`CaptureDisplayCoordinator`] (`HostDisplayCoordinator`) 统一调度；
//! - **安全桌面日志去重**：每次实际切入安全桌面仅输出一次日志，消除 `Winlogon` 瞬态探测引起的日志刷屏。

use super::d3d_surface::{
    has_real_attached_primary_output, pulse_monitor_wake, DxgiCore, GdiFallbackCapturer,
    UpdateOutcome,
};
use super::health::{
    detect_display_off_stall, is_recoverable_anyhow_dxgi_error, is_recoverable_dxgi_error,
    post_unlock_dxgi_retry_backoff_ms, should_emit_dxgi_gdi_fallback_warning,
    should_mount_vdd_on_secure_desktop, should_recover_stalled_dxgi_first_frame,
    DisplayOffStallInput, POST_UNLOCK_DXGI_MAX_RECOVERIES,
};
use crate::display_orchestrator::{CaptureDisplayCoordinator, UnlockRecoveryAction};
use crate::win_desktop::{query_input_desktop_state, sync_thread_to_input_desktop};
use crate::win_vdd;
use anyhow::{Context, Result};
use my_remote_proto::{DirtyRect, DisplayInputArea};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO};

#[derive(Debug, Clone)]
pub(super) struct WorkerMeta {
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) has_valid_cache: bool,
    pub(super) input_area: Option<DisplayInputArea>,
    pub(super) is_hdr_active: bool,
    pub(super) is_auto_virtual_display_active: bool,
    pub(super) on_secure_desktop: bool,
    pub(super) baked_cursor_state: Option<((i32, i32, i32, i32), bool)>,
    pub(super) capture_health_warning: Option<String>,
    pub(super) desktop_switched: bool,
}

#[derive(Debug, Clone)]
pub(super) struct WorkerCarryover {
    width: u32,
    height: u32,
    has_valid_cache: bool,
    session_started_at: Instant,
    on_secure_desktop: bool,
    logged_secure_desktop: bool,
    pending_unlock_recovery: bool,
    secure_desktop_exited_at: Option<Instant>,
    default_desktop_grace_until: Option<Instant>,
    awaiting_post_unlock_dxgi_frame: bool,
    post_unlock_dxgi_recoveries: u8,
    desktop_switched_pending: bool,
    no_output_since: Option<Instant>,
    dxgi_failed_on_default_since: Option<Instant>,
    blank_only_since: Option<Instant>,
    consecutive_blank_frames: u32,
    last_real_frame_at: Option<Instant>,
    monitor_off_unhandled: bool,
    last_dxgi_error: Option<String>,
}

pub(super) enum CaptureCmd {
    Acquire {
        timeout_ms: u32,
        bgra_cache: Vec<u8>,
    },
    Shutdown,
}

pub(super) enum CaptureReply {
    Result {
        outcome: Result<Option<(u64, Vec<DirtyRect>)>>,
        bgra_cache: Vec<u8>,
        meta: WorkerMeta,
    },
    NeedRespawn {
        bgra_cache: Vec<u8>,
        meta: WorkerMeta,
        carryover: WorkerCarryover,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecoverOutcome {
    DxgiReady,
    FallbackGdi,
    NeedRespawn,
}

enum AcquireStep {
    Ready(Result<Option<(u64, Vec<DirtyRect>)>>),
    NeedRespawn,
}

/// 驻留在独立纯净采集线程 (`lucidesk-win-capture`) 内的桌面绑定状态
pub(super) struct DxgiCaptureState {
    output_name: Option<[u16; 32]>,
    dxgi: Option<DxgiCore>,
    gdi: Option<GdiFallbackCapturer>,
    width: u32,
    height: u32,
    has_valid_cache: bool,
    desktop_accessible: bool,
    on_secure_desktop: bool,
    logged_secure_desktop: bool,
    pending_unlock_recovery: bool,
    confirmed_default_desktop: bool,
    secure_desktop_exited_at: Option<Instant>,
    default_desktop_grace_until: Option<Instant>,
    awaiting_post_unlock_dxgi_frame: bool,
    post_unlock_dxgi_recoveries: u8,
    desktop_switched_pending: bool,
    session_started_at: Instant,
    last_dxgi_retry: Instant,
    dxgi_retry_backoff_ms: u64,
    last_gdi_frame: Option<Instant>,
    last_dxgi_error: Option<String>,
    coordinator: Option<Arc<dyn CaptureDisplayCoordinator>>,
    no_output_since: Option<Instant>,
    dxgi_failed_on_default_since: Option<Instant>,
    blank_only_since: Option<Instant>,
    consecutive_blank_frames: u32,
    last_real_frame_at: Option<Instant>,
    last_headless_probe: Instant,
    monitor_off_unhandled: bool,
    last_wake_pulse: Instant,
}

impl DxgiCaptureState {
    fn auto_vdd_enabled(&self) -> bool {
        self.coordinator
            .as_ref()
            .is_some_and(|c| c.is_auto_vdd_enabled())
    }

    fn has_vdd_guard(&self) -> bool {
        self.coordinator
            .as_ref()
            .is_some_and(|c| c.has_active_vdd_guard())
    }

    fn is_auto_fallback_active(&self) -> bool {
        self.coordinator
            .as_ref()
            .is_some_and(|c| c.is_auto_fallback_active())
    }

    fn is_driver_reloading(&self) -> bool {
        self.coordinator
            .as_ref()
            .is_some_and(|c| c.is_driver_reload_in_progress())
    }

    fn is_session_closed(&self) -> bool {
        self.coordinator.as_ref().is_some_and(|c| c.is_closed())
    }

    pub(super) fn new_primary(
        coordinator: Option<Arc<dyn CaptureDisplayCoordinator>>,
    ) -> Result<(Self, Vec<u8>)> {
        win_vdd::ensure_console_display_power_monitor();

        let desk = sync_thread_to_input_desktop();
        let desktop_accessible = desk.is_some();
        let on_secure = desk.as_ref().map(|d| d.is_secure).unwrap_or(false);
        let confirmed_default = desktop_accessible && !on_secure;
        let mut initial_dxgi_err: Option<String> = None;

        let auto_enabled = coordinator.as_ref().is_some_and(|c| c.is_auto_vdd_enabled());
        let driver_ready = win_vdd::query_driver_status().is_ready();

        // 若调用方已通过 HostDisplayCoordinator::prepare_initial_display 挂载好活 Parsec 虚拟屏，
        // has_active_vdd_guard() 已为 true，直接等待 DXGI 输出就绪即可，零重复挂载！
        let already_guarded = coordinator
            .as_ref()
            .is_some_and(|c| c.has_active_vdd_guard());

        if !already_guarded
            && auto_enabled
            && driver_ready
            && !coordinator
                .as_ref()
                .is_some_and(|c| c.is_driver_reload_in_progress() || c.is_closed())
            && win_vdd::should_auto_replace_primary_with_parsec_vdd()
        {
            if let Some(coord) = coordinator.as_ref() {
                let reason = if win_vdd::is_primary_display_third_party_virtual_only() {
                    "检测到远端无真实物理屏且主屏正被第三方虚拟屏占据"
                } else {
                    "检测到远端物理显示器已关闭或仅存在无头模拟/幽灵屏"
                };
                let _ = coord.request_auto_fallback_vdd(reason);
            }
        }

        if on_secure {
            if let Some(coord) = coordinator.as_ref() {
                coord.on_enter_secure_desktop();
            }
            if coordinator
                .as_ref()
                .is_some_and(|c| c.has_active_vdd_guard())
            {
                for _ in 0..12 {
                    if has_real_attached_primary_output() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        } else {
            let prefer_parsec = coordinator
                .as_ref()
                .is_some_and(|c| c.has_active_vdd_guard());
            let mut needs_vdd_override = false;

            // 若刚挂载了自动虚拟屏，最多等待 2.5s 让 Windows 激活 Parsec 输出并绑定 60fps DXGI
            let initial_attempts = if prefer_parsec { 25 } else { 1 };
            for attempt in 0..initial_attempts {
                if attempt > 0 {
                    std::thread::sleep(Duration::from_millis(100));
                }
                match DxgiCore::new(None, prefer_parsec) {
                    Ok(core) => {
                        let bad_output = (core.is_simulated_headless
                            || core.third_party_virtual_name.is_some())
                            && auto_enabled
                            && driver_ready
                            && !coordinator
                                .as_ref()
                                .is_some_and(|c| c.is_driver_reload_in_progress() || c.is_closed());
                        if !bad_output {
                            return Ok(Self::from_dxgi_core(core, None, coordinator));
                        }
                        if !prefer_parsec {
                            needs_vdd_override = true;
                            break;
                        }
                    }
                    Err(e) => {
                        initial_dxgi_err = Some(format!("{e:#}"));
                    }
                }
            }

            // 物理显示器刚从 DPMS 息屏唤醒：短暂等待 300ms 避免误挂载虚拟屏
            if !prefer_parsec && !needs_vdd_override && !has_real_attached_primary_output() {
                for _ in 0..3 {
                    std::thread::sleep(Duration::from_millis(100));
                    if let Ok(core) = DxgiCore::new(None, false) {
                        if !core.is_simulated_headless && core.third_party_virtual_name.is_none() {
                            return Ok(Self::from_dxgi_core(core, None, coordinator));
                        }
                    }
                }
            }

            if (needs_vdd_override
                || !has_real_attached_primary_output()
                || win_vdd::is_console_display_off())
                && auto_enabled
                && driver_ready
            {
                if let Some(coord) = coordinator.as_ref() {
                    if !coord.has_active_vdd_guard()
                        && coord.request_auto_fallback_vdd(
                            "未检测到可用的物理显示器输出（可能物理关屏或无头主机）",
                        )
                    {
                        for attempt in 0..25 {
                            if attempt > 0 {
                                std::thread::sleep(Duration::from_millis(100));
                            }
                            match DxgiCore::new(None, true) {
                                Ok(core)
                                    if !core.is_simulated_headless
                                        && core.third_party_virtual_name.is_none() =>
                                {
                                    tracing::info!(
                                        "Parsec 虚拟显示器已就绪 ({}×{})，已切入 60fps DXGI 采集",
                                        core.width,
                                        core.height
                                    );
                                    return Ok(Self::from_dxgi_core(core, None, coordinator));
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    initial_dxgi_err = Some(format!("{e:#}"));
                                }
                            }
                        }
                    }
                }
            }
        }

        // Winlogon 锁屏/登录页/UAC 或 DXGI 暂不可用：走 GDI BitBlt 兜底
        let gdi = match GdiFallbackCapturer::new() {
            Ok(g) => g,
            Err(first_err) => {
                if let Some(coord) = coordinator.as_ref() {
                    if !coord.has_active_vdd_guard()
                        && coord.request_auto_fallback_vdd("DXGI 与 GDI 均未检测到可用显示器")
                    {
                        for attempt in 0..25 {
                            if attempt > 0 {
                                std::thread::sleep(Duration::from_millis(100));
                            }
                            if !on_secure {
                                match DxgiCore::new(None, true) {
                                    Ok(core)
                                        if !core.is_simulated_headless
                                            && core.third_party_virtual_name.is_none() =>
                                    {
                                        return Ok(Self::from_dxgi_core(core, None, coordinator));
                                    }
                                    Ok(_) => {}
                                    Err(e) => {
                                        initial_dxgi_err = Some(format!("{e:#}"));
                                    }
                                }
                            }
                            if let Ok(g) = GdiFallbackCapturer::new() {
                                return Ok(Self::from_gdi_fallback(
                                    g,
                                    desktop_accessible,
                                    on_secure,
                                    confirmed_default,
                                    initial_dxgi_err,
                                    coordinator,
                                ));
                            }
                        }
                    }
                }
                return Err(first_err).context(
                    "DXGI 与 GDI 桌面采集均不可用（若远端已关闭显示器或无显示器，请在被控端设置页安装虚拟显示器驱动；若处于锁屏/登录页，请安装 Windows 系统服务）",
                );
            }
        };
        let has_auto_vdd = coordinator
            .as_ref()
            .is_some_and(|c| c.has_active_vdd_guard());
        tracing::info!(
            "桌面采集以 GDI 安全桌面模式启动 ({}×{}, secure={}, auto_vdd={})，解锁返回普通桌面后将自动切回 60fps DXGI",
            gdi.width,
            gdi.height,
            on_secure,
            has_auto_vdd
        );
        Ok(Self::from_gdi_fallback(
            gdi,
            desktop_accessible,
            on_secure,
            confirmed_default,
            initial_dxgi_err,
            coordinator,
        ))
    }

    fn from_gdi_fallback(
        gdi: GdiFallbackCapturer,
        desktop_accessible: bool,
        on_secure: bool,
        confirmed_default: bool,
        initial_dxgi_err: Option<String>,
        coordinator: Option<Arc<dyn CaptureDisplayCoordinator>>,
    ) -> (Self, Vec<u8>) {
        let now = Instant::now();
        let w = gdi.width;
        let h = gdi.height;
        let bgra_cache = vec![0u8; (w as usize) * (h as usize) * 4];
        let state = Self {
            output_name: None,
            dxgi: None,
            gdi: Some(gdi),
            width: w,
            height: h,
            has_valid_cache: false,
            desktop_accessible,
            on_secure_desktop: on_secure,
            logged_secure_desktop: on_secure,
            pending_unlock_recovery: false,
            confirmed_default_desktop: confirmed_default,
            secure_desktop_exited_at: None,
            default_desktop_grace_until: None,
            awaiting_post_unlock_dxgi_frame: false,
            post_unlock_dxgi_recoveries: 0,
            desktop_switched_pending: false,
            session_started_at: now,
            last_dxgi_retry: now,
            dxgi_retry_backoff_ms: 250,
            last_gdi_frame: None,
            last_dxgi_error: if on_secure {
                None
            } else {
                initial_dxgi_err.or_else(|| Some("DXGI 硬件采集初始化失败".to_string()))
            },
            coordinator,
            no_output_since: None,
            dxgi_failed_on_default_since: confirmed_default.then_some(now),
            blank_only_since: None,
            consecutive_blank_frames: 0,
            last_real_frame_at: None,
            last_headless_probe: now,
            monitor_off_unhandled: false,
            last_wake_pulse: now,
        };
        (state, bgra_cache)
    }

    fn from_dxgi_core(
        core: DxgiCore,
        output_name: Option<[u16; 32]>,
        coordinator: Option<Arc<dyn CaptureDisplayCoordinator>>,
    ) -> (Self, Vec<u8>) {
        let now = Instant::now();
        let w = core.width;
        let h = core.height;
        let bgra_cache = vec![0u8; (w as usize) * (h as usize) * 4];
        let state = Self {
            output_name,
            dxgi: Some(core),
            gdi: None,
            width: w,
            height: h,
            has_valid_cache: false,
            desktop_accessible: true,
            on_secure_desktop: false,
            logged_secure_desktop: false,
            pending_unlock_recovery: false,
            confirmed_default_desktop: true,
            secure_desktop_exited_at: None,
            default_desktop_grace_until: None,
            awaiting_post_unlock_dxgi_frame: false,
            post_unlock_dxgi_recoveries: 0,
            desktop_switched_pending: false,
            session_started_at: now,
            last_dxgi_retry: now,
            dxgi_retry_backoff_ms: 250,
            last_gdi_frame: None,
            last_dxgi_error: None,
            coordinator,
            no_output_since: None,
            dxgi_failed_on_default_since: None,
            blank_only_since: None,
            consecutive_blank_frames: 0,
            last_real_frame_at: None,
            last_headless_probe: now,
            monitor_off_unhandled: false,
            last_wake_pulse: now,
        };
        (state, bgra_cache)
    }

    pub(super) fn for_display(output_name: [u16; 32]) -> Result<(Self, Vec<u8>)> {
        let desktop = sync_thread_to_input_desktop();
        anyhow::ensure!(
            !desktop.as_ref().is_some_and(|d| d.is_secure),
            "锁屏或安全桌面期间只能使用主屏"
        );
        let core = DxgiCore::new(Some(output_name), false)?;
        Ok(Self::from_dxgi_core(core, Some(output_name), None))
    }

    pub(super) fn from_carryover(
        output_name: Option<[u16; 32]>,
        coordinator: Option<Arc<dyn CaptureDisplayCoordinator>>,
        carry: WorkerCarryover,
        bgra_cache: &mut Vec<u8>,
    ) -> Self {
        let now = Instant::now();
        let mut state = Self {
            output_name,
            dxgi: None,
            gdi: None,
            width: carry.width,
            height: carry.height,
            has_valid_cache: carry.has_valid_cache,
            desktop_accessible: false,
            on_secure_desktop: carry.on_secure_desktop,
            logged_secure_desktop: carry.logged_secure_desktop,
            pending_unlock_recovery: carry.pending_unlock_recovery,
            confirmed_default_desktop: false,
            secure_desktop_exited_at: carry.secure_desktop_exited_at,
            default_desktop_grace_until: carry.default_desktop_grace_until,
            awaiting_post_unlock_dxgi_frame: carry.awaiting_post_unlock_dxgi_frame,
            post_unlock_dxgi_recoveries: carry.post_unlock_dxgi_recoveries,
            desktop_switched_pending: carry.desktop_switched_pending,
            session_started_at: carry.session_started_at,
            last_dxgi_retry: now,
            dxgi_retry_backoff_ms: 250,
            last_gdi_frame: None,
            last_dxgi_error: carry.last_dxgi_error,
            coordinator,
            no_output_since: carry.no_output_since,
            dxgi_failed_on_default_since: carry.dxgi_failed_on_default_since,
            blank_only_since: carry.blank_only_since,
            consecutive_blank_frames: carry.consecutive_blank_frames,
            last_real_frame_at: carry.last_real_frame_at,
            last_headless_probe: now,
            monitor_off_unhandled: carry.monitor_off_unhandled,
            last_wake_pulse: now,
        };
        let _ = state.try_recover_dxgi(bgra_cache);
        state
    }

    fn into_carryover(self) -> WorkerCarryover {
        WorkerCarryover {
            width: self.width,
            height: self.height,
            has_valid_cache: self.has_valid_cache,
            session_started_at: self.session_started_at,
            on_secure_desktop: self.on_secure_desktop,
            logged_secure_desktop: self.logged_secure_desktop,
            pending_unlock_recovery: self.pending_unlock_recovery,
            secure_desktop_exited_at: self.secure_desktop_exited_at,
            default_desktop_grace_until: self.default_desktop_grace_until,
            awaiting_post_unlock_dxgi_frame: self.awaiting_post_unlock_dxgi_frame,
            post_unlock_dxgi_recoveries: self.post_unlock_dxgi_recoveries,
            desktop_switched_pending: self.desktop_switched_pending,
            no_output_since: self.no_output_since,
            dxgi_failed_on_default_since: self.dxgi_failed_on_default_since,
            blank_only_since: self.blank_only_since,
            consecutive_blank_frames: self.consecutive_blank_frames,
            last_real_frame_at: self.last_real_frame_at,
            monitor_off_unhandled: self.monitor_off_unhandled,
            last_dxgi_error: self.last_dxgi_error,
        }
    }

    fn input_area(&self) -> Option<DisplayInputArea> {
        let rect = self.dxgi.as_ref()?.rect;
        Some(DisplayInputArea {
            pixels: (self.width, self.height),
            origin: (f64::from(rect.left), f64::from(rect.top)),
            extent: (
                f64::from(rect.right - rect.left),
                f64::from(rect.bottom - rect.top),
            ),
        })
    }

    fn baked_cursor_state(&self) -> Option<((i32, i32, i32, i32), bool)> {
        let core = self.dxgi.as_ref()?;
        Some((
            (
                core.rect.left,
                core.rect.top,
                core.rect.right,
                core.rect.bottom,
            ),
            core.cursor_detector.is_baked(),
        ))
    }

    fn capture_health_warning(&self) -> Option<String> {
        if let Some(core) = &self.dxgi {
            if core.is_simulated_headless {
                return Some(
                    "⚠ 当前远端未接物理显示器，正运行在 Windows 模拟屏（约 13 FPS 且最高 1080p），请安装虚拟显示器驱动或开启「仅用虚拟屏」以解锁 2K/4K 与 60 FPS"
                        .to_string(),
                );
            }
            if let Some(ref third_name) = core.third_party_virtual_name {
                return Some(format!(
                    "⚠ 当前主屏由第三方虚拟屏 [{third_name}] 接管，第三方后台可能强行锁回分辨率并每 5 秒触发画面中断；请点击「仅用虚拟屏」或安装/启用本程序虚拟屏驱动"
                ));
            }
            if core.is_software_adapter {
                return Some(format!(
                    "⚠ 当前虚拟屏正运行在软件渲染器 [{}]，会导致低帧率与 1080p 限制，请点击「修复/重载驱动」绑定物理显卡",
                    core.adapter_name
                ));
            }
            if self.monitor_off_unhandled {
                if !win_vdd::query_driver_status().is_ready() {
                    return Some(
                        "⚠ 检测到远端显示器已关闭或无画面输出，但尚未安装虚拟显示器驱动；请点击下方「在远端一键安装虚拟屏驱动」以自动防黑屏"
                            .to_string(),
                    );
                }
                if !self.auto_vdd_enabled() {
                    return Some(
                        "⚠ 检测到远端显示器已关闭或无画面输出，可在被控端设置开启「物理关屏/无显示器时自动启用虚拟屏」，或点击下方「仅用虚拟屏」"
                            .to_string(),
                    );
                }
            }
            return None;
        }
        if self.monitor_off_unhandled && self.output_name.is_none() {
            if !win_vdd::query_driver_status().is_ready() {
                return Some(
                    "⚠ 检测到远端显示器已关闭或无画面输出，但尚未安装虚拟显示器驱动；请点击下方「在远端一键安装虚拟屏驱动」以自动防黑屏"
                        .to_string(),
                );
            }
            if !self.auto_vdd_enabled() {
                return Some(
                    "⚠ 检测到远端显示器已关闭或无画面输出，可在被控端设置开启「物理关屏/无显示器时自动启用虚拟屏」，或点击下方「仅用虚拟屏」"
                        .to_string(),
                );
            }
        }
        let in_default_grace = self
            .default_desktop_grace_until
            .is_some_and(|until| Instant::now() < until);
        let dxgi_failed_ms = self
            .dxgi_failed_on_default_since
            .map(|t| t.elapsed().as_millis() as u64);
        if should_emit_dxgi_gdi_fallback_warning(
            self.output_name.is_none(),
            false,
            self.on_secure_desktop,
            self.is_driver_reloading(),
            in_default_grace,
            self.last_dxgi_error.is_some(),
            dxgi_failed_ms,
        ) {
            let reason = self
                .last_dxgi_error
                .as_deref()
                .map(|s| {
                    let trimmed: String = s.chars().take(90).collect();
                    format!("（{trimmed}）")
                })
                .unwrap_or_default();
            return Some(format!(
                "⚠ DXGI 硬件采集暂不可用{reason}，当前已降级至 GDI 软采集，请点击「修复/重载驱动」绑定物理显卡"
            ));
        }
        None
    }

    pub(super) fn snapshot_meta(&mut self) -> WorkerMeta {
        let desktop_switched = std::mem::take(&mut self.desktop_switched_pending);
        WorkerMeta {
            width: self.width,
            height: self.height,
            has_valid_cache: self.has_valid_cache,
            input_area: self.input_area(),
            is_hdr_active: self.dxgi.as_ref().is_some_and(|c| c.is_hdr),
            is_auto_virtual_display_active: self.is_auto_fallback_active(),
            on_secure_desktop: self.on_secure_desktop,
            baked_cursor_state: self.baked_cursor_state(),
            capture_health_warning: self.capture_health_warning(),
            desktop_switched,
        }
    }

    fn sync_dimensions_with_cache(&mut self, new_w: u32, new_h: u32, bgra_cache: &mut Vec<u8>) {
        let needed = (new_w as usize) * (new_h as usize) * 4;
        if (new_w, new_h) != (self.width, self.height) {
            tracing::info!(
                "Windows 桌面采集已无断连热切换至新分辨率 {}×{} -> {}×{}",
                self.width,
                self.height,
                new_w,
                new_h
            );
            self.width = new_w;
            self.height = new_h;
            *bgra_cache = vec![0u8; needed];
            self.has_valid_cache = false;
        } else if bgra_cache.len() != needed {
            bgra_cache.resize(needed, 0);
            self.has_valid_cache = false;
        }
    }

    fn is_already_on_live_parsec_vdd(&self) -> bool {
        self.dxgi.as_ref().is_some_and(|c| c.is_parsec_virtual)
            || win_vdd::has_active_parsec_primary_path()
    }

    fn build_stall_input(&self) -> DisplayOffStallInput {
        let session_elapsed = self.session_started_at.elapsed();
        let console_display_off_effective_ms = win_vdd::console_display_off_duration()
            .map(|dur| dur.min(session_elapsed).as_millis() as u64);
        let dxgi_awaiting_first_frame_ms = self
            .dxgi
            .as_ref()
            .filter(|c| c.first)
            .and_then(|c| c.first_poll_started_at)
            .map(|t| t.elapsed().as_millis() as u64);
        let already_on_parsec_vdd = self.dxgi.as_ref().is_some_and(|c| c.is_parsec_virtual);
        DisplayOffStallInput {
            is_primary: self.output_name.is_none(),
            auto_virtual_display: self.auto_vdd_enabled(),
            has_vdd_guard: self.has_vdd_guard(),
            already_on_parsec_vdd,
            driver_reload_in_progress: self.is_driver_reloading(),
            has_valid_cache: self.has_valid_cache,
            dxgi_active: self.dxgi.is_some(),
            desktop_accessible: self.desktop_accessible,
            confirmed_default_desktop: self.confirmed_default_desktop,
            dxgi_awaiting_first_frame_ms,
            dxgi_failed_on_default_ms: self
                .dxgi_failed_on_default_since
                .map(|t| t.elapsed().as_millis() as u64),
            blank_only_ms: self
                .blank_only_since
                .map(|t| t.elapsed().as_millis() as u64),
            consecutive_blank_frames: self.consecutive_blank_frames,
            console_display_off_effective_ms,
            since_last_real_frame_ms: self
                .last_real_frame_at
                .map(|t| t.elapsed().as_millis() as u64),
        }
    }

    fn try_mount_auto_vdd_and_recover(&mut self, reason: &str, bgra_cache: &mut Vec<u8>) -> bool {
        if self.output_name.is_some()
            || self.has_vdd_guard()
            || self.is_driver_reloading()
            || self.is_session_closed()
        {
            return false;
        }
        if self.is_already_on_live_parsec_vdd() {
            return false;
        }
        let Some(coord) = self.coordinator.as_ref() else {
            return false;
        };
        if !coord.is_auto_vdd_enabled() || !win_vdd::query_driver_status().is_ready() {
            self.monitor_off_unhandled = true;
            return false;
        }

        self.dxgi = None;
        if !coord.request_auto_fallback_vdd(reason) {
            return false;
        }

        self.no_output_since = None;
        self.dxgi_failed_on_default_since = None;
        self.blank_only_since = None;
        self.consecutive_blank_frames = 0;
        self.monitor_off_unhandled = false;
        self.dxgi_retry_backoff_ms = 250;
        self.last_dxgi_retry = Instant::now();

        if self.on_secure_desktop {
            self.gdi = None;
            return false;
        }

        for attempt in 0..15 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(100));
            }
            match DxgiCore::new(None, true) {
                Ok(fresh)
                    if !fresh.is_simulated_headless
                        && fresh.third_party_virtual_name.is_none() =>
                {
                    let (fw, fh) = (fresh.width, fresh.height);
                    self.sync_dimensions_with_cache(fw, fh, bgra_cache);
                    self.dxgi = Some(fresh);
                    self.gdi = None;
                    self.last_dxgi_error = None;
                    self.awaiting_post_unlock_dxgi_frame = true;
                    self.post_unlock_dxgi_recoveries = 0;
                    tracing::info!(
                        "Parsec 自动虚拟显示器已接管主屏 ({}×{})，已恢复 60fps DXGI 采集",
                        self.width,
                        self.height
                    );
                    return true;
                }
                Ok(_) => {}
                Err(e) => {
                    self.last_dxgi_error = Some(format!("{e:#}"));
                }
            }
        }
        false
    }

    fn try_recover_dxgi(&mut self, bgra_cache: &mut Vec<u8>) -> RecoverOutcome {
        let was_secure = self.on_secure_desktop;
        // 调用 SetThreadDesktop 前必须释放 DXGI 与 GDI 句柄，避免 ERROR_BUSY (170)
        self.dxgi = None;
        self.gdi = None;

        let desk = sync_thread_to_input_desktop();
        if let Some(ref d) = desk {
            if !d.thread_matched {
                tracing::warn!(
                    "采集线程 SetThreadDesktop 切换至 [{}] 未成功，通知外层重建纯净 OS 采集线程",
                    d.name
                );
                if was_secure && !d.is_secure {
                    let now = Instant::now();
                    self.has_valid_cache = false;
                    self.secure_desktop_exited_at = Some(now);
                    self.default_desktop_grace_until = Some(now + Duration::from_millis(300));
                    self.awaiting_post_unlock_dxgi_frame = true;
                    self.post_unlock_dxgi_recoveries = 0;
                    self.no_output_since = None;
                    self.dxgi_failed_on_default_since = None;
                    self.desktop_switched_pending = true;
                    self.logged_secure_desktop = false;
                    // 标记给新纯净 Default 线程执行解锁协调恢复，严禁在受污染 Winlogon 线程调用 SetDisplayConfig！
                    self.pending_unlock_recovery = true;
                } else if !was_secure && d.is_secure {
                    self.secure_desktop_exited_at = None;
                    self.default_desktop_grace_until = None;
                    self.awaiting_post_unlock_dxgi_frame = false;
                    self.post_unlock_dxgi_recoveries = 0;
                    self.desktop_switched_pending = true;
                    self.pending_unlock_recovery = false;
                }
                self.on_secure_desktop = d.is_secure;
                self.last_dxgi_retry = Instant::now();
                return RecoverOutcome::NeedRespawn;
            }
        }

        let now_secure = desk.as_ref().map(|d| d.is_secure).unwrap_or(false);
        let exited_secure_now = (was_secure && !now_secure)
            || (self.pending_unlock_recovery && desk.is_some() && !now_secure);

        if exited_secure_now {
            let now = Instant::now();
            self.pending_unlock_recovery = false;
            self.logged_secure_desktop = false;
            self.has_valid_cache = false;
            self.secure_desktop_exited_at = Some(now);
            self.default_desktop_grace_until = Some(now + Duration::from_millis(300));
            self.awaiting_post_unlock_dxgi_frame = true;
            self.post_unlock_dxgi_recoveries = 0;
            self.no_output_since = None;
            self.dxgi_failed_on_default_since = None;
            self.desktop_switched_pending = true;
            tracing::info!(
                "检测到已离开安全桌面 (Winlogon -> Default)，先由 HostDisplayCoordinator 重检 PnP 真实屏并平滑切回 60fps DXGI..."
            );
            if let Some(coord) = self.coordinator.as_ref() {
                if coord.on_exit_secure_desktop((self.width, self.height))
                    == UnlockRecoveryAction::RemountedLiveParsec
                {
                    std::thread::sleep(Duration::from_millis(160));
                }
            }
        } else if !was_secure && now_secure {
            self.secure_desktop_exited_at = None;
            self.default_desktop_grace_until = None;
            self.awaiting_post_unlock_dxgi_frame = false;
            self.post_unlock_dxgi_recoveries = 0;
            self.desktop_switched_pending = true;
            self.pending_unlock_recovery = false;
        }
        self.desktop_accessible = desk.is_some();
        self.on_secure_desktop = now_secure;
        self.confirmed_default_desktop = self.desktop_accessible && !self.on_secure_desktop;
        self.last_dxgi_retry = Instant::now();

        if let Some(coord) = self.coordinator.as_ref() {
            if !coord.is_driver_reload_in_progress() {
                let _ = coord.prune_dead_guards();
            }
        }

        if self.on_secure_desktop {
            self.dxgi_retry_backoff_ms = 250;
            self.last_dxgi_error = None;
            self.dxgi_failed_on_default_since = None;
            if let Some(coord) = self.coordinator.as_ref() {
                coord.on_enter_secure_desktop();
            }
            if self.output_name.is_none() && !self.has_vdd_guard() {
                let display_off = win_vdd::is_console_display_off();
                if should_mount_vdd_on_secure_desktop(
                    has_real_attached_primary_output(),
                    display_off,
                ) {
                    let reason = if display_off {
                        "锁屏安全桌面期间检测到远端显示器处于熄屏/关闭态"
                    } else {
                        "锁屏安全桌面期间检测到远端显示器已关闭或为模拟/幽灵屏"
                    };
                    let _ = self.try_mount_auto_vdd_and_recover(reason, bgra_cache);
                } else if let Some(stall) = detect_display_off_stall(self.build_stall_input()) {
                    let _ =
                        self.try_mount_auto_vdd_and_recover(stall.log_description(), bgra_cache);
                }
            }
            if self.output_name.is_none() && self.gdi.is_none() {
                if let Ok(g) = GdiFallbackCapturer::new() {
                    let (gw, gh) = (g.width, g.height);
                    self.gdi = Some(g);
                    self.sync_dimensions_with_cache(gw, gh, bgra_cache);
                    if !self.logged_secure_desktop {
                        self.logged_secure_desktop = true;
                        tracing::info!(
                            "检测到进入安全桌面 (锁屏/UAC)，已无断连切换至 GDI 采集 ({}×{})",
                            self.width,
                            self.height
                        );
                    }
                }
            }
            return RecoverOutcome::FallbackGdi;
        }

        if self.output_name.is_none()
            && !self.has_vdd_guard()
            && !self.is_driver_reloading()
            && win_vdd::should_auto_replace_primary_with_parsec_vdd()
            && self.try_mount_auto_vdd_and_recover(
                "会话恢复期间检测到主屏为 Windows 模拟屏、幽灵屏或无物理屏第三方虚拟屏",
                bgra_cache,
            )
        {
            return RecoverOutcome::DxgiReady;
        }

        if self.output_name.is_none()
            && self
                .default_desktop_grace_until
                .is_some_and(|until| Instant::now() < until)
        {
            self.dxgi_retry_backoff_ms = 250;
            if let Ok(g) = GdiFallbackCapturer::new() {
                let (gw, gh) = (g.width, g.height);
                self.gdi = Some(g);
                self.sync_dimensions_with_cache(gw, gh, bgra_cache);
            }
            return RecoverOutcome::FallbackGdi;
        }
        self.default_desktop_grace_until = None;

        match DxgiCore::new(self.output_name, self.has_vdd_guard()) {
            Ok(fresh) => {
                let (fw, fh) = (fresh.width, fresh.height);
                self.sync_dimensions_with_cache(fw, fh, bgra_cache);
                self.dxgi = Some(fresh);
                self.gdi = None;
                self.no_output_since = None;
                self.dxgi_failed_on_default_since = None;
                self.blank_only_since = None;
                self.consecutive_blank_frames = 0;
                self.monitor_off_unhandled = false;
                self.secure_desktop_exited_at = None;
                self.dxgi_retry_backoff_ms = 250;
                self.last_dxgi_error = None;
                tracing::info!("DXGI 60fps 硬件桌面采集已自动恢复 ({}×{})", self.width, self.height);
                RecoverOutcome::DxgiReady
            }
            Err(e) => {
                let err_text = format!("{e:#}");
                tracing::debug!("DXGI 桌面暂不可用，启用 GDI 兜底并等待恢复: {err_text}");
                self.last_dxgi_error = Some(err_text);
                self.dxgi_retry_backoff_ms =
                    (self.dxgi_retry_backoff_ms.saturating_mul(2)).min(2000);
                if self.confirmed_default_desktop {
                    self.dxgi_failed_on_default_since
                        .get_or_insert_with(Instant::now);
                } else {
                    self.dxgi_failed_on_default_since = None;
                }
                if self.output_name.is_none() {
                    if !has_real_attached_primary_output() {
                        let since = *self.no_output_since.get_or_insert_with(Instant::now);
                        if let Some(coord) = self.coordinator.as_ref() {
                            if coord.has_active_vdd_guard() {
                                let since_secure_exit_ms = self
                                    .secure_desktop_exited_at
                                    .map(|t| t.elapsed().as_millis() as u64);
                                let no_out_ms = since.elapsed().as_millis() as u64;
                                if coord.handle_stale_vdd_guard(
                                    no_out_ms,
                                    since_secure_exit_ms,
                                    self.confirmed_default_desktop,
                                ) {
                                    self.no_output_since = Some(Instant::now());
                                }
                            }
                        }
                        if since.elapsed() >= Duration::from_millis(450)
                            && !self.has_vdd_guard()
                            && self.try_mount_auto_vdd_and_recover(
                                "会话期间检测到活动显示器断开或关闭",
                                bgra_cache,
                            )
                        {
                            return RecoverOutcome::DxgiReady;
                        }
                    } else {
                        self.no_output_since = None;
                        if let Some(stall) = detect_display_off_stall(self.build_stall_input()) {
                            if self.try_mount_auto_vdd_and_recover(
                                stall.log_description(),
                                bgra_cache,
                            ) {
                                return RecoverOutcome::DxgiReady;
                            }
                        }
                    }
                    if self.gdi.is_none() {
                        if let Ok(g) = GdiFallbackCapturer::new() {
                            let (gw, gh) = (g.width, g.height);
                            self.gdi = Some(g);
                            self.sync_dimensions_with_cache(gw, gh, bgra_cache);
                        }
                    }
                }
                RecoverOutcome::FallbackGdi
            }
        }
    }

    fn acquire_via_gdi(&mut self, timeout_ms: u32, bgra_cache: &mut Vec<u8>) -> AcquireStep {
        let desktop_changed_now =
            query_input_desktop_state().is_some_and(|is_sec| is_sec != self.on_secure_desktop);

        let retry_interval = if self.on_secure_desktop {
            250
        } else {
            self.dxgi_retry_backoff_ms.clamp(250, 2000)
        };
        if desktop_changed_now
            || self.last_dxgi_retry.elapsed() >= Duration::from_millis(retry_interval)
        {
            match self.try_recover_dxgi(bgra_cache) {
                RecoverOutcome::DxgiReady => return AcquireStep::Ready(Ok(None)),
                RecoverOutcome::NeedRespawn => return AcquireStep::NeedRespawn,
                RecoverOutcome::FallbackGdi => {}
            }
        }

        let target_interval = Duration::from_millis(timeout_ms.clamp(16, 33) as u64);
        if let Some(wait) = self
            .last_gdi_frame
            .and_then(|last| target_interval.checked_sub(last.elapsed()))
        {
            std::thread::sleep(wait);
        }

        if self.gdi.is_none() {
            if let Ok(g) = GdiFallbackCapturer::new() {
                let (gw, gh) = (g.width, g.height);
                self.gdi = Some(g);
                self.sync_dimensions_with_cache(gw, gh, bgra_cache);
            }
        }

        let Some(gdi) = self.gdi.as_mut() else {
            std::thread::sleep(Duration::from_millis(16));
            return AcquireStep::Ready(Ok(None));
        };
        let captured = match gdi.capture_into(bgra_cache, self.on_secure_desktop) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("GDI 兜底采集遇到瞬态显示切换异常，重建缓冲: {e:#}");
                self.gdi = None;
                return AcquireStep::Ready(Ok(None));
            }
        };
        self.last_gdi_frame = Some(Instant::now());
        if captured {
            let (gw, gh) = (gdi.width, gdi.height);
            if (gw, gh) != (self.width, self.height) {
                self.width = gw;
                self.height = gh;
            }
            self.has_valid_cache = true;
            self.blank_only_since = None;
            self.consecutive_blank_frames = 0;
            self.monitor_off_unhandled = false;
            self.last_real_frame_at = Some(Instant::now());
            match SystemTime::now().duration_since(UNIX_EPOCH) {
                Ok(dur) => AcquireStep::Ready(Ok(Some((dur.as_micros() as u64, Vec::new())))),
                Err(e) => AcquireStep::Ready(Err(e.into())),
            }
        } else {
            self.blank_only_since.get_or_insert_with(Instant::now);
            self.consecutive_blank_frames = self.consecutive_blank_frames.saturating_add(1);
            AcquireStep::Ready(Ok(None))
        }
    }

    fn acquire_in_place(&mut self, timeout_ms: u32, bgra_cache: &mut Vec<u8>) -> AcquireStep {
        if self.is_driver_reloading() {
            if self.dxgi.is_some() || self.gdi.is_some() {
                self.dxgi = None;
                self.gdi = None;
            }
            std::thread::sleep(Duration::from_millis(timeout_ms.clamp(16, 40) as u64));
            return AcquireStep::Ready(Ok(None));
        }

        let awaiting_first_or_off = !self.has_valid_cache
            || self.dxgi.as_ref().is_some_and(|c| c.first)
            || win_vdd::is_console_display_off();
        if awaiting_first_or_off
            && !self.on_secure_desktop
            && !self.has_vdd_guard()
            && !self.dxgi.as_ref().is_some_and(|c| c.is_parsec_virtual)
            && self.last_wake_pulse.elapsed() >= Duration::from_secs(1)
        {
            self.last_wake_pulse = Instant::now();
            pulse_monitor_wake();
        }

        if self.dxgi.is_none() {
            if self.output_name.is_none() {
                return self.acquire_via_gdi(timeout_ms, bgra_cache);
            }
            return match self.try_recover_dxgi(bgra_cache) {
                RecoverOutcome::DxgiReady => AcquireStep::Ready(Ok(None)),
                RecoverOutcome::NeedRespawn => AcquireStep::NeedRespawn,
                RecoverOutcome::FallbackGdi => {
                    AcquireStep::Ready(Err(anyhow::anyhow!("副屏已断开或暂不可用")))
                }
            };
        } else if self.output_name.is_none()
            && !self.has_vdd_guard()
            && !self.is_driver_reloading()
            && !self.dxgi.as_ref().is_some_and(|c| c.is_parsec_virtual)
        {
            if let Some(stall) = detect_display_off_stall(self.build_stall_input()) {
                if self.try_mount_auto_vdd_and_recover(stall.log_description(), bgra_cache) {
                    return AcquireStep::Ready(Ok(None));
                }
            }
            if self.last_headless_probe.elapsed() >= Duration::from_secs(2) {
                self.last_headless_probe = Instant::now();
                let need_replace = self.dxgi.as_ref().is_some_and(|c| {
                    c.is_simulated_headless || c.third_party_virtual_name.is_some()
                }) || !has_real_attached_primary_output();
                if need_replace
                    && self.try_mount_auto_vdd_and_recover(
                        "会话巡检检测到远端物理显示器已关闭、变为模拟/幽灵屏或被第三方虚拟屏占据",
                        bgra_cache,
                    )
                {
                    return AcquireStep::Ready(Ok(None));
                }
            }
        }

        if let Some(core) = self.dxgi.as_ref() {
            let first_poll_ms = core.first_poll_elapsed_ms();
            if should_recover_stalled_dxgi_first_frame(
                self.output_name.is_none(),
                core.first,
                self.has_valid_cache,
                self.awaiting_post_unlock_dxgi_frame,
                self.post_unlock_dxgi_recoveries,
                first_poll_ms,
                self.consecutive_blank_frames,
            ) {
                let retry_backoff_ms = if self.awaiting_post_unlock_dxgi_frame
                    && self.has_valid_cache
                    && self.consecutive_blank_frames < 4
                {
                    self.post_unlock_dxgi_recoveries =
                        self.post_unlock_dxgi_recoveries.saturating_add(1);
                    post_unlock_dxgi_retry_backoff_ms(self.post_unlock_dxgi_recoveries)
                } else {
                    self.dxgi_retry_backoff_ms.clamp(600, 2000)
                };
                tracing::warn!(
                    "DXGI 主屏采集轮询首帧 {}ms 仍未产出有效画面 (valid_cache={}, post_unlock={}, retry={}/{}, blanks={}, parsec={})，临时切回 GDI 立即出图并延后 {}ms 重建 DXGI",
                    first_poll_ms,
                    self.has_valid_cache,
                    self.awaiting_post_unlock_dxgi_frame,
                    self.post_unlock_dxgi_recoveries,
                    POST_UNLOCK_DXGI_MAX_RECOVERIES,
                    self.consecutive_blank_frames,
                    core.is_parsec_virtual,
                    retry_backoff_ms
                );
                self.dxgi = None;
                self.gdi = None;
                self.blank_only_since = None;
                self.consecutive_blank_frames = 0;
                self.dxgi_retry_backoff_ms = retry_backoff_ms;
                self.last_dxgi_retry = Instant::now();
                return self.acquire_via_gdi(timeout_ms, bgra_cache);
            }
        }

        if let Some(core) = self.dxgi.as_mut() {
            if core.first {
                core.first_poll_started_at.get_or_insert_with(Instant::now);
            }
        }

        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        let acquire_res = unsafe {
            self.dxgi
                .as_ref()
                .expect("dxgi checked above")
                .duplication
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        };
        match acquire_res {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return AcquireStep::Ready(Ok(None)),
            Err(e) if is_recoverable_dxgi_error(e.code()) => {
                tracing::warn!(
                    "DXGI 采集访问中断 ({:?})，检测安全桌面并自动无缝恢复...",
                    e.code()
                );
                self.dxgi = None;
                self.gdi = None;
                let entering_secure = query_input_desktop_state().unwrap_or(false);
                if !entering_secure {
                    self.awaiting_post_unlock_dxgi_frame = true;
                    self.post_unlock_dxgi_recoveries = 0;
                    std::thread::sleep(Duration::from_millis(60));
                }
                return match self.try_recover_dxgi(bgra_cache) {
                    RecoverOutcome::NeedRespawn => AcquireStep::NeedRespawn,
                    RecoverOutcome::DxgiReady | RecoverOutcome::FallbackGdi => {
                        AcquireStep::Ready(Ok(None))
                    }
                };
            }
            Err(e) => {
                tracing::warn!("DXGI 异常 ({e:?})，切入 GDI 兜底采集...");
                self.dxgi = None;
                self.gdi = None;
                return match self.try_recover_dxgi(bgra_cache) {
                    RecoverOutcome::NeedRespawn => AcquireStep::NeedRespawn,
                    RecoverOutcome::DxgiReady | RecoverOutcome::FallbackGdi => {
                        AcquireStep::Ready(Ok(None))
                    }
                };
            }
        }

        let mut need_recover = false;
        let mut got_real_frame = false;
        let mut got_blank_frame = false;
        let result = {
            let core = self.dxgi.as_mut().expect("dxgi checked above");
            core.update_pointer_baking_state(&info);
            if !core.first && info.LastPresentTime == 0 {
                Ok(None)
            } else {
                match resource.context("DXGI frame missing").and_then(|r| {
                    core.update_cache_from_resource(
                        r,
                        info,
                        bgra_cache,
                        &mut self.has_valid_cache,
                    )
                }) {
                    Ok(UpdateOutcome::Captured(ts, dirty)) => {
                        got_real_frame = true;
                        Ok(Some((ts, dirty)))
                    }
                    Ok(UpdateOutcome::SkipBlank) => {
                        got_blank_frame = true;
                        Ok(None)
                    }
                    Ok(UpdateOutcome::ModeChanged) => {
                        need_recover = true;
                        Ok(None)
                    }
                    Err(e) => {
                        if self.output_name.is_none() || is_recoverable_anyhow_dxgi_error(&e) {
                            tracing::warn!(
                                "DXGI 帧读取中断（显示器切换/断开或驱动重置），自动无缝恢复中: {e:#}"
                            );
                            need_recover = true;
                            Ok(None)
                        } else {
                            Err(e)
                        }
                    }
                }
            }
        };

        if got_real_frame {
            self.awaiting_post_unlock_dxgi_frame = false;
            self.post_unlock_dxgi_recoveries = 0;
            self.blank_only_since = None;
            self.consecutive_blank_frames = 0;
            self.monitor_off_unhandled = false;
            self.last_real_frame_at = Some(Instant::now());
        } else if got_blank_frame {
            self.blank_only_since.get_or_insert_with(Instant::now);
            self.consecutive_blank_frames = self.consecutive_blank_frames.saturating_add(1);
        }

        if let Some(core) = &self.dxgi {
            if let Err(e) = unsafe { core.duplication.ReleaseFrame() } {
                if self.output_name.is_none() || is_recoverable_dxgi_error(e.code()) {
                    tracing::debug!(
                        "DXGI ReleaseFrame 返回可恢复异常 ({:?})，准备重建采集器",
                        e.code()
                    );
                    need_recover = true;
                } else {
                    return AcquireStep::Ready(Err(e.into()));
                }
            }
        }
        if need_recover {
            self.dxgi = None;
            self.gdi = None;
            if !self.on_secure_desktop {
                self.awaiting_post_unlock_dxgi_frame = true;
                self.post_unlock_dxgi_recoveries = 0;
            }
            std::thread::sleep(Duration::from_millis(40));
            if self.try_recover_dxgi(bgra_cache) == RecoverOutcome::NeedRespawn {
                return AcquireStep::NeedRespawn;
            }
        }
        AcquireStep::Ready(result)
    }
}

pub(super) fn run_capture_worker(
    mut state: DxgiCaptureState,
    cmd_rx: Receiver<CaptureCmd>,
    reply_tx: SyncSender<CaptureReply>,
) {
    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            CaptureCmd::Acquire {
                timeout_ms,
                mut bgra_cache,
            } => match state.acquire_in_place(timeout_ms, &mut bgra_cache) {
                AcquireStep::Ready(outcome) => {
                    let meta = state.snapshot_meta();
                    if reply_tx
                        .send(CaptureReply::Result {
                            outcome,
                            bgra_cache,
                            meta,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                AcquireStep::NeedRespawn => {
                    let meta = state.snapshot_meta();
                    let carryover = state.into_carryover();
                    let _ = reply_tx.send(CaptureReply::NeedRespawn {
                        bgra_cache,
                        meta,
                        carryover,
                    });
                    break;
                }
            },
            CaptureCmd::Shutdown => break,
        }
    }
}
