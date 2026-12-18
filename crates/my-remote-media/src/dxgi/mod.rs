//! Windows 桌面采集引擎（DXGI Desktop Duplication + HDR FP16 色调映射 + GDI 安全桌面兜底）
//!
//! Phase 1 模块化拆解：
//! - `hdr_tonemap`：FP16 scRGB → sRGB LUT 与 Windows `SDRWhiteLevel` 白电平查询；
//! - `d3d_surface`：D3D11/DXGI 表面拷贝、全零黑帧拦截、GDI `BitBlt` 安全桌面兜底；
//! - `health`：停滞检测、软件光标烘焙识别、主输出优先级打分与可恢复错误判定；
//! - `capture_loop`：独立纯净采集线程状态机（零私有 `VirtualDisplayGuard`，全部委托给 `HostDisplayCoordinator`）。

mod capture_loop;
mod d3d_surface;
mod hdr_tonemap;
mod health;

pub use d3d_surface::{
    additional_displays, has_attached_primary_output, has_real_attached_primary_output,
};

use self::capture_loop::{
    run_capture_worker, CaptureCmd, CaptureReply, DxgiCaptureState, WorkerCarryover, WorkerMeta,
};
use crate::display_orchestrator::{CaptureDisplayCoordinator, HostDisplayCoordinator};
use crate::{CapturedFrame, ScreenCapturer};
use anyhow::{Context, Result};
use my_remote_proto::{DirtyRect, DisplayInputArea};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub struct DxgiCapturer {
    output_name: Option<[u16; 32]>,
    coordinator: Option<Arc<dyn CaptureDisplayCoordinator>>,
    /// 仅当外部未传入共享 `HostDisplayCoordinator`（独立调用 `new` / `new_with_virtual_display`）时持有，
    /// Drop 时先 `join` 采集线程再确定性卸载。
    owned_coordinator: Option<Arc<HostDisplayCoordinator>>,
    cmd_tx: Option<SyncSender<CaptureCmd>>,
    reply_rx: Receiver<CaptureReply>,
    worker: Option<JoinHandle<()>>,
    bgra_cache: Vec<u8>,
    meta: WorkerMeta,
    desktop_switched: bool,
    last_respawn_at: Option<Instant>,
}

impl DxgiCapturer {
    pub fn new() -> Result<Self> {
        Self::new_with_virtual_display(true)
    }

    pub fn new_with_virtual_display(auto_virtual_display: bool) -> Result<Self> {
        let owned = Arc::new(HostDisplayCoordinator::new(auto_virtual_display));
        owned.prepare_initial_display((1920, 1080));
        let bridge = owned.capture_bridge();
        Self::spawn_initial(None, Some(bridge), Some(owned))
    }

    /// 由会话级 `HostDisplayCoordinator` 创建主屏采集器（共享单一虚拟屏与拓扑状态机，零重复挂载）
    pub fn new_with_coordinator(coordinator: Arc<dyn CaptureDisplayCoordinator>) -> Result<Self> {
        Self::spawn_initial(None, Some(coordinator), None)
    }

    pub fn for_display(output_name: [u16; 32]) -> Result<Self> {
        Self::spawn_initial(Some(output_name), None, None)
    }

    fn spawn_initial(
        output_name: Option<[u16; 32]>,
        coordinator: Option<Arc<dyn CaptureDisplayCoordinator>>,
        owned_coordinator: Option<Arc<HostDisplayCoordinator>>,
    ) -> Result<Self> {
        let coord_for_worker = coordinator.clone();
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<CaptureCmd>(1);
        let (reply_tx, reply_rx) = mpsc::sync_channel::<CaptureReply>(1);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(WorkerMeta, Vec<u8>)>>(1);

        let worker = std::thread::Builder::new()
            .name("lucidesk-win-capture".to_string())
            .spawn(move || {
                let init_res = match output_name {
                    Some(name) => DxgiCaptureState::for_display(name),
                    None => DxgiCaptureState::new_primary(coord_for_worker),
                };
                match init_res {
                    Ok((mut state, bgra_cache)) => {
                        let meta = state.snapshot_meta();
                        if init_tx.send(Ok((meta, bgra_cache))).is_err() {
                            return;
                        }
                        run_capture_worker(state, cmd_rx, reply_tx);
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                    }
                }
            })
            .context("创建 Windows 桌面采集线程失败")?;

        match init_rx.recv() {
            Ok(Ok((meta, bgra_cache))) => {
                let desktop_switched = meta.desktop_switched;
                Ok(Self {
                    output_name,
                    coordinator,
                    owned_coordinator,
                    cmd_tx: Some(cmd_tx),
                    reply_rx,
                    worker: Some(worker),
                    bgra_cache,
                    meta,
                    desktop_switched,
                    last_respawn_at: None,
                })
            }
            Ok(Err(e)) => {
                let _ = worker.join();
                if let Some(owned) = owned_coordinator {
                    owned.teardown_for_shutdown();
                }
                Err(e)
            }
            Err(_) => {
                let _ = worker.join();
                if let Some(owned) = owned_coordinator {
                    owned.teardown_for_shutdown();
                }
                anyhow::bail!("Windows 桌面采集线程初始化时意外退出")
            }
        }
    }

    fn respawn_worker(&mut self, carryover: WorkerCarryover) -> Result<()> {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(CaptureCmd::Shutdown);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        if self
            .last_respawn_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(500))
        {
            std::thread::sleep(Duration::from_millis(250));
        }
        self.last_respawn_at = Some(Instant::now());

        let output_name = self.output_name;
        let coord_for_worker = self.coordinator.clone();
        let mut bgra_for_worker = std::mem::take(&mut self.bgra_cache);
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<CaptureCmd>(1);
        let (reply_tx, reply_rx) = mpsc::sync_channel::<CaptureReply>(1);
        let (init_tx, init_rx) = mpsc::sync_channel::<(WorkerMeta, Vec<u8>)>(1);

        let worker = std::thread::Builder::new()
            .name("lucidesk-win-capture".to_string())
            .spawn(move || {
                let mut state = DxgiCaptureState::from_carryover(
                    output_name,
                    coord_for_worker,
                    carryover,
                    &mut bgra_for_worker,
                );
                let meta = state.snapshot_meta();
                if init_tx.send((meta, bgra_for_worker)).is_err() {
                    return;
                }
                run_capture_worker(state, cmd_rx, reply_tx);
            })
            .context("重建 Windows 桌面采集线程失败")?;

        let (meta, bgra_cache) = init_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("重建后的 Windows 桌面采集线程意外退出"))?;
        self.cmd_tx = Some(cmd_tx);
        self.reply_rx = reply_rx;
        self.worker = Some(worker);
        self.bgra_cache = bgra_cache;
        if meta.desktop_switched {
            self.desktop_switched = true;
        }
        self.meta = meta;
        Ok(())
    }

    pub fn acquire_in_place(&mut self, timeout_ms: u32) -> Result<Option<(u64, Vec<DirtyRect>)>> {
        let tx = self
            .cmd_tx
            .as_ref()
            .context("Windows 桌面采集线程已关闭")?;
        let bgra_cache = std::mem::take(&mut self.bgra_cache);
        tx.send(CaptureCmd::Acquire {
            timeout_ms,
            bgra_cache,
        })
        .map_err(|_| anyhow::anyhow!("Windows 桌面采集线程意外终止"))?;

        match self
            .reply_rx
            .recv()
            .map_err(|_| anyhow::anyhow!("Windows 桌面采集线程未返回采集结果"))?
        {
            CaptureReply::Result {
                outcome,
                bgra_cache,
                meta,
            } => {
                self.bgra_cache = bgra_cache;
                if meta.desktop_switched {
                    self.desktop_switched = true;
                }
                self.meta = meta;
                outcome
            }
            CaptureReply::NeedRespawn {
                bgra_cache,
                meta,
                carryover,
            } => {
                self.bgra_cache = bgra_cache;
                if meta.desktop_switched {
                    self.desktop_switched = true;
                }
                self.meta = meta;
                self.respawn_worker(carryover)?;
                Ok(None)
            }
        }
    }

    pub fn cached_bgra(&self) -> &[u8] {
        if self.meta.has_valid_cache {
            &self.bgra_cache
        } else {
            &[]
        }
    }
}

impl Drop for DxgiCapturer {
    fn drop(&mut self) {
        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(CaptureCmd::Shutdown);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        // 若为独立模式自建的协调器，必须在采集线程彻底 join 释放全部 DXGI/GDI 句柄后再确定性卸载虚拟屏
        if let Some(owned) = self.owned_coordinator.take() {
            owned.teardown_for_shutdown();
        }
    }
}

impl ScreenCapturer for DxgiCapturer {
    fn display_size(&self) -> (u32, u32) {
        (self.meta.width, self.meta.height)
    }

    fn input_area(&self) -> Option<DisplayInputArea> {
        self.meta.input_area
    }

    fn capture_next_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        let Some((timestamp_us, dirty_rects)) = self.acquire_in_place(timeout_ms)? else {
            return Ok(None);
        };
        Ok(Some(CapturedFrame {
            width: self.meta.width,
            height: self.meta.height,
            timestamp_us,
            dirty_rects,
            bgra: self.bgra_cache.clone(),
        }))
    }

    fn capture_in_place(&mut self, timeout_ms: u32) -> Result<Option<(u64, Vec<DirtyRect>)>> {
        self.acquire_in_place(timeout_ms)
    }

    fn latest_bgra(&self) -> &[u8] {
        self.cached_bgra()
    }

    fn is_hdr_active(&self) -> bool {
        self.meta.is_hdr_active
    }

    fn is_auto_virtual_display_active(&self) -> bool {
        self.meta.is_auto_virtual_display_active
    }

    fn baked_cursor_state(&self) -> Option<((i32, i32, i32, i32), bool)> {
        self.meta.baked_cursor_state
    }

    fn capture_health_warning(&self) -> Option<String> {
        self.meta.capture_health_warning.clone()
    }

    fn take_desktop_switched(&mut self) -> bool {
        std::mem::take(&mut self.desktop_switched)
    }

    fn is_on_secure_desktop(&self) -> bool {
        self.meta.on_secure_desktop
    }
}

#[cfg(test)]
mod tests {
    use super::d3d_surface::{
        collect_dxgi_damage_rects, mapped_surface_is_all_zero, GdiFallbackCapturer,
    };
    use super::hdr_tonemap::{
        f16_to_f32_nonneg_lut, fp16_scrgb_pixel_to_bgra, linear_to_srgb_u8_lut,
    };
    use super::health::{
        detect_display_off_stall, is_recoverable_anyhow_dxgi_error,
        post_unlock_dxgi_retry_backoff_ms, rank_primary_output_candidate,
        should_emit_dxgi_gdi_fallback_warning, should_mount_vdd_on_secure_desktop,
        should_recover_stalled_dxgi_first_frame, BakedCursorDetector, DisplayOffStallInput,
        DisplayOffStallReason, POST_UNLOCK_DXGI_MAX_RECOVERIES,
    };
    use my_remote_proto::DirtyRect;
    use windows::Win32::Foundation::{POINT, RECT};
    use windows::Win32::Graphics::Dxgi::{
        DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_DEVICE_REMOVED, DXGI_OUTDUPL_MOVE_RECT,
    };

    fn encode_f16(v: f32) -> u16 {
        if v <= 0.0 {
            return 0;
        }
        let bits = v.to_bits();
        let exp = ((bits >> 23) & 0xFF) as i32 - 127 + 15;
        let mant = (bits >> 13) & 0x03FF;
        if exp <= 0 {
            0
        } else if exp >= 31 {
            0x7C00
        } else {
            ((exp as u16) << 10) | (mant as u16)
        }
    }

    #[test]
    fn mapped_surface_all_zero_guard_detects_uninitialized_frames() {
        let mut buf = vec![0u8; 64 * 16 * 4];
        unsafe {
            assert!(mapped_surface_is_all_zero(buf.as_ptr(), 64, 16, 64 * 4, 4));
        }
        buf[3] = 255;
        unsafe {
            assert!(!mapped_surface_is_all_zero(buf.as_ptr(), 64, 16, 64 * 4, 4));
        }

        let mut fp16_buf = vec![0u8; 32 * 8 * 8];
        unsafe {
            assert!(mapped_surface_is_all_zero(
                fp16_buf.as_ptr(),
                32,
                8,
                32 * 8,
                8
            ));
        }
        fp16_buf[6] = 0x00;
        fp16_buf[7] = 0x3C;
        unsafe {
            assert!(!mapped_surface_is_all_zero(
                fp16_buf.as_ptr(),
                32,
                8,
                32 * 8,
                8
            ));
        }
    }

    #[test]
    fn fp16_scrgb_sdr_white_level_normalization_prevents_overexposure() {
        let f16_lut = f16_to_f32_nonneg_lut();
        let srgb_lut = linear_to_srgb_u8_lut();

        let mid_lin = ((128.0f32 / 255.0 + 0.055) / 1.055).powf(2.4);
        let scrgb_mid = encode_f16(mid_lin * 3.0);
        let mut px = [0u8; 8];
        px[0..2].copy_from_slice(&scrgb_mid.to_le_bytes());
        px[2..4].copy_from_slice(&scrgb_mid.to_le_bytes());
        px[4..6].copy_from_slice(&scrgb_mid.to_le_bytes());
        px[6..8].copy_from_slice(&0x3C00u16.to_le_bytes());

        let out_mid = fp16_scrgb_pixel_to_bgra(&px, 1.0 / 3.0, f16_lut, srgb_lut);
        assert!(
            (127..=129).contains(&out_mid[0])
                && out_mid[0] == out_mid[1]
                && out_mid[1] == out_mid[2]
                && out_mid[3] == 255,
            "240 nits HDR 中灰应精确还原至 128，实测 {out_mid:?}"
        );

        let scrgb_white = encode_f16(3.0);
        px[0..2].copy_from_slice(&scrgb_white.to_le_bytes());
        px[2..4].copy_from_slice(&scrgb_white.to_le_bytes());
        px[4..6].copy_from_slice(&scrgb_white.to_le_bytes());
        let out_white = fp16_scrgb_pixel_to_bgra(&px, 1.0 / 3.0, f16_lut, srgb_lut);
        assert_eq!(out_white, [255, 255, 255, 255]);

        let hr = encode_f16(6.0);
        let hg = encode_f16(3.0);
        let hb = encode_f16(0.75);
        px[0..2].copy_from_slice(&hr.to_le_bytes());
        px[2..4].copy_from_slice(&hg.to_le_bytes());
        px[4..6].copy_from_slice(&hb.to_le_bytes());
        let out_hdr = fp16_scrgb_pixel_to_bgra(&px, 1.0 / 3.0, f16_lut, srgb_lut);
        assert_eq!(out_hdr[2], 255, "峰值红通道应保持 255");
        assert!(
            (184..=192).contains(&out_hdr[1]),
            "绿通道应按色相保持缩放到线性 0.5 (sRGB ~188)，实测 {}",
            out_hdr[1]
        );
        assert!(
            out_hdr[0] < out_hdr[1],
            "蓝通道应保持低于绿通道，实测 {out_hdr:?}"
        );
    }

    #[test]
    fn baked_cursor_detector_distinguishes_hw_cursor_from_baked_vdd_cursor() {
        let mut vdd = BakedCursorDetector::new(true);
        assert!(!vdd.on_frame(100, 0, false, Some((500, 400))));
        assert!(vdd.on_frame(200, 0, false, Some((520, 410))));
        assert!(vdd.is_baked());
        assert!(!vdd.on_frame(0, 300, true, Some((530, 420))));
        assert!(!vdd.is_baked());

        let mut phys = BakedCursorDetector::new(false);
        assert!(!phys.on_frame(0, 100, true, Some((100, 100))));
        assert!(!phys.on_frame(150, 0, false, Some((120, 110))));
        assert!(!phys.on_frame(200, 210, true, Some((140, 120))));
        assert!(!phys.is_baked());

        let mut phys_sw = BakedCursorDetector::new(false);
        assert!(!phys_sw.on_frame(100, 0, false, Some((300, 300))));
        assert!(!phys_sw.on_frame(200, 0, false, Some((310, 305))));
        assert!(phys_sw.on_frame(300, 0, false, Some((320, 315))));
        assert!(phys_sw.is_baked());
    }

    #[test]
    fn gdi_fallback_queries_valid_primary_dimensions() {
        let (w, h) = GdiFallbackCapturer::query_screen_dims();
        println!("[Win GDI Fallback Verified] primary_dims={}x{}", w, h);
        assert!(w >= 640 && h >= 480);
    }

    #[test]
    fn recoverable_dxgi_error_matches_wrapped_access_lost_0x887a0026() {
        let raw_access_lost = anyhow::Error::from(windows::core::Error::from(DXGI_ERROR_ACCESS_LOST));
        assert!(is_recoverable_anyhow_dxgi_error(&raw_access_lost));

        let wrapped = raw_access_lost.context("GetFrameDirtyRects 失败");
        assert!(is_recoverable_anyhow_dxgi_error(&wrapped));

        let wrapped_device_removed =
            anyhow::Error::from(windows::core::Error::from(DXGI_ERROR_DEVICE_REMOVED))
                .context("Map staging texture 失败");
        assert!(is_recoverable_anyhow_dxgi_error(&wrapped_device_removed));

        let non_dxgi = anyhow::anyhow!("unrelated non-dxgi failure");
        assert!(!is_recoverable_anyhow_dxgi_error(&non_dxgi));
    }

    #[test]
    fn display_off_stall_detector_triggers_on_powered_off_display_and_avoids_false_positives() {
        let healthy_static = DisplayOffStallInput {
            is_primary: true,
            auto_virtual_display: true,
            has_vdd_guard: false,
            already_on_parsec_vdd: false,
            driver_reload_in_progress: false,
            has_valid_cache: true,
            dxgi_active: true,
            desktop_accessible: true,
            confirmed_default_desktop: true,
            dxgi_awaiting_first_frame_ms: None,
            dxgi_failed_on_default_ms: None,
            blank_only_ms: None,
            consecutive_blank_frames: 0,
            console_display_off_effective_ms: None,
            since_last_real_frame_ms: Some(300_000),
        };
        assert_eq!(detect_display_off_stall(healthy_static), None);

        let mut first_frame_stall = healthy_static;
        first_frame_stall.has_valid_cache = false;
        first_frame_stall.dxgi_awaiting_first_frame_ms = Some(1200);
        assert_eq!(detect_display_off_stall(first_frame_stall), None);
        first_frame_stall.dxgi_awaiting_first_frame_ms = Some(2500);
        assert_eq!(
            detect_display_off_stall(first_frame_stall),
            Some(DisplayOffStallReason::DxgiFirstFrameStall)
        );

        let mut blank_stall = healthy_static;
        blank_stall.blank_only_ms = Some(1600);
        blank_stall.consecutive_blank_frames = 3;
        assert_eq!(
            detect_display_off_stall(blank_stall),
            Some(DisplayOffStallReason::ContinuousBlankFrames)
        );

        let mut power_off = healthy_static;
        power_off.console_display_off_effective_ms = Some(1500);
        power_off.since_last_real_frame_ms = Some(1800);
        assert_eq!(
            detect_display_off_stall(power_off),
            Some(DisplayOffStallReason::ConsoleDisplayOff)
        );
        power_off.since_last_real_frame_ms = Some(100);
        assert_eq!(detect_display_off_stall(power_off), None);

        let mut dxgi_fail = healthy_static;
        dxgi_fail.dxgi_active = false;
        dxgi_fail.dxgi_failed_on_default_ms = Some(1500);
        assert_eq!(
            detect_display_off_stall(dxgi_fail),
            Some(DisplayOffStallReason::DxgiInitFailedOnDefaultDesktop)
        );

        let locked_non_system = DisplayOffStallInput {
            is_primary: true,
            auto_virtual_display: true,
            has_vdd_guard: false,
            already_on_parsec_vdd: false,
            driver_reload_in_progress: false,
            has_valid_cache: false,
            dxgi_active: false,
            desktop_accessible: false,
            confirmed_default_desktop: false,
            dxgi_awaiting_first_frame_ms: None,
            dxgi_failed_on_default_ms: None,
            blank_only_ms: Some(5000),
            consecutive_blank_frames: 50,
            console_display_off_effective_ms: None,
            since_last_real_frame_ms: None,
        };
        assert_eq!(detect_display_off_stall(locked_non_system), None);

        let mut locked_system_monitor_off = locked_non_system;
        locked_system_monitor_off.desktop_accessible = true;
        assert_eq!(
            detect_display_off_stall(locked_system_monitor_off),
            Some(DisplayOffStallReason::GdiBlankOnlyStall)
        );

        let mut already_parsec = first_frame_stall;
        already_parsec.already_on_parsec_vdd = true;
        assert_eq!(detect_display_off_stall(already_parsec), None);

        let mut has_guard = first_frame_stall;
        has_guard.has_vdd_guard = true;
        assert_eq!(detect_display_off_stall(has_guard), None);

        let mut reloading = first_frame_stall;
        reloading.driver_reload_in_progress = true;
        assert_eq!(detect_display_off_stall(reloading), None);

        let mut disabled = first_frame_stall;
        disabled.auto_virtual_display = false;
        assert_eq!(detect_display_off_stall(disabled), None);

        let mut secondary = first_frame_stall;
        secondary.is_primary = false;
        assert_eq!(detect_display_off_stall(secondary), None);
    }

    #[test]
    fn primary_output_candidate_ranking_prefers_parsec_when_auto_vdd_active() {
        let parsec_rank = rank_primary_output_candidate(true, true, false, false);
        let physical_rank = rank_primary_output_candidate(true, false, false, false);
        let third_party_rank = rank_primary_output_candidate(true, false, true, false);
        let simulated_rank = rank_primary_output_candidate(true, false, false, true);
        let ghost_parsec_rank = rank_primary_output_candidate(true, true, false, true);
        assert!(parsec_rank > physical_rank);
        assert!(physical_rank > third_party_rank);
        assert!(third_party_rank > simulated_rank);
        assert_eq!(ghost_parsec_rank, 0);
    }

    #[test]
    fn stalled_dxgi_first_frame_watchdog_recovers_post_unlock_zombie_duplication() {
        assert!(!should_recover_stalled_dxgi_first_frame(
            true, false, false, true, 0, 5_000, 10
        ));
        assert!(!should_recover_stalled_dxgi_first_frame(
            false, true, false, true, 0, 5_000, 10
        ));
        assert!(!should_recover_stalled_dxgi_first_frame(
            true, true, false, false, 0, 500, 2
        ));
        assert!(should_recover_stalled_dxgi_first_frame(
            true, true, false, false, 0, 900, 0
        ));

        assert!(!should_recover_stalled_dxgi_first_frame(
            true, true, true, true, 0, 899, 0
        ));
        assert!(should_recover_stalled_dxgi_first_frame(
            true, true, true, true, 0, 900, 0
        ));
        assert!(should_recover_stalled_dxgi_first_frame(
            true,
            true,
            true,
            true,
            POST_UNLOCK_DXGI_MAX_RECOVERIES - 1,
            950,
            0
        ));
        assert!(!should_recover_stalled_dxgi_first_frame(
            true,
            true,
            true,
            true,
            POST_UNLOCK_DXGI_MAX_RECOVERIES,
            5_000,
            0
        ));
        assert_eq!(post_unlock_dxgi_retry_backoff_ms(1), 600);
        assert_eq!(post_unlock_dxgi_retry_backoff_ms(2), 1_200);
        assert_eq!(post_unlock_dxgi_retry_backoff_ms(3), 2_000);

        assert!(!should_recover_stalled_dxgi_first_frame(
            true, true, true, false, 0, 5_000, 0
        ));

        assert!(should_recover_stalled_dxgi_first_frame(
            true, true, true, false, 0, 120, 4
        ));
    }

    #[test]
    fn secure_desktop_vdd_check_includes_console_display_off() {
        assert!(!should_mount_vdd_on_secure_desktop(true, false));
        assert!(should_mount_vdd_on_secure_desktop(false, false));
        assert!(should_mount_vdd_on_secure_desktop(true, true));
        assert!(should_mount_vdd_on_secure_desktop(false, true));
    }

    #[test]
    fn dxgi_gdi_fallback_warning_ignores_transient_transitions_and_requires_sustained_error() {
        assert!(!should_emit_dxgi_gdi_fallback_warning(
            true,
            false,
            false,
            false,
            false,
            false,
            Some(10_000)
        ));
        assert!(!should_emit_dxgi_gdi_fallback_warning(
            true,
            false,
            false,
            false,
            true,
            true,
            Some(10_000)
        ));
        assert!(!should_emit_dxgi_gdi_fallback_warning(
            true,
            false,
            false,
            true,
            false,
            true,
            Some(10_000)
        ));
        assert!(!should_emit_dxgi_gdi_fallback_warning(
            true,
            false,
            true,
            false,
            false,
            true,
            Some(10_000)
        ));
        assert!(!should_emit_dxgi_gdi_fallback_warning(
            true,
            true,
            false,
            false,
            false,
            true,
            Some(10_000)
        ));
        assert!(!should_emit_dxgi_gdi_fallback_warning(
            true,
            false,
            false,
            false,
            false,
            true,
            Some(1_500)
        ));
        assert!(should_emit_dxgi_gdi_fallback_warning(
            true,
            false,
            false,
            false,
            false,
            true,
            Some(4_000)
        ));
    }

    #[test]
    fn dxgi_damage_rects_include_both_move_destination_and_source_bounds() {
        let moved = [DXGI_OUTDUPL_MOVE_RECT {
            SourcePoint: POINT { x: 438, y: 205 },
            DestinationRect: RECT {
                left: 737,
                top: 205,
                right: 1024,
                bottom: 455,
            },
        }];
        let rects = collect_dxgi_damage_rects(&[], &moved, 1024, 533);
        assert_eq!(
            rects,
            vec![
                DirtyRect {
                    x: 737,
                    y: 205,
                    width: 287,
                    height: 250,
                },
                DirtyRect {
                    x: 438,
                    y: 205,
                    width: 287,
                    height: 250,
                },
            ]
        );
    }
}
