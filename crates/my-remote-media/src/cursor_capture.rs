//! 跨平台远端鼠标光标形态采集与双向缓存（UU远程 × RustDesk 融合双轨方案）
//!
//! 1. **标准系统光标（占 ~95% 办公场景）**：
//!    - Windows 通过 `GetCursorInfo` 与预加载 `IDC_*` 系统共享句柄 O(1) 比对；
//!    - macOS 通过 `NSCursor.currentSystemCursor` 比对标准系统光标；
//!    - Linux 通过 `libXfixes.so.3` (`XFixesGetCursorImage`) 按光标名映射标准形态；
//!    仅发 1 字节 `StandardCursor` 枚举，主控端直接切成本机 OS 原生矢量光标，高分屏永不发糊、0ms 本地硬件跟手！
//! 2. **非标准自定义光标（Figma / PS / IDE 自定义图标 / 游戏光标）**：
//!    - 提取完整 RGBA8 像素（正确处理彩色 Alpha 与经典单色 AND/XOR 反色蒙版 + 高对比描边）及热点 `(hot_x, hot_y)`；
//!    - 首次出现时 Zstd 压缩发送并写入两端同步的 128 项 LRU 缓存，后续复现仅发 8 字节哈希 ID！
//! 3. **隐藏光标状态**：全屏播放视频 / 3D 游戏隐藏指针时自动同步 `CursorShapeUpdate::Hidden`。

use anyhow::{anyhow, ensure, Result};
use my_remote_proto::{CursorShapeUpdate, StandardCursor};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// 双向同步自定义光标位图缓存上限
pub const MAX_CUSTOM_CURSOR_CACHE: usize = 128;
/// 单张自定义光标最大边长保护（128×128 = 64 KiB RGBA）
pub const MAX_CURSOR_DIM: u16 = 128;

/// 控制端解码并缓存后的自定义光标像素数据
#[derive(Debug, Clone)]
pub struct DecodedCustomCursor {
    pub id: u64,
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    /// 非透明可见像素紧密包围盒 `(min_x, min_y, max_x, max_y)`；全透明光标为 `None`
    pub visible_bounds: Option<(u16, u16, u16, u16)>,
    pub rgba: Vec<u8>,
}

/// 扫描 RGBA 像素计算非透明可见区域的紧密包围盒（仅在解码入缓存时执行一次，渲染期零开销）
fn compute_visible_bounds(width: u16, height: u16, rgba: &[u8]) -> Option<(u16, u16, u16, u16)> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return None;
    }
    let mut min_x = u16::MAX;
    let mut min_y = u16::MAX;
    let mut max_x = 0u16;
    let mut max_y = 0u16;
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let a = rgba[(row + x) * 4 + 3];
            if a >= 16 {
                let xu = x as u16;
                let yu = y as u16;
                if xu < min_x {
                    min_x = xu;
                }
                if yu < min_y {
                    min_y = yu;
                }
                if xu > max_x {
                    max_x = xu;
                }
                if yu > max_y {
                    max_y = yu;
                }
            }
        }
    }
    if min_x == u16::MAX {
        None
    } else {
        Some((min_x, min_y, max_x, max_y))
    }
}

/// 判断是否属于 Windows 标准 DPI 光标画布尺寸（32 × 125%/150%/175%/200%/225%/250%/300%/350%/400%）
#[inline]
fn is_standard_dpi_cursor_box(dim: u16) -> bool {
    matches!(dim, 40 | 48 | 56 | 64 | 72 | 80 | 96 | 112 | 128)
}

impl DecodedCustomCursor {
    /// 计算自定义光标在主控端逻辑坐标系（egui points，与本机原生 32pt OS 光标完全等比）下的
    /// 显示尺寸 `(size_w, size_h)` 与热点偏移 `(hot_x, hot_y)`。
    ///
    /// 核心解决跨分辨率 / 跨 DPI 热切换（如 5K 200% ↔ 2K 100%）以及 VDI/远程桌面套娃软件
    /// （如至安盾、RDP、Citrix、Electron/Qt）自定义光标忽大忽小的问题：
    /// 1. `<= 32×32` 的 1× 位图绝不被远端高 DPI 除成 16pt 蚂蚁大小；
    /// 2. 落在高分画布左上角 `0..32` 内的 1× 填充位图保持 1:1，不被误缩半；
    /// 3. Windows 标准高 DPI 方盒（40/48/56/64/72/80/96/112/128，即使切到 100% DPI 后应用仍残留旧 64×64 位图）
    ///    统一按画布内在倍率 `dim / 32.0` 归回标准 32pt 逻辑尺寸（仅对 >=80px 满幅居中的画笔工具例外）；
    /// 4. 全透明空白光标返回 `None`，不绘制残影。
    pub fn logical_layout(&self, host_scale: f32) -> Option<([f32; 2], [f32; 2])> {
        let (min_x, min_y, max_x, max_y) = self.visible_bounds?;
        let vis_w = (max_x - min_x + 1) as f32;
        let vis_h = (max_y - min_y + 1) as f32;
        let vis_max = vis_w.max(vis_h);
        let w = self.width as f32;
        let h = self.height as f32;
        let box_max = w.max(h);
        let host_scale = host_scale.clamp(1.0, 3.0);

        let is_centered_large_brush = |min_box: f32| -> bool {
            if w < min_box || h < min_box || (w - h).abs() > 4.0 {
                return false;
            }
            if vis_max < box_max * 0.88 {
                return false;
            }
            let cx = w * 0.5;
            let cy = h * 0.5;
            (self.hot_x as f32 - cx).abs() <= w * 0.14
                && (self.hot_y as f32 - cy).abs() <= h * 0.14
        };

        let effective_scale = if self.width <= 32 && self.height <= 32 {
            // 1× 标准/VDI 小光标：永远保持 1:1 逻辑尺寸，不被远端 200% DPI 压成 16pt
            1.0
        } else if max_x < 32 && max_y < 32 && self.hot_x < 32 && self.hot_y < 32 {
            // 1× 光标被贴在 48×48/64×64 透明大画布左上角：实际图形为 1×，保持 1:1
            1.0
        } else if self.width == self.height && is_standard_dpi_cursor_box(self.width) {
            if is_centered_large_brush(80.0) {
                host_scale
            } else {
                let mut s = box_max / 32.0;
                // 防止极小居中的 1× 图形在大画布中被过度压小
                if vis_max >= 14.0 && (vis_max / s) < 14.0 {
                    s = (vis_max / 14.0).clamp(1.0, s);
                }
                s
            }
        } else if is_centered_large_brush(72.0) {
            host_scale
        } else {
            // 非标准尺寸紧裁切光标（如 VDI/Qt/macOS 紧裁切 24×38、44×44 等）：
            // 以 host_scale 为基准，同时拦截切分辨率后残留高倍位图过大（>34pt）或 1× 位图过小（<14pt）
            let mut s = host_scale;
            if (vis_max / s) > 34.0 {
                s = (vis_max / 24.0).max(s);
            }
            if vis_max >= 14.0 && (vis_max / s) < 14.0 {
                s = (vis_max / 14.0).clamp(1.0, s);
            }
            s.max(1.0)
        };

        Some((
            [w / effective_scale, h / effective_scale],
            [
                (self.hot_x as f32) / effective_scale,
                (self.hot_y as f32) / effective_scale,
            ],
        ))
    }
}

/// 控制端当前解析完成的远端光标状态
#[derive(Debug, Clone)]
pub enum ResolvedCursor {
    Hidden,
    Standard(StandardCursor),
    Custom(Arc<DecodedCustomCursor>),
}

impl Default for ResolvedCursor {
    fn default() -> Self {
        Self::Standard(StandardCursor::Default)
    }
}

/// 确定性 128 项 FIFO/LRU 同步缓存（用于 Host 侧记录已发 ID 与 Viewer 侧缓存像素）
struct SyncCursorCache<V> {
    cap: usize,
    order: VecDeque<u64>,
    map: HashMap<u64, V>,
}

impl<V> SyncCursorCache<V> {
    fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            order: VecDeque::with_capacity(cap),
            map: HashMap::with_capacity(cap),
        }
    }

    fn get_and_touch(&mut self, id: u64) -> Option<&V> {
        if !self.map.contains_key(&id) {
            return None;
        }
        if let Some(pos) = self.order.iter().position(|&k| k == id) {
            self.order.remove(pos);
        }
        self.order.push_back(id);
        self.map.get(&id)
    }

    fn insert(&mut self, id: u64, val: V) {
        if self.map.contains_key(&id) {
            if let Some(pos) = self.order.iter().position(|&k| k == id) {
                self.order.remove(pos);
            }
            self.order.push_back(id);
            self.map.insert(id, val);
            return;
        }
        if self.map.len() >= self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
        }
        self.order.push_back(id);
        self.map.insert(id, val);
    }
}

/// 控制端光标解码与缓存器
pub struct RemoteCursorCache {
    cache: SyncCursorCache<Arc<DecodedCustomCursor>>,
    current: ResolvedCursor,
}

impl RemoteCursorCache {
    pub fn new() -> Self {
        Self {
            cache: SyncCursorCache::new(MAX_CUSTOM_CURSOR_CACHE),
            current: ResolvedCursor::default(),
        }
    }

    pub fn current(&self) -> &ResolvedCursor {
        &self.current
    }

    pub fn apply(&mut self, update: CursorShapeUpdate) -> Result<ResolvedCursor> {
        let resolved = match update {
            CursorShapeUpdate::Hidden => ResolvedCursor::Hidden,
            CursorShapeUpdate::Standard(kind) => ResolvedCursor::Standard(kind),
            CursorShapeUpdate::CustomBitmap {
                id,
                width,
                height,
                hot_x,
                hot_y,
                rgba_zstd,
            } => {
                ensure!(
                    width > 0
                        && height > 0
                        && width <= MAX_CURSOR_DIM
                        && height <= MAX_CURSOR_DIM,
                    "非法光标尺寸 {}×{}",
                    width,
                    height
                );
                let expected = (width as usize) * (height as usize) * 4;
                let rgba = zstd::bulk::decompress(&rgba_zstd, expected)
                    .map_err(|e| anyhow!("解压自定义光标失败: {e}"))?;
                ensure!(
                    rgba.len() == expected,
                    "自定义光标像素长度异常: got {}, expected {}",
                    rgba.len(),
                    expected
                );
                let visible_bounds = compute_visible_bounds(width, height, &rgba);
                let cursor = Arc::new(DecodedCustomCursor {
                    id,
                    width,
                    height,
                    hot_x: hot_x.min(width.saturating_sub(1)),
                    hot_y: hot_y.min(height.saturating_sub(1)),
                    visible_bounds,
                    rgba,
                });
                self.cache.insert(id, Arc::clone(&cursor));
                ResolvedCursor::Custom(cursor)
            }
            CursorShapeUpdate::CachedCustom(id) => {
                if let Some(cached) = self.cache.get_and_touch(id) {
                    ResolvedCursor::Custom(Arc::clone(cached))
                } else {
                    ResolvedCursor::Standard(StandardCursor::Default)
                }
            }
        };
        self.current = resolved.clone();
        Ok(resolved)
    }
}

impl Default for RemoteCursorCache {
    fn default() -> Self {
        Self::new()
    }
}

/// 快速 64-bit 光标内容哈希（含宽高、热点与 RGBA 像素）
fn hash_cursor_rgba(width: u16, height: u16, hot_x: u16, hot_y: u16, rgba: &[u8]) -> u64 {
    let mut h: u64 = 0xCBF2_9CE4_8422_2325
        ^ ((width as u64) << 48)
        ^ ((height as u64) << 32)
        ^ ((hot_x as u64) << 16)
        ^ (hot_y as u64);
    for chunk in rgba.chunks(8) {
        let mut word = 0u64;
        for (i, &b) in chunk.iter().enumerate() {
            word |= (b as u64) << (i * 8);
        }
        h = (h ^ word).wrapping_mul(0x1000_0000_01B3);
        h = h.rotate_left(23);
    }
    h ^= h >> 33;
    h = h.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    h ^= h >> 33;
    h
}

/// 平台底层采样结果
enum SampledCursor {
    Unchanged,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Hidden,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    Standard(StandardCursor),
    CustomRgba {
        width: u16,
        height: u16,
        hot_x: u16,
        hot_y: u16,
        rgba: Vec<u8>,
    },
}

/// 被控端实时光标形态监听器（仅在形态发生变化时返回 `Some(CursorShapeUpdate)`，静止零流量）
pub struct CursorMonitor {
    backend: PlatformCursorBackend,
    sent_custom: SyncCursorCache<()>,
    last_emitted: Option<LastEmitted>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastEmitted {
    Hidden,
    Standard(StandardCursor),
    CustomId(u64),
}

impl CursorMonitor {
    pub fn new() -> Self {
        Self {
            backend: PlatformCursorBackend::new(),
            sent_custom: SyncCursorCache::new(MAX_CUSTOM_CURSOR_CACHE),
            last_emitted: None,
        }
    }

    /// 远端分辨率或系统 DPI 发生热切换后调用：刷新系统标准光标句柄表并强制重新采样，
    /// 避免 Windows 切分辨率/DPI 后系统光标句柄变化或残留旧尺寸位图导致光标显示异常。
    pub fn invalidate_for_display_change(&mut self) {
        self.backend.invalidate_for_display_change();
        self.last_emitted = None;
    }

    /// 轮询一次当前系统光标形态；若相对上次推送未发生变化则返回 `None`
    pub fn poll_change(&mut self) -> Option<CursorShapeUpdate> {
        let sample = self.backend.sample();
        self.encode_sample(sample)
    }

    #[cfg(any(target_os = "linux", test))]
    pub fn portal_bitmap(&mut self, w: u16, h: u16, x: u16, y: u16, mut rgba: Vec<u8>) -> Option<CursorShapeUpdate> {
        if w == 0 || h == 0 || w > 384 || h > 384 || x >= w || y >= h || rgba.len() != w as usize * h as usize * 4 {
            return None;
        }
        unpremultiply_cursor_rgba_if_needed(&mut rgba);
        let (width, height, hot_x, hot_y, rgba) = downsample_cursor_to_max_dim(w,h,x,y,rgba);
        self.encode_sample(SampledCursor::CustomRgba {width,height,hot_x,hot_y,rgba})
    }

    fn encode_sample(&mut self, sample: SampledCursor) -> Option<CursorShapeUpdate> {
        match sample {
            SampledCursor::Unchanged => None,
            SampledCursor::Hidden => {
                if self.last_emitted == Some(LastEmitted::Hidden) {
                    return None;
                }
                self.last_emitted = Some(LastEmitted::Hidden);
                Some(CursorShapeUpdate::Hidden)
            }
            SampledCursor::Standard(kind) => {
                if self.last_emitted == Some(LastEmitted::Standard(kind)) {
                    return None;
                }
                self.last_emitted = Some(LastEmitted::Standard(kind));
                Some(CursorShapeUpdate::Standard(kind))
            }
            SampledCursor::CustomRgba {
                width,
                height,
                hot_x,
                hot_y,
                rgba,
            } => {
                if width == 0 || height == 0 || rgba.len() != (width as usize) * (height as usize) * 4 {
                    return None;
                }
                let id = hash_cursor_rgba(width, height, hot_x, hot_y, &rgba);
                if self.last_emitted == Some(LastEmitted::CustomId(id)) {
                    return None;
                }
                self.last_emitted = Some(LastEmitted::CustomId(id));
                if self.sent_custom.get_and_touch(id).is_some() {
                    Some(CursorShapeUpdate::CachedCustom(id))
                } else {
                    let Ok(rgba_zstd) = zstd::bulk::compress(&rgba, 3) else {
                        return None;
                    };
                    self.sent_custom.insert(id, ());
                    Some(CursorShapeUpdate::CustomBitmap {
                        id,
                        width,
                        height,
                        hot_x,
                        hot_y,
                        rgba_zstd,
                    })
                }
            }
        }
    }
}

impl Default for CursorMonitor {
    fn default() -> Self {
        Self::new()
    }
}

/// 将明确为预乘 Alpha (`PremultipliedLast` RGBA) 的像素原地还原为直通 RGBA（不做启发式提前跳过，免疫 ColorSync 1-ulp 舍入）
#[cfg(any(target_os = "macos", test))]
fn unpremultiply_rgba_in_place(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else if a < 255 {
            px[0] = ((px[0] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[1] = ((px[1] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[2] = ((px[2] as u32 * 255 + a / 2) / a).min(255) as u8;
        }
    }
}

/// 若 32bpp 光标像素为 Windows/X11 常见的预乘 Alpha（所有半透明像素均满足 R,G,B <= A），
/// 转为直通 RGBA，避免主控端 `from_rgba_unmultiplied` 二次预乘产生黑边发灰。
#[cfg(any(windows, target_os = "linux", test))]
fn unpremultiply_cursor_rgba_if_needed(rgba: &mut [u8]) {
    let mut has_partial = false;
    for px in rgba.chunks_exact(4) {
        let a = px[3];
        if a > 0 && a < 255 {
            has_partial = true;
            if px[0] > a || px[1] > a || px[2] > a {
                return;
            }
        }
    }
    if !has_partial {
        return;
    }
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3] as u32;
        if a > 0 && a < 255 {
            px[0] = ((px[0] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[1] = ((px[1] as u32 * 255 + a / 2) / a).min(255) as u8;
            px[2] = ((px[2] as u32 * 255 + a / 2) / a).min(255) as u8;
        }
    }
}

/// 为 XOR 反色像素（经典 I 型文字光标 / VDI 彩色反色十字）的透明邻域补 1px 深色描边，
/// 确保在白底网页与暗色 IDE / 终端下都锐利可见。
#[cfg(windows)]
fn apply_xor_contrast_outline(width: usize, height: usize, rgba: &mut [u8], xor_flags: &[bool]) {
    if !xor_flags.iter().any(|&v| v) {
        return;
    }
    for y in 0..height {
        for x in 0..width {
            let idx = y * width + x;
            if rgba[idx * 4 + 3] != 0 {
                continue;
            }
            let mut near_xor = false;
            for dy in -1isize..=1 {
                for dx in -1isize..=1 {
                    if dx == 0 && dy == 0 {
                        continue;
                    }
                    let nx = x as isize + dx;
                    let ny = y as isize + dy;
                    if nx >= 0
                        && ny >= 0
                        && (nx as usize) < width
                        && (ny as usize) < height
                        && xor_flags[(ny as usize) * width + (nx as usize)]
                    {
                        near_xor = true;
                    }
                }
            }
            if near_xor {
                rgba[idx * 4..idx * 4 + 4].copy_from_slice(&[18, 20, 26, 230]);
            }
        }
    }
}

/// 若超高分屏或大指针设置产出 `129..=256px` 光标，采用 Alpha 加权 2×2 盒滤波平滑降至 `<= MAX_CURSOR_DIM`，
/// 完整保留热点比例与边缘锐度（保持 v9 协议兼容，不再直接丢弃退化为箭头）。
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
fn downsample_cursor_to_max_dim(
    mut width: u16,
    mut height: u16,
    mut hot_x: u16,
    mut hot_y: u16,
    mut rgba: Vec<u8>,
) -> (u16, u16, u16, u16, Vec<u8>) {
    while width > MAX_CURSOR_DIM || height > MAX_CURSOR_DIM {
        let sw = width as usize;
        let sh = height as usize;
        let dw = sw.div_ceil(2);
        let dh = sh.div_ceil(2);
        let mut out = vec![0u8; dw * dh * 4];
        for oy in 0..dh {
            for ox in 0..dw {
                let mut r_sum = 0u32;
                let mut g_sum = 0u32;
                let mut b_sum = 0u32;
                let mut a_sum = 0u32;
                let mut samples = 0u32;
                for dy in 0..2 {
                    let sy = oy * 2 + dy;
                    if sy >= sh {
                        continue;
                    }
                    for dx in 0..2 {
                        let sx = ox * 2 + dx;
                        if sx >= sw {
                            continue;
                        }
                        let off = (sy * sw + sx) * 4;
                        let a = rgba[off + 3] as u32;
                        r_sum += rgba[off] as u32 * a;
                        g_sum += rgba[off + 1] as u32 * a;
                        b_sum += rgba[off + 2] as u32 * a;
                        a_sum += a;
                        samples += 1;
                    }
                }
                let doff = (oy * dw + ox) * 4;
                if a_sum > 0 && samples > 0 {
                    out[doff] = ((r_sum + a_sum / 2) / a_sum).min(255) as u8;
                    out[doff + 1] = ((g_sum + a_sum / 2) / a_sum).min(255) as u8;
                    out[doff + 2] = ((b_sum + a_sum / 2) / a_sum).min(255) as u8;
                    out[doff + 3] = ((a_sum + samples / 2) / samples).min(255) as u8;
                }
            }
        }
        width = dw as u16;
        height = dh as u16;
        hot_x = (hot_x / 2).min(width.saturating_sub(1));
        hot_y = (hot_y / 2).min(height.saturating_sub(1));
        rgba = out;
    }
    (width, height, hot_x, hot_y, rgba)
}

// ============================================================================
// Windows 原生后端（GetCursorInfo + IDC_* 共享句柄秒匹配 + GetIconInfo/GetDIBits）
// ============================================================================
#[cfg(windows)]
struct PlatformCursorBackend {
    standard_handles: HashMap<isize, StandardCursor>,
    last_visible: Option<bool>,
    last_hcursor: isize,
}

#[cfg(windows)]
impl PlatformCursorBackend {
    fn load_standard_handles(map: &mut HashMap<isize, StandardCursor>) {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let pairs: &[(windows::core::PCWSTR, StandardCursor)] = &[
            (IDC_ARROW, StandardCursor::Default),
            (IDC_IBEAM, StandardCursor::Text),
            (IDC_HAND, StandardCursor::Pointer),
            (IDC_WAIT, StandardCursor::Wait),
            (IDC_APPSTARTING, StandardCursor::Progress),
            (IDC_CROSS, StandardCursor::Crosshair),
            (IDC_SIZEALL, StandardCursor::Move),
            (IDC_NO, StandardCursor::NotAllowed),
            (IDC_HELP, StandardCursor::Help),
            (IDC_SIZEWE, StandardCursor::ResizeEw),
            (IDC_SIZENS, StandardCursor::ResizeNs),
            (IDC_SIZENWSE, StandardCursor::ResizeNwse),
            (IDC_SIZENESW, StandardCursor::ResizeNesw),
            (IDC_UPARROW, StandardCursor::Default),
        ];
        unsafe {
            for &(res_id, kind) in pairs {
                if let Ok(h) = LoadCursorW(None, res_id) {
                    if !h.is_invalid() {
                        map.insert(h.0 as isize, kind);
                    }
                }
            }
        }
    }

    fn new() -> Self {
        let mut map = HashMap::new();
        Self::load_standard_handles(&mut map);
        Self {
            standard_handles: map,
            last_visible: None,
            last_hcursor: 0,
        }
    }

    fn invalidate_for_display_change(&mut self) {
        // 保留既有标准句柄并补充刷新后的系统共享句柄，兼容切换前后不同 DPI 上下文窗口
        Self::load_standard_handles(&mut self.standard_handles);
        self.last_visible = None;
        self.last_hcursor = 0;
    }

    fn sample(&mut self) -> SampledCursor {
        use windows::Win32::UI::WindowsAndMessaging::*;
        unsafe {
            let mut ci = CURSORINFO {
                cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            if GetCursorInfo(&mut ci).is_err() {
                // 桌面切换至 Winlogon（锁屏/UAC）时会触发 E_ACCESSDENIED，尝试切入当前输入桌面后重试一次
                if crate::win_desktop::sync_thread_to_input_desktop().is_some() {
                    ci = CURSORINFO {
                        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                        ..Default::default()
                    };
                    if let Err(e) = GetCursorInfo(&mut ci) {
                        tracing::debug!("GetCursorInfo 切换桌面后仍失败: {e:?}");
                        return SampledCursor::Unchanged;
                    }
                } else {
                    return SampledCursor::Unchanged;
                }
            }
            let visible = (ci.flags.0 & CURSOR_SHOWING.0) != 0 && !ci.hCursor.is_invalid();
            let raw_handle = ci.hCursor.0 as isize;
            if self.last_visible == Some(visible) && (!visible || self.last_hcursor == raw_handle) {
                return SampledCursor::Unchanged;
            }
            self.last_visible = Some(visible);
            self.last_hcursor = raw_handle;

            if !visible {
                return SampledCursor::Hidden;
            }
            if let Some(&std_kind) = self.standard_handles.get(&raw_handle) {
                return SampledCursor::Standard(std_kind);
            }
            // 非系统标准句柄（如至安盾 VDI / PS / Figma / 游戏 / Chrome 自定义指针）：提取 RGBA 位图与热点
            if let Some((w, h, hx, hy, rgba)) = win_extract_hcursor_rgba(ci.hCursor) {
                if compute_visible_bounds(w, h, &rgba).is_none() {
                    // 空白全透明自定义光标（常见于 VDI/游戏自绘软件指针时隐藏 OS 指针）
                    SampledCursor::Hidden
                } else {
                    SampledCursor::CustomRgba {
                        width: w,
                        height: h,
                        hot_x: hx,
                        hot_y: hy,
                        rgba,
                    }
                }
            } else {
                SampledCursor::Standard(StandardCursor::Default)
            }
        }
    }
}

#[cfg(windows)]
fn win_extract_hcursor_rgba(
    hcursor: windows::Win32::UI::WindowsAndMessaging::HCURSOR,
) -> Option<(u16, u16, u16, u16, Vec<u8>)> {
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::UI::WindowsAndMessaging::*;

    const MAX_RAW_WIN_CURSOR_DIM: i32 = 256;

    struct GdiBitmapGuard(HBITMAP);
    impl Drop for GdiBitmapGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = DeleteObject(self.0.into());
                }
            }
        }
    }
    struct GdiDcGuard(HDC);
    impl Drop for GdiDcGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = DeleteDC(self.0);
                }
            }
        }
    }

    unsafe {
        let mut info = ICONINFO::default();
        GetIconInfo(HICON(hcursor.0), &mut info).ok()?;
        let _mask_guard = GdiBitmapGuard(info.hbmMask);
        let _color_guard = GdiBitmapGuard(info.hbmColor);

        let hdc = CreateCompatibleDC(None);
        if hdc.is_invalid() {
            return None;
        }
        let _dc_guard = GdiDcGuard(hdc);

        let read_bgra_top_down = |hbm: HBITMAP, w: i32, h: i32| -> Option<Vec<u8>> {
            let mut bi = BITMAPINFO::default();
            bi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
            bi.bmiHeader.biWidth = w;
            bi.bmiHeader.biHeight = -h; // top-down
            bi.bmiHeader.biPlanes = 1;
            bi.bmiHeader.biBitCount = 32;
            bi.bmiHeader.biCompression = BI_RGB.0;
            let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
            let lines = GetDIBits(
                hdc,
                hbm,
                0,
                h as u32,
                Some(buf.as_mut_ptr().cast()),
                &mut bi,
                DIB_RGB_COLORS,
            );
            if lines == 0 {
                None
            } else {
                Some(buf)
            }
        };

        if !info.hbmColor.is_invalid() {
            let mut bm = BITMAP::default();
            if GetObjectW(
                info.hbmColor.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some((&mut bm as *mut BITMAP).cast()),
            ) == 0
            {
                return None;
            }
            let w = bm.bmWidth;
            let h = bm.bmHeight.abs();
            if w <= 0 || h <= 0 || w > MAX_RAW_WIN_CURSOR_DIM || h > MAX_RAW_WIN_CURSOR_DIM {
                return None;
            }
            let color_bgra = read_bgra_top_down(info.hbmColor, w, h)?;
            let has_alpha = color_bgra.chunks_exact(4).any(|p| p[3] != 0);
            let all_color_zero = color_bgra.iter().all(|&b| b == 0);
            let mut rgba = vec![0u8; color_bgra.len()];
            let mut xor_flags = vec![false; (w as usize) * (h as usize)];

            if has_alpha {
                let mask_opt = if !info.hbmMask.is_invalid() {
                    read_bgra_top_down(info.hbmMask, w, h)
                } else {
                    None
                };
                for (idx, (src, dst)) in color_bgra
                    .chunks_exact(4)
                    .zip(rgba.chunks_exact_mut(4))
                    .enumerate()
                {
                    let (r, g, b, mut a) = (src[2], src[1], src[0], src[3]);
                    if a == 0 && (r != 0 || g != 0 || b != 0) {
                        if let Some(ref mask_bgra) = mask_opt {
                            let m = &mask_bgra[idx * 4..idx * 4 + 4];
                            let mask_one = m[0] != 0 || m[1] != 0 || m[2] != 0;
                            if !mask_one {
                                // 混合格式 32bpp 光标：Alpha=0 但 AND=0 的有效彩色像素
                                a = 255;
                            } else {
                                // 混合格式 XOR 反色像素（AND=1 且彩色非零）
                                a = 255;
                                xor_flags[idx] = true;
                            }
                        }
                    }
                    dst[0] = r;
                    dst[1] = g;
                    dst[2] = b;
                    dst[3] = a;
                }
                unpremultiply_cursor_rgba_if_needed(&mut rgba);
                apply_xor_contrast_outline(w as usize, h as usize, &mut rgba, &xor_flags);
            } else if bm.bmBitsPixel == 32 && all_color_zero {
                // 32bpp 全零透明空白光标（部分 VDI 客户端会传入全 0 hbmMask），保持全透明避免渲染成纯黑方块
            } else if !info.hbmMask.is_invalid() {
                // 传统彩色无 Alpha 光标：结合 1-bit AND 蒙版（AND=0 不透明；AND=1 && RGB=0 透明；AND=1 && RGB!=0 为 XOR 反色像素！）
                let mask_bgra = read_bgra_top_down(info.hbmMask, w, h)?;
                for (idx, ((src, m), dst)) in color_bgra
                    .chunks_exact(4)
                    .zip(mask_bgra.chunks_exact(4))
                    .zip(rgba.chunks_exact_mut(4))
                    .enumerate()
                {
                    let mask_one = m[0] != 0 || m[1] != 0 || m[2] != 0;
                    let (r, g, b) = (src[2], src[1], src[0]);
                    if !mask_one {
                        dst.copy_from_slice(&[r, g, b, 255]);
                    } else if r == 0 && g == 0 && b == 0 {
                        dst.copy_from_slice(&[0, 0, 0, 0]);
                    } else {
                        // 彩色 XOR 反色像素（至安盾/RDP/X11 反色 I 型光标与十字线）：保留高对比可见性
                        dst.copy_from_slice(&[r, g, b, 255]);
                        xor_flags[idx] = true;
                    }
                }
                apply_xor_contrast_outline(w as usize, h as usize, &mut rgba, &xor_flags);
            } else {
                for (src, dst) in color_bgra.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
                    dst[0] = src[2];
                    dst[1] = src[1];
                    dst[2] = src[0];
                    dst[3] = 255;
                }
            }
            let wu = w as u16;
            let hu = h as u16;
            let hx = (info.xHotspot as u16).min(wu.saturating_sub(1));
            let hy = (info.yHotspot as u16).min(hu.saturating_sub(1));
            return Some(downsample_cursor_to_max_dim(wu, hu, hx, hy, rgba));
        }

        // 单色光标（hbmMask 高度为 2*h：上半为 AND 蒙版，下半为 XOR 蒙版）
        if !info.hbmMask.is_invalid() {
            let mut bm = BITMAP::default();
            if GetObjectW(
                info.hbmMask.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some((&mut bm as *mut BITMAP).cast()),
            ) == 0
            {
                return None;
            }
            let w = bm.bmWidth;
            let full_h = bm.bmHeight.abs();
            let h = full_h / 2;
            if w <= 0 || h <= 0 || w > MAX_RAW_WIN_CURSOR_DIM || h > MAX_RAW_WIN_CURSOR_DIM {
                return None;
            }
            let mask_full = read_bgra_top_down(info.hbmMask, w, full_h)?;
            let half_bytes = (w as usize) * (h as usize) * 4;
            let and_plane = &mask_full[..half_bytes];
            let xor_plane = &mask_full[half_bytes..half_bytes * 2];

            let mut rgba = vec![0u8; half_bytes];
            let mut xor_flags = vec![false; (w as usize) * (h as usize)];
            for idx in 0..((w as usize) * (h as usize)) {
                let off = idx * 4;
                let and_one = and_plane[off] != 0;
                let xor_one = xor_plane[off] != 0;
                match (and_one, xor_one) {
                    (false, false) => rgba[off..off + 4].copy_from_slice(&[0, 0, 0, 255]),
                    (false, true) => rgba[off..off + 4].copy_from_slice(&[255, 255, 255, 255]),
                    (true, false) => rgba[off..off + 4].copy_from_slice(&[0, 0, 0, 0]),
                    (true, true) => {
                        // XOR 反色像素（经典 I 型文字光标）：渲染为白色并补 1px 深色描边，黑白底皆清晰
                        rgba[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
                        xor_flags[idx] = true;
                    }
                }
            }
            apply_xor_contrast_outline(w as usize, h as usize, &mut rgba, &xor_flags);
            let wu = w as u16;
            let hu = h as u16;
            let hx = (info.xHotspot as u16).min(wu.saturating_sub(1));
            let hy = (info.yHotspot as u16).min(hu.saturating_sub(1));
            return Some(downsample_cursor_to_max_dim(wu, hu, hx, hy, rgba));
        }

        None
    }
}

// ============================================================================
// macOS 原生后端（AppKit NSCursor 标准形态匹配 + AutoreleasePool 保护）
//
// 注意：macOS 在任何编辑器/终端/浏览器敲击键盘时都会触发 `[NSCursor setHiddenUntilMouseMoves:YES]`
// 令 `CGCursorIsVisible()` 变为 `false`。远控场景下绝不能据此向主控端发送 `Hidden`，
// 否则主控端本地鼠标指针会在打字或空闲时莫名消失；当本地指针暂隐时保持上一次有效光标形态（默认箭头）。
// ============================================================================
#[cfg(target_os = "macos")]
struct PlatformCursorBackend {
    last_hash: Option<u64>,
}

#[cfg(target_os = "macos")]
mod macos_cursor {
    use std::ffi::{c_char, c_void};
    use std::ptr;

    // Apple CoreGraphics <CGImage.h>:
    // - kCGImageAlphaPremultipliedLast = 1
    // - kCGBitmapByteOrder32Big = 4 << 12 (0x4000) -> 内存中严格按 [R, G, B, A] 字节排列
    //   （注意：2 << 12 为 kCGBitmapByteOrder32Little，会导致字节变为 [A, B, G, R]，使黑底 R=0 被误作 Alpha=0 镂空！）
    pub(super) const K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST: u32 = 1;
    pub(super) const K_CG_BITMAP_BYTE_ORDER_32_BIG: u32 = 4 << 12;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct NSPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct NSSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct CGRect {
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    }

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {}

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGCursorIsVisible() -> bool;
        fn CGImageGetWidth(image: *mut c_void) -> usize;
        fn CGImageGetHeight(image: *mut c_void) -> usize;
        fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
        fn CGColorSpaceRelease(space: *mut c_void);
        fn CGBitmapContextCreate(
            data: *mut u8,
            width: usize,
            height: usize,
            bits_per_component: usize,
            bytes_per_row: usize,
            space: *mut c_void,
            bitmap_info: u32,
        ) -> *mut c_void;
        fn CGContextDrawImage(c: *mut c_void, rect: CGRect, image: *mut c_void);
        fn CGContextRelease(c: *mut c_void);
    }

    #[link(name = "objc", kind = "dylib")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *const c_void;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    struct AutoreleasePool(*mut c_void);

    impl AutoreleasePool {
        unsafe fn new() -> Self {
            Self(objc_autoreleasePoolPush())
        }
    }

    impl Drop for AutoreleasePool {
        fn drop(&mut self) {
            unsafe {
                objc_autoreleasePoolPop(self.0);
            }
        }
    }

    unsafe fn send_ptr(obj: *const c_void, sel_name: &[u8]) -> *const c_void {
        if obj.is_null() {
            return ptr::null();
        }
        let sel = sel_registerName(sel_name.as_ptr().cast());
        let f: unsafe extern "C" fn(*const c_void, *const c_void) -> *const c_void =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel)
    }

    /// 提取当前 macOS 全局系统光标的 Retina RGBA8 位图与像素级精确热点坐标：
    /// `[NSCursor currentSystemCursor]` 封装了 WindowServer 当前实际光标图像（箭头 / IBeam / 手型 /
    /// 窗口八向缩放 / 应用自定义光标），但每次返回独立包装实例故不可与 `arrowCursor` 做 `isEqual:` 比较。
    /// 若因打字自动藏指针 (`!CGCursorIsVisible()`) 且已有有效光标，返回 `None` 保持控制端光标不消失。
    pub fn extract_system_cursor_rgba(allow_when_hidden: bool) -> Option<(u16, u16, u16, u16, Vec<u8>)> {
        unsafe {
            if !allow_when_hidden && !CGCursorIsVisible() {
                return None;
            }
            let _pool = AutoreleasePool::new();
            let cls = objc_getClass(b"NSCursor\0".as_ptr().cast());
            if cls.is_null() {
                return None;
            }
            let mut cur = send_ptr(cls, b"currentSystemCursor\0");
            if cur.is_null() {
                cur = send_ptr(cls, b"currentCursor\0");
            }
            if cur.is_null() {
                return None;
            }

            let hot_fn: unsafe extern "C" fn(*const c_void, *const c_void) -> NSPoint =
                std::mem::transmute(objc_msgSend as *const ());
            let hs = hot_fn(cur, sel_registerName(b"hotSpot\0".as_ptr().cast()));

            let img = send_ptr(cur, b"image\0");
            if img.is_null() {
                return None;
            }
            let size_fn: unsafe extern "C" fn(*const c_void, *const c_void) -> NSSize =
                std::mem::transmute(objc_msgSend as *const ());
            let ns_sz = size_fn(img, sel_registerName(b"size\0".as_ptr().cast()));

            let cgimg_fn: unsafe extern "C" fn(
                *const c_void,
                *const c_void,
                *mut CGRect,
                *const c_void,
                *const c_void,
            ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());
            let cgimg_sel =
                sel_registerName(b"CGImageForProposedRect:context:hints:\0".as_ptr().cast());
            let mut proposed_2x = CGRect {
                x: 0.0,
                y: 0.0,
                w: (ns_sz.width * 2.0).round(),
                h: (ns_sz.height * 2.0).round(),
            };
            let mut cgimg = if ns_sz.width >= 8.0
                && ns_sz.width <= 64.0
                && ns_sz.height >= 8.0
                && ns_sz.height <= 64.0
            {
                cgimg_fn(img, cgimg_sel, &mut proposed_2x, ptr::null(), ptr::null())
            } else {
                ptr::null_mut()
            };
            if cgimg.is_null() {
                cgimg = cgimg_fn(img, cgimg_sel, ptr::null_mut(), ptr::null(), ptr::null());
            }
            if cgimg.is_null() {
                return None;
            }

            let w = CGImageGetWidth(cgimg);
            let h = CGImageGetHeight(cgimg);
            if w == 0 || h == 0 || w > 512 || h > 512 {
                return None;
            }

            let mut rgba = vec![0u8; w * h * 4];
            let cs = CGColorSpaceCreateDeviceRGB();
            if cs.is_null() {
                return None;
            }
            let ctx = CGBitmapContextCreate(
                rgba.as_mut_ptr(),
                w,
                h,
                8,
                w * 4,
                cs,
                K_CG_IMAGE_ALPHA_PREMULTIPLIED_LAST | K_CG_BITMAP_BYTE_ORDER_32_BIG,
            );
            CGColorSpaceRelease(cs);
            if ctx.is_null() {
                return None;
            }
            CGContextDrawImage(
                ctx,
                CGRect {
                    x: 0.0,
                    y: 0.0,
                    w: w as f64,
                    h: h as f64,
                },
                cgimg,
            );
            CGContextRelease(ctx);

            super::unpremultiply_rgba_in_place(&mut rgba);
            super::compute_visible_bounds(w as u16, h as u16, &rgba)?;

            let sx = if ns_sz.width > 0.5 {
                w as f64 / ns_sz.width
            } else {
                1.0
            };
            let sy = if ns_sz.height > 0.5 {
                h as f64 / ns_sz.height
            } else {
                1.0
            };
            let hx = (hs.x * sx).round().clamp(0.0, (w - 1) as f64) as u16;
            let hy = (hs.y * sy).round().clamp(0.0, (h - 1) as f64) as u16;

            let (dw, dh, dhx, dhy, drgba) =
                super::downsample_cursor_to_max_dim(w as u16, h as u16, hx, hy, rgba);
            Some((dw, dh, dhx, dhy, drgba))
        }
    }
}

#[cfg(target_os = "macos")]
impl PlatformCursorBackend {
    fn new() -> Self {
        Self { last_hash: None }
    }

    fn invalidate_for_display_change(&mut self) {
        self.last_hash = None;
    }

    fn sample(&mut self) -> SampledCursor {
        let allow_hidden_bootstrap = self.last_hash.is_none();
        let Some((width, height, hot_x, hot_y, rgba)) =
            macos_cursor::extract_system_cursor_rgba(allow_hidden_bootstrap)
        else {
            return if self.last_hash.is_some() {
                SampledCursor::Unchanged
            } else {
                self.last_hash = Some(0);
                SampledCursor::Standard(StandardCursor::Default)
            };
        };

        let hash = hash_cursor_rgba(width, height, hot_x, hot_y, &rgba);
        if self.last_hash == Some(hash) {
            return SampledCursor::Unchanged;
        }
        self.last_hash = Some(hash);
        SampledCursor::CustomRgba {
            width,
            height,
            hot_x,
            hot_y,
            rgba,
        }
    }
}

// ============================================================================
// Linux 原生后端（运行时 dlopen libX11 + libXfixes，零编译期 C 头文件依赖）
// ============================================================================
#[cfg(target_os = "linux")]
mod linux_cursor {
    use super::SampledCursor;
    use libloading::Library;
    use my_remote_proto::StandardCursor;
    use std::ffi::{c_char, c_int, c_short, c_ulong, c_ushort, c_void, CStr};

    #[repr(C)]
    struct XFixesCursorImage {
        x: c_short,
        y: c_short,
        width: c_ushort,
        height: c_ushort,
        xhot: c_ushort,
        yhot: c_ushort,
        cursor_serial: c_ulong,
        pixels: *const c_ulong,
        atom: c_ulong,
        name: *const c_char,
    }

    type FnXOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    type FnXCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnXFree = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnXFixesGetCursorImage = unsafe extern "C" fn(*mut c_void) -> *mut XFixesCursorImage;

    pub struct LinuxCursorBackend {
        _x11: Option<Library>,
        _xfixes: Option<Library>,
        display: *mut c_void,
        fn_close: Option<FnXCloseDisplay>,
        fn_free: Option<FnXFree>,
        fn_get_img: Option<FnXFixesGetCursorImage>,
        last_serial: c_ulong,
    }

    unsafe impl Send for LinuxCursorBackend {}

    impl LinuxCursorBackend {
        pub fn new() -> Self {
            unsafe {
                let Ok(x11) = Library::new("libX11.so.6") else {
                    return Self::empty();
                };
                let Ok(xfixes) = Library::new("libXfixes.so.3") else {
                    return Self::empty();
                };
                let Ok(fn_open) = x11.get::<FnXOpenDisplay>(b"XOpenDisplay\0") else {
                    return Self::empty();
                };
                let Ok(fn_close) = x11.get::<FnXCloseDisplay>(b"XCloseDisplay\0").map(|s| *s) else {
                    return Self::empty();
                };
                let Ok(fn_free) = x11.get::<FnXFree>(b"XFree\0").map(|s| *s) else {
                    return Self::empty();
                };
                let Ok(fn_get_img) = xfixes
                    .get::<FnXFixesGetCursorImage>(b"XFixesGetCursorImage\0")
                    .map(|s| *s)
                else {
                    return Self::empty();
                };
                let display = fn_open(std::ptr::null());
                if display.is_null() {
                    return Self::empty();
                }
                Self {
                    _x11: Some(x11),
                    _xfixes: Some(xfixes),
                    display,
                    fn_close: Some(fn_close),
                    fn_free: Some(fn_free),
                    fn_get_img: Some(fn_get_img),
                    last_serial: 0,
                }
            }
        }

        fn empty() -> Self {
            Self {
                _x11: None,
                _xfixes: None,
                display: std::ptr::null_mut(),
                fn_close: None,
                fn_free: None,
                fn_get_img: None,
                last_serial: 0,
            }
        }

        pub fn invalidate_for_display_change(&mut self) {
            self.last_serial = 0;
        }

        pub fn sample(&mut self) -> SampledCursor {
            let (Some(fn_get), Some(fn_free)) = (self.fn_get_img, self.fn_free) else {
                return SampledCursor::Unchanged;
            };
            if self.display.is_null() {
                return SampledCursor::Unchanged;
            }
            unsafe {
                let img = fn_get(self.display);
                if img.is_null() {
                    return SampledCursor::Unchanged;
                }
                let serial = (*img).cursor_serial;
                if serial == self.last_serial && serial != 0 {
                    fn_free(img.cast());
                    return SampledCursor::Unchanged;
                }
                self.last_serial = serial;

                if !(*img).name.is_null() {
                    if let Ok(name) = CStr::from_ptr((*img).name).to_str() {
                        if let Some(std_kind) = map_x11_cursor_name(name) {
                            fn_free(img.cast());
                            return SampledCursor::Standard(std_kind);
                        }
                    }
                }

                let w = (*img).width;
                let h = (*img).height;
                let res = if w > 0
                    && h > 0
                    && w <= 256
                    && h <= 256
                    && !(*img).pixels.is_null()
                {
                    let count = (w as usize) * (h as usize);
                    let src = std::slice::from_raw_parts((*img).pixels, count);
                    let mut rgba = Vec::with_capacity(count * 4);
                    for &argb in src {
                        let p = argb as u32;
                        let a = ((p >> 24) & 0xFF) as u8;
                        let r = ((p >> 16) & 0xFF) as u8;
                        let g = ((p >> 8) & 0xFF) as u8;
                        let b = (p & 0xFF) as u8;
                        rgba.extend_from_slice(&[r, g, b, a]);
                    }
                    super::unpremultiply_cursor_rgba_if_needed(&mut rgba);
                    let (dw, dh, dhx, dhy, drgba) = super::downsample_cursor_to_max_dim(
                        w,
                        h,
                        (*img).xhot.min(w - 1),
                        (*img).yhot.min(h - 1),
                        rgba,
                    );
                    if super::compute_visible_bounds(dw, dh, &drgba).is_none() {
                        SampledCursor::Hidden
                    } else {
                        SampledCursor::CustomRgba {
                            width: dw,
                            height: dh,
                            hot_x: dhx,
                            hot_y: dhy,
                            rgba: drgba,
                        }
                    }
                } else {
                    SampledCursor::Standard(StandardCursor::Default)
                };
                fn_free(img.cast());
                res
            }
        }
    }

    impl Drop for LinuxCursorBackend {
        fn drop(&mut self) {
            if !self.display.is_null() {
                if let Some(fn_close) = self.fn_close {
                    unsafe {
                        fn_close(self.display);
                    }
                }
            }
        }
    }

    fn map_x11_cursor_name(name: &str) -> Option<StandardCursor> {
        match name {
            "left_ptr" | "default" | "arrow" => Some(StandardCursor::Default),
            "xterm" | "text" | "ibeam" => Some(StandardCursor::Text),
            "hand1" | "hand2" | "pointer" => Some(StandardCursor::Pointer),
            "watch" | "wait" => Some(StandardCursor::Wait),
            "left_ptr_watch" | "progress" => Some(StandardCursor::Progress),
            "crosshair" | "cross" | "tcross" => Some(StandardCursor::Crosshair),
            "fleur" | "move" | "all-scroll" => Some(StandardCursor::Move),
            "crossed_circle" | "not-allowed" | "no-drop" => Some(StandardCursor::NotAllowed),
            "question_arrow" | "help" => Some(StandardCursor::Help),
            "sb_h_double_arrow" | "ew-resize" | "col-resize" => Some(StandardCursor::ResizeEw),
            "sb_v_double_arrow" | "ns-resize" | "row-resize" => Some(StandardCursor::ResizeNs),
            "nwse-resize" | "size_fdiag" => Some(StandardCursor::ResizeNwse),
            "nesw-resize" | "size_bdiag" => Some(StandardCursor::ResizeNesw),
            "grab" | "openhand" => Some(StandardCursor::Grab),
            "grabbing" | "closedhand" => Some(StandardCursor::Grabbing),
            "vertical-text" => Some(StandardCursor::VerticalText),
            "zoom-in" => Some(StandardCursor::ZoomIn),
            "zoom-out" => Some(StandardCursor::ZoomOut),
            _ => None,
        }
    }
}

#[cfg(target_os = "linux")]
type PlatformCursorBackend = linux_cursor::LinuxCursorBackend;

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
struct PlatformCursorBackend;

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
impl PlatformCursorBackend {
    fn new() -> Self {
        Self
    }
    fn invalidate_for_display_change(&mut self) {}
    fn sample(&mut self) -> SampledCursor {
        SampledCursor::Unchanged
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_cursor_bitmap_roundtrip_and_cache_hit() {
        let mut rgba = vec![0u8; 16 * 16 * 4];
        for px in rgba.chunks_exact_mut(4) {
            px.copy_from_slice(&[255, 128, 32, 255]);
        }
        let id = hash_cursor_rgba(16, 16, 4, 4, &rgba);
        let compressed = zstd::bulk::compress(&rgba, 3).unwrap();

        let mut cache = RemoteCursorCache::new();
        let r1 = cache
            .apply(CursorShapeUpdate::CustomBitmap {
                id,
                width: 16,
                height: 16,
                hot_x: 4,
                hot_y: 4,
                rgba_zstd: compressed,
            })
            .unwrap();
        match r1 {
            ResolvedCursor::Custom(c) => {
                assert_eq!((c.width, c.height, c.hot_x, c.hot_y), (16, 16, 4, 4));
                assert_eq!(c.rgba, rgba);
            }
            _ => panic!("expected custom cursor"),
        }

        // 切到标准光标再切回缓存 ID，必须零像素传输秒命中
        let _ = cache.apply(CursorShapeUpdate::Standard(StandardCursor::Text)).unwrap();
        let r2 = cache.apply(CursorShapeUpdate::CachedCustom(id)).unwrap();
        match r2 {
            ResolvedCursor::Custom(c) => assert_eq!(c.id, id),
            _ => panic!("expected cached custom cursor hit"),
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_extracts_real_color_and_monochrome_cursors_cleanly() {
        use windows::Win32::UI::WindowsAndMessaging::*;
        for (name, idc) in [("IDC_ARROW", IDC_ARROW), ("IDC_IBEAM", IDC_IBEAM), ("IDC_HAND", IDC_HAND)] {
            let h = unsafe { LoadCursorW(None, idc) }.expect("LoadCursorW should succeed");
            let (w, h_px, hx, hy, rgba) =
                win_extract_hcursor_rgba(h).expect("win_extract_hcursor_rgba should succeed");
            let opaque_pixels = rgba.chunks_exact(4).filter(|p| p[3] > 0).count();
            println!(
                "[Win Extract {name}] {}x{} hot=({hx},{hy}) opaque_px={opaque_pixels}",
                w, h_px
            );
            assert!(w >= 16 && h_px >= 16);
            assert!(hx < w && hy < h_px);
            assert!(opaque_pixels > 0, "{name} 提取结果不应全透明");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_live_cursor_monitor_polls_cleanly() {
        use windows::Win32::UI::WindowsAndMessaging::*;
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        let raw_res = unsafe { GetCursorInfo(&mut ci) };
        println!(
            "[Win Cursor Raw] res={raw_res:?} flags={:?} hCursor={:?} pt=({}, {})",
            ci.flags, ci.hCursor, ci.ptScreenPos.x, ci.ptScreenPos.y
        );
        let mut mon = CursorMonitor::new();
        let first = mon.poll_change();
        println!(
            "[Win Cursor Monitor Verified] std_table={} initial={first:?}",
            mon.backend.standard_handles.len()
        );
        if raw_res.is_ok() {
            assert!(first.is_some(), "GetCursorInfo 成功时首次采样应识别当前光标形态");
            // 未切换时第二次采样必须返回 None（0 带宽）
            assert!(mon.poll_change().is_none());
        }
    }

    fn make_test_cursor(
        w: u16,
        h: u16,
        hot_x: u16,
        hot_y: u16,
        rect: Option<(u16, u16, u16, u16)>,
    ) -> DecodedCustomCursor {
        let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
        if let Some((x0, y0, x1, y1)) = rect {
            for y in y0..=y1.min(h - 1) {
                for x in x0..=x1.min(w - 1) {
                    let off = ((y as usize) * (w as usize) + (x as usize)) * 4;
                    rgba[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
                }
            }
        }
        let visible_bounds = compute_visible_bounds(w, h, &rgba);
        DecodedCustomCursor {
            id: 1,
            width: w,
            height: h,
            hot_x,
            hot_y,
            visible_bounds,
            rgba,
        }
    }

    #[test]
    fn custom_cursor_layout_prevents_giant_and_tiny_after_resolution_switch() {
        // 1. 远端切分辨率 5K 200% -> 2K 100% 后，至安盾/桌面应用仍残留旧 64×64 (200%) 光标：
        //    host_scale=1.0 时必须归回标准 32×32pt（绝不能暴涨成 64×64pt 巨大光标！）
        let stale_2x = make_test_cursor(64, 64, 12, 0, Some((0, 0, 33, 43)));
        let (sz, hot) = stale_2x.logical_layout(1.0).unwrap();
        assert!((sz[0] - 32.0).abs() < 0.01 && (sz[1] - 32.0).abs() < 0.01);
        assert!((hot[0] - 6.0).abs() < 0.01 && hot[1].abs() < 0.01);

        // 2. 远端 5K 200% 时，至安盾 VDI 下发未缩放 32×32 (1×) 光标：
        //    host_scale=2.0 时必须保持 32×32pt（绝不能被除以 2 压成 16×16pt 蚂蚁光标！）
        let unscaled_vdi = make_test_cursor(32, 32, 6, 0, Some((0, 0, 16, 21)));
        let (sz, hot) = unscaled_vdi.logical_layout(2.0).unwrap();
        assert!((sz[0] - 32.0).abs() < 0.01 && (sz[1] - 32.0).abs() < 0.01);
        assert!((hot[0] - 6.0).abs() < 0.01 && hot[1].abs() < 0.01);

        // 3. 1× VDI 指针被贴进 64×64 透明画布左上角 (0..32)：无论 host_scale=1.0 还是 2.0 均保持 1:1
        let padded_1x = make_test_cursor(64, 64, 0, 0, Some((0, 0, 11, 18)));
        for hs in [1.0, 2.0] {
            let (sz, _) = padded_1x.logical_layout(hs).unwrap();
            assert!((sz[0] - 64.0).abs() < 0.01 && (sz[1] - 64.0).abs() < 0.01);
        }

        // 4. 150% (48×48) 与 300% (96×96) 光标在不同 host_scale 下稳定归回 32×32pt
        let dpi150 = make_test_cursor(48, 48, 9, 0, Some((0, 0, 25, 32)));
        let (sz, hot) = dpi150.logical_layout(1.0).unwrap();
        assert!((sz[0] - 32.0).abs() < 0.01 && (hot[0] - 6.0).abs() < 0.01);

        let dpi300 = make_test_cursor(96, 96, 18, 0, Some((0, 0, 50, 65)));
        let (sz, hot) = dpi300.logical_layout(1.0).unwrap();
        assert!((sz[0] - 32.0).abs() < 0.01 && (hot[0] - 6.0).abs() < 0.01);

        // 5. 真正的 Photoshop 96×96 满幅居中画笔圆环保留画笔比例
        let brush = make_test_cursor(96, 96, 48, 48, Some((2, 2, 93, 93)));
        let (sz, hot) = brush.logical_layout(1.0).unwrap();
        assert!((sz[0] - 96.0).abs() < 0.01 && (hot[0] - 48.0).abs() < 0.01);

        // 6. 全透明空白光标不绘制
        let blank = make_test_cursor(32, 32, 0, 0, None);
        assert!(blank.logical_layout(1.0).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_extracts_live_system_cursor_with_valid_hotspot() {
        if let Some((w, h, hx, hy, rgba)) = macos_cursor::extract_system_cursor_rgba(true) {
            assert!(w >= 8 && h >= 8);
            assert!(hx < w && hy < h);
            assert_eq!(rgba.len(), (w as usize) * (h as usize) * 4);
            assert!(compute_visible_bounds(w, h, &rgba).is_some());
        }
    }

    #[test]
    fn premultiplied_unpremultiply_and_oversized_downsample_preserve_quality() {
        // 预乘半透明白边 (128,128,128,128) 还原为直通 (255,255,255,128)
        let mut premul = vec![128, 128, 128, 128, 255, 255, 255, 255];
        unpremultiply_cursor_rgba_if_needed(&mut premul);
        assert_eq!(&premul[0..4], &[255, 255, 255, 128]);
        assert_eq!(&premul[4..8], &[255, 255, 255, 255]);

        // 直通半透明白边 (255,255,255,128) 保持不变
        let mut straight = vec![255, 255, 255, 128];
        unpremultiply_cursor_rgba_if_needed(&mut straight);
        assert_eq!(&straight[0..4], &[255, 255, 255, 128]);

        // 192×192 超大光标平滑降至 96×96 且热点按比例缩放
        let big = vec![255u8; 192 * 192 * 4];
        let (dw, dh, hx, hy, out) = downsample_cursor_to_max_dim(192, 192, 40, 20, big);
        assert_eq!((dw, dh, hx, hy), (96, 96, 20, 10));
        assert_eq!(out.len(), 96 * 96 * 4);
        assert_eq!(&out[0..4], &[255, 255, 255, 255]);

        // macOS PremultipliedLast + ByteOrder32Big (4 << 12 = 0x4000) 黑底白边+半透明阴影像素校验：
        // 黑底 (0,0,0,255) 必须保持 Alpha=255 实心黑，绝不可退化为镂空透明！
        let mut mac_arrow = vec![
            0, 0, 0, 255, // 实心黑内部
            255, 255, 255, 255, // 实心白描边
            0, 0, 0, 64, // 半透明黑投影
            128, 128, 128, 128, // 50% 抗锯齿白边
        ];
        unpremultiply_rgba_in_place(&mut mac_arrow);
        assert_eq!(&mac_arrow[0..4], &[0, 0, 0, 255]);
        assert_eq!(&mac_arrow[4..8], &[255, 255, 255, 255]);
        assert_eq!(&mac_arrow[8..12], &[0, 0, 0, 64]);
        assert_eq!(&mac_arrow[12..16], &[255, 255, 255, 128]);
    }
}
