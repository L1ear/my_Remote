//! macOS 原生屏幕采集（CoreGraphics `CGDisplayCreateImage`，零外部依赖）

use crate::{CapturedFrame, ScreenCapturer};
use anyhow::{ensure, Result};
use my_remote_proto::{DirtyRect, DisplayInputArea, MAX_ADDITIONAL_DISPLAYS};
use std::ffi::c_void;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

type CGDirectDisplayID = u32;
type CGImageRef = *mut c_void;
type CGDataProviderRef = *mut c_void;
type CFDataRef = *const c_void;
type CFTypeRef = *const c_void;

#[repr(C)]
struct CGRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> CGDirectDisplayID;
    fn CGGetActiveDisplayList(max: u32, ids: *mut CGDirectDisplayID, count: *mut u32) -> i32;
    fn CGDisplayIsActive(id: CGDirectDisplayID) -> u32;
    fn CGDisplayMirrorsDisplay(id: CGDirectDisplayID) -> CGDirectDisplayID;
    fn CGDisplayBounds(id: CGDirectDisplayID) -> CGRect;
    fn CGDisplayPixelsWide(display: CGDirectDisplayID) -> usize;
    fn CGDisplayPixelsHigh(display: CGDirectDisplayID) -> usize;
    fn CGDisplayCreateImage(display_id: CGDirectDisplayID) -> CGImageRef;
    fn CGImageGetWidth(image: CGImageRef) -> usize;
    fn CGImageGetHeight(image: CGImageRef) -> usize;
    fn CGImageGetBytesPerRow(image: CGImageRef) -> usize;
    fn CGImageGetDataProvider(image: CGImageRef) -> CGDataProviderRef;
    fn CGDataProviderCopyData(provider: CGDataProviderRef) -> CFDataRef;
    fn CGImageRelease(image: CGImageRef);
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

static REQUESTED_SCREEN_CAPTURE_ONCE: AtomicBool = AtomicBool::new(false);

/// 无弹窗检测当前进程是否已获授 macOS「录屏与系统录音 (Screen Recording)」权限
pub fn has_screen_capture_access() -> bool {
    unsafe { CGPreflightScreenCaptureAccess() }
}

/// 请求 macOS「录屏与系统录音」系统授权弹窗
pub fn request_screen_capture_access() -> bool {
    unsafe { CGRequestScreenCaptureAccess() }
}

/// 打开 macOS「系统设置 → 隐私与安全性 → 录屏与系统录音」面板
pub fn open_screen_capture_settings() {
    let _ = Command::new("/usr/bin/open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture")
        .spawn();
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFDataGetBytePtr(the_data: CFDataRef) -> *const u8;
    fn CFDataGetLength(the_data: CFDataRef) -> isize;
    fn CFRelease(cf: CFTypeRef);
}

pub fn additional_displays() -> Result<Vec<(u32, u32, u32)>> {
    let mut ids = [0; MAX_ADDITIONAL_DISPLAYS + 1];
    let mut count = 0;
    unsafe {
        ensure!(
            CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) == 0,
            "无法读取 macOS 显示器列表"
        );
        let main = CGMainDisplayID();
        Ok(ids
            .into_iter()
            .take(count as usize)
            .filter(|&id| id != main && CGDisplayMirrorsDisplay(id) == 0)
            .map(|id| {
                (
                    id,
                    CGDisplayPixelsWide(id) as u32,
                    CGDisplayPixelsHigh(id) as u32,
                )
            })
            .collect())
    }
}

pub struct MacOsCapturer {
    display_id: CGDirectDisplayID,
    secondary: bool,
    width: u32,
    height: u32,
    bgra_cache: Vec<u8>,
}

impl MacOsCapturer {
    pub fn new() -> Result<Self> {
        Self::open(unsafe { CGMainDisplayID() }, false)
    }

    pub fn for_display(display_id: u32) -> Result<Self> {
        Self::open(display_id, true)
    }

    fn open(display_id: u32, secondary: bool) -> Result<Self> {
        unsafe {
            if secondary {
                ensure!(
                    CGDisplayIsActive(display_id) != 0
                        && CGMainDisplayID() != display_id
                        && CGDisplayMirrorsDisplay(display_id) == 0,
                    "副屏已断开或暂不可用"
                );
            }
            if !CGPreflightScreenCaptureAccess()
                && !REQUESTED_SCREEN_CAPTURE_ONCE.swap(true, Ordering::SeqCst)
            {
                let _ = CGRequestScreenCaptureAccess();
                tracing::warn!(
                    "macOS 录屏权限尚未授予：请在「系统设置 → 隐私与安全性 → 录屏与系统录音」中开启 Lucidesk 澄屏，否则仅能看到桌面壁纸"
                );
            }
            let img = CGDisplayCreateImage(display_id);
            ensure!(
                !img.is_null(),
                "macOS 屏幕录制权限未授予：请在「系统设置 → 隐私与安全性 → 录屏与系统录音」中允许 my-remote-app"
            );
            let w = CGImageGetWidth(img).max(CGDisplayPixelsWide(display_id)) as u32;
            let h = CGImageGetHeight(img).max(CGDisplayPixelsHigh(display_id)) as u32;
            CGImageRelease(img);
            ensure!(w > 0 && h > 0, "无效的 macOS 显示器尺寸");
            Ok(Self {
                display_id,
                secondary,
                width: w,
                height: h,
                bgra_cache: vec![0u8; (w as usize) * (h as usize) * 4],
            })
        }
    }
}

impl ScreenCapturer for MacOsCapturer {
    fn display_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn input_area(&self) -> Option<DisplayInputArea> {
        let bounds = unsafe { CGDisplayBounds(self.display_id) };
        (bounds.width > 0.0 && bounds.height > 0.0).then_some(DisplayInputArea {
            pixels: self.display_size(),
            origin: (bounds.x, bounds.y),
            extent: (bounds.width, bounds.height),
        })
    }

    fn capture_in_place(&mut self, timeout_ms: u32) -> Result<Option<(u64, Vec<DirtyRect>)>> {
        // 控制最高 60 FPS 采集节奏，避免空转吃满 CPU
        let _ = timeout_ms;
        std::thread::sleep(Duration::from_millis(16));
        unsafe {
            if self.secondary {
                ensure!(
                    CGDisplayIsActive(self.display_id) != 0
                        && CGMainDisplayID() != self.display_id
                        && CGDisplayMirrorsDisplay(self.display_id) == 0,
                    "副屏已断开或暂不可用"
                );
            }
            let img = CGDisplayCreateImage(self.display_id);
            if img.is_null() {
                return Ok(None);
            }
            let w = CGImageGetWidth(img);
            let h = CGImageGetHeight(img);
            let bpr = CGImageGetBytesPerRow(img);
            let provider = CGImageGetDataProvider(img);
            let data = if !provider.is_null() {
                CGDataProviderCopyData(provider)
            } else {
                std::ptr::null()
            };
            if !data.is_null() && w > 0 && h > 0 {
                if w != self.width as usize || h != self.height as usize {
                    self.width = w as u32;
                    self.height = h as u32;
                    self.bgra_cache.resize(w * h * 4, 0);
                    tracing::info!("macOS 桌面采集已热切换至新分辨率 {}×{}", self.width, self.height);
                }
                let ptr = CFDataGetBytePtr(data);
                let len = CFDataGetLength(data) as usize;
                let row_bytes = w * 4;
                if !ptr.is_null() && bpr >= row_bytes && len >= bpr * h {
                    let src = std::slice::from_raw_parts(ptr, len);
                    for y in 0..h {
                        let s_off = y * bpr;
                        let d_off = y * row_bytes;
                        self.bgra_cache[d_off..d_off + row_bytes]
                            .copy_from_slice(&src[s_off..s_off + row_bytes]);
                    }
                }
                CFRelease(data);
            }
            CGImageRelease(img);
        }
        let ts = SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros() as u64;
        Ok(Some((ts, Vec::new())))
    }

    fn latest_bgra(&self) -> &[u8] {
        &self.bgra_cache
    }

    fn capture_next_frame(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>> {
        let Some((ts, dirty)) = self.capture_in_place(timeout_ms)? else {
            return Ok(None);
        };
        Ok(Some(CapturedFrame {
            width: self.width,
            height: self.height,
            timestamp_us: ts,
            dirty_rects: dirty,
            bgra: self.bgra_cache.clone(),
        }))
    }
}
