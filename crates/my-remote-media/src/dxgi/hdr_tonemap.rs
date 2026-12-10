//! Windows HDR / scRGB FP16 → 标准 8-bit sRGB BGRA 色调映射与白电平查询

use std::mem::size_of;
use std::sync::OnceLock;
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
    DXGI_COLOR_SPACE_TYPE,
};

pub(super) const LINEAR_TO_SRGB_LUT_MAX: usize = 16_384;

/// 预计算 IEEE-754 binary16 (FP16) → 非负有限 `f32` 查表（256 KiB 常驻缓存，热路径零分支）：
/// scRGB 负值对应超 sRGB 广色域边界，直接钳制为 `0.0`；NaN 钳制为 `0.0`；+Inf 钳制为 `1000.0`。
pub(super) fn f16_to_f32_nonneg_lut() -> &'static [f32; 65_536] {
    static LUT: OnceLock<Box<[f32; 65_536]>> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = Box::new([0.0f32; 65_536]);
        for bits in 0u32..65_536u32 {
            let b = bits as u16;
            let sign = (b >> 15) & 1;
            if sign != 0 {
                table[bits as usize] = 0.0;
                continue;
            }
            let exp = ((b >> 10) & 0x1F) as i32;
            let mant = (b & 0x03FF) as u32;
            let val = if exp == 0 {
                if mant == 0 {
                    0.0
                } else {
                    (mant as f32) * (1.0 / 16_777_216.0)
                }
            } else if exp == 31 {
                if mant == 0 {
                    1000.0
                } else {
                    0.0
                }
            } else {
                let f_bits = (((exp - 15 + 127) as u32) << 23) | (mant << 13);
                f32::from_bits(f_bits)
            };
            table[bits as usize] = val;
        }
        table
    })
}

/// 预计算线性光 `[0.0, 1.0]` → IEC 61966-2-1 8-bit sRGB 查表（16 KiB 驻留 L1 缓存，全区间 ±0 LSB 精确）
pub(super) fn linear_to_srgb_u8_lut() -> &'static [u8; LINEAR_TO_SRGB_LUT_MAX + 1] {
    static LUT: OnceLock<[u8; LINEAR_TO_SRGB_LUT_MAX + 1]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0u8; LINEAR_TO_SRGB_LUT_MAX + 1];
        for (i, slot) in table.iter_mut().enumerate() {
            let linear = i as f64 / LINEAR_TO_SRGB_LUT_MAX as f64;
            let srgb = if linear <= 0.003_130_8 {
                linear * 12.92
            } else {
                1.055 * linear.powf(1.0 / 2.4) - 0.055
            };
            *slot = (srgb.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
        }
        table
    })
}

/// 将单像素 Windows DWM 线性 scRGB FP16 (`R16G16B16A16_FLOAT`) 转换为标准 8-bit sRGB BGRA：
/// - 按 Windows `DISPLAYCONFIG_SDR_WHITE_LEVEL` 倍率 (`sdr_white_scale = SDRWhiteLevel / 1000.0`) 还原白电平，
///   确保标准 SDR 桌面 UI（`[0.0, 1.0]`）100% 保真不发灰、不过曝；
/// - 对超出 SDR 峰值的真实 HDR 高光（`max_c > 1.0`）执行色相保持的等比压缩（`c / max_c`），避免单通道硬截断偏黄/偏青。
#[inline(always)]
pub(super) fn fp16_scrgb_pixel_to_bgra(
    src8: &[u8],
    inv_white: f32,
    f16_lut: &[f32; 65_536],
    srgb_lut: &[u8; LINEAR_TO_SRGB_LUT_MAX + 1],
) -> [u8; 4] {
    let r_bits = u16::from_le_bytes([src8[0], src8[1]]) as usize;
    let g_bits = u16::from_le_bytes([src8[2], src8[3]]) as usize;
    let b_bits = u16::from_le_bytes([src8[4], src8[5]]) as usize;

    let mut r = f16_lut[r_bits] * inv_white;
    let mut g = f16_lut[g_bits] * inv_white;
    let mut b = f16_lut[b_bits] * inv_white;

    let max_c = r.max(g).max(b);
    if max_c > 1.0 {
        let scale = 1.0 / max_c;
        r *= scale;
        g *= scale;
        b *= scale;
    }

    let scale_idx = LINEAR_TO_SRGB_LUT_MAX as f32;
    let ri = ((r * scale_idx) + 0.5) as usize;
    let gi = ((g * scale_idx) + 0.5) as usize;
    let bi = ((b * scale_idx) + 0.5) as usize;
    [
        srgb_lut[bi.min(LINEAR_TO_SRGB_LUT_MAX)],
        srgb_lut[gi.min(LINEAR_TO_SRGB_LUT_MAX)],
        srgb_lut[ri.min(LINEAR_TO_SRGB_LUT_MAX)],
        255,
    ]
}

#[inline]
pub(super) fn convert_fp16_row_to_bgra(
    src_row: &[u8],
    dst_row: &mut [u8],
    inv_white: f32,
    f16_lut: &[f32; 65_536],
    srgb_lut: &[u8; LINEAR_TO_SRGB_LUT_MAX + 1],
) {
    for (src_px, dst_px) in src_row.chunks_exact(8).zip(dst_row.chunks_exact_mut(4)) {
        let bgra = fp16_scrgb_pixel_to_bgra(src_px, inv_white, f16_lut, srgb_lut);
        dst_px.copy_from_slice(&bgra);
    }
}

fn wide_str_eq(a: &[u16], b: &[u16]) -> bool {
    let al = a.iter().position(|&c| c == 0).unwrap_or(a.len());
    let bl = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    al == bl
        && a[..al]
            .iter()
            .zip(&b[..bl])
            .all(|(&x, &y)| x.to_ascii_lowercase() == y.to_ascii_lowercase())
}

trait U16AsciiLower {
    fn to_ascii_lowercase(self) -> u16;
}

impl U16AsciiLower for u16 {
    #[inline]
    fn to_ascii_lowercase(self) -> u16 {
        if (b'A' as u16..=b'Z' as u16).contains(&self) {
            self + 32
        } else {
            self
        }
    }
}

/// 查询指定 GDI 显示器（如 `\\.\DISPLAY1`）当前的 Windows HDR「SDR 内容亮度」白电平倍率：
/// - `SDRWhiteLevel = 1000` 对应 80 nits（scRGB 1.0）；
/// - 例如滑块处于 240 nits 时返回 `3.0`，将 DWM scRGB 浮点值除以该倍率即可无损还原标准 SDR 亮度。
pub(super) fn query_sdr_white_scale(gdi_device_name: &[u16; 32]) -> f32 {
    unsafe {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count).0
            != 0
            || path_count == 0
        {
            return 1.0;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
        .0 != 0
        {
            return 1.0;
        }
        paths.truncate(path_count as usize);

        for path in &paths {
            let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut src_name.header) != 0 {
                continue;
            }
            if !wide_str_eq(&src_name.viewGdiDeviceName, gdi_device_name) {
                continue;
            }
            let mut sdr_white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                    size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                SDRWhiteLevel: 1000,
            };
            if DisplayConfigGetDeviceInfo(&mut sdr_white.header) == 0 && sdr_white.SDRWhiteLevel > 0
            {
                return (sdr_white.SDRWhiteLevel as f32 / 1000.0).clamp(0.5, 16.0);
            }
        }
        1.0
    }
}

pub(super) fn is_hdr_color_space(cs: DXGI_COLOR_SPACE_TYPE) -> bool {
    cs == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
        || cs == DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
}
