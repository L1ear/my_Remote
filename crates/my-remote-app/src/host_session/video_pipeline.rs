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
            if !actively_draining_refine {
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
            let poll_ms = if actively_draining_refine { 1 } else { 16 };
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
                last_h264_idr_ms = 0;
                last_h264_emit_ms = 0;
                ambient_small_streak = 0;
                has_pending_refine = false;
                actively_draining_refine = false;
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

            match captured {
                Some((timestamp_us, dirty_rects)) => {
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
                        tile_encoder.find_changed_tiles(width, height, bgra, &dirty_rects)
                    };

                    if !force_full && changed.is_empty() {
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

                    if !force_full {
                        let input_recent = now_us()
                            .saturating_sub(last_input_us.load(Ordering::Relaxed))
                            < AMBIENT_IDLE_INPUT_QUIET_US;
                        if !input_recent && changed.len() <= AMBIENT_IDLE_TILE_THRESHOLD {
                            ambient_small_streak = ambient_small_streak.saturating_add(1);
                            if ambient_small_streak >= AMBIENT_IDLE_STREAK_TRIGGER
                                && last_ambient_send_at.elapsed() < AMBIENT_IDLE_FRAME_INTERVAL
                            {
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
                                if tx.blocking_send(pkt).is_err() {
                                    break;
                                }
                                id += 1;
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
                                            &dirty_rects,
                                            Some(BATCH_ZSTD_LIVE_LEVEL),
                                        )?
                                    {
                                        pending_refine_at_ms.fill(0);
                                        has_pending_refine = false;
                                        if tx.blocking_send(pkt).is_err() {
                                            break;
                                        }
                                        id += 1;
                                    }
                                }
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "硬件 H.264 编码异常，本会话无缝降级至共享字典 4:4:4 + LRU 无损引擎: {e:#}"
                                );
                                hw_encoder = None;
                                tile_encoder.reset();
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
                                &dirty_rects,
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
}
