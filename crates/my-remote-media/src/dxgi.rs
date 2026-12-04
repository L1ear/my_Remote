use crate::win_desktop::sync_thread_to_input_desktop;
use crate::win_vdd::{self, VirtualDisplayGuard};
use crate::{CapturedFrame, ScreenCapturer};
use anyhow::{Context, Result};
use my_remote_proto::{DirtyRect, DisplayInputArea};
use std::ffi::c_void;
use std::mem::size_of;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::core::Interface;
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
    GetSystemMetrics, SendNotifyMessageW, HWND_BROADCAST, SC_MONITORPOWER, SM_CXSCREEN,
    SM_CYSCREEN, WM_SYSCOMMAND,
};

struct DxgiCore {
    duplication: IDXGIOutputDuplication,
    rect: RECT,
    context: ID3D11DeviceContext,
    staging: ID3D11Texture2D,
    width: u32,
    height: u32,
    rotation: DXGI_MODE_ROTATION,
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
            // GDI BitBlt 部分控件 Alpha 字节可能为 0，统一置为 255 与 DXGI 帧语义完全一致
            for px in dst.chunks_exact_mut(4) {
                px[3] = 255;
            }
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

/// 快速检测已映射的 D3D11 BGRA 表面是否全零 (`0x00000000`，含 Alpha=0)：
/// - 正常 Windows DWM 合成帧首像素 Alpha 即为 `0xFF`，第 1 次 u64 比较即返回 `false`（~1ns）；
/// - 仅在 DXGI 刚重建或虚拟显示器/MPO 切换吐出未初始化全零黑表面时返回 `true`，杜绝闪黑帧！
unsafe fn mapped_surface_is_all_zero(
    ptr: *const u8,
    width: u32,
    height: u32,
    row_pitch: usize,
) -> bool {
    let row_bytes = (width as usize) * 4;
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
            let duplication = output
                .cast::<IDXGIOutput1>()?
                .DuplicateOutput(&device)
                .context("DuplicateOutput 失败")?;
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
            let desc = D3D11_TEXTURE2D_DESC {
                Width: raw_w,
                Height: raw_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..Default::default()
            };
            let mut staging = None;
            device.CreateTexture2D(&desc, None, Some(&mut staging))?;
            return Ok(Self {
                duplication,
                rect,
                context: context.context("D3D11 context missing")?,
                staging: staging.context("staging texture missing")?,
                width,
                height,
                rotation: mode.Rotation,
                first: true,
            });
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
        let use_partial = !self.first
            && *has_valid_cache
            && identity_rot
            && !dirty_rects.is_empty()
            && dirty_rects.len() <= 64
            && dirty_pixels * 100 < total_pixels * 55;

        unsafe {
            texture.GetDesc(&mut desc);
            self.staging.GetDesc(&mut staging_desc);
            if desc.Width != staging_desc.Width
                || desc.Height != staging_desc.Height
                || desc.Format != staging_desc.Format
            {
                tracing::info!(
                    "检测到 DXGI 显示模式变化 ({}×{} -> {}×{})，准备无断连热重建采集器...",
                    staging_desc.Width,
                    staging_desc.Height,
                    desc.Width,
                    desc.Height
                );
                return Ok(UpdateOutcome::ModeChanged);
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

            // 全帧拷贝时拦截未初始化全零表面（DXGI 重建首帧 LastPresentTime==0 或虚拟屏/MPO 过渡帧常为全 0x00000000）
            if !use_partial
                && mapped_surface_is_all_zero(
                    mapped.pData.cast::<u8>(),
                    desc.Width,
                    desc.Height,
                    mapped.RowPitch as usize,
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
            if use_partial {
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

        if !on_secure {
            if let Ok(core) = DxgiCore::new(None) {
                return Ok(Self::from_dxgi_core(core, None, auto_virtual_display, None));
            }
            // 若物理显示器刚从 DPMS 息屏唤醒，先短暂等待 300ms 避免误挂载虚拟屏
            if !has_attached_primary_output() {
                for _ in 0..3 {
                    std::thread::sleep(Duration::from_millis(100));
                    if let Ok(core) = DxgiCore::new(None) {
                        return Ok(Self::from_dxgi_core(core, None, auto_virtual_display, None));
                    }
                }
            }
            // 物理关屏 / DP 断开 / 无头主机：自动挂载 Parsec 虚拟显示器并等待 Windows 激活输出
            if !has_attached_primary_output()
                && auto_virtual_display
                && win_vdd::query_driver_status().is_ready()
            {
                tracing::info!("未检测到活动物理显示器，正在自动挂载 Parsec 虚拟显示器以防止黑屏...");
                match VirtualDisplayGuard::plug_in() {
                    Ok(guard) => {
                        vdd_guard = Some(guard);
                        for _ in 0..25 {
                            std::thread::sleep(Duration::from_millis(100));
                            if let Ok(core) = DxgiCore::new(None) {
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
                    && win_vdd::query_driver_status().is_ready()
                {
                    if let Ok(guard) = VirtualDisplayGuard::plug_in() {
                        vdd_guard = Some(guard);
                        for _ in 0..25 {
                            std::thread::sleep(Duration::from_millis(100));
                            if !on_secure {
                                if let Ok(core) = DxgiCore::new(None) {
                                    return Ok(Self::from_dxgi_core(
                                        core,
                                        None,
                                        auto_virtual_display,
                                        vdd_guard,
                                    ));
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

        match DxgiCore::new(self.output_name) {
            Ok(fresh) => {
                let (fw, fh) = (fresh.width, fresh.height);
                // 同分辨率重建输出复制会话时保留上一帧有效 BGRA 画面，
                // 杜绝恢复间隙 4:4:4 锐化补帧读取到全零黑缓冲导致闪黑屏！
                self.sync_dimensions_with_cache(fw, fh);
                self.dxgi = Some(fresh);
                self.gdi = None;
                self.no_output_since = None;
                tracing::info!("DXGI 60fps 硬件桌面采集已自动恢复 ({}×{})", self.width, self.height);
                true
            }
            Err(e) => {
                tracing::debug!("DXGI 桌面暂不可用，启用 GDI 兜底并等待恢复: {e:#}");
                if self.output_name.is_none() {
                    if !has_attached_primary_output() {
                        let since = *self.no_output_since.get_or_insert_with(Instant::now);
                        if since.elapsed() >= Duration::from_millis(600)
                            && self.auto_virtual_display
                            && self.vdd_guard.is_none()
                            && win_vdd::query_driver_status().is_ready()
                        {
                            tracing::info!(
                                "会话期间检测到物理显示器断开或关闭，正在无缝挂载 Parsec 虚拟显示器..."
                            );
                            match VirtualDisplayGuard::plug_in() {
                                Ok(guard) => {
                                    self.vdd_guard = Some(guard);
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
        // 每 250ms 检测是否已解锁返回 Default 桌面，一旦返回立刻无缝恢复 60fps DXGI！
        if self.last_dxgi_retry.elapsed() >= Duration::from_millis(250) {
            if self.try_recover_dxgi() {
                return Ok(None);
            }
        } else {
            let _ = sync_thread_to_input_desktop();
        }

        std::thread::sleep(Duration::from_millis(timeout_ms.clamp(16, 33) as u64));

        if self.gdi.is_none() {
            if let Ok(g) = GdiFallbackCapturer::new() {
                let (gw, gh) = (g.width, g.height);
                self.gdi = Some(g);
                self.sync_dimensions_with_cache(gw, gh);
            }
        }

        let Some(gdi) = self.gdi.as_mut() else {
            return Ok(None);
        };
        if gdi.capture_into(&mut self.bgra_cache, self.on_secure_desktop)? {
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
        if !self.has_valid_cache && self.last_wake_pulse.elapsed() >= Duration::from_secs(1) {
            self.last_wake_pulse = Instant::now();
            pulse_monitor_wake();
        }
        if self.dxgi.is_none() {
            if self.output_name.is_none() {
                return self.acquire_via_gdi(timeout_ms);
            }
            anyhow::ensure!(self.try_recover_dxgi(), "副屏已断开或暂不可用");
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

        let mut mode_changed = false;
        let result = {
            let core = self.dxgi.as_mut().expect("dxgi checked above");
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
                        mode_changed = true;
                        Ok(None)
                    }
                    Err(e) => Err(e),
                }
            }
        };

        if let Some(core) = &self.dxgi {
            if let Err(e) = unsafe { core.duplication.ReleaseFrame() } {
                if is_recoverable_dxgi_error(e.code()) {
                    self.dxgi = None;
                } else {
                    return Err(e.into());
                }
            }
        }
        if mode_changed {
            self.dxgi = None;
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
        || code == E_ACCESSDENIED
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapped_surface_all_zero_guard_detects_uninitialized_frames() {
        let mut buf = vec![0u8; 64 * 16 * 4];
        unsafe {
            assert!(mapped_surface_is_all_zero(buf.as_ptr(), 64, 16, 64 * 4));
        }
        // 即使全黑桌面，DWM 合成后的像素 Alpha 也是 255，不会被误拦
        buf[3] = 255;
        unsafe {
            assert!(!mapped_surface_is_all_zero(buf.as_ptr(), 64, 16, 64 * 4));
        }
    }

    #[test]
    fn gdi_fallback_queries_valid_primary_dimensions() {
        let (w, h) = GdiFallbackCapturer::query_screen_dims();
        println!("[Win GDI Fallback Verified] primary_dims={}x{}", w, h);
        assert!(w >= 640 && h >= 480);
    }
}
