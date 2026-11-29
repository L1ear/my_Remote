//! Linux X11 桌面采集（运行时 `dlopen("libX11.so.6")`，零编译期 `libx11-dev` 头文件依赖）

use crate::{CapturedFrame, ScreenCapturer};
use anyhow::{anyhow, ensure, Result};
use libloading::{Library, Symbol};
use my_remote_proto::DirtyRect;
use std::ffi::{c_char, c_int, c_long, c_uint, c_ulong, c_void};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[repr(C)]
struct XWindowAttributes {
    x: c_int,
    y: c_int,
    width: c_int,
    height: c_int,
    border_width: c_int,
    depth: c_int,
    visual: *mut c_void,
    root: c_ulong,
    class: c_int,
    bit_gravity: c_int,
    win_gravity: c_int,
    backing_store: c_int,
    backing_planes: c_ulong,
    backing_pixel: c_ulong,
    save_under: c_int,
    colormap: c_ulong,
    map_installed: c_int,
    map_state: c_int,
    all_event_masks: c_long,
    your_event_mask: c_long,
    do_not_propagate_mask: c_long,
    override_redirect: c_int,
    screen: *mut c_void,
}

#[repr(C)]
struct XImage {
    width: c_int,
    height: c_int,
    xoffset: c_int,
    format: c_int,
    data: *mut u8,
    byte_order: c_int,
    bitmap_unit: c_int,
    bitmap_bit_order: c_int,
    bitmap_pad: c_int,
    depth: c_int,
    bytes_per_line: c_int,
    bits_per_pixel: c_int,
    red_mask: c_ulong,
    green_mask: c_ulong,
    blue_mask: c_ulong,
}

type FnXOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type FnXCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnXDefaultRootWindow = unsafe extern "C" fn(*mut c_void) -> c_ulong;
type FnXGetWindowAttributes =
    unsafe extern "C" fn(*mut c_void, c_ulong, *mut XWindowAttributes) -> c_int;
type FnXGetImage = unsafe extern "C" fn(
    *mut c_void,
    c_ulong,
    c_int,
    c_int,
    c_uint,
    c_uint,
    c_ulong,
    c_int,
) -> *mut XImage;
type FnXDestroyImage = unsafe extern "C" fn(*mut XImage) -> c_int;

const Z_PIXMAP: c_int = 2;
const ALL_PLANES: c_ulong = !0;

pub struct LinuxX11Capturer {
    _lib: Library,
    display: *mut c_void,
    root: c_ulong,
    fn_close: FnXCloseDisplay,
    fn_attr: FnXGetWindowAttributes,
    fn_get_image: FnXGetImage,
    fn_destroy_image: FnXDestroyImage,
    width: u32,
    height: u32,
    bgra_cache: Vec<u8>,
}

unsafe impl Send for LinuxX11Capturer {}

impl LinuxX11Capturer {
    pub fn new() -> Result<Self> {
        unsafe {
            let lib = Library::new("libX11.so.6")
                .map_err(|e| anyhow!("无法加载 libX11.so.6（当前桌面可能无 X11 会话）: {e}"))?;
            let fn_open: Symbol<FnXOpenDisplay> = lib.get(b"XOpenDisplay\0")?;
            let fn_close: FnXCloseDisplay = *lib.get::<FnXCloseDisplay>(b"XCloseDisplay\0")?;
            let fn_root: Symbol<FnXDefaultRootWindow> = lib.get(b"XDefaultRootWindow\0")?;
            let fn_attr: FnXGetWindowAttributes =
                *lib.get::<FnXGetWindowAttributes>(b"XGetWindowAttributes\0")?;
            let fn_get_image: FnXGetImage = *lib.get::<FnXGetImage>(b"XGetImage\0")?;
            let fn_destroy_image: FnXDestroyImage =
                *lib.get::<FnXDestroyImage>(b"XDestroyImage\0")?;

            let display = fn_open(std::ptr::null());
            ensure!(!display.is_null(), "XOpenDisplay 失败，请检查 DISPLAY 环境变量");
            let root = fn_root(display);
            let mut attrs: XWindowAttributes = std::mem::zeroed();
            ensure!(
                fn_attr(display, root, &mut attrs) != 0 && attrs.width > 0 && attrs.height > 0,
                "无法获取 X11 桌面尺寸"
            );
            let w = attrs.width as u32;
            let h = attrs.height as u32;
            Ok(Self {
                _lib: lib,
                display,
                root,
                fn_close,
                fn_attr,
                fn_get_image,
                fn_destroy_image,
                width: w,
                height: h,
                bgra_cache: vec![0u8; (w as usize) * (h as usize) * 4],
            })
        }
    }
}

impl Drop for LinuxX11Capturer {
    fn drop(&mut self) {
        unsafe {
            if !self.display.is_null() {
                (self.fn_close)(self.display);
            }
        }
    }
}

impl ScreenCapturer for LinuxX11Capturer {
    fn display_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn capture_in_place(&mut self, _timeout_ms: u32) -> Result<Option<(u64, Vec<DirtyRect>)>> {
        std::thread::sleep(Duration::from_millis(16));
        unsafe {
            // 检测 xrandr 分辨率热切换并自动重建缓冲
            let mut attrs: XWindowAttributes = std::mem::zeroed();
            if (self.fn_attr)(self.display, self.root, &mut attrs) != 0
                && attrs.width > 0
                && attrs.height > 0
            {
                let nw = attrs.width as u32;
                let nh = attrs.height as u32;
                if nw != self.width || nh != self.height {
                    self.width = nw;
                    self.height = nh;
                    self.bgra_cache.resize((nw as usize) * (nh as usize) * 4, 0);
                    tracing::info!("Linux X11 采集已热切换至新分辨率 {}×{}", nw, nh);
                }
            }
            let img = (self.fn_get_image)(
                self.display,
                self.root,
                0,
                0,
                self.width,
                self.height,
                ALL_PLANES,
                Z_PIXMAP,
            );
            if img.is_null() {
                return Ok(None);
            }
            let bpl = (*img).bytes_per_line as usize;
            let bpp = (*img).bits_per_pixel;
            let data = (*img).data;
            if !data.is_null() && bpp == 32 {
                let row_bytes = (self.width as usize) * 4;
                for y in 0..(self.height as usize) {
                    let src = std::slice::from_raw_parts(data.add(y * bpl), row_bytes);
                    let dst = &mut self.bgra_cache[y * row_bytes..(y + 1) * row_bytes];
                    dst.copy_from_slice(src);
                    for px in dst.chunks_exact_mut(4) {
                        px[3] = 255;
                    }
                }
            }
            (self.fn_destroy_image)(img);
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
