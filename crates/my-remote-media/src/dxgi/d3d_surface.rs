//! D3D11 / DXGI Output Duplication 表面回读、全零帧拦截与 GDI BitBlt 兜底采集器

use super::hdr_tonemap::{
    convert_fp16_row_to_bgra, f16_to_f32_nonneg_lut, fp16_scrgb_pixel_to_bgra, is_hdr_color_space,
    linear_to_srgb_u8_lut, query_sdr_white_scale,
};
use super::health::{rank_primary_output_candidate, BakedCursorDetector};
use crate::win_vdd;
use anyhow::{Context, Result};
use my_remote_proto::DirtyRect;
use rayon::prelude::*;
use std::ffi::c_void;
use std::mem::size_of;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetDeviceCaps,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DESKTOPHORZRES,
    DESKTOPVERTRES, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ, SRCCOPY,
};
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorInfo, GetSystemMetrics, CURSORINFO, CURSOR_SHOWING, SM_CXSCREEN, SM_CYSCREEN,
};

pub(super) enum UpdateOutcome {
    Captured(u64, Vec<DirtyRect>),
    SkipBlank,
    ModeChanged,
}

#[inline]
pub(super) fn bytes_all_zero(slice: &[u8]) -> bool {
    let (prefix, words, suffix) = unsafe { slice.align_to::<u64>() };
    prefix.iter().all(|&b| b == 0)
        && words.iter().all(|&w| w == 0)
        && suffix.iter().all(|&b| b == 0)
}

/// 快速检测已映射的 D3D11 表面是否全零（支持 4B/px BGRA8 与 8B/px FP16）
pub(super) unsafe fn mapped_surface_is_all_zero(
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

pub(super) fn pulse_monitor_wake() {
    // 仅重置显示/系统空闲计时器，绝不在采集线程调用 SendNotifyMessageW(HWND_BROADCAST, ...)
    unsafe {
        let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
    }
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

/// 检查当前是否存在真实的活动主显示器输出（排除无输出、无 CCD 活动路径、幽灵 Parsec 0x10 屏、Windows 模拟屏及独占第三方冲突虚拟屏）
pub fn has_real_attached_primary_output() -> bool {
    if !has_attached_primary_output() {
        return false;
    }
    let probe = win_vdd::probe_display_topology();
    probe.primary_kind.is_some() && !probe.needs_auto_vdd_takeover()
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

pub(super) fn collect_dxgi_damage_rects(
    dirty: &[RECT],
    moved: &[DXGI_OUTDUPL_MOVE_RECT],
    width: u32,
    height: u32,
) -> Vec<DirtyRect> {
    let mut raw = Vec::with_capacity(dirty.len() + moved.len() * 2);
    raw.extend_from_slice(dirty);
    for mv in moved {
        raw.push(mv.DestinationRect);
        let w = mv.DestinationRect.right.saturating_sub(mv.DestinationRect.left);
        let h = mv.DestinationRect.bottom.saturating_sub(mv.DestinationRect.top);
        if w > 0 && h > 0 {
            raw.push(RECT {
                left: mv.SourcePoint.x,
                top: mv.SourcePoint.y,
                right: mv.SourcePoint.x.saturating_add(w),
                bottom: mv.SourcePoint.y.saturating_add(h),
            });
        }
    }
    raw.into_iter()
        .filter_map(|r| {
            let x = r.left.max(0) as u32;
            let y = r.top.max(0) as u32;
            let right = (r.right.max(0) as u32).min(width);
            let bottom = (r.bottom.max(0) as u32).min(height);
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
        .collect()
}

pub(super) struct DxgiCore {
    pub(super) device: ID3D11Device,
    pub(super) duplication: IDXGIOutputDuplication,
    pub(super) rect: RECT,
    pub(super) device_name: [u16; 32],
    pub(super) adapter_name: String,
    pub(super) is_parsec_virtual: bool,
    pub(super) is_software_adapter: bool,
    pub(super) is_simulated_headless: bool,
    pub(super) third_party_virtual_name: Option<String>,
    pub(super) context: ID3D11DeviceContext,
    pub(super) staging: ID3D11Texture2D,
    pub(super) staging_format: DXGI_FORMAT,
    pub(super) is_hdr: bool,
    pub(super) sdr_white_scale: f32,
    pub(super) last_white_level_check: Instant,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) rotation: DXGI_MODE_ROTATION,
    pub(super) cursor_detector: BakedCursorDetector,
    pub(super) first_poll_started_at: Option<Instant>,
    pub(super) first: bool,
}

impl DxgiCore {
    pub(super) fn new(output_name: Option<[u16; 32]>, prefer_parsec: bool) -> Result<Self> {
        let outputs = attached_outputs()?;
        let (adapter, output, desc) = match output_name {
            Some(name) => outputs
                .into_iter()
                .find(|(_, _, desc)| {
                    desc.DeviceName == name
                        && (desc.DesktopCoordinates.left, desc.DesktopCoordinates.top) != (0, 0)
                })
                .context("未发现可用的目标显示器")?,
            None => {
                let mut candidates: Vec<(IDXGIAdapter1, IDXGIOutput, DXGI_OUTPUT_DESC)> = outputs
                    .into_iter()
                    .filter(|(_, _, desc)| {
                        (desc.DesktopCoordinates.left, desc.DesktopCoordinates.top) == (0, 0)
                    })
                    .collect();
                if candidates.len() <= 1 {
                    candidates.pop().context("未发现可用的目标显示器")?
                } else {
                    candidates
                        .into_iter()
                        .max_by_key(|(_, _, desc)| {
                            // 先检查是否为模拟屏或 0x10/PnP 缺席幽灵虚拟屏，严禁让幽灵 Parsec 屏压过真实物理屏！
                            let is_sim =
                                win_vdd::is_simulated_display_device_name(&desc.DeviceName);
                            let is_parsec = !is_sim
                                && win_vdd::is_parsec_display_device_name(&desc.DeviceName);
                            let is_third = !is_sim
                                && !is_parsec
                                && win_vdd::is_third_party_virtual_display_device_name(
                                    &desc.DeviceName,
                                );
                            rank_primary_output_candidate(prefer_parsec, is_parsec, is_third, is_sim)
                        })
                        .context("未发现可用的目标显示器")?
                }
            }
        };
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
            // 先结合 PnP 在位核验识别模拟屏与 0x10/PnP 缺席幽灵虚拟屏：
            // 幽灵 Parsec 屏绝不能将 `is_parsec_virtual` 标为 true，否则会绕过运行时自动虚拟屏替换与 2s 巡检！
            let is_ghost_or_simulated =
                win_vdd::is_simulated_display_device_name(&desc.DeviceName);
            let is_parsec_name = win_vdd::is_parsec_display_device_name(&desc.DeviceName);
            let is_parsec_virtual = is_parsec_name && !is_ghost_or_simulated;
            let is_virtual_output =
                is_parsec_name || win_vdd::is_virtual_display_device_name(&desc.DeviceName);
            let third_party_virtual_name = if is_parsec_name || is_ghost_or_simulated {
                None
            } else {
                win_vdd::third_party_virtual_display_name(&desc.DeviceName)
            };
            let is_software_fallback_on_gpu = !is_virtual_output
                && is_software_adapter
                && win_vdd::detect_preferred_hardware_gpu_vendor_id().is_some();
            let is_simulated_headless =
                is_ghost_or_simulated || (!is_virtual_output && is_software_fallback_on_gpu);

            if is_simulated_headless {
                tracing::warn!(
                    "DXGI 采集输出正运行在 Windows 无头模拟屏或失效幽灵屏 [{}]；启用活 Parsec 虚拟屏后将自动切回 60fps 硬件渲染",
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
                                .with_context(|| {
                                    format!("DuplicateOutput ({e:?}) 与 DuplicateOutput1 均失败")
                                })?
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
            Ok(Self {
                device,
                duplication,
                rect,
                device_name: desc.DeviceName,
                adapter_name,
                is_parsec_virtual: is_parsec_virtual && !is_ghost_or_simulated,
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
                first_poll_started_at: None,
                first: true,
            })
        }
    }

    pub(super) fn first_poll_elapsed_ms(&self) -> u64 {
        self.first_poll_started_at
            .map(|t| t.elapsed().as_millis() as u64)
            .unwrap_or(0)
    }

    pub(super) fn update_pointer_baking_state(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) {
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
        let dirty_count = (d as usize / size_of::<RECT>()).min(dirty.len());
        let moved_count = (m as usize / size_of::<DXGI_OUTDUPL_MOVE_RECT>()).min(moved.len());
        Ok(collect_dxgi_damage_rects(
            &dirty[..dirty_count],
            &moved[..moved_count],
            self.width,
            self.height,
        ))
    }

    pub(super) fn update_cache_from_resource(
        &mut self,
        resource: IDXGIResource,
        info: DXGI_OUTDUPL_FRAME_INFO,
        bgra_cache: &mut [u8],
        has_valid_cache: &mut bool,
    ) -> Result<UpdateOutcome> {
        let mut dirty_rects = self.damage(info.TotalMetadataBufferSize)?;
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
                let new_scale = query_sdr_white_scale(&self.device_name);
                if (new_scale - self.sdr_white_scale).abs() > 1e-3 {
                    self.sdr_white_scale = new_scale;
                    use_partial = false;
                }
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
        if !use_partial {
            dirty_rects.clear();
        }
        self.first = false;
        *has_valid_cache = true;
        let ts = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as u64;
        Ok(UpdateOutcome::Captured(ts, dirty_rects))
    }
}

/// 安全桌面 (`Winlogon` 锁屏 / 登录页 / UAC 弹窗) 与 DXGI 暂不可用时的 Win32 GDI `BitBlt` 采集兜底器
pub(super) struct GdiFallbackCapturer {
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_obj: HGDIOBJ,
    bits_ptr: *const u8,
    pub(super) width: u32,
    pub(super) height: u32,
}

unsafe impl Send for GdiFallbackCapturer {}

impl GdiFallbackCapturer {
    pub(super) fn query_screen_dims() -> (u32, u32) {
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

    pub(super) fn new() -> Result<Self> {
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
                    biHeight: -(height as i32),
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

    pub(super) fn capture_into(&mut self, dst: &mut Vec<u8>, include_layered: bool) -> Result<bool> {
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
            if bytes_all_zero(src) {
                return Ok(false);
            }
            if dst.len() != len {
                dst.resize(len, 0);
            }
            dst.copy_from_slice(src);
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
