//! 跨平台低延迟硬件 H.264 编解码抽象层（Windows MF / macOS VideoToolbox / Linux NVENC & VA-API）
//!
//! 统一线协议格式：标准 Annex-B H.264 码流（`00 00 00 01` 起始码，IDR 帧自动附带 SPS+PPS，0 B 帧零重排延迟），
//! 任意两台 Windows / macOS / Linux 设备均可直接互通硬编硬解。

#[cfg(any(target_os = "linux", test))]
mod ffmpeg_packets;
pub mod sps_vui;
#[cfg(windows)]
pub mod windows_mf;
#[cfg(target_os = "macos")]
pub mod macos_vt;
#[cfg(target_os = "linux")]
pub mod linux_hw;

use anyhow::Result;
use rayon::prelude::*;

/// 标准硬件视频编码器的分辨率上限（兼容全平台 NVENC / AMD AMF / Intel QSV / Apple VideoToolbox / Windows DXVA H.264 Level 5.2）
/// Level 5.2 上限为 36,864 个宏块（9,437,184 像素，即 4096×2304 或 3840×2400），完整覆盖：
/// - 13.6" / 15" MacBook Air Retina (`3420×2214`)
/// - 14" / 16" MacBook Pro Retina (`3024×1964` / `3456×2234`)
/// - 标准 16:9 4K (`3840×2160`) 与 16:10 4K+ (`3840×2400`)
/// 仅当超过该上限（例如 5120×2880 5K 屏）时动态帧按 2× 盒式抗锯齿降至 2560×1440 保 60 FPS。
pub const MAX_H264_WIDTH: u32 = 4096;
pub const MAX_H264_HEIGHT: u32 = 2400;
pub const MAX_H264_PIXELS: u64 = 4096 * 2304;

/// 默认质量优先码控值（0..=100，88 在 AMD/NVENC/QSV/VideoToolbox 下对应约 QP 18~21，
/// 动态滚动文字清晰不发虚，同时依托长 GOP 在静止背景上依然保持极低码率）
pub const DEFAULT_VIDEO_QUALITY: u32 = 88;
/// 默认长 GOP 帧数（QUIC 可靠流不丢包，3600 帧 ≈ 60s，杜绝每 2 秒一次的巨型 IDR 关键帧流量尖峰）
pub const DEFAULT_GOP_FRAMES: u32 = 3600;

#[derive(Debug, Clone, Copy)]
pub struct VideoEncoderConfig {
    pub src_width: u32,
    pub src_height: u32,
    pub max_fps: u32,
    /// 配置给 H.264 编码器的目标码率 (bps)，各后端保留突发窗口。
    pub bitrate_bps: u32,
    /// 优先使用按目标码率调节的 VBR，供显式选择码率的会话使用。
    pub use_target_bitrate: bool,
    /// 质量优先目标 (0..=100)
    pub quality: u32,
    /// 长 GOP 关键帧间隔（帧数）
    pub gop_frames: u32,
}

impl VideoEncoderConfig {
    pub fn for_display(src_width: u32, src_height: u32) -> Self {
        let (enc_w, enc_h) = compute_encode_dimensions(src_width, src_height);
        Self {
            src_width,
            src_height,
            max_fps: 60,
            bitrate_bps: compute_target_bitrate_bps(enc_w, enc_h),
            use_target_bitrate: false,
            quality: DEFAULT_VIDEO_QUALITY,
            gop_frames: DEFAULT_GOP_FRAMES,
        }
    }
}

/// 解码输出的标准 NV12（BT.709 Limited Range）帧，直接送入跨平台 wgpu Y+UV 着色器
#[derive(Debug, Clone)]
pub struct Nv12Frame {
    pub width: u32,
    pub height: u32,
    pub y_stride: u32,
    pub uv_stride: u32,
    pub y_plane: Vec<u8>,
    pub uv_plane: Vec<u8>,
}

/// 编码输出的标准 Annex-B H.264 访问单元
#[derive(Debug, Clone)]
pub struct EncodedH264Frame {
    pub annex_b: Vec<u8>,
    pub is_keyframe: bool,
    pub width: u32,
    pub height: u32,
}

pub trait VideoEncoder: Send {
    fn backend_name(&self) -> String;
    fn encode_dimensions(&self) -> (u32, u32);
    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        src_w: u32,
        src_h: u32,
        timestamp_us: u64,
        force_keyframe: bool,
    ) -> Result<Option<EncodedH264Frame>>;
}

pub trait VideoDecoder: Send {
    fn backend_name(&self) -> String;
    fn configure_dimensions(&mut self, _width: u32, _height: u32) -> Result<()> {
        Ok(())
    }
    fn decode(&mut self, annex_b: &[u8], timestamp_us: u64) -> Result<Option<Nv12Frame>>;
}

/// 创建当前操作系统的硬件加速 H.264 编码器
pub fn create_video_encoder(cfg: VideoEncoderConfig) -> Result<Box<dyn VideoEncoder>> {
    #[cfg(windows)]
    {
        Ok(Box::new(windows_mf::MfH264Encoder::new(cfg)?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos_vt::VtH264Encoder::new(cfg)?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(linux_hw::LinuxH264Encoder::new(cfg)?))
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = cfg;
        anyhow::bail!("当前平台暂不支持硬件 H.264 编码")
    }
}

/// 创建当前操作系统的硬件加速 H.264 解码器
pub fn create_video_decoder() -> Result<Box<dyn VideoDecoder>> {
    #[cfg(windows)]
    {
        Ok(Box::new(windows_mf::MfH264Decoder::new()?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos_vt::VtH264Decoder::new()?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(linux_hw::LinuxH264Decoder::new()?))
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        anyhow::bail!("当前平台暂不支持硬件 H.264 解码")
    }
}

/// 计算合法偶数 H.264 编码尺寸；若源屏超过 Level 5.2 上限（如 5120×2880 5K），优先 2× 精确等比降至 2560×1440 保 60 FPS
pub fn compute_encode_dimensions(src_w: u32, src_h: u32) -> (u32, u32) {
    let mut w = src_w.max(64);
    let mut h = src_h.max(64);
    let exceeds = |cw: u32, ch: u32| {
        cw > MAX_H264_WIDTH
            || ch > MAX_H264_HEIGHT
            || u64::from(cw) * u64::from(ch) > MAX_H264_PIXELS
    };
    if exceeds(w, h) {
        if !exceeds(w / 2, h / 2) {
            w /= 2;
            h /= 2;
        } else {
            let scale_dim = (MAX_H264_WIDTH as f64 / w as f64)
                .min(MAX_H264_HEIGHT as f64 / h as f64);
            let scale_area =
                (MAX_H264_PIXELS as f64 / (w as f64 * h as f64)).sqrt();
            let scale = scale_dim.min(scale_area);
            w = (w as f64 * scale).floor() as u32;
            h = (h as f64 * scale).floor() as u32;
        }
    }
    // H.264 YUV 4:2:0 必须为偶数宽高
    w = (w & !1).max(64);
    h = (h & !1).max(64);
    (w, h)
}

/// 按编码像素量分配桌面友好型质量 VBR 码率预算（混合引擎下静止/微动为 0 bps，仅在大范围动态期间提供充足码率消除 16×16 宏块方框）
pub fn compute_target_bitrate_bps(enc_w: u32, enc_h: u32) -> u32 {
    let pixels = u64::from(enc_w) * u64::from(enc_h);
    if pixels <= 1920 * 1080 {
        12_000_000 // 12 Mbps (1080p)
    } else if pixels <= 2560 * 1600 {
        22_000_000 // 22 Mbps (2K)
    } else {
        36_000_000 // 36 Mbps (3K Retina / 4K)
    }
}

/// 多核并行 BGRA → NV12（BT.709 Limited Range），支持 1:1 尺寸、精确 2× 降采样与通用等比降采样
///
/// 系数与 GPU WGSL BT.709 解码矩阵严格互逆：
/// - `Y  = (( 47*R + 157*G +  16*B + 128) >> 8) + 16`
/// - `Cb = ((-26*R -  86*G + 112*B + 128) >> 8) + 128`
/// - `Cr = ((112*R - 102*G -  10*B + 128) >> 8) + 128`
pub fn bgra_to_nv12(
    bgra: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    nv12_out: &mut Vec<u8>,
) {
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let sw = src_w as usize;
    let sh = src_h as usize;
    let src_stride = sw * 4;
    let y_len = dw * dh;
    let uv_len = dw * (dh / 2);
    if nv12_out.len() != y_len + uv_len {
        nv12_out.resize(y_len + uv_len, 0);
    }

    let (y_plane, uv_plane) = nv12_out.split_at_mut(y_len);
    let exact_1x = dw <= sw && dh <= sh && (sw - dw) <= 1 && (sh - dh) <= 1;
    // 兼容奇数折半后再做偶数对齐的情形（例如 2214 / 2 = 1107 -> 偶数 1106，此时 sh - dw*2 == 2）
    let exact_2x = sw >= dw * 2 && sh >= dh * 2 && (sw - dw * 2) <= 3 && (sh - dh * 2) <= 3;

    // 每次并行处理 2 行 Y + 1 行交错 UV，彻底无锁且缓存友好
    y_plane
        .par_chunks_exact_mut(dw * 2)
        .zip(uv_plane.par_chunks_exact_mut(dw))
        .enumerate()
        .for_each(|(pair_y, (y_two_rows, uv_row))| {
            let (y_row0, y_row1) = y_two_rows.split_at_mut(dw);
            let dy0 = pair_y * 2;
            let dy1 = dy0 + 1;

            if exact_1x {
                let s0 = &bgra[dy0 * src_stride..dy0 * src_stride + dw * 4];
                let s1 = &bgra[dy1 * src_stride..dy1 * src_stride + dw * 4];
                for bx in 0..(dw / 2) {
                    let x0 = bx * 2;
                    let o0 = x0 * 4;
                    let o1 = o0 + 4;

                    let (b00, g00, r00) = (s0[o0] as i32, s0[o0 + 1] as i32, s0[o0 + 2] as i32);
                    let (b01, g01, r01) = (s0[o1] as i32, s0[o1 + 1] as i32, s0[o1 + 2] as i32);
                    let (b10, g10, r10) = (s1[o0] as i32, s1[o0 + 1] as i32, s1[o0 + 2] as i32);
                    let (b11, g11, r11) = (s1[o1] as i32, s1[o1 + 1] as i32, s1[o1 + 2] as i32);

                    y_row0[x0] = rgb_to_y709(r00, g00, b00);
                    y_row0[x0 + 1] = rgb_to_y709(r01, g01, b01);
                    y_row1[x0] = rgb_to_y709(r10, g10, b10);
                    y_row1[x0 + 1] = rgb_to_y709(r11, g11, b11);

                    let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
                    let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
                    let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;
                    let (u, v) = rgb_to_uv709(r_avg, g_avg, b_avg);
                    uv_row[x0] = u;
                    uv_row[x0 + 1] = v;
                }
            } else if exact_2x {
                // 5K (5120×2880) → 2K (2560×1440) 极速 2× 盒式降采样
                let r0_a = &bgra[(dy0 * 2) * src_stride..(dy0 * 2 + 1) * src_stride];
                let r0_b = &bgra[(dy0 * 2 + 1) * src_stride..(dy0 * 2 + 2) * src_stride];
                let r1_a = &bgra[(dy1 * 2) * src_stride..(dy1 * 2 + 1) * src_stride];
                let r1_b = &bgra[(dy1 * 2 + 1) * src_stride..(dy1 * 2 + 2) * src_stride];

                for bx in 0..(dw / 2) {
                    let x0 = bx * 2;
                    let sx0 = (x0 * 2) * 4;
                    let sx1 = ((x0 + 1) * 2) * 4;

                    let (r00, g00, b00) = box2x2(r0_a, r0_b, sx0);
                    let (r01, g01, b01) = box2x2(r0_a, r0_b, sx1);
                    let (r10, g10, b10) = box2x2(r1_a, r1_b, sx0);
                    let (r11, g11, b11) = box2x2(r1_a, r1_b, sx1);

                    y_row0[x0] = rgb_to_y709(r00, g00, b00);
                    y_row0[x0 + 1] = rgb_to_y709(r01, g01, b01);
                    y_row1[x0] = rgb_to_y709(r10, g10, b10);
                    y_row1[x0 + 1] = rgb_to_y709(r11, g11, b11);

                    let (u, v) = rgb_to_uv709(
                        (r00 + r01 + r10 + r11 + 2) >> 2,
                        (g00 + g01 + g10 + g11 + 2) >> 2,
                        (b00 + b01 + b10 + b11 + 2) >> 2,
                    );
                    uv_row[x0] = u;
                    uv_row[x0 + 1] = v;
                }
            } else {
                let sy0_a = ((dy0 * sh) / dh).min(sh - 1);
                let sy0_b = (sy0_a + usize::from(sh > dh)).min(sh - 1);
                let sy1_a = ((dy1 * sh) / dh).min(sh - 1);
                let sy1_b = (sy1_a + usize::from(sh > dh)).min(sh - 1);
                let s0_a = &bgra[sy0_a * src_stride..(sy0_a + 1) * src_stride];
                let s0_b = &bgra[sy0_b * src_stride..(sy0_b + 1) * src_stride];
                let s1_a = &bgra[sy1_a * src_stride..(sy1_a + 1) * src_stride];
                let s1_b = &bgra[sy1_b * src_stride..(sy1_b + 1) * src_stride];
                let step_x = if sw > dw { 4usize } else { 0usize };
                let max_off = (sw - 1) * 4;
                let sample2x2 = |ra: &[u8], rb: &[u8], ox: usize| -> (i32, i32, i32) {
                    let ox2 = (ox + step_x).min(max_off);
                    let b = ra[ox] as i32 + ra[ox2] as i32 + rb[ox] as i32 + rb[ox2] as i32;
                    let g = ra[ox + 1] as i32
                        + ra[ox2 + 1] as i32
                        + rb[ox + 1] as i32
                        + rb[ox2 + 1] as i32;
                    let r = ra[ox + 2] as i32
                        + ra[ox2 + 2] as i32
                        + rb[ox + 2] as i32
                        + rb[ox2 + 2] as i32;
                    ((r + 2) >> 2, (g + 2) >> 2, (b + 2) >> 2)
                };
                for bx in 0..(dw / 2) {
                    let x0 = bx * 2;
                    let sx0 = ((x0 * sw) / dw).min(sw - 1) * 4;
                    let sx1 = (((x0 + 1) * sw) / dw).min(sw - 1) * 4;

                    let (r00, g00, b00) = sample2x2(s0_a, s0_b, sx0);
                    let (r01, g01, b01) = sample2x2(s0_a, s0_b, sx1);
                    let (r10, g10, b10) = sample2x2(s1_a, s1_b, sx0);
                    let (r11, g11, b11) = sample2x2(s1_a, s1_b, sx1);

                    y_row0[x0] = rgb_to_y709(r00, g00, b00);
                    y_row0[x0 + 1] = rgb_to_y709(r01, g01, b01);
                    y_row1[x0] = rgb_to_y709(r10, g10, b10);
                    y_row1[x0 + 1] = rgb_to_y709(r11, g11, b11);

                    let (u, v) = rgb_to_uv709(
                        (r00 + r01 + r10 + r11 + 2) >> 2,
                        (g00 + g01 + g10 + g11 + 2) >> 2,
                        (b00 + b01 + b10 + b11 + 2) >> 2,
                    );
                    uv_row[x0] = u;
                    uv_row[x0 + 1] = v;
                }
            }
        });
}

#[inline(always)]
fn box2x2(row_a: &[u8], row_b: &[u8], off: usize) -> (i32, i32, i32) {
    let b = row_a[off] as i32
        + row_a[off + 4] as i32
        + row_b[off] as i32
        + row_b[off + 4] as i32;
    let g = row_a[off + 1] as i32
        + row_a[off + 5] as i32
        + row_b[off + 1] as i32
        + row_b[off + 5] as i32;
    let r = row_a[off + 2] as i32
        + row_a[off + 6] as i32
        + row_b[off + 2] as i32
        + row_b[off + 6] as i32;
    ((r + 2) >> 2, (g + 2) >> 2, (b + 2) >> 2)
}

#[inline(always)]
fn rgb_to_y709(r: i32, g: i32, b: i32) -> u8 {
    (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16).clamp(16, 235) as u8
}

#[inline(always)]
fn rgb_to_uv709(r: i32, g: i32, b: i32) -> (u8, u8) {
    let u = (((-26 * r - 86 * g + 112 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
    let v = (((112 * r - 102 * g - 10 * b + 128) >> 8) + 128).clamp(16, 240) as u8;
    (u, v)
}

/// 拆分 Annex-B H.264 字节流中的所有 NAL 单元切片（不含 `00 00 01` / `00 00 00 01` 起始码）
pub fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut i = 0usize;
    let mut nal_start: Option<usize> = None;

    while i + 2 < data.len() {
        let sc_len = if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            3
        } else if i + 3 < data.len()
            && data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 0
            && data[i + 3] == 1
        {
            4
        } else {
            0
        };

        if sc_len > 0 {
            if let Some(start) = nal_start {
                if i > start {
                    nals.push(&data[start..i]);
                }
            }
            i += sc_len;
            nal_start = Some(i);
        } else {
            i += 1;
        }
    }

    if let Some(start) = nal_start {
        if start < data.len() {
            nals.push(&data[start..]);
        }
    }
    nals
}

/// 检查 Annex-B 访问单元是否包含 IDR 关键帧（NAL type == 5）
pub fn annex_b_contains_idr(data: &[u8]) -> bool {
    split_annex_b_nals(data)
        .iter()
        .any(|nal| !nal.is_empty() && (nal[0] & 0x1F) == 5)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_dimensions_cap_5k_cleanly_to_2k() {
        assert_eq!(compute_encode_dimensions(2560, 1440), (2560, 1440));
        assert_eq!(compute_encode_dimensions(3420, 2214), (3420, 2214));
        assert_eq!(compute_encode_dimensions(3456, 2234), (3456, 2234));
        assert_eq!(compute_encode_dimensions(3840, 2160), (3840, 2160));
        assert_eq!(compute_encode_dimensions(3840, 2400), (3840, 2400));
        assert_eq!(compute_encode_dimensions(5120, 2880), (2560, 1440));
        assert_eq!(compute_encode_dimensions(1365, 767), (1364, 766));
    }

    #[test]
    fn bgra_to_nv12_neutral_gray_and_5k_downscale() {
        let mut bgra = vec![0u8; 4 * 4 * 4];
        for px in bgra.chunks_exact_mut(4) {
            px[0] = 128;
            px[1] = 128;
            px[2] = 128;
            px[3] = 255;
        }
        let mut nv12 = Vec::new();
        bgra_to_nv12(&bgra, 4, 4, 4, 4, &mut nv12);
        assert_eq!(nv12.len(), 16 + 8);
        assert!(nv12[..16].iter().all(|&y| (125..=127).contains(&y)));
        assert!(nv12[16..].iter().all(|&uv| uv == 128));

        // 2x downscale check
        let mut nv12_half = Vec::new();
        bgra_to_nv12(&bgra, 4, 4, 2, 2, &mut nv12_half);
        assert_eq!(nv12_half.len(), 4 + 2);
        assert!(nv12_half[4..].iter().all(|&uv| uv == 128));
    }
}
