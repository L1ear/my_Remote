//! 硬件 H.264 + 4:4:4 共享字典无损 Build-to-Lossless 混合视频编码管线。

use super::lock_unpoisoned;
use super::monitors;
use crate::now_us;
use anyhow::{anyhow, Result};
use my_remote_media::tile_codec::{coalesce_tiles_to_rects, Tile444Encoder, DEFAULT_TILE_SIZE};
use my_remote_media::video_codec::{create_video_encoder, VideoEncoderConfig};
use my_remote_media::ScreenCapturer;
use my_remote_net::quic_transport::SendStream;
use my_remote_proto::{
    write_framed_msg, ColorMode, DirtyRect, EncodedTile, FrameCodec, StreamQuality,
    VideoFramePacket,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

/// 局部小改动（<= 240 块 32×32 精细瓦片）直接秒发共享字典 4:4:4 无损，完全不唤醒 H.264
const DIRECT_LOSSLESS_TILE_THRESHOLD: usize = 240;
/// 静态页面局部持续微动（<= 96 块 32×32 瓦片）触发低动静态降帧阈值
const AMBIENT_IDLE_TILE_THRESHOLD: usize = 96;
/// 远端用户无键鼠操作超过 600ms 后启用自适应降帧
const AMBIENT_IDLE_INPUT_QUIET_US: u64 = 600_000;
/// 连续小微动帧数触发阈值
const AMBIENT_IDLE_STREAK_TRIGGER: u32 = 6;
/// 低动静态微动节流间隔（~15 FPS）
const AMBIENT_IDLE_FRAME_INTERVAL: Duration = Duration::from_millis(66);

fn throttle_ambient_motion(mode: ColorMode, recent_input: bool, tiles: usize) -> bool {
    // A small video or progress indicator can be the only moving region.
    // Keep the configured FPS cap and the earlier unchanged-frame skip.
    mode != ColorMode::Yuv420 && !recent_input && tiles <= AMBIENT_IDLE_TILE_THRESHOLD
}

/// 共享字典批量 Zstd 压缩等级
const BATCH_ZSTD_LIVE_LEVEL: i32 = 1;
const BATCH_ZSTD_REFINE_LEVEL: i32 = 3;
/// 单瓦片停稳后自动锐化回 100% 无损 4:4:4 的老化时长（ms）
const REFINE_IDLE_DELAY_MS: u64 = 120;
/// 每次 4:4:4 锐化补帧的最大 32×32 瓦片分片数
const REFINE_CHUNK_MAX_TILES: usize = 1400;
/// H.264 局部脏矩形提示上限
const H264_DIRTY_HINTS_MAX: usize = 128;
/// 允许在 H.264 动态帧期间顺带补发静止区 4:4:4 锐化的最大当帧变化瓦片数
const H264_LOCAL_MOTION_REFINE_MAX_TILES: usize = 480;

pub(super) fn color_mode_to_u8(m: ColorMode) -> u8 {
    match m {
        ColorMode::BuildToLossless444 => 0,
        ColorMode::Yuv444 => 1,
        ColorMode::Yuv420 => 2,
    }
}

pub(super) fn u8_to_color_mode(v: u8) -> ColorMode {
    match v {
        1 => ColorMode::Yuv444,
        2 => ColorMode::Yuv420,
        _ => ColorMode::BuildToLossless444,
    }
}

pub(super) type BakedCursorMap = Arc<Mutex<HashMap<u32, ((i32, i32, i32, i32), bool)>>>;

struct BakedCursorEntryGuard {
    map: BakedCursorMap,
    display_id: u32,
}

impl Drop for BakedCursorEntryGuard {
    fn drop(&mut self) {
        lock_unpoisoned(&self.map).remove(&self.display_id);
    }
}

pub(super) fn is_current_cursor_baked(map: &BakedCursorMap) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

        let guard = lock_unpoisoned(map);
        if guard.is_empty() || !guard.values().any(|&(_, baked)| baked) {
            return false;
        }
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_ok() {
            guard.values().any(|&((l, t, r, b), baked)| {
                baked && pt.x >= l && pt.x < r && pt.y >= t && pt.y < b
            })
        } else {
            guard.len() == 1 && guard.values().next().is_some_and(|&(_, baked)| baked)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = map;
        false
    }
}

#[derive(Clone)]
pub(super) struct VideoSettings {
    pub mode: Arc<AtomicU8>,
    pub last_input_us: Arc<AtomicU64>,
    pub left_button_down: Arc<AtomicBool>,
    pub quality_by_display: Arc<[watch::Sender<StreamQuality>]>,
    pub baked_cursors: BakedCursorMap,
    pub cancel: CancellationToken,
    pub video_workers: TaskTracker,
}

pub(super) enum VideoOutput {
    Primary {
        force_idr: Arc<AtomicBool>,
        desktop_size: Arc<AtomicU64>,
        display_epoch: Arc<AtomicU64>,
        primary_is_hdr: Arc<AtomicBool>,
        auto_vdd_active: Arc<AtomicBool>,
        capture_warning: Arc<watch::Sender<Option<String>>>,
        default_desktop_frame_ready: Arc<AtomicBool>,
        /// 当会话以 `SessionMode::ExtendedDisplay` 运行时，持续同步扩展虚拟副屏的桌面坐标区域供触控精准映射
        primary_input_area: Option<monitors::InputArea>,
    },
    Secondary {
        display_id: u32,
        area: monitors::InputArea,
    },
}

#[cfg(windows)]
struct HighResTimerGuard {
    active: bool,
}

#[cfg(windows)]
impl HighResTimerGuard {
    fn acquire() -> Self {
        let ok = unsafe { windows::Win32::Media::timeBeginPeriod(1) == 0 };
        Self { active: ok }
    }
}

#[cfg(windows)]
impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        if self.active {
            unsafe {
                let _ = windows::Win32::Media::timeEndPeriod(1);
            }
        }
    }
}

pub(super) fn video_encoder_config(
    width: u32,
    height: u32,
    quality: Option<StreamQuality>,
) -> VideoEncoderConfig {
    let mut config = VideoEncoderConfig::for_display(width, height);
    if let Some(quality) = quality {
        config.bitrate_bps = u32::from(quality.bitrate_mbps) * 1_000_000;
        config.max_fps = u32::from(quality.max_fps);
        config.use_target_bitrate = true;
    }
    config
}

fn mark_rects_in_refine_map(
    refine_at_ms: &mut [u64],
    width: u32,
    height: u32,
    cols: u32,
    rects: &[DirtyRect],
    stamp_ms: u64,
) {
    if rects.is_empty() {
        refine_at_ms.fill(stamp_ms);
        return;
    }
    for rect in rects {
        let right = rect.x.saturating_add(rect.width).min(width);
        let bottom = rect.y.saturating_add(rect.height).min(height);
        if right <= rect.x || bottom <= rect.y {
            continue;
        }
        for row in rect.y / DEFAULT_TILE_SIZE..bottom.div_ceil(DEFAULT_TILE_SIZE) {
            let base = (row * cols) as usize;
            let c0 = (rect.x / DEFAULT_TILE_SIZE) as usize;
            let c1 = right.div_ceil(DEFAULT_TILE_SIZE) as usize;
            refine_at_ms[base + c0..base + c1].fill(stamp_ms);
        }
    }
}

fn clear_rects_in_refine_map(
    refine_at_ms: &mut [u64],
    width: u32,
    height: u32,
    cols: u32,
    rects: &[DirtyRect],
) {
    for rect in rects {
        let right = rect.x.saturating_add(rect.width).min(width);
        let bottom = rect.y.saturating_add(rect.height).min(height);
        if right <= rect.x || bottom <= rect.y {
            continue;
        }
        for row in rect.y / DEFAULT_TILE_SIZE..bottom.div_ceil(DEFAULT_TILE_SIZE) {
            let base = (row * cols) as usize;
            let c0 = (rect.x / DEFAULT_TILE_SIZE) as usize;
            let c1 = right.div_ceil(DEFAULT_TILE_SIZE) as usize;
            refine_at_ms[base + c0..base + c1].fill(0);
        }
    }
}

fn mark_rects_in_unsynced_grid(
    unsynced_grid: &mut [bool],
    unsynced_count: &mut usize,
    width: u32,
    height: u32,
    cols: u32,
    rects: &[DirtyRect],
) {
    if unsynced_grid.is_empty() || cols == 0 {
        return;
    }
    if rects.is_empty() {
        unsynced_grid.fill(true);
        *unsynced_count = unsynced_grid.len();
        return;
    }
    let rows = (unsynced_grid.len() / cols as usize) as u32;
    for rect in rects {
        let right = rect.x.saturating_add(rect.width).min(width);
        let bottom = rect.y.saturating_add(rect.height).min(height);
        if right <= rect.x || bottom <= rect.y {
            continue;
        }
        let r0 = rect.y / DEFAULT_TILE_SIZE;
        let r1 = bottom.div_ceil(DEFAULT_TILE_SIZE).min(rows);
        let c0 = (rect.x / DEFAULT_TILE_SIZE) as usize;
        let c1 = (right.div_ceil(DEFAULT_TILE_SIZE) as usize).min(cols as usize);
        for row in r0..r1 {
            let base = (row * cols) as usize;
            for cell in &mut unsynced_grid[base + c0..base + c1] {
                if !*cell {
                    *cell = true;
                    *unsynced_count += 1;
                }
            }
        }
    }
}

/// 追踪因低动静态降帧节流或硬件编码器暂未产出而尚未与 `tile_encoder.prev_bgra` 同步的累积脏区：
/// 1. 保留所有被跳帧的增量脏区，避免后续帧仅扫描本帧 DXGI `dirty_rects` 时永久漏掉跨帧变化区域（消除半截切边残影）；
/// 2. 当动画在节流窗口内停止进入静止态后，超时立即冲刷最终尾帧，确保画面 100% 收敛不卡在半动画状态。
#[derive(Default)]
struct DeferredDamage {
    has_deferred_frame: bool,
    last_timestamp_us: u64,
    full_scan: bool,
    rects: Vec<DirtyRect>,
    immediate_flush: bool,
}

impl DeferredDamage {
    fn reset(&mut self) {
        self.has_deferred_frame = false;
        self.last_timestamp_us = 0;
        self.full_scan = false;
        self.rects.clear();
        self.immediate_flush = false;
    }

    fn record_deferred(
        &mut self,
        timestamp_us: u64,
        changed_tiles: Vec<DirtyRect>,
        full_scan: bool,
        immediate_flush: bool,
    ) {
        self.has_deferred_frame = true;
        self.last_timestamp_us = timestamp_us;
        self.full_scan = full_scan;
        self.rects = if full_scan { Vec::new() } else { changed_tiles };
        self.immediate_flush = self.immediate_flush || immediate_flush;
    }

    fn should_flush(&self, last_ambient_send_at: Instant, input_recent: bool) -> bool {
        self.has_deferred_frame
            && (self.immediate_flush
                || input_recent
                || last_ambient_send_at.elapsed() >= AMBIENT_IDLE_FRAME_INTERVAL)
    }

    fn poll_timeout_ms(&self, last_ambient_send_at: Instant) -> u32 {
        if !self.has_deferred_frame {
            return 16;
        }
        if self.immediate_flush {
            return 1;
        }
        let rem_ms = AMBIENT_IDLE_FRAME_INTERVAL
            .saturating_sub(last_ambient_send_at.elapsed())
            .as_millis() as u32;
        rem_ms.clamp(1, 16)
    }

    fn find_changed_tiles(
        &self,
        tile_encoder: &Tile444Encoder,
        width: u32,
        height: u32,
        bgra: &[u8],
        new_dirty_rects: &[DirtyRect],
        is_deferred_flush: bool,
    ) -> Vec<DirtyRect> {
        if is_deferred_flush {
            if self.full_scan || !self.has_deferred_frame {
                tile_encoder.find_changed_tiles(width, height, bgra, &[])
            } else {
                tile_encoder.find_changed_tiles(width, height, bgra, &self.rects)
            }
        } else if self.full_scan || new_dirty_rects.is_empty() {
            tile_encoder.find_changed_tiles(width, height, bgra, &[])
        } else if self.rects.is_empty() {
            tile_encoder.find_changed_tiles(width, height, bgra, new_dirty_rects)
        } else {
            let mut combined = Vec::with_capacity(self.rects.len() + new_dirty_rects.len());
            combined.extend_from_slice(&self.rects);
            combined.extend_from_slice(new_dirty_rects);
            tile_encoder.find_changed_tiles(width, height, bgra, &combined)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn take_next_mature_refine_chunk(
    refine_at_ms: &mut [u64],
    width: u32,
    height: u32,
    cols: u32,
    rows: u32,
    now_ms: u64,
    min_age_ms: u64,
    max_tiles: usize,
) -> (Vec<DirtyRect>, bool, bool) {
    let mut chunk = Vec::new();
    let mut any_remaining = false;
    let mut more_mature = false;
    for row in 0..rows {
        let y = row * DEFAULT_TILE_SIZE;
        let th = (height - y).min(DEFAULT_TILE_SIZE);
        for col in 0..cols {
            let idx = (row * cols + col) as usize;
            let stamp = refine_at_ms[idx];
            if stamp == 0 {
                continue;
            }
            let mature = stamp == 1 || now_ms.saturating_sub(stamp) >= min_age_ms;
            if mature {
                if chunk.len() < max_tiles {
                    refine_at_ms[idx] = 0;
                    let x = col * DEFAULT_TILE_SIZE;
                    let tw = (width - x).min(DEFAULT_TILE_SIZE);
                    chunk.push(DirtyRect {
                        x,
                        y,
                        width: tw,
                        height: th,
                    });
                } else {
                    any_remaining = true;
                    more_mature = true;
                }
            } else {
                any_remaining = true;
            }
        }
    }
    (chunk, any_remaining, more_mature)
}

pub(super) async fn video(
    stream: &mut SendStream,
    mut capture: Box<dyn ScreenCapturer>,
    settings: VideoSettings,
    output: VideoOutput,
) -> Result<()> {
    let VideoSettings {
        mode: mode_atomic,
        last_input_us,
        left_button_down,
        quality_by_display,
        baked_cursors,
        cancel,
        video_workers,
    } = settings;
    let display_id_key = match &output {
        VideoOutput::Primary { .. } => 1u32,
        VideoOutput::Secondary { display_id, .. } => *display_id,
    };
    let display_index = match &output {
        VideoOutput::Primary { .. } => 0,
        VideoOutput::Secondary { display_id, .. } => (*display_id - 1) as usize,
    };
    let quality_tx = quality_by_display.get(display_index).cloned();
    let (tx, mut rx) = mpsc::channel::<VideoFramePacket>(4);

    let worker_cancel = cancel.clone();
    let worker = video_workers.spawn_blocking(move || -> Result<()> {
        #[cfg(windows)]
        let _high_res_timer = HighResTimerGuard::acquire();
        let _baked_guard = BakedCursorEntryGuard {
            map: baked_cursors.clone(),
            display_id: display_id_key,
        };
        let mut last_baked_state: Option<((i32, i32, i32, i32), bool)> = None;
        let (mut width, mut height) = capture.display_size();
        let mut cols = width.div_ceil(DEFAULT_TILE_SIZE).max(1);
        let mut rows = height.div_ceil(DEFAULT_TILE_SIZE).max(1);
        let mut tile_encoder = Tile444Encoder::new(DEFAULT_TILE_SIZE, BATCH_ZSTD_LIVE_LEVEL);
        let mut encoder_quality = quality_tx.as_ref().map(|tx| *tx.borrow());
        let mut last_capture_at: Option<Instant> = None;

        let encoder_config = video_encoder_config(width, height, encoder_quality);
        let mut hw_encoder = match create_video_encoder(encoder_config) {
            Ok(enc) => {
                tracing::info!(
                    "桌面串流已启用混合省流硬件引擎: {} ({}×{} -> 编码 {:?}) + 32×32 精细 4:4:4 + 8192-LRU 瓦片缓存",
                    enc.backend_name(),
                    width,
                    height,
                    enc.encode_dimensions()
                );
                Some(enc)
            }
            Err(e) => {
                tracing::warn!(
                    "硬件 H.264 编码器暂不可用，自动使用共享字典 4:4:4 + LRU 无损引擎: {e:#}"
                );
                None
            }
        };

        let session_start = Instant::now();
        let elapsed_ms = || -> u64 { session_start.elapsed().as_millis() as u64 + 2 };

        let mut pending_refine_at_ms = vec![0u64; (cols * rows) as usize];
        let mut has_pending_refine = false;
        let mut actively_draining_refine = false;
        let mut has_captured_any = false;
        let mut need_h264_idr = true;
        let mut h264_unsynced_grid = vec![false; (cols * rows) as usize];
        let mut h264_unsynced_tiles: usize = 0;
        let mut last_h264_idr_ms: u64 = 0;
        let mut last_h264_emit_ms: u64 = 0;
        let mut last_mode = u8_to_color_mode(mode_atomic.load(Ordering::Relaxed));
        let mut id = 0u64;
        let mut ambient_small_streak = 0u32;
        let mut consecutive_h264_frames = 0u32;
        let mut last_ambient_send_at = Instant::now() - AMBIENT_IDLE_FRAME_INTERVAL;
        let mut deferred = DeferredDamage::default();

        let try_emit_refine_chunk =
            |capture: &dyn ScreenCapturer,
             tile_encoder: &mut Tile444Encoder,
             pending_refine_at_ms: &mut [u64],
             has_pending_refine: &mut bool,
             actively_draining_refine: &mut bool,
             cur_mode: ColorMode,
             now_ms: u64,
             has_captured_any: bool,
             width: u32,
             height: u32,
             cols: u32,
             rows: u32,
             id: &mut u64|
             -> Result<bool> {
                *actively_draining_refine = false;
                if !has_captured_any
                    || !*has_pending_refine
                    || !(cur_mode == ColorMode::BuildToLossless444 || cur_mode == ColorMode::Yuv444)
                {
                    return Ok(true);
                }
                let bgra = capture.latest_bgra();
                if bgra.len() != (width as usize) * (height as usize) * 4 {
                    return Ok(true);
                }
                let (chunk, any_remaining, more_mature) = take_next_mature_refine_chunk(
                    pending_refine_at_ms,
                    width,
                    height,
                    cols,
                    rows,
                    now_ms,
                    REFINE_IDLE_DELAY_MS,
                    REFINE_CHUNK_MAX_TILES,
                );
                *has_pending_refine = any_remaining;
                if chunk.is_empty() {
                    return Ok(true);
                }
                *actively_draining_refine = more_mature;
                if let Some((pkt, stats)) = tile_encoder.encode_batch_cached(
                    *id,
                    now_us(),
                    width,
                    height,
                    bgra,
                    true,
                    &chunk,
                    false,
                    Some(BATCH_ZSTD_REFINE_LEVEL),
                )? {
                    tracing::debug!(
                        "4:4:4 锐化补帧: tiles={} hits={} misses={} wire={:.1}KB",
                        stats.total_tiles,
                        stats.cache_hits,
                        stats.cache_misses,
                        stats.compressed_bytes as f64 / 1024.0
                    );
                    if tx.blocking_send(pkt).is_err() {
                        return Ok(false);
                    }
                    *id += 1;
                }
                Ok(true)
            };

        let mut last_area = None;
        let mut last_capture_warning = capture.capture_health_warning();
        while !tx.is_closed() && !worker_cancel.is_cancelled() {
            let cur_mode = u8_to_color_mode(mode_atomic.load(Ordering::Relaxed));
            if cur_mode != last_mode {
                last_mode = cur_mode;
                ambient_small_streak = 0;
                if cur_mode == ColorMode::Yuv444 {
                    pending_refine_at_ms.fill(1);
                    has_pending_refine = true;
                } else {
                    need_h264_idr = true;
                }
            }
            if matches!(&output, VideoOutput::Primary { force_idr, .. }
                if force_idr.swap(false, Ordering::Relaxed))
            {
                need_h264_idr = true;
                ambient_small_streak = 0;
            }

            let target_quality = quality_tx.as_ref().map(|tx| *tx.borrow());
            let input_recent_before_poll = now_us()
                .saturating_sub(last_input_us.load(Ordering::Relaxed))
                < AMBIENT_IDLE_INPUT_QUIET_US;
            let flush_due_before_poll = has_captured_any
                && (deferred.should_flush(last_ambient_send_at, input_recent_before_poll)
                    || need_h264_idr);
            if !actively_draining_refine && !flush_due_before_poll {
                if let Some(quality) = target_quality {
                    let interval = Duration::from_secs(1) / u32::from(quality.max_fps);
                    let paced_interval = if quality.max_fps >= 60 {
                        interval.saturating_sub(Duration::from_millis(2))
                    } else {
                        interval
                    };
                    if let Some(wait) = last_capture_at
                        .and_then(|last| paced_interval.checked_sub(last.elapsed()))
                    {
                        std::thread::sleep(wait);
                    }
                }
            }
            let poll_ms = if actively_draining_refine || flush_due_before_poll {
                1
            } else if deferred.has_deferred_frame {
                deferred.poll_timeout_ms(last_ambient_send_at)
            } else {
                16
            };
            let captured = capture.capture_in_place(poll_ms)?;
            let cur_baked = capture.baked_cursor_state();
            if cur_baked != last_baked_state {
                last_baked_state = cur_baked;
                let mut guard = lock_unpoisoned(&baked_cursors);
                if let Some(st) = cur_baked {
                    guard.insert(display_id_key, st);
                } else {
                    guard.remove(&display_id_key);
                }
            }
            if captured.is_some() {
                last_capture_at = Some(Instant::now());
            }
            if let VideoOutput::Primary {
                primary_is_hdr,
                auto_vdd_active,
                capture_warning,
                default_desktop_frame_ready,
                primary_input_area,
                ..
            } = &output
            {
                primary_is_hdr.store(capture.is_hdr_active(), Ordering::Relaxed);
                auto_vdd_active.store(capture.is_auto_virtual_display_active(), Ordering::Relaxed);
                if capture.is_on_secure_desktop() {
                    default_desktop_frame_ready.store(false, Ordering::Release);
                } else if captured.is_some() {
                    default_desktop_frame_ready.store(true, Ordering::Release);
                }
                let cur_warn = capture.capture_health_warning();
                if cur_warn != last_capture_warning {
                    last_capture_warning = cur_warn.clone();
                    capture_warning.send_replace(cur_warn);
                }
                if let Some(area) = primary_input_area {
                    let current_area = capture.input_area();
                    if current_area != last_area {
                        *lock_unpoisoned(area) = current_area;
                        last_area = current_area;
                    }
                }
            }
            if let VideoOutput::Secondary { area, .. } = &output {
                let current_area = capture.input_area();
                if current_area != last_area {
                    *lock_unpoisoned(area) = current_area;
                    last_area = current_area;
                }
            }
            let tick_ms = elapsed_ms();

            let desktop_switched = capture.take_desktop_switched();
            let (cur_w, cur_h) = capture.display_size();
            let resolution_changed = cur_w > 0 && cur_h > 0 && (cur_w != width || cur_h != height);
            if desktop_switched && !resolution_changed {
                tracing::info!(
                    "视频管线检测到远端桌面会话切换（如锁屏解锁），重建硬件编码器并强制刷新关键帧..."
                );
                need_h264_idr = true;
                has_captured_any = false;
                last_h264_idr_ms = 0;
                last_h264_emit_ms = 0;
                ambient_small_streak = 0;
                pending_refine_at_ms.fill(0);
                has_pending_refine = false;
                actively_draining_refine = false;
                h264_unsynced_grid.fill(false);
                h264_unsynced_tiles = 0;
                deferred.reset();
                tile_encoder.reset();
                if let VideoOutput::Primary { display_epoch, .. } = &output {
                    display_epoch.fetch_add(1, Ordering::Relaxed);
                }
            }
            if resolution_changed {
                tracing::info!(
                    "视频管线检测到分辨率热切换: {}×{} -> {}×{}，正在无缝重建编码器...",
                    width,
                    height,
                    cur_w,
                    cur_h
                );
                width = cur_w;
                height = cur_h;
                cols = width.div_ceil(DEFAULT_TILE_SIZE).max(1);
                rows = height.div_ceil(DEFAULT_TILE_SIZE).max(1);
                pending_refine_at_ms = vec![0u64; (cols * rows) as usize];
                has_pending_refine = false;
                actively_draining_refine = false;
                has_captured_any = false;
                need_h264_idr = true;
                h264_unsynced_grid = vec![false; (cols * rows) as usize];
                h264_unsynced_tiles = 0;
                last_h264_idr_ms = 0;
                last_h264_emit_ms = 0;
                ambient_small_streak = 0;
                deferred.reset();
                tile_encoder.reset();
                if let VideoOutput::Primary {
                    desktop_size,
                    display_epoch,
                    ..
                } = &output
                {
                    desktop_size.store(
                        (u64::from(width) << 32) | u64::from(height),
                        Ordering::Relaxed,
                    );
                    display_epoch.fetch_add(1, Ordering::Relaxed);
                }
            }
            if resolution_changed || desktop_switched || target_quality != encoder_quality {
                encoder_quality = target_quality;
                need_h264_idr = true;
                last_h264_idr_ms = 0;
                last_h264_emit_ms = 0;
                drop(hw_encoder.take());
                let encoder_config = video_encoder_config(width, height, encoder_quality);
                hw_encoder = match create_video_encoder(encoder_config) {
                    Ok(enc) => {
                        tracing::info!(
                            "已重建硬件 H.264 编码器: {} ({}×{} -> 编码 {:?}, 串流设置 {:?})",
                            enc.backend_name(),
                            width,
                            height,
                            enc.encode_dimensions(),
                            encoder_quality
                        );
                        Some(enc)
                    }
                    Err(e) => {
                        tracing::warn!("重建硬件编码器失败，切回 4:4:4 无损引擎: {e:#}");
                        None
                    }
                };
            }

            let input_recent_now = now_us()
                .saturating_sub(last_input_us.load(Ordering::Relaxed))
                < AMBIENT_IDLE_INPUT_QUIET_US;
            let frame_input = match captured {
                Some((timestamp_us, dirty_rects)) => Some((timestamp_us, dirty_rects, false)),
                None if has_captured_any
                    && (deferred.should_flush(last_ambient_send_at, input_recent_now)
                        || need_h264_idr) =>
                {
                    let ts = deferred.last_timestamp_us.max(now_us());
                    Some((ts, Vec::new(), true))
                }
                None => None,
            };

            match frame_input {
                Some((timestamp_us, dirty_rects, is_deferred_flush)) => {
                    actively_draining_refine = false;
                    has_captured_any = true;
                    let bgra = capture.latest_bgra();
                    if bgra.len() != (width as usize) * (height as usize) * 4 {
                        continue;
                    }

                    let force_full =
                        id == 0 || need_h264_idr || !tile_encoder.has_reference(width, height);
                    let changed = if force_full {
                        Vec::new()
                    } else {
                        deferred.find_changed_tiles(
                            &tile_encoder,
                            width,
                            height,
                            bgra,
                            &dirty_rects,
                            is_deferred_flush,
                        )
                    };

                    if !force_full && changed.is_empty() {
                        deferred.reset();
                        consecutive_h264_frames = 0;
                        if !try_emit_refine_chunk(
                            capture.as_ref(),
                            &mut tile_encoder,
                            &mut pending_refine_at_ms,
                            &mut has_pending_refine,
                            &mut actively_draining_refine,
                            cur_mode,
                            tick_ms,
                            has_captured_any,
                            width,
                            height,
                            cols,
                            rows,
                            &mut id,
                        )? {
                            break;
                        }
                        continue;
                    }

                    if !force_full && !is_deferred_flush {
                        if throttle_ambient_motion(cur_mode, input_recent_now, changed.len()) {
                            ambient_small_streak = ambient_small_streak.saturating_add(1);
                            if ambient_small_streak >= AMBIENT_IDLE_STREAK_TRIGGER
                                && last_ambient_send_at.elapsed() < AMBIENT_IDLE_FRAME_INTERVAL
                            {
                                deferred.record_deferred(timestamp_us, changed, false, false);
                                if !try_emit_refine_chunk(
                                    capture.as_ref(),
                                    &mut tile_encoder,
                                    &mut pending_refine_at_ms,
                                    &mut has_pending_refine,
                                    &mut actively_draining_refine,
                                    cur_mode,
                                    tick_ms,
                                    has_captured_any,
                                    width,
                                    height,
                                    cols,
                                    rows,
                                    &mut id,
                                )? {
                                    break;
                                }
                                continue;
                            }
                            last_ambient_send_at = Instant::now();
                        } else {
                            ambient_small_streak = 0;
                        }
                    } else if is_deferred_flush {
                        last_ambient_send_at = Instant::now();
                        ambient_small_streak = 0;
                    } else {
                        ambient_small_streak = 0;
                    }

                    let use_hybrid = hw_encoder.is_some() && cur_mode != ColorMode::Yuv444;
                    let is_dragging = left_button_down.load(Ordering::Relaxed);
                    if use_hybrid {
                        let direct_batch_444 =
                            if !force_full && cur_mode == ColorMode::BuildToLossless444 {
                                if changed.len() <= DIRECT_LOSSLESS_TILE_THRESHOLD {
                                    true
                                } else if consecutive_h264_frames == 0 && !is_dragging {
                                    let (hits, misses) =
                                        tile_encoder.probe_cache_hits(width, height, bgra, &changed);
                                    hits * 4 >= changed.len() * 3 && misses <= 192
                                } else {
                                    false
                                }
                            } else {
                                false
                            };

                        if direct_batch_444 {
                            consecutive_h264_frames = 0;
                            mark_rects_in_unsynced_grid(
                                &mut h264_unsynced_grid,
                                &mut h264_unsynced_tiles,
                                width,
                                height,
                                cols,
                                &changed,
                            );
                            if let Some((pkt, _stats)) = tile_encoder.encode_batch_cached(
                                id,
                                timestamp_us,
                                width,
                                height,
                                bgra,
                                true,
                                &changed,
                                false,
                                Some(BATCH_ZSTD_LIVE_LEVEL),
                            )? {
                                clear_rects_in_refine_map(
                                    &mut pending_refine_at_ms,
                                    width,
                                    height,
                                    cols,
                                    &changed,
                                );
                                deferred.reset();
                                if tx.blocking_send(pkt).is_err() {
                                    break;
                                }
                                id += 1;
                            } else {
                                deferred.reset();
                            }
                            if !try_emit_refine_chunk(
                                capture.as_ref(),
                                &mut tile_encoder,
                                &mut pending_refine_at_ms,
                                &mut has_pending_refine,
                                &mut actively_draining_refine,
                                cur_mode,
                                tick_ms,
                                has_captured_any,
                                width,
                                height,
                                cols,
                                rows,
                                &mut id,
                            )? {
                                break;
                            }
                            continue;
                        }

                        let total_tiles = (cols as usize) * (rows as usize);
                        let idr_cooldown_ok = last_h264_idr_ms == 0
                            || tick_ms.saturating_sub(last_h264_idr_ms) >= 400;
                        let wake_combined_resync = consecutive_h264_frames == 0
                            && h264_unsynced_tiles > 0
                            && h264_unsynced_tiles.saturating_add(changed.len()) * 3 >= total_tiles;
                        let wake_scene_cut_idr = consecutive_h264_frames == 0
                            && last_h264_emit_ms > 0
                            && tick_ms.saturating_sub(last_h264_emit_ms) >= 500
                            && changed.len().saturating_mul(100) >= total_tiles.saturating_mul(35);
                        let resync_idr = idr_cooldown_ok
                            && (h264_unsynced_tiles * 3 >= total_tiles
                                || wake_combined_resync
                                || wake_scene_cut_idr);
                        let want_idr = need_h264_idr || resync_idr;
                        let Some(enc) = hw_encoder.as_mut() else {
                            continue;
                        };
                        let mut encode_res =
                            enc.encode_bgra(bgra, width, height, timestamp_us, want_idr);
                        if matches!(encode_res, Ok(None)) && force_full {
                            encode_res = enc.encode_bgra(
                                bgra,
                                width,
                                height,
                                timestamp_us.saturating_add(16_667),
                                true,
                            );
                        }
                        match encode_res {
                            Ok(Some(h264)) => {
                                let was_full = force_full;
                                need_h264_idr = false;
                                last_h264_emit_ms = tick_ms;
                                if h264_unsynced_tiles > 0 {
                                    h264_unsynced_grid.fill(false);
                                    h264_unsynced_tiles = 0;
                                }
                                if h264.is_keyframe {
                                    last_h264_idr_ms = tick_ms;
                                }
                                let dirty_hints = if was_full {
                                    Vec::new()
                                } else {
                                    coalesce_tiles_to_rects(
                                        &changed,
                                        H264_DIRTY_HINTS_MAX,
                                        width,
                                        height,
                                    )
                                };

                                let mut tiles = Vec::with_capacity(1 + dirty_hints.len());
                                tiles.push(EncodedTile {
                                    rect: DirtyRect {
                                        x: 0,
                                        y: 0,
                                        width: h264.width,
                                        height: h264.height,
                                    },
                                    data: h264.annex_b,
                                });
                                for &r in &dirty_hints {
                                    tiles.push(EncodedTile {
                                        rect: r,
                                        data: Vec::new(),
                                    });
                                }

                                tile_encoder.update_reference_rects(
                                    width,
                                    height,
                                    bgra,
                                    &changed,
                                    was_full,
                                );
                                deferred.reset();

                                let pkt = VideoFramePacket {
                                    frame_id: id,
                                    timestamp_us,
                                    screen_width: width,
                                    screen_height: height,
                                    codec: FrameCodec::H264AnnexB,
                                    is_refinement: h264.is_keyframe,
                                    tiles,
                                };
                                if cur_mode == ColorMode::BuildToLossless444 {
                                    if was_full || dirty_hints.is_empty() {
                                        pending_refine_at_ms.fill(tick_ms);
                                    } else {
                                        mark_rects_in_refine_map(
                                            &mut pending_refine_at_ms,
                                            width,
                                            height,
                                            cols,
                                            &dirty_hints,
                                            tick_ms,
                                        );
                                    }
                                    has_pending_refine = true;
                                }
                                if tx.blocking_send(pkt).is_err() {
                                    break;
                                }
                                id += 1;
                                consecutive_h264_frames = consecutive_h264_frames.saturating_add(1);

                                if !was_full
                                    && !dirty_hints.is_empty()
                                    && !is_dragging
                                    && changed.len() <= H264_LOCAL_MOTION_REFINE_MAX_TILES
                                    && !try_emit_refine_chunk(
                                        capture.as_ref(),
                                        &mut tile_encoder,
                                        &mut pending_refine_at_ms,
                                        &mut has_pending_refine,
                                        &mut actively_draining_refine,
                                        cur_mode,
                                        tick_ms,
                                        has_captured_any,
                                        width,
                                        height,
                                        cols,
                                        rows,
                                        &mut id,
                                    )?
                                {
                                    break;
                                }
                            }
                            Ok(None) => {
                                if force_full {
                                    if let Some((pkt, _stats)) = tile_encoder
                                        .encode_batch_with_damage(
                                            id,
                                            timestamp_us,
                                            width,
                                            height,
                                            bgra,
                                            true,
                                            false,
                                            &[],
                                            Some(BATCH_ZSTD_LIVE_LEVEL),
                                        )?
                                    {
                                        pending_refine_at_ms.fill(0);
                                        has_pending_refine = false;
                                        need_h264_idr = false;
                                        deferred.reset();
                                        if tx.blocking_send(pkt).is_err() {
                                            break;
                                        }
                                        id += 1;
                                    }
                                } else if is_deferred_flush {
                                    if let Some((pkt, _stats)) = tile_encoder.encode_batch_cached(
                                        id,
                                        timestamp_us,
                                        width,
                                        height,
                                        bgra,
                                        true,
                                        &changed,
                                        false,
                                        Some(BATCH_ZSTD_LIVE_LEVEL),
                                    )? {
                                        clear_rects_in_refine_map(
                                            &mut pending_refine_at_ms,
                                            width,
                                            height,
                                            cols,
                                            &changed,
                                        );
                                        mark_rects_in_unsynced_grid(
                                            &mut h264_unsynced_grid,
                                            &mut h264_unsynced_tiles,
                                            width,
                                            height,
                                            cols,
                                            &changed,
                                        );
                                        deferred.reset();
                                        if tx.blocking_send(pkt).is_err() {
                                            break;
                                        }
                                        id += 1;
                                    } else {
                                        deferred.reset();
                                    }
                                } else {
                                    deferred.record_deferred(timestamp_us, changed, false, true);
                                }
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "硬件 H.264 编码异常，本会话无缝降级至共享字典 4:4:4 + LRU 无损引擎: {e:#}"
                                );
                                hw_encoder = None;
                                tile_encoder.reset();
                                need_h264_idr = true;
                                deferred.record_deferred(timestamp_us, Vec::new(), true, true);
                            }
                        }
                    } else {
                        let encoded = if force_full {
                            tile_encoder.encode_batch_with_damage(
                                id,
                                timestamp_us,
                                width,
                                height,
                                bgra,
                                true,
                                false,
                                &[],
                                Some(BATCH_ZSTD_LIVE_LEVEL),
                            )?
                        } else {
                            tile_encoder.encode_batch_cached(
                                id,
                                timestamp_us,
                                width,
                                height,
                                bgra,
                                false,
                                &changed,
                                false,
                                Some(BATCH_ZSTD_LIVE_LEVEL),
                            )?
                        };
                        deferred.reset();
                        if let Some((pkt, _stats)) = encoded {
                            if force_full {
                                pending_refine_at_ms.fill(0);
                                has_pending_refine = false;
                            } else {
                                clear_rects_in_refine_map(
                                    &mut pending_refine_at_ms,
                                    width,
                                    height,
                                    cols,
                                    &changed,
                                );
                            }
                            need_h264_idr = false;
                            mark_rects_in_unsynced_grid(
                                &mut h264_unsynced_grid,
                                &mut h264_unsynced_tiles,
                                width,
                                height,
                                cols,
                                if force_full { &[] } else { &changed },
                            );
                            if tx.blocking_send(pkt).is_err() {
                                break;
                            }
                            id += 1;
                        }
                    }
                }
                None => {
                    consecutive_h264_frames = 0;
                    if !try_emit_refine_chunk(
                        capture.as_ref(),
                        &mut tile_encoder,
                        &mut pending_refine_at_ms,
                        &mut has_pending_refine,
                        &mut actively_draining_refine,
                        cur_mode,
                        tick_ms,
                        has_captured_any,
                        width,
                        height,
                        cols,
                        rows,
                        &mut id,
                    )? {
                        break;
                    }
                }
            }
        }
        Ok(())
    });

    while let Some(packet) = rx.recv().await {
        write_framed_msg(stream, &packet).await?;
    }
    worker.await??;
    Err(anyhow!("采集器已停止"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use my_remote_proto::read_framed_msg;
    use tokio::time::timeout;

    #[test]
    fn video_mode_keeps_small_animations_at_stream_rate() {
        for tiles in [1, 48, AMBIENT_IDLE_TILE_THRESHOLD] {
            assert!(!throttle_ambient_motion(ColorMode::Yuv420, false, tiles));
            for mode in [ColorMode::Yuv444, ColorMode::BuildToLossless444] {
                assert!(throttle_ambient_motion(mode, false, tiles));
                assert!(!throttle_ambient_motion(mode, true, tiles));
            }
        }
        assert!(!throttle_ambient_motion(ColorMode::Yuv444, false, 97));
    }

    #[test]
    fn unsynced_grid_deduplicates_repeated_typing_and_detects_large_tab_switch() {
        let (w, h) = (1920u32, 1080u32);
        let cols = w.div_ceil(DEFAULT_TILE_SIZE);
        let rows = h.div_ceil(DEFAULT_TILE_SIZE);
        let total = (cols * rows) as usize;
        let mut grid = vec![false; total];
        let mut count = 0usize;

        let typing_line: Vec<DirtyRect> = (0..8u32)
            .map(|c| DirtyRect {
                x: c * 32,
                y: 64,
                width: 32,
                height: 32,
            })
            .collect();
        for _ in 0..300 {
            mark_rects_in_unsynced_grid(&mut grid, &mut count, w, h, cols, &typing_line);
        }
        assert_eq!(count, 8);
        assert!(count * 3 < total);

        mark_rects_in_unsynced_grid(
            &mut grid,
            &mut count,
            w,
            h,
            cols,
            &[DirtyRect {
                x: 0,
                y: 0,
                width: w,
                height: h / 2,
            }],
        );
        assert!(count * 3 >= total);
    }

    #[test]
    fn refine_chunk_only_requests_1ms_burst_when_mature_tiles_remain() {
        let (w, h) = (320u32, 160u32);
        let (cols, rows) = (10u32, 5u32);
        let mut stamps = vec![0u64; 50];
        for s in &mut stamps[0..6] {
            *s = 100;
        }
        stamps[48] = 220;
        stamps[49] = 220;

        let (c1, rem1, mature1) =
            take_next_mature_refine_chunk(&mut stamps, w, h, cols, rows, 250, 120, 4);
        assert_eq!(c1.len(), 4);
        assert!(rem1);
        assert!(mature1);

        let (c2, rem2, mature2) =
            take_next_mature_refine_chunk(&mut stamps, w, h, cols, rows, 250, 120, 4);
        assert_eq!(c2.len(), 2);
        assert!(rem2);
        assert!(!mature2);
    }

    #[tokio::test]
    async fn deterministic_teardown_barrier_drops_video_capturer_before_display_teardown(
    ) -> Result<()> {
        use my_remote_net::quic_transport::{QuicHostServer, QuicViewerClient};

        struct DropOrderCapturer {
            inner: my_remote_media::SyntheticCodeCapturer,
            events: Arc<Mutex<Vec<&'static str>>>,
            first_frame_sent: Arc<AtomicBool>,
        }

        impl ScreenCapturer for DropOrderCapturer {
            fn display_size(&self) -> (u32, u32) {
                self.inner.display_size()
            }

            fn capture_next_frame(
                &mut self,
                timeout_ms: u32,
            ) -> Result<Option<my_remote_media::CapturedFrame>> {
                self.inner.capture_next_frame(timeout_ms)
            }

            fn capture_in_place(
                &mut self,
                timeout_ms: u32,
            ) -> Result<Option<(u64, Vec<DirtyRect>)>> {
                let res = self.inner.capture_in_place(timeout_ms);
                self.first_frame_sent.store(true, Ordering::Release);
                res
            }

            fn latest_bgra(&self) -> &[u8] {
                self.inner.latest_bgra()
            }
        }

        impl Drop for DropOrderCapturer {
            fn drop(&mut self) {
                lock_unpoisoned(&self.events).push("capturer_dropped");
            }
        }

        let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let first_frame_sent = Arc::new(AtomicBool::new(false));
        let capturer = Box::new(DropOrderCapturer {
            inner: my_remote_media::SyntheticCodeCapturer::new(320, 180),
            events: events.clone(),
            first_frame_sent: first_frame_sent.clone(),
        });

        let server = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr();
        let client = QuicViewerClient::new_pinned(server.certificate_fingerprint())?;

        let client_task = tokio::spawn(async move {
            let conn = client.connect(addr).await?;
            let mut uni = conn.accept_uni().await?;
            let _pkt: VideoFramePacket = read_framed_msg(&mut uni).await?;
            tokio::time::sleep(Duration::from_millis(80)).await;
            conn.close(0u32.into(), b"done");
            Ok::<_, anyhow::Error>(())
        });

        let conn = server.accept().await.context("listener closed")?.await?;
        let mut stream = conn.open_uni().await?;

        let cancel = CancellationToken::new();
        let video_workers = TaskTracker::new();
        let (warn_tx, _warn_rx) = watch::channel(None);
        let settings = VideoSettings {
            mode: Arc::new(AtomicU8::new(color_mode_to_u8(ColorMode::Yuv444))),
            last_input_us: Arc::new(AtomicU64::new(now_us())),
            left_button_down: Arc::new(AtomicBool::new(false)),
            quality_by_display: Arc::from([]),
            baked_cursors: Arc::new(Mutex::new(HashMap::new())),
            cancel: cancel.clone(),
            video_workers: video_workers.clone(),
        };

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let ready_flag = first_frame_sent.clone();
        tokio::spawn(async move {
            while !ready_flag.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let _ = shutdown_tx.send(true);
        });

        let _ = tokio::select! {
            res = video(
                &mut stream,
                capturer,
                settings,
                VideoOutput::Primary {
                    force_idr: Arc::new(AtomicBool::new(false)),
                    desktop_size: Arc::new(AtomicU64::new((320u64 << 32) | 180u64)),
                    display_epoch: Arc::new(AtomicU64::new(0)),
                    primary_is_hdr: Arc::new(AtomicBool::new(false)),
                    auto_vdd_active: Arc::new(AtomicBool::new(false)),
                    capture_warning: Arc::new(warn_tx),
                    default_desktop_frame_ready: Arc::new(AtomicBool::new(true)),
                    primary_input_area: None,
                },
            ) => res,
            _ = shutdown_rx.changed() => Ok(()),
        };

        cancel.cancel();
        video_workers.close();
        timeout(Duration::from_millis(1500), video_workers.wait())
            .await
            .context("video_workers 未在超时内退出")?;
        lock_unpoisoned(&events).push("display_teardown");

        let _ = timeout(Duration::from_secs(3), client_task).await;
        assert_eq!(
            *lock_unpoisoned(&events),
            vec!["capturer_dropped", "display_teardown"],
            "视频采集器必须先于显示/虚拟屏收尾彻底释放"
        );
        Ok(())
    }

    #[test]
    fn deferred_damage_preserves_skipped_dirty_rects_across_incremental_frames() {
        let (w, h) = (256u32, 64u32);
        let fill_rect = |buf: &mut [u8], rect: DirtyRect, bgr: [u8; 3]| {
            let stride = (w as usize) * 4;
            for y in rect.y..rect.y + rect.height {
                for x in rect.x..rect.x + rect.width {
                    let off = (y as usize) * stride + (x as usize) * 4;
                    buf[off] = bgr[0];
                    buf[off + 1] = bgr[1];
                    buf[off + 2] = bgr[2];
                    buf[off + 3] = 255;
                }
            }
        };

        let mut enc = Tile444Encoder::new(DEFAULT_TILE_SIZE, 1);
        let mut bgra = vec![230u8; (w as usize) * (h as usize) * 4];
        for px in bgra.chunks_exact_mut(4) {
            px[3] = 255;
        }
        // Frame 0: 通知卡片停在 x=32..160
        let pos0 = DirtyRect {
            x: 32,
            y: 0,
            width: 128,
            height: 64,
        };
        fill_rect(&mut bgra, pos0, [240, 200, 120]);
        enc.update_reference_rects(w, h, &bgra, &[], true);

        let mut deferred = DeferredDamage::default();

        // Frame 1（被节流跳过）：通知右移至 x=64..192，擦除 x=32..64
        fill_rect(
            &mut bgra,
            DirtyRect {
                x: 32,
                y: 0,
                width: 32,
                height: 64,
            },
            [230, 230, 230],
        );
        fill_rect(
            &mut bgra,
            DirtyRect {
                x: 160,
                y: 0,
                width: 32,
                height: 64,
            },
            [240, 200, 120],
        );
        let dirty1 = [DirtyRect {
            x: 32,
            y: 0,
            width: 160,
            height: 64,
        }];
        let changed1 = deferred.find_changed_tiles(&enc, w, h, &bgra, &dirty1, false);
        deferred.record_deferred(16_000, changed1, false, false);

        // Frame 2（放行发送）：通知继续右移至 x=128..256，本帧 DXGI 仅报 x=64..256（不含 x=32..64！）
        fill_rect(
            &mut bgra,
            DirtyRect {
                x: 64,
                y: 0,
                width: 64,
                height: 64,
            },
            [230, 230, 230],
        );
        fill_rect(
            &mut bgra,
            DirtyRect {
                x: 192,
                y: 0,
                width: 64,
                height: 64,
            },
            [240, 200, 120],
        );
        let dirty2 = [DirtyRect {
            x: 64,
            y: 0,
            width: 192,
            height: 64,
        }];
        let changed2 = deferred.find_changed_tiles(&enc, w, h, &bgra, &dirty2, false);
        assert!(
            changed2.iter().any(|r| r.x == 32 && r.y == 0),
            "跳过帧中被擦除的左侧区域 x=32..64 必须并入下一帧变更列表，实测: {changed2:?}"
        );
        assert!(
            changed2.iter().any(|r| r.x == 32 && r.y == 32),
            "跳过帧中被擦除的左下区域 x=32,y=32 必须并入下一帧变更列表，实测: {changed2:?}"
        );
    }

    #[tokio::test]
    async fn ambient_idle_throttle_preserves_skipped_dirty_rects_and_flushes_final_frame(
    ) -> Result<()> {
        use my_remote_media::tile_codec::Tile444Decoder;
        use my_remote_net::quic_transport::{QuicHostServer, QuicViewerClient};

        const W: u32 = 320;
        const H: u32 = 64;
        const BG: [u8; 3] = [230, 230, 230];
        const CARD: [u8; 3] = [245, 180, 90];

        fn paint_rect(buf: &mut [u8], rect: DirtyRect, bgr: [u8; 3]) {
            let stride = (W as usize) * 4;
            for y in rect.y..(rect.y + rect.height).min(H) {
                for x in rect.x..(rect.x + rect.width).min(W) {
                    let off = (y as usize) * stride + (x as usize) * 4;
                    buf[off] = bgr[0];
                    buf[off + 1] = bgr[1];
                    buf[off + 2] = bgr[2];
                    buf[off + 3] = 255;
                }
            }
        }

        // 模拟 Windows DXGI 增量脏区：通知卡片从左向右滑出屏幕，经历：
        // - 前 6 帧连续微动触发 AMBIENT_IDLE 节流
        // - 第 6 帧被节流跳过（擦除左侧旧卡片）
        // - 第 7 帧放行发送（仅携带本帧增量脏区，不含第 6 帧左侧区域）
        // - 第 8 帧再次在 66ms 窗口内被节流跳过（卡片彻底滑出屏幕）
        // - 之后画面完全静止（持续返回 Ok(None)），验证尾帧自动冲刷且零半截残影
        struct SlidingToastCapturer {
            bgra: Vec<u8>,
            step: usize,
            last_step_at: Instant,
        }

        impl SlidingToastCapturer {
            fn new() -> Self {
                let mut bgra = vec![0u8; (W as usize) * (H as usize) * 4];
                paint_rect(
                    &mut bgra,
                    DirtyRect {
                        x: 0,
                        y: 0,
                        width: W,
                        height: H,
                    },
                    BG,
                );
                Self {
                    bgra,
                    step: 0,
                    last_step_at: Instant::now() - Duration::from_secs(1),
                }
            }
        }

        impl ScreenCapturer for SlidingToastCapturer {
            fn display_size(&self) -> (u32, u32) {
                (W, H)
            }

            fn capture_next_frame(
                &mut self,
                _timeout_ms: u32,
            ) -> Result<Option<my_remote_media::CapturedFrame>> {
                Ok(None)
            }

            fn capture_in_place(&mut self, timeout_ms: u32) -> Result<Option<(u64, Vec<DirtyRect>)>> {
                // 0..=6: 快速连续 10ms 一帧（第 6 帧落入 66ms 节流窗被跳过）
                // 7: 间隔 80ms 后到达（放行发送，且 DXGI 只报新旧两帧差集）
                // 8: 间隔 10ms 后到达（落入 66ms 节流窗被跳过，彻底清空卡片）
                // 9+: 静止无帧
                let positions: &[Option<u32>] = &[
                    Some(0),
                    Some(16),
                    Some(32),
                    Some(48),
                    Some(64),
                    Some(80),
                    Some(112), // step 6: throttled! erases 80..112
                    Some(160), // step 7: sent after >66ms! dirty_rects only covers 112..256
                    None,      // step 8: throttled within 66ms! erases 160..256 -> completely clean
                ];
                if self.step >= positions.len() {
                    std::thread::sleep(Duration::from_millis(timeout_ms.clamp(1, 16) as u64));
                    return Ok(None);
                }
                let required_gap = match self.step {
                    0 => Duration::ZERO,
                    7 => Duration::from_millis(80),
                    _ => Duration::from_millis(8),
                };
                if let Some(wait) = required_gap.checked_sub(self.last_step_at.elapsed()) {
                    let sleep_for = wait.min(Duration::from_millis(timeout_ms.clamp(1, 16) as u64));
                    std::thread::sleep(sleep_for);
                    if self.last_step_at.elapsed() < required_gap {
                        return Ok(None);
                    }
                }

                let prev_x = if self.step == 0 {
                    None
                } else {
                    positions[self.step - 1]
                };
                let cur_x = positions[self.step];
                let mut dirty = Vec::new();
                if let Some(px) = prev_x {
                    let r = DirtyRect {
                        x: px,
                        y: 0,
                        width: 96u32.min(W - px),
                        height: H,
                    };
                    paint_rect(&mut self.bgra, r, BG);
                    dirty.push(r);
                }
                if let Some(cx) = cur_x {
                    let r = DirtyRect {
                        x: cx,
                        y: 0,
                        width: 96u32.min(W - cx),
                        height: H,
                    };
                    paint_rect(&mut self.bgra, r, CARD);
                    dirty.push(r);
                }
                if self.step == 0 {
                    dirty.clear();
                }
                self.step += 1;
                self.last_step_at = Instant::now();
                Ok(Some((now_us(), dirty)))
            }

            fn latest_bgra(&self) -> &[u8] {
                &self.bgra
            }
        }

        let expected_final = {
            let mut buf = vec![0u8; (W as usize) * (H as usize) * 4];
            paint_rect(
                &mut buf,
                DirtyRect {
                    x: 0,
                    y: 0,
                    width: W,
                    height: H,
                },
                BG,
            );
            buf
        };

        let server = QuicHostServer::bind("127.0.0.1:0".parse()?)?;
        let addr = server.local_addr();
        let client = QuicViewerClient::new_pinned(server.certificate_fingerprint())?;

        let client_task = tokio::spawn(async move {
            let conn = client.connect(addr).await?;
            let mut uni = conn.accept_uni().await?;
            let mut dec = Tile444Decoder::new();
            let mut packets = 0usize;
            let deadline = tokio::time::Instant::now() + Duration::from_millis(1200);
            while tokio::time::Instant::now() < deadline {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                match timeout(remaining, read_framed_msg::<_, VideoFramePacket>(&mut uni)).await {
                    Ok(Ok(pkt)) => {
                        dec.apply_packet(&pkt)?;
                        packets += 1;
                        if packets >= 3 && dec.framebuffer_bgra() == expected_final.as_slice() {
                            break;
                        }
                    }
                    _ => break,
                }
            }
            conn.close(0u32.into(), b"done");
            Ok::<(usize, Vec<u8>), anyhow::Error>((packets, dec.framebuffer_bgra().to_vec()))
        });

        let conn = server.accept().await.context("listener closed")?.await?;
        let mut stream = conn.open_uni().await?;

        let cancel = CancellationToken::new();
        let video_workers = TaskTracker::new();
        let (warn_tx, _warn_rx) = watch::channel(None);
        // 模拟用户超过 600ms 无键鼠操作（激活 AMBIENT_IDLE 节流）
        let stale_input_us = now_us().saturating_sub(2_000_000);
        let settings = VideoSettings {
            mode: Arc::new(AtomicU8::new(color_mode_to_u8(ColorMode::Yuv444))),
            last_input_us: Arc::new(AtomicU64::new(stale_input_us)),
            left_button_down: Arc::new(AtomicBool::new(false)),
            quality_by_display: Arc::from([]),
            baked_cursors: Arc::new(Mutex::new(HashMap::new())),
            cancel: cancel.clone(),
            video_workers: video_workers.clone(),
        };

        let host_task = tokio::spawn(async move {
            let _ = video(
                &mut stream,
                Box::new(SlidingToastCapturer::new()),
                settings,
                VideoOutput::Primary {
                    force_idr: Arc::new(AtomicBool::new(false)),
                    desktop_size: Arc::new(AtomicU64::new((u64::from(W) << 32) | u64::from(H))),
                    display_epoch: Arc::new(AtomicU64::new(0)),
                    primary_is_hdr: Arc::new(AtomicBool::new(false)),
                    auto_vdd_active: Arc::new(AtomicBool::new(false)),
                    capture_warning: Arc::new(warn_tx),
                    default_desktop_frame_ready: Arc::new(AtomicBool::new(true)),
                    primary_input_area: None,
                },
            )
            .await;
        });

        let (packets, decoded_final) = timeout(Duration::from_secs(3), client_task)
            .await
            .context("client_task 超时")???;

        cancel.cancel();
        let _ = timeout(Duration::from_secs(2), host_task).await;
        video_workers.close();
        let _ = timeout(Duration::from_secs(2), video_workers.wait()).await;

        assert!(packets >= 3, "应至少收到首帧、节流放行帧与尾帧，实测 {packets}");
        let mismatch_count = decoded_final
            .chunks_exact(4)
            .filter(|px| px[0] != BG[0] || px[1] != BG[1] || px[2] != BG[2])
            .count();
        assert_eq!(
            mismatch_count, 0,
            "滑出动画结束后控制端画面必须 100% 干净收敛，但残留 {mismatch_count} 个残影像素"
        );
        Ok(())
    }
}
