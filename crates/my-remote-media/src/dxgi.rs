use crate::win_desktop::sync_thread_to_input_desktop;
use crate::win_vdd::{self, VirtualDisplayGuard};
use crate::{CapturedFrame, ScreenCapturer};
use anyhow::{Context, Result};
use my_remote_proto::{DirtyRect, DisplayInputArea};
use rayon::prelude::*;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::core::Interface;
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::{
    Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
    Direct3D11::*,
    Dxgi::Common::*,
    Dxgi::*,
    Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetDeviceCaps,
        ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT,
        DESKTOPHORZRES, DESKTOPVERTRES, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, SRCCOPY,
    },
};
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorInfo, GetSystemMetrics, SendNotifyMessageW, CURSORINFO, CURSOR_SHOWING,
    HWND_BROADCAST, SC_MONITORPOWER, SM_CXSCREEN, SM_CYSCREEN, WM_SYSCOMMAND,
};

const LINEAR_TO_SRGB_LUT_MAX: usize = 16_384;

/// 预计算 IEEE-754 binary16 (FP16) → 非负有限 `f32` 查表（256 KiB 常驻缓存，热路径零分支）：
/// scRGB 负值对应超 sRGB 广色域边界，直接钳制为 `0.0`；NaN 钳制为 `0.0`；+Inf 钳制为 `1000.0`。
fn f16_to_f32_nonneg_lut() -> &'static [f32; 65_536] {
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
fn linear_to_srgb_u8_lut() -> &'static [u8; LINEAR_TO_SRGB_LUT_MAX + 1] {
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
fn fp16_scrgb_pixel_to_bgra(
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
fn convert_fp16_row_to_bgra(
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
fn query_sdr_white_scale(gdi_device_name: &[u16; 32]) -> f32 {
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

fn is_hdr_color_space(cs: DXGI_COLOR_SPACE_TYPE) -> bool {
    cs == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
        || cs == DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
}

fn create_staging_texture(
    device: &ID3D11Device,
    raw_w: u32,
    raw_h: u32,
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: raw_w,
        Height: raw_h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..Default::default()
    };
    let mut staging = None;
    unsafe {
        device.CreateTexture2D(&desc, None, Some(&mut staging))?;
    }
    staging.context("staging texture missing")
}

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

fn query_os_cursor_in_rect(rect: RECT) -> Option<(i32, i32)> {
    unsafe {
        let mut ci = CURSORINFO {
            cbSize: size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut ci).is_err() {
            return None;
        }
        let showing = (ci.flags.0 & CURSOR_SHOWING.0) != 0 && !ci.hCursor.is_invalid();
        if !showing {
            return None;
        }
        let x = ci.ptScreenPos.x;
        let y = ci.ptScreenPos.y;
        if x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom {
            Some((x, y))
        } else {
            None
        }
    }
}

struct DxgiCore {
    device: ID3D11Device,
    duplication: IDXGIOutputDuplication,
    rect: RECT,
    device_name: [u16; 32],
    adapter_name: String,
    is_software_adapter: bool,
    is_simulated_headless: bool,
    third_party_virtual_name: Option<String>,
    context: ID3D11DeviceContext,
    staging: ID3D11Texture2D,
    staging_format: DXGI_FORMAT,
    is_hdr: bool,
    sdr_white_scale: f32,
    last_white_level_check: Instant,
    width: u32,
    height: u32,
    rotation: DXGI_MODE_ROTATION,
    cursor_detector: BakedCursorDetector,
    first: bool,
}

/// 安全桌面 (`Winlogon` 锁屏 / 登录页 / UAC 弹窗) 与 DXGI 暂不可用时的 Win32 GDI `BitBlt` 采集兜底器
///
/// 在 `LocalSystem` 服务助手下，当采集线程通过 `SetThreadDesktop` 切入 `Winlogon` 安全桌面后，
/// `IDXGIOutputDuplication` 会被内核拒绝，但 GDI `GetDC(NULL) + BitBlt` 可直接稳定捕获锁屏与 UAC 界面！
struct GdiFallbackCapturer {
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits_ptr: *const u8,
    width: u32,
    height: u32,
}

// 实例由单一采集线程独占拥有并在 Drop 时统一释放 GDI 对象
unsafe impl Send for GdiFallbackCapturer {}

impl GdiFallbackCapturer {
    fn query_screen_dims() -> (u32, u32) {
        unsafe {
            let screen_dc = GetDC(None);
            let (mut w, mut h) = if !screen_dc.is_invalid() {
                let dw = GetDeviceCaps(Some(screen_dc), DESKTOPHORZRES);
                let dh = GetDeviceCaps(Some(screen_dc), DESKTOPVERTRES);
                let _ = ReleaseDC(None, screen_dc);
                (dw, dh)
            } else {
                (0, 0)
            };
            if w <= 0 || h <= 0 {
                w = GetSystemMetrics(SM_CXSCREEN);
                h = GetSystemMetrics(SM_CYSCREEN);
            }
            (w.max(0) as u32, h.max(0) as u32)
        }
    }

    fn new() -> Result<Self> {
        let (w, h) = Self::query_screen_dims();
        anyhow::ensure!(
            w >= 64 && h >= 64 && w <= 8192 && h <= 8192,
            "GDI 无法读取有效主屏尺寸 ({w}×{h})"
        );
        Self::new_with_size(w, h)
    }

    fn new_with_size(width: u32, height: u32) -> Result<Self> {
        unsafe {
            let screen_dc = GetDC(None);
            anyhow::ensure!(!screen_dc.is_invalid(), "GetDC(NULL) 失败");
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            let _ = ReleaseDC(None, screen_dc);
            anyhow::ensure!(!mem_dc.is_invalid(), "CreateCompatibleDC 失败");

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32), // Top-down BGRA，与 DXGI 像素布局完全一致
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut c_void = std::ptr::null_mut();
            let bitmap = match CreateDIBSection(
                Some(mem_dc),
                &bmi,
                DIB_RGB_COLORS,
                &mut bits,
                None,
                0,
            ) {
                Ok(bmp) if !bmp.is_invalid() && !bits.is_null() => bmp,
                Ok(bmp) => {
                    if !bmp.is_invalid() {
                        let _ = DeleteObject(HGDIOBJ(bmp.0));
                    }
                    let _ = DeleteDC(mem_dc);
                    anyhow::bail!("CreateDIBSection 返回空位图指针");
                }
                Err(e) => {
                    let _ = DeleteDC(mem_dc);
                    return Err(e.into());
                }
            };
            let old_obj = SelectObject(mem_dc, HGDIOBJ(bitmap.0));
            Ok(Self {
                mem_dc,
                bitmap,
                old_obj,
                bits_ptr: bits.cast::<u8>(),
                width,
                height,
            })
        }
    }

    fn capture_into(&mut self, dst: &mut Vec<u8>, include_layered: bool) -> Result<bool> {
        let (cur_w, cur_h) = Self::query_screen_dims();
        if cur_w >= 64
            && cur_h >= 64
            && cur_w <= 8192
            && cur_h <= 8192
            && (cur_w != self.width || cur_h != self.height)
        {
            *self = Self::new_with_size(cur_w, cur_h)?;
        }
        unsafe {
            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                return Ok(false);
            }
            // 普通桌面下仅用 SRCCOPY（不带 CAPTUREBLT），配合 WS_EX_LAYERED + WDA_EXCLUDEFROMCAPTURE
            // 确保即使回退至 GDI 采集也绝不录进本地隐私屏保遮罩窗；Winlogon 安全桌面保留 CAPTUREBLT。
            let rop = if include_layered {
                SRCCOPY | CAPTUREBLT
            } else {
                SRCCOPY
            };
            let blt_res = BitBlt(
                self.mem_dc,
                0,
                0,
                self.width as i32,
                self.height as i32,
                Some(screen_dc),
                0,
                0,
                rop,
            );
            let _ = ReleaseDC(None, screen_dc);
            if blt_res.is_err() {
                return Ok(false);
            }
            let len = (self.width as usize) * (self.height as usize) * 4;
            let src = std::slice::from_raw_parts(self.bits_ptr, len);
            // 若 BitBlt 读到整帧全 0x00000000（如显示器尚未唤醒或桌面切换过渡帧），直接跳过防闪黑
            if bytes_all_zero(src) {
                return Ok(false);
            }
            if dst.len() != len {
                dst.resize(len, 0);
            }
            dst.copy_from_slice(src);
            // GDI BitBlt 部分控件 Alpha 字节可能为 0，多线程并行置为 255 与 DXGI 帧语义完全一致
            dst.par_chunks_mut(65_536).for_each(|chunk| {
                for px in chunk.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            });
            Ok(true)
        }
    }
}

impl Drop for GdiFallbackCapturer {
    fn drop(&mut self) {
        unsafe {
            if !self.mem_dc.is_invalid() {
                if !self.old_obj.is_invalid() {
                    let _ = SelectObject(self.mem_dc, self.old_obj);
                }
                if !self.bitmap.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
                }
                let _ = DeleteDC(self.mem_dc);
            }
        }
    }
}

/// Duplicates the primary display, whose origin in Windows desktop coordinates is (0, 0).
/// 性能优化与锁屏/UAC 穿透：
/// - 正常桌面 (`Default`) 走 60 FPS DXGI Desktop Duplication + 持久复用 `bgra_cache` + 脏区局部回读；
/// - 锁屏 / 登录页 / UAC (`Winlogon` 安全桌面) 自动通过 `SetThreadDesktop` 切换并无缝降级至 GDI `BitBlt` 捕获；
/// - 解锁返回 `Default` 桌面后自动无断连切回 60 FPS DXGI 硬件采集；
/// - 拦截未初始化全零黑帧并在恢复期保留旧画面，彻底杜绝闪黑屏。
pub struct DxgiCapturer {
    output_name: Option<[u16; 32]>,
    dxgi: Option<DxgiCore>,
    gdi: Option<GdiFallbackCapturer>,
    width: u32,
    height: u32,
    has_valid_cache: bool,
    bgra_cache: Vec<u8>,
    on_secure_desktop: bool,
    last_dxgi_retry: Instant,
    dxgi_retry_backoff_ms: u64,
    last_gdi_frame: Option<Instant>,
    last_dxgi_error: Option<String>,
    auto_virtual_display: bool,
    vdd_guard: Option<VirtualDisplayGuard>,
    no_output_since: Option<Instant>,
    last_wake_pulse: Instant,
}

fn pulse_monitor_wake() {
    unsafe {
        let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        let _ = SendNotifyMessageW(
            HWND_BROADCAST,
            WM_SYSCOMMAND,
            WPARAM(SC_MONITORPOWER as usize),
            LPARAM(-1),
        );
    }
}

enum UpdateOutcome {
    Captured(u64, Vec<DirtyRect>),
    SkipBlank,
    ModeChanged,
}

#[inline]
fn bytes_all_zero(slice: &[u8]) -> bool {
    let (prefix, words, suffix) = unsafe { slice.align_to::<u64>() };
    prefix.iter().all(|&b| b == 0)
        && words.iter().all(|&w| w == 0)
        && suffix.iter().all(|&b| b == 0)
}

/// 快速检测已映射的 D3D11 表面是否全零（支持 4B/px BGRA8 与 8B/px FP16）：
/// - 正常 Windows DWM 合成帧首像素 Alpha 非零（BGRA8 为 `0xFF`，FP16 为 `0x3C00`），第 1 次 u64 比较即返回 `false`（~1ns）；
/// - 仅在 DXGI 刚重建或虚拟显示器/MPO 切换吐出未初始化全零黑表面时返回 `true`，杜绝闪黑帧！
unsafe fn mapped_surface_is_all_zero(
    ptr: *const u8,
    width: u32,
    height: u32,
    row_pitch: usize,
    bytes_per_pixel: usize,
) -> bool {
    let row_bytes = (width as usize) * bytes_per_pixel;
    for y in 0..(height as usize) {
        let row = std::slice::from_raw_parts(ptr.add(y * row_pitch), row_bytes);
        if !bytes_all_zero(row) {
            return false;
        }
    }
    true
}

fn attached_outputs() -> Result<Vec<(IDXGIAdapter1, IDXGIOutput, DXGI_OUTPUT_DESC)>> {
    let mut outputs = Vec::new();
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        for index in 0.. {
            let adapter = match factory.EnumAdapters1(index) {
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                result => result?,
            };
            for output_index in 0.. {
                let output = match adapter.EnumOutputs(output_index) {
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    result => result?,
                };
                let desc = output.GetDesc()?;
                let rect = desc.DesktopCoordinates;
                if desc.AttachedToDesktop.as_bool()
                    && rect.left < rect.right
                    && rect.top < rect.bottom
                {
                    outputs.push((adapter.clone(), output, desc));
                }
            }
        }
    }
    Ok(outputs)
}

pub fn has_attached_primary_output() -> bool {
    attached_outputs()
        .map(|list| {
            list.iter()
                .any(|(_, _, desc)| (desc.DesktopCoordinates.left, desc.DesktopCoordinates.top) == (0, 0))
        })
        .unwrap_or(false)
}

/// 检查当前是否存在真实的活动主显示器输出（排除无物理屏时 Windows 伪造的 13 FPS 模拟屏，以及独占主屏的第三方冲突虚拟屏）
pub fn has_real_attached_primary_output() -> bool {
    has_attached_primary_output() && !win_vdd::should_auto_replace_primary_with_parsec_vdd()
}

pub fn additional_displays() -> Result<Vec<([u16; 32], u32, u32)>> {
    let mut displays = Vec::new();
    for (_, _, desc) in attached_outputs()? {
        let rect = desc.DesktopCoordinates;
        if (rect.left, rect.top) != (0, 0) {
            displays.push((
                desc.DeviceName,
                (rect.right - rect.left) as u32,
                (rect.bottom - rect.top) as u32,
            ));
        }
    }
    Ok(displays)
}

impl DxgiCore {
    fn new(output_name: Option<[u16; 32]>) -> Result<Self> {
        let (adapter, output, desc) = attached_outputs()?
            .into_iter()
            .find(|(_, _, desc)| match output_name {
                Some(name) => {
                    desc.DeviceName == name
                        && (desc.DesktopCoordinates.left, desc.DesktopCoordinates.top) != (0, 0)
                }
                None => (desc.DesktopCoordinates.left, desc.DesktopCoordinates.top) == (0, 0),
            })
            .context("未发现可用的目标显示器")?;
        let rect = desc.DesktopCoordinates;
        unsafe {
            let (adapter_name, is_software_adapter) = adapter
                .GetDesc1()
                .ok()
                .map(|ad| {
                    let len = ad
                        .Description
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(ad.Description.len());
                    let name = String::from_utf16_lossy(&ad.Description[..len]);
                    let sw = (ad.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0
                        || ad.VendorId == 0x1414;
                    (name, sw)
                })
                .unwrap_or_else(|| ("Unknown".to_string(), false));
            let is_virtual_output = win_vdd::is_virtual_display_device_name(&desc.DeviceName);
            let third_party_virtual_name =
                win_vdd::third_party_virtual_display_name(&desc.DeviceName);
            let is_simulated_headless =
                !is_virtual_output && win_vdd::is_simulated_display_device_name(&desc.DeviceName);
            if is_simulated_headless {
                tracing::warn!(
                    "DXGI 采集输出正运行在 Windows 无头模拟屏 [{}] (约 13 FPS 且无 2K/4K)；启用 Parsec 虚拟屏后将自动切回 60fps 硬件渲染",
                    adapter_name
                );
            } else if let Some(ref third_name) = third_party_virtual_name {
                tracing::warn!(
                    "DXGI 采集输出正绑定在第三方虚拟屏 [{}] (render={})，第三方后台可能强行重置分辨率或每 5 秒触发 0x887A0026 中断",
                    third_name,
                    adapter_name
                );
            } else if is_software_adapter {
                tracing::warn!(
                    "DXGI 采集输出正运行在软件渲染适配器 [{}] (virtual={})，帧率与延迟可能受限；建议以管理员/系统服务运行以自动绑定物理 GPU",
                    adapter_name,
                    is_virtual_output
                );
            } else {
                tracing::info!(
                    "DXGI 桌面采集已绑定渲染适配器: {} (virtual={})",
                    adapter_name,
                    is_virtual_output
                );
            }
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = device.context("D3D11 device missing")?;
            let color_space = output
                .cast::<IDXGIOutput6>()
                .ok()
                .and_then(|o6| o6.GetDesc1().ok())
                .map(|d1| d1.ColorSpace)
                .unwrap_or(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709);
            let output_is_hdr = is_hdr_color_space(color_space);

            // 采集接口选择：
            // - HDR / Windows 11 ACM 显示器使用 DXGI 1.5 `DuplicateOutput1` 请求 `R16G16B16A16_FLOAT` 原生线性 scRGB，避免过曝发白；
            // - 普通 SDR 显示器（含 ParsecVDA 等 IddCx 虚拟屏）直走经典 `IDXGIOutput1::DuplicateOutput` 60fps 零协商快路径，
            //   仅当失败时再回退 `DuplicateOutput1`。
            let duplication = if output_is_hdr {
                if let Ok(output5) = output.cast::<IDXGIOutput5>() {
                    let preferred = [
                        DXGI_FORMAT_R16G16B16A16_FLOAT,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                    ];
                    match output5.DuplicateOutput1(&device, 0, &preferred) {
                        Ok(dupl) => dupl,
                        Err(e) => {
                            tracing::debug!(
                                "HDR DuplicateOutput1 失败 ({e:?})，回退至 IDXGIOutput1::DuplicateOutput"
                            );
                            output
                                .cast::<IDXGIOutput1>()?
                                .DuplicateOutput(&device)
                                .context("DuplicateOutput 失败")?
                        }
                    }
                } else {
                    output
                        .cast::<IDXGIOutput1>()?
                        .DuplicateOutput(&device)
                        .context("DuplicateOutput 失败")?
                }
            } else {
                match output.cast::<IDXGIOutput1>()?.DuplicateOutput(&device) {
                    Ok(dupl) => dupl,
                    Err(e) => {
                        if let Ok(output5) = output.cast::<IDXGIOutput5>() {
                            let preferred = [
                                DXGI_FORMAT_B8G8R8A8_UNORM,
                                DXGI_FORMAT_R16G16B16A16_FLOAT,
                            ];
                            output5
                                .DuplicateOutput1(&device, 0, &preferred)
                                .with_context(|| format!("DuplicateOutput ({e:?}) 与 DuplicateOutput1 均失败"))?
                        } else {
                            return Err(e).context("DuplicateOutput 失败");
                        }
                    }
                }
            };
            let mode = duplication.GetDesc();
            let width = (rect.right - rect.left) as u32;
            let height = (rect.bottom - rect.top) as u32;
            let sideways = matches!(
                mode.Rotation,
                DXGI_MODE_ROTATION_ROTATE90 | DXGI_MODE_ROTATION_ROTATE270
            );
            let (raw_w, raw_h) = if sideways {
                (height, width)
            } else {
                (width, height)
            };
            let initial_format = if output_is_hdr
                || mode.ModeDesc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT
            {
                DXGI_FORMAT_R16G16B16A16_FLOAT
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            };
            let staging = create_staging_texture(&device, raw_w, raw_h, initial_format)?;
            let sdr_white_scale = if output_is_hdr || initial_format == DXGI_FORMAT_R16G16B16A16_FLOAT
            {
                let scale = query_sdr_white_scale(&desc.DeviceName);
                tracing::info!(
                    "检测到 Windows HDR / 广色域输出 (ColorSpace={:?}, SDR白电平={:.0} nits / {:.2}x)，已启用 FP16 scRGB → SDR 自动色调映射",
                    color_space,
                    scale * 80.0,
                    scale
                );
                scale
            } else {
                1.0
            };
            return Ok(Self {
                device,
                duplication,
                rect,
                device_name: desc.DeviceName,
                adapter_name,
                is_software_adapter,
                is_simulated_headless,
                third_party_virtual_name,
                context: context.context("D3D11 context missing")?,
                staging,
                staging_format: initial_format,
                is_hdr: output_is_hdr || initial_format == DXGI_FORMAT_R16G16B16A16_FLOAT,
                sdr_white_scale,
                last_white_level_check: Instant::now(),
                width,
                height,
                rotation: mode.Rotation,
                cursor_detector: BakedCursorDetector::new(
                    is_virtual_output || is_software_adapter || is_simulated_headless,
                ),
                first: true,
            });
        }
    }

    fn update_pointer_baking_state(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) {
        let prev = self.cursor_detector.is_baked();
        let os_pos = if info.LastMouseUpdateTime == 0 || !info.PointerPosition.Visible.as_bool() {
            if info.LastPresentTime != 0 {
                query_os_cursor_in_rect(self.rect)
            } else {
                None
            }
        } else {
            None
        };
        let now = self.cursor_detector.on_frame(
            info.LastPresentTime,
            info.LastMouseUpdateTime,
            info.PointerPosition.Visible.as_bool(),
            os_pos,
        );
        if now != prev {
            tracing::info!(
                "DXGI 输出光标合成状态切换: baked_in_frame={} (rect={}..{},{}..{})",
                now,
                self.rect.left,
                self.rect.right,
                self.rect.top,
                self.rect.bottom
            );
        }
    }

    fn damage(&self, bytes: u32) -> Result<Vec<DirtyRect>> {
        if self.first || bytes == 0 || self.rotation != DXGI_MODE_ROTATION_IDENTITY {
            return Ok(Vec::new());
        }
        let mut dirty = vec![RECT::default(); (bytes as usize).div_ceil(size_of::<RECT>())];
        let mut moved = vec![
            DXGI_OUTDUPL_MOVE_RECT::default();
            (bytes as usize).div_ceil(size_of::<DXGI_OUTDUPL_MOVE_RECT>())
        ];
        let (mut d, mut m) = (0, 0);
        unsafe {
            self.duplication
                .GetFrameDirtyRects(bytes, dirty.as_mut_ptr(), &mut d)?;
            self.duplication
                .GetFrameMoveRects(bytes, moved.as_mut_ptr(), &mut m)?;
        }
        dirty.truncate(d as usize / size_of::<RECT>());
        dirty.extend(
            moved
                .iter()
                .take(m as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>())
                .map(|r| r.DestinationRect),
        );
        Ok(dirty
            .into_iter()
            .filter_map(|r| {
                let x = r.left.max(0) as u32;
                let y = r.top.max(0) as u32;
                let right = (r.right.max(0) as u32).min(self.width);
                let bottom = (r.bottom.max(0) as u32).min(self.height);
                if right > x && bottom > y {
                    Some(DirtyRect {
                        x,
                        y,
                        width: right - x,
                        height: bottom - y,
                    })
                } else {
                    None
                }
            })
            .collect())
    }

    fn update_cache_from_resource(
        &mut self,
        resource: IDXGIResource,
        info: DXGI_OUTDUPL_FRAME_INFO,
        bgra_cache: &mut [u8],
        has_valid_cache: &mut bool,
    ) -> Result<UpdateOutcome> {
        let dirty_rects = self.damage(info.TotalMetadataBufferSize)?;
        let texture: ID3D11Texture2D = resource.cast()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        let mut staging_desc = D3D11_TEXTURE2D_DESC::default();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();

        let total_pixels = (self.width as u64) * (self.height as u64);
        let dirty_pixels: u64 = dirty_rects
            .iter()
            .map(|r| u64::from(r.width) * u64::from(r.height))
            .sum();
        let identity_rot = matches!(
            self.rotation,
            DXGI_MODE_ROTATION_IDENTITY | DXGI_MODE_ROTATION_UNSPECIFIED
        );
        let mut use_partial = !self.first
            && *has_valid_cache
            && identity_rot
            && !dirty_rects.is_empty()
            && dirty_rects.len() <= 64
            && dirty_pixels * 100 < total_pixels * 55;

        unsafe {
            texture.GetDesc(&mut desc);
            self.staging.GetDesc(&mut staging_desc);
            if desc.Width != staging_desc.Width || desc.Height != staging_desc.Height {
                tracing::info!(
                    "检测到 DXGI 显示模式变化 ({}×{} -> {}×{})，准备无断连热重建采集器...",
                    staging_desc.Width,
                    staging_desc.Height,
                    desc.Width,
                    desc.Height
                );
                return Ok(UpdateOutcome::ModeChanged);
            }
            if desc.Format != staging_desc.Format {
                if matches!(
                    desc.Format,
                    DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R16G16B16A16_FLOAT
                ) {
                    tracing::info!(
                        "检测到 DXGI 帧像素格式变化 ({:?} -> {:?})，原地重建暂存纹理",
                        staging_desc.Format,
                        desc.Format
                    );
                    self.staging =
                        create_staging_texture(&self.device, desc.Width, desc.Height, desc.Format)?;
                    self.staging_format = desc.Format;
                    self.is_hdr = desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT;
                    if self.is_hdr {
                        self.sdr_white_scale = query_sdr_white_scale(&self.device_name);
                        self.last_white_level_check = Instant::now();
                    }
                    use_partial = false;
                } else {
                    tracing::info!(
                        "检测到不支持的 DXGI 帧格式 ({:?})，准备重建采集器...",
                        desc.Format
                    );
                    return Ok(UpdateOutcome::ModeChanged);
                }
            }

            let is_fp16 = self.staging_format == DXGI_FORMAT_R16G16B16A16_FLOAT;
            if is_fp16 && self.last_white_level_check.elapsed() >= Duration::from_secs(1) {
                self.sdr_white_scale = query_sdr_white_scale(&self.device_name);
                self.last_white_level_check = Instant::now();
            }

            if use_partial {
                for r in &dirty_rects {
                    let src_box = D3D11_BOX {
                        left: r.x,
                        top: r.y,
                        front: 0,
                        right: r.x + r.width,
                        bottom: r.y + r.height,
                        back: 1,
                    };
                    self.context.CopySubresourceRegion(
                        &self.staging,
                        0,
                        r.x,
                        r.y,
                        0,
                        &texture,
                        0,
                        Some(&src_box),
                    );
                }
            } else {
                self.context.CopyResource(&self.staging, &texture);
            }

            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;

            let src_bpp = if is_fp16 { 8usize } else { 4usize };
            // 全帧拷贝时拦截未初始化全零表面（DXGI 重建首帧 LastPresentTime==0 或虚拟屏/MPO 过渡帧常为全 0x00000000）
            if !use_partial
                && mapped_surface_is_all_zero(
                    mapped.pData.cast::<u8>(),
                    desc.Width,
                    desc.Height,
                    mapped.RowPitch as usize,
                    src_bpp,
                )
            {
                self.context.Unmap(&self.staging, 0);
                tracing::debug!(
                    "已拦截 DXGI 未初始化全零黑帧 (first={}, last_present={}, accum={})",
                    self.first,
                    info.LastPresentTime,
                    info.AccumulatedFrames
                );
                return Ok(UpdateOutcome::SkipBlank);
            }

            let dst_stride = (self.width as usize) * 4;
            if is_fp16 {
                let f16_lut = f16_to_f32_nonneg_lut();
                let srgb_lut = linear_to_srgb_u8_lut();
                let inv_white = 1.0 / self.sdr_white_scale.max(0.5);
                let src_base = mapped.pData.cast::<u8>();
                let src_pitch = mapped.RowPitch as usize;

                if use_partial {
                    for r in &dirty_rects {
                        let row_px = r.width as usize;
                        let src_x_off = (r.x as usize) * 8;
                        let dst_x_off = (r.x as usize) * 4;
                        for dy in 0..(r.height as usize) {
                            let y = (r.y as usize) + dy;
                            let src_row = std::slice::from_raw_parts(
                                src_base.add(y * src_pitch + src_x_off),
                                row_px * 8,
                            );
                            let dst_start = y * dst_stride + dst_x_off;
                            convert_fp16_row_to_bgra(
                                src_row,
                                &mut bgra_cache[dst_start..dst_start + row_px * 4],
                                inv_white,
                                f16_lut,
                                srgb_lut,
                            );
                        }
                    }
                } else if identity_rot {
                    let row_src_bytes = (desc.Width as usize) * 8;
                    let total_src_bytes = src_pitch * (desc.Height as usize);
                    let src_all = std::slice::from_raw_parts(src_base, total_src_bytes);
                    bgra_cache
                        .par_chunks_exact_mut(dst_stride)
                        .enumerate()
                        .for_each(|(y, dst_row)| {
                            let off = y * src_pitch;
                            let src_row = &src_all[off..off + row_src_bytes];
                            convert_fp16_row_to_bgra(src_row, dst_row, inv_white, f16_lut, srgb_lut);
                        });
                } else {
                    for y in 0..desc.Height as usize {
                        let row = std::slice::from_raw_parts(
                            src_base.add(y * src_pitch),
                            (desc.Width as usize) * 8,
                        );
                        for (x, pixel) in row.chunks_exact(8).enumerate() {
                            let (dx, dy) = match self.rotation {
                                DXGI_MODE_ROTATION_ROTATE90 => (self.width as usize - 1 - y, x),
                                DXGI_MODE_ROTATION_ROTATE270 => (y, self.height as usize - 1 - x),
                                _ => (self.width as usize - 1 - x, self.height as usize - 1 - y),
                            };
                            let start = (dy * self.width as usize + dx) * 4;
                            let bgra =
                                fp16_scrgb_pixel_to_bgra(pixel, inv_white, f16_lut, srgb_lut);
                            bgra_cache[start..start + 4].copy_from_slice(&bgra);
                        }
                    }
                }
            } else if use_partial {
                for r in &dirty_rects {
                    let row_bytes = (r.width as usize) * 4;
                    let x_off = (r.x as usize) * 4;
                    for dy in 0..(r.height as usize) {
                        let y = (r.y as usize) + dy;
                        let src_row = std::slice::from_raw_parts(
                            mapped
                                .pData
                                .cast::<u8>()
                                .add(y * mapped.RowPitch as usize + x_off),
                            row_bytes,
                        );
                        let dst_start = y * dst_stride + x_off;
                        bgra_cache[dst_start..dst_start + row_bytes].copy_from_slice(src_row);
                    }
                }
            } else if identity_rot {
                let row_bytes = (desc.Width as usize) * 4;
                if mapped.RowPitch as usize == row_bytes {
                    let full = std::slice::from_raw_parts(
                        mapped.pData.cast::<u8>(),
                        row_bytes * desc.Height as usize,
                    );
                    bgra_cache.copy_from_slice(full);
                } else {
                    for y in 0..desc.Height as usize {
                        let row = std::slice::from_raw_parts(
                            mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize),
                            row_bytes,
                        );
                        let start = y * row_bytes;
                        bgra_cache[start..start + row_bytes].copy_from_slice(row);
                    }
                }
            } else {
                for y in 0..desc.Height as usize {
                    let row = std::slice::from_raw_parts(
                        mapped.pData.cast::<u8>().add(y * mapped.RowPitch as usize),
                        desc.Width as usize * 4,
                    );
                    for (x, pixel) in row.chunks_exact(4).enumerate() {
                        let (dx, dy) = match self.rotation {
                            DXGI_MODE_ROTATION_ROTATE90 => (self.width as usize - 1 - y, x),
                            DXGI_MODE_ROTATION_ROTATE270 => (y, self.height as usize - 1 - x),
                            _ => (self.width as usize - 1 - x, self.height as usize - 1 - y),
                        };
                        let start = (dy * self.width as usize + dx) * 4;
                        bgra_cache[start..start + 4].copy_from_slice(pixel);
                    }
                }
            }
            self.context.Unmap(&self.staging, 0);
        }
        self.first = false;
        *has_valid_cache = true;
        let ts = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as u64;
        Ok(UpdateOutcome::Captured(ts, dirty_rects))
    }
}

impl DxgiCapturer {
    pub fn new() -> Result<Self> {
        Self::new_with_virtual_display(true)
    }

    pub fn new_with_virtual_display(auto_virtual_display: bool) -> Result<Self> {
        let desk = sync_thread_to_input_desktop();
        let on_secure = desk.as_ref().map(|d| d.is_secure).unwrap_or(false);
        let mut vdd_guard: Option<VirtualDisplayGuard> = None;
        let mut initial_dxgi_err: Option<String> = None;

        if !on_secure {
            // 物理显示器全断开/关机时：
            // 1) Windows 往往伪造 FORCED_AVAILABILITY 模拟屏 (1024×768 / ~13 FPS / 无 2K/4K)；
            // 2) 或者第三方远控（如 UU 远程 GameViewer / ToDesk / Oray）残留其虚拟屏并每 5 秒强行锁回分辨率 + 触发 0x887A0026；
            // 若已开启无头虚拟屏自动兜底且 Parsec VDD 就绪，立即切入本程序可控的 60fps 硬件虚拟屏！
            if auto_virtual_display
                && !win_vdd::is_driver_reload_in_progress()
                && win_vdd::query_driver_status().is_ready()
                && win_vdd::should_auto_replace_primary_with_parsec_vdd()
            {
                let reason = if win_vdd::is_primary_display_third_party_virtual_only() {
                    "检测到远端无真实物理屏且主屏正被第三方虚拟屏占据（可能导致分辨率被强行锁回及 5 秒中断）"
                } else {
                    "检测到远端仅存在 Windows 无头模拟屏（约 13 FPS 且无 2K/4K）"
                };
                tracing::info!("{reason}，正在自动挂载并切换至 Parsec 60fps 虚拟显示器...");
                match win_vdd::plug_in_and_activate_primary() {
                    Ok(guard) => {
                        vdd_guard = Some(guard);
                        for _ in 0..25 {
                            match DxgiCore::new(None) {
                                Ok(core)
                                    if !core.is_simulated_headless
                                        && core.third_party_virtual_name.is_none() =>
                                {
                                    tracing::info!(
                                        "Parsec 虚拟显示器已接管主屏 ({}×{})，已切入 60fps DXGI 采集",
                                        core.width,
                                        core.height
                                    );
                                    return Ok(Self::from_dxgi_core(
                                        core,
                                        None,
                                        auto_virtual_display,
                                        vdd_guard,
                                    ));
                                }
                                Ok(_) => {
                                    std::thread::sleep(Duration::from_millis(100));
                                }
                                Err(e) => {
                                    initial_dxgi_err = Some(format!("{e:#}"));
                                    std::thread::sleep(Duration::from_millis(100));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("替换模拟屏/第三方虚拟屏挂载 Parsec 虚拟显示器失败: {e:#}");
                    }
                }
            }

            match DxgiCore::new(None) {
                Ok(core) => {
                    return Ok(Self::from_dxgi_core(
                        core,
                        None,
                        auto_virtual_display,
                        vdd_guard,
                    ));
                }
                Err(e) => {
                    initial_dxgi_err = Some(format!("{e:#}"));
                }
            }
            // 若物理显示器刚从 DPMS 息屏唤醒，先短暂等待 300ms 避免误挂载虚拟屏
            if !has_real_attached_primary_output() {
                for _ in 0..3 {
                    std::thread::sleep(Duration::from_millis(100));
                    if let Ok(core) = DxgiCore::new(None) {
                        if !core.is_simulated_headless && core.third_party_virtual_name.is_none() {
                            return Ok(Self::from_dxgi_core(
                                core,
                                None,
                                auto_virtual_display,
                                vdd_guard,
                            ));
                        }
                    }
                }
            }
            // 物理关屏 / DP 断开 / 无头主机：自动挂载 Parsec 虚拟显示器并等待 Windows 激活输出
            if !has_real_attached_primary_output()
                && auto_virtual_display
                && !win_vdd::is_driver_reload_in_progress()
                && vdd_guard.is_none()
                && win_vdd::query_driver_status().is_ready()
            {
                tracing::info!("未检测到活动物理显示器，正在自动挂载 Parsec 虚拟显示器以防止黑屏...");
                match win_vdd::plug_in_and_activate_primary() {
                    Ok(guard) => {
                        vdd_guard = Some(guard);
                        for _ in 0..25 {
                            std::thread::sleep(Duration::from_millis(100));
                            match DxgiCore::new(None) {
                                Ok(core) => {
                                    tracing::info!(
                                        "Parsec 虚拟显示器已就绪 ({}×{})，已切入 60fps DXGI 采集",
                                        core.width,
                                        core.height
                                    );
                                    return Ok(Self::from_dxgi_core(
                                        core,
                                        None,
                                        auto_virtual_display,
                                        vdd_guard,
                                    ));
                                }
                                Err(e) => {
                                    initial_dxgi_err = Some(format!("{e:#}"));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("自动挂载 Parsec 虚拟显示器失败: {e:#}");
                    }
                }
            }
        }

        // 当前处于 Winlogon 锁屏/登录页/UAC 或 DXGI 暂不可用：走 GDI BitBlt 兜底，支持锁屏直接连接；
        // 若锁屏无头且 GDI 也无有效屏幕，同样自动尝试挂载虚拟屏后重试！
        let gdi = match GdiFallbackCapturer::new() {
            Ok(g) => g,
            Err(first_err) => {
                if vdd_guard.is_none()
                    && auto_virtual_display
                    && !win_vdd::is_driver_reload_in_progress()
                    && win_vdd::query_driver_status().is_ready()
                {
                    if let Ok(guard) = win_vdd::plug_in_and_activate_primary() {
                        vdd_guard = Some(guard);
                        for _ in 0..25 {
                            std::thread::sleep(Duration::from_millis(100));
                            if !on_secure {
                                match DxgiCore::new(None) {
                                    Ok(core) => {
                                        return Ok(Self::from_dxgi_core(
                                            core,
                                            None,
                                            auto_virtual_display,
                                            vdd_guard,
                                        ));
                                    }
                                    Err(e) => {
                                        initial_dxgi_err = Some(format!("{e:#}"));
                                    }
                                }
                            }
                            if let Ok(g) = GdiFallbackCapturer::new() {
                                let w = g.width;
                                let h = g.height;
                                return Ok(Self {
                                    output_name: None,
                                    dxgi: None,
                                    gdi: Some(g),
                                    width: w,
                                    height: h,
                                    has_valid_cache: false,
                                    bgra_cache: vec![0u8; (w as usize) * (h as usize) * 4],
                                    on_secure_desktop: on_secure,
                                    last_dxgi_retry: Instant::now(),
                                    dxgi_retry_backoff_ms: 250,
                                    last_gdi_frame: None,
                                    last_dxgi_error: if on_secure {
                                        None
                                    } else {
                                        initial_dxgi_err.or_else(|| Some("DXGI 初始化暂不可用".to_string()))
                                    },
                                    auto_virtual_display,
                                    vdd_guard,
                                    no_output_since: None,
                                    last_wake_pulse: Instant::now(),
                                });
                            }
                        }
                    }
                }
                return Err(first_err).context(
                    "DXGI 与 GDI 桌面采集均不可用（若远端已关闭显示器或无显示器，请在被控端设置页安装虚拟显示器驱动；若处于锁屏/登录页，请安装 Windows 系统服务）",
                );
            }
        };
        let w = gdi.width;
        let h = gdi.height;
        tracing::info!(
            "桌面采集以 GDI 安全桌面模式启动 ({}×{}, secure={})，解锁返回普通桌面后将自动切回 60fps DXGI",
            w,
            h,
            on_secure
        );
        Ok(Self {
            output_name: None,
            dxgi: None,
            gdi: Some(gdi),
            width: w,
            height: h,
            has_valid_cache: false,
            bgra_cache: vec![0u8; (w as usize) * (h as usize) * 4],
            on_secure_desktop: on_secure,
            last_dxgi_retry: Instant::now(),
            dxgi_retry_backoff_ms: 250,
            last_gdi_frame: None,
            last_dxgi_error: if on_secure {
                None
            } else {
                initial_dxgi_err.or_else(|| Some("DXGI 硬件采集初始化失败".to_string()))
            },
            auto_virtual_display,
            vdd_guard,
            no_output_since: None,
            last_wake_pulse: Instant::now(),
        })
    }

    fn from_dxgi_core(
        core: DxgiCore,
        output_name: Option<[u16; 32]>,
        auto_virtual_display: bool,
        vdd_guard: Option<VirtualDisplayGuard>,
    ) -> Self {
        let w = core.width;
        let h = core.height;
        Self {
            output_name,
            dxgi: Some(core),
            gdi: None,
            width: w,
            height: h,
            has_valid_cache: false,
            bgra_cache: vec![0u8; (w as usize) * (h as usize) * 4],
            on_secure_desktop: false,
            last_dxgi_retry: Instant::now(),
            dxgi_retry_backoff_ms: 250,
            last_gdi_frame: None,
            last_dxgi_error: None,
            auto_virtual_display,
            vdd_guard,
            no_output_since: None,
            last_wake_pulse: Instant::now(),
        }
    }

    pub fn for_display(output_name: [u16; 32]) -> Result<Self> {
        let desktop = sync_thread_to_input_desktop();
        anyhow::ensure!(
            !desktop.as_ref().is_some_and(|d| d.is_secure),
            "锁屏或安全桌面期间只能使用主屏"
        );
        let core = DxgiCore::new(Some(output_name))?;
        Ok(Self::from_dxgi_core(core, Some(output_name), false, None))
    }

    fn sync_dimensions_with_cache(&mut self, new_w: u32, new_h: u32) {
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
            self.bgra_cache = vec![0u8; (new_w as usize) * (new_h as usize) * 4];
            self.has_valid_cache = false;
        }
    }

    fn try_recover_dxgi(&mut self) -> bool {
        self.dxgi = None;
        let desk = sync_thread_to_input_desktop();
        self.on_secure_desktop = desk.as_ref().map(|d| d.is_secure).unwrap_or(false);
        self.last_dxgi_retry = Instant::now();

        if self.on_secure_desktop {
            self.dxgi_retry_backoff_ms = 250;
            self.last_dxgi_error = None;
            // 正在 Winlogon 锁屏/UAC 桌面，直接激活 GDI 采集器，无需反复尝试 DXGI
            if self.output_name.is_none() && self.gdi.is_none() {
                if let Ok(g) = GdiFallbackCapturer::new() {
                    let (gw, gh) = (g.width, g.height);
                    self.gdi = Some(g);
                    self.sync_dimensions_with_cache(gw, gh);
                    tracing::info!(
                        "检测到进入安全桌面 (锁屏/UAC)，已无断连切换至 GDI 采集 ({}×{})",
                        self.width,
                        self.height
                    );
                }
            }
            return false;
        }

        // 正在执行 ParsecVDA 驱动热重载时，主动释放无头自动虚拟屏句柄并暂缓重挂，
        // 避免采集线程持有 ROOT\DISPLAY 设备句柄否决 PnP Disable 导致驱动进入 DN_NEED_RESTART！
        if win_vdd::is_driver_reload_in_progress() {
            if self.vdd_guard.is_some() {
                tracing::info!(
                    "检测到 Parsec 虚拟屏驱动正在热重载，主动释放无头自动虚拟屏句柄以避免自锁 PnP 禁用..."
                );
                self.vdd_guard = None;
            }
        } else if self.vdd_guard.as_ref().is_some_and(|g| !g.is_alive()) {
            // 若驱动刚刚执行过 Disable/Enable 重载，先释放失效的旧虚拟屏句柄，允许自动重新挂载！
            tracing::info!("检测到旧 Parsec 虚拟屏心跳句柄已失效（驱动已重载），正在释放准备重连...");
            self.vdd_guard = None;
        }

        // 若主屏掉回 Windows 无头模拟屏，或在无物理屏时（例如锁屏解锁后）仅剩第三方冲突虚拟屏，
        // 先无缝挂载并切换至本程序可控的 Parsec 60fps 虚拟屏再绑定 DXGI！
        if self.output_name.is_none()
            && self.auto_virtual_display
            && !win_vdd::is_driver_reload_in_progress()
            && self.vdd_guard.is_none()
            && win_vdd::query_driver_status().is_ready()
            && win_vdd::should_auto_replace_primary_with_parsec_vdd()
        {
            tracing::info!(
                "会话恢复期间检测到主屏为 Windows 模拟屏或无物理屏第三方虚拟屏，正在无缝切换至 Parsec 60fps 虚拟显示器..."
            );
            match win_vdd::plug_in_and_activate_primary() {
                Ok(guard) => {
                    self.vdd_guard = Some(guard);
                    self.dxgi_retry_backoff_ms = 250;
                }
                Err(vdd_err) => {
                    tracing::warn!("恢复期间切换 Parsec 虚拟显示器失败: {vdd_err:#}");
                }
            }
        }

        match DxgiCore::new(self.output_name) {
            Ok(fresh) => {
                let (fw, fh) = (fresh.width, fresh.height);
                // 同分辨率重建输出复制会话时保留上一帧有效 BGRA 画面，
                // 杜绝恢复间隙 4:4:4 锐化补帧读取到全零黑缓冲导致闪黑屏！
                self.sync_dimensions_with_cache(fw, fh);
                self.dxgi = Some(fresh);
                self.gdi = None;
                self.no_output_since = None;
                self.dxgi_retry_backoff_ms = 250;
                self.last_dxgi_error = None;
                tracing::info!("DXGI 60fps 硬件桌面采集已自动恢复 ({}×{})", self.width, self.height);
                true
            }
            Err(e) => {
                let err_text = format!("{e:#}");
                tracing::debug!("DXGI 桌面暂不可用，启用 GDI 兜底并等待恢复: {err_text}");
                self.last_dxgi_error = Some(err_text);
                self.dxgi_retry_backoff_ms = (self.dxgi_retry_backoff_ms.saturating_mul(2)).min(2000);
                if self.output_name.is_none() {
                    if !has_real_attached_primary_output() {
                        let since = *self.no_output_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= Duration::from_millis(1200) && self.vdd_guard.is_some() {
                            self.vdd_guard = None;
                        }
                        if since.elapsed() >= Duration::from_millis(450)
                            && self.auto_virtual_display
                            && !win_vdd::is_driver_reload_in_progress()
                            && self.vdd_guard.is_none()
                            && win_vdd::query_driver_status().is_ready()
                        {
                            tracing::info!(
                                "会话期间检测到活动显示器断开或关闭，正在无缝挂载 Parsec 虚拟显示器..."
                            );
                            match win_vdd::plug_in_and_activate_primary() {
                                Ok(guard) => {
                                    self.vdd_guard = Some(guard);
                                    self.dxgi_retry_backoff_ms = 250;
                                }
                                Err(vdd_err) => {
                                    tracing::warn!("会话中自动挂载虚拟显示器失败: {vdd_err:#}");
                                }
                            }
                        }
                    } else {
                        self.no_output_since = None;
                    }
                    if self.gdi.is_none() {
                        if let Ok(g) = GdiFallbackCapturer::new() {
                            let (gw, gh) = (g.width, g.height);
                            self.gdi = Some(g);
                            self.sync_dimensions_with_cache(gw, gh);
                        }
                    }
                }
                false
            }
        }
    }

    fn acquire_via_gdi(&mut self, timeout_ms: u32) -> Result<Option<(u64, Vec<DirtyRect>)>> {
        // 按退避节奏检测是否已解锁返回 Default 桌面或 DXGI 恢复（安全桌面 250ms，持续异常退避至 2s 避免每 250ms 卡顿）
        let retry_interval = if self.on_secure_desktop {
            250
        } else {
            self.dxgi_retry_backoff_ms.clamp(250, 2000)
        };
        if self.last_dxgi_retry.elapsed() >= Duration::from_millis(retry_interval) {
            if self.try_recover_dxgi() {
                return Ok(None);
            }
        } else {
            let _ = sync_thread_to_input_desktop();
        }

        // 按上一帧距今耗时平滑补齐帧间隔，避免 BitBlt 前无脑 sleep(33ms) 把兜底帧率腰斩至 9 FPS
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
                self.sync_dimensions_with_cache(gw, gh);
            }
        }

        let Some(gdi) = self.gdi.as_mut() else {
            std::thread::sleep(Duration::from_millis(16));
            return Ok(None);
        };
        let captured = match gdi.capture_into(&mut self.bgra_cache, self.on_secure_desktop) {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!("GDI 兜底采集遇到瞬态显示切换异常，重建缓冲: {e:#}");
                self.gdi = None;
                return Ok(None);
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
            let ts = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as u64;
            Ok(Some((ts, Vec::new())))
        } else {
            Ok(None)
        }
    }

    /// 零克隆捕获：直接更新内部持久 BGRA 缓存并返回引用，供硬件编码器与 4:4:4 脏瓦片共享
    pub fn acquire_in_place(&mut self, timeout_ms: u32) -> Result<Option<(u64, Vec<DirtyRect>)>> {
        if win_vdd::is_driver_reload_in_progress() && self.vdd_guard.is_some() {
            tracing::info!(
                "检测到 Parsec 虚拟屏驱动正在热重载，采集线程立即释放无头虚拟屏句柄..."
            );
            self.dxgi = None;
            self.vdd_guard = None;
        }
        if !self.has_valid_cache && self.last_wake_pulse.elapsed() >= Duration::from_secs(1) {
            self.last_wake_pulse = Instant::now();
            pulse_monitor_wake();
        }
        if self.dxgi.is_none() {
            if self.output_name.is_none() {
                return self.acquire_via_gdi(timeout_ms);
            }
            anyhow::ensure!(self.try_recover_dxgi(), "副屏已断开或暂不可用");
        } else if self.output_name.is_none()
            && self.auto_virtual_display
            && !win_vdd::is_driver_reload_in_progress()
            && self.vdd_guard.is_none()
            && self
                .dxgi
                .as_ref()
                .is_some_and(|c| c.is_simulated_headless || c.third_party_virtual_name.is_some())
            && self.last_dxgi_retry.elapsed() >= Duration::from_secs(2)
            && win_vdd::query_driver_status().is_ready()
            && win_vdd::should_auto_replace_primary_with_parsec_vdd()
        {
            // 若会话中途新装/重载好了 Parsec VDD 驱动，自动从模拟屏/冲突第三方虚拟屏无缝升级至 60fps Parsec 虚拟屏
            if self.try_recover_dxgi() {
                return Ok(None);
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
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) if is_recoverable_dxgi_error(e.code()) => {
                tracing::warn!(
                    "DXGI 采集访问中断 ({:?})，检测安全桌面并自动无缝恢复...",
                    e.code()
                );
                self.dxgi = None;
                let desk = sync_thread_to_input_desktop();
                if desk.as_ref().map(|d| d.is_secure).unwrap_or(false) {
                    // 刚进入锁屏/UAC，不睡眠 80ms，立即切 GDI 采集锁屏画面！
                    self.try_recover_dxgi();
                } else {
                    std::thread::sleep(Duration::from_millis(60));
                    self.try_recover_dxgi();
                }
                return Ok(None);
            }
            Err(e) => {
                tracing::warn!("DXGI 异常 ({e:?})，切入 GDI 兜底采集...");
                self.dxgi = None;
                self.try_recover_dxgi();
                return Ok(None);
            }
        }

        let mut need_recover = false;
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
                        &mut self.bgra_cache,
                        &mut self.has_valid_cache,
                    )
                }) {
                    Ok(UpdateOutcome::Captured(ts, dirty)) => Ok(Some((ts, dirty))),
                    Ok(UpdateOutcome::SkipBlank) => Ok(None),
                    Ok(UpdateOutcome::ModeChanged) => {
                        need_recover = true;
                        Ok(None)
                    }
                    Err(e) => {
                        // 捕获 GetFrameDirtyRects / GetFrameMoveRects / Map 等阶段抛出的 0x887A0026 (DXGI_ERROR_ACCESS_LOST / 键控互斥已弃用)
                        // 以及一切显示器热拔插/驱动重置异常，主屏绝不因此断连，自动无断连重建采集器！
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

        if let Some(core) = &self.dxgi {
            if let Err(e) = unsafe { core.duplication.ReleaseFrame() } {
                if self.output_name.is_none() || is_recoverable_dxgi_error(e.code()) {
                    tracing::debug!("DXGI ReleaseFrame 返回可恢复异常 ({:?})，准备重建采集器", e.code());
                    need_recover = true;
                } else {
                    return Err(e.into());
                }
            }
        }
        if need_recover {
            self.dxgi = None;
            std::thread::sleep(Duration::from_millis(40));
            self.try_recover_dxgi();
        }
        result
    }

    pub fn cached_bgra(&self) -> &[u8] {
        if self.has_valid_cache {
            &self.bgra_cache
        } else {
            &[]
        }
    }
}

fn is_recoverable_dxgi_error(code: windows::core::HRESULT) -> bool {
    code == DXGI_ERROR_ACCESS_LOST
        || code == DXGI_ERROR_INVALID_CALL
        || code == DXGI_ERROR_DEVICE_REMOVED
        || code == DXGI_ERROR_DEVICE_RESET
        || code == DXGI_ERROR_SESSION_DISCONNECTED
        || code == DXGI_ERROR_UNSUPPORTED
        || code == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE
        || code == E_ACCESSDENIED
}

fn is_recoverable_anyhow_dxgi_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<windows::core::Error>()
            .is_some_and(|we| is_recoverable_dxgi_error(we.code()))
    })
}

impl ScreenCapturer for DxgiCapturer {
    fn display_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn input_area(&self) -> Option<DisplayInputArea> {
        let rect = self.dxgi.as_ref()?.rect;
        Some(DisplayInputArea {
            pixels: self.display_size(),
            origin: (f64::from(rect.left), f64::from(rect.top)),
            extent: (
                f64::from(rect.right - rect.left),
                f64::from(rect.bottom - rect.top),
            ),
        })
    }

    fn capture_next_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        let Some((timestamp_us, dirty_rects)) = self.acquire_in_place(timeout_ms)? else {
            return Ok(None);
        };
        Ok(Some(CapturedFrame {
            width: self.width,
            height: self.height,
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
        self.dxgi.as_ref().is_some_and(|c| c.is_hdr)
    }

    fn is_auto_virtual_display_active(&self) -> bool {
        self.vdd_guard.is_some()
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
            return None;
        }
        if !self.on_secure_desktop && self.output_name.is_none() {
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // 即使全黑桌面，DWM 合成后的像素 Alpha 也是 255，不会被误拦
        buf[3] = 255;
        unsafe {
            assert!(!mapped_surface_is_all_zero(buf.as_ptr(), 64, 16, 64 * 4, 4));
        }

        // FP16 (8 bytes/pixel) 全零检测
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
        // Alpha = 1.0f16 (0x3C00)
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

        // 模拟 Windows HDR 240 nits（SDRWhiteLevel = 3000 -> 3.0x）：
        // 1) sRGB 中灰 #808080 线性值 ≈ 0.21586，在 240 nits HDR 桌面里 scRGB 为 0.21586 * 3.0 ≈ 0.6476；
        //    传统 DuplicateOutput 未除以 3.0 会把它错误映射成 210+（严重发白），
        //    归一化后必须精确还原为 128 (±1)！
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

        // 2) SDR 纯白 (3.0 in scRGB at 240 nits) 必须精确还原为 255（不发灰）
        let scrgb_white = encode_f16(3.0);
        px[0..2].copy_from_slice(&scrgb_white.to_le_bytes());
        px[2..4].copy_from_slice(&scrgb_white.to_le_bytes());
        px[4..6].copy_from_slice(&scrgb_white.to_le_bytes());
        let out_white = fp16_scrgb_pixel_to_bgra(&px, 1.0 / 3.0, f16_lut, srgb_lut);
        assert_eq!(out_white, [255, 255, 255, 255]);

        // 3) 真实 HDR 高光（红 6.0、绿 3.0、蓝 0.75 @ 240 nits -> 归一化 2.0, 1.0, 0.25）
        //    保持色相比率（R=255, G≈188, B≈99），不因单通道截断变惨黄 (255, 255, x)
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
        // 1. 虚拟显示器（软件光标烘焙进桌面图像）：LastMouseUpdateTime=0, PointerPosition.Visible=false，
        //    光标在输出矩形内移动并触发桌面刷新后立即识别为 baked=true
        let mut vdd = BakedCursorDetector::new(true);
        assert!(!vdd.on_frame(100, 0, false, Some((500, 400))));
        assert!(vdd.on_frame(200, 0, false, Some((520, 410))));
        assert!(vdd.is_baked());
        // 若后续驱动切回硬件光标，立即解除抑制恢复 0ms 本地指针
        assert!(!vdd.on_frame(0, 300, true, Some((530, 420))));
        assert!(!vdd.is_baked());

        // 2. 正常物理屏（硬件光标）：LastMouseUpdateTime!=0 && PointerPosition.Visible=true 永不误判
        let mut phys = BakedCursorDetector::new(false);
        assert!(!phys.on_frame(0, 100, true, Some((100, 100))));
        assert!(!phys.on_frame(150, 0, false, Some((120, 110))));
        assert!(!phys.on_frame(200, 210, true, Some((140, 120))));
        assert!(!phys.is_baked());

        // 3. 物理屏触发软件光标（如系统指针轨迹 / WDA 软合成）：连续 2 次移动刷新且无硬件指针可见才判定 baked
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
        // 0x887A0026 (DXGI_ERROR_ACCESS_LOST / 中文系统“键控互斥已弃用。”) 在被 anyhow::Context 包装后仍必须识别为可恢复错误，
        // 绝不允许在第三方虚拟屏热拔插或拓扑切换瞬间中断远控会话！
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
}
