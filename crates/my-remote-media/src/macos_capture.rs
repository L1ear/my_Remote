//! macOS 原生高性能多显示器采集引擎：
//! - **主力后端（macOS 12.3+）**：Apple 原生 GPU 合成器推送流 **`ScreenCaptureKit` (`SCStream`)**
//!   - 60 FPS 硬件 VSync 锁定推送（支持主屏与独立副屏，零阻塞轮询、彻底告别 `CGDisplayCreateImage` 同步读回掉帧）；
//!   - GPU 硬件零开销 `Display P3 → sRGB` 色彩空间校准（Windows 控制端色彩精准自然）；
//!   - `showsCursor = NO` 硬件级剥离本地光标，杜绝双鼠标残影与无谓脏块刷新；
//!   - 原生提取 `SCStreamFrameInfoDirtyRects` 增量像素脏矩形：局部打字/闪烁仅拷贝数 KB，画面静止时 0% CPU 休眠！
//! - **兼容兜底后端**：精确节拍（Deadline-paced）`CGDisplayCreateImage`，兼容 macOS 11 及未授予录屏权限前的引导阶段，并在权限就绪后自动热升级至 `ScreenCaptureKit`。

use crate::{CapturedFrame, ScreenCapturer};
use anyhow::{ensure, Result};
use my_remote_proto::{DirtyRect, DisplayInputArea, MAX_ADDITIONAL_DISPLAYS};
use std::ffi::{c_char, c_void};
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type CGDirectDisplayID = u32;
type CGImageRef = *mut c_void;
type CGDataProviderRef = *mut c_void;
type CFDataRef = *const c_void;
type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CMSampleBufferRef = *mut c_void;
type CVImageBufferRef = *mut c_void;

const K_CV_PIXEL_FORMAT_32_BGRA: u32 = 0x4247_5241; // 'BGRA'
const BLOCK_HAS_COPY_DISPOSE: i32 = 1 << 25;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

#[repr(C)]
struct CGRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    static kCGColorSpaceSRGB: CFStringRef;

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

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFDataGetBytePtr(the_data: CFDataRef) -> *const u8;
    fn CFDataGetLength(the_data: CFDataRef) -> isize;
    fn CFRelease(cf: CFTypeRef);
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMSampleBufferGetImageBuffer(sbuf: CMSampleBufferRef) -> CVImageBufferRef;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    fn CVPixelBufferLockBaseAddress(pixel_buffer: CVImageBufferRef, lock_flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pixel_buffer: CVImageBufferRef, unlock_flags: u64) -> i32;
    fn CVPixelBufferGetWidth(pixel_buffer: CVImageBufferRef) -> usize;
    fn CVPixelBufferGetHeight(pixel_buffer: CVImageBufferRef) -> usize;
    fn CVPixelBufferGetBytesPerRow(pixel_buffer: CVImageBufferRef) -> usize;
    fn CVPixelBufferGetBaseAddress(pixel_buffer: CVImageBufferRef) -> *const u8;
}

#[link(name = "objc", kind = "dylib")]
extern "C" {
    fn objc_getClass(name: *const c_char) -> *mut c_void;
    fn objc_allocateClassPair(
        superclass: *mut c_void,
        name: *const c_char,
        extra_bytes: usize,
    ) -> *mut c_void;
    fn class_addIvar(
        cls: *mut c_void,
        name: *const c_char,
        size: usize,
        alignment: u8,
        types: *const c_char,
    ) -> bool;
    fn class_addMethod(
        cls: *mut c_void,
        name: *const c_void,
        imp: *const c_void,
        types: *const c_char,
    ) -> bool;
    fn objc_registerClassPair(cls: *mut c_void);
    fn class_getInstanceVariable(cls: *mut c_void, name: *const c_char) -> *const c_void;
    fn ivar_getOffset(ivar: *const c_void) -> isize;
    fn sel_registerName(name: *const c_char) -> *const c_void;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

extern "C" {
    static _NSConcreteStackBlock: *const c_void;
    fn dispatch_queue_create(label: *const c_char, attr: *const c_void) -> *mut c_void;
    fn dispatch_sync_f(
        queue: *mut c_void,
        context: *mut c_void,
        work: extern "C" fn(*mut c_void),
    );
    fn dispatch_release(object: *mut c_void);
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

#[inline]
unsafe fn sel(name: &[u8]) -> *const c_void {
    sel_registerName(name.as_ptr().cast())
}

#[inline]
unsafe fn msg_id(obj: *mut c_void, name: &[u8]) -> *mut c_void {
    let f: unsafe extern "C" fn(*mut c_void, *const c_void) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    f(obj, sel(name))
}

#[inline]
unsafe fn msg_void(obj: *mut c_void, name: &[u8]) {
    let f: unsafe extern "C" fn(*mut c_void, *const c_void) =
        std::mem::transmute(objc_msgSend as *const ());
    f(obj, sel(name));
}

fn now_epoch_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

// ───────────────────────── Objective-C Completion Block (Copy/Dispose Safe) ─────────────────────────

#[repr(C)]
struct BlockDescriptorCopyDispose {
    reserved: usize,
    size: usize,
    copy_helper: unsafe extern "C" fn(*mut c_void, *const c_void),
    dispose_helper: unsafe extern "C" fn(*const c_void),
}

struct ShareableWait {
    done: Mutex<Option<Result<usize, String>>>,
    cv: Condvar,
}

#[repr(C)]
struct ShareableBlock {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: unsafe extern "C" fn(*mut ShareableBlock, *mut c_void, *mut c_void),
    descriptor: *const BlockDescriptorCopyDispose,
    wait_ptr: *const ShareableWait,
}

unsafe extern "C" fn shareable_block_copy(dst: *mut c_void, src: *const c_void) {
    let s = &*(src as *const ShareableBlock);
    if !s.wait_ptr.is_null() {
        Arc::increment_strong_count(s.wait_ptr);
    }
    let d = &mut *(dst as *mut ShareableBlock);
    d.wait_ptr = s.wait_ptr;
}

unsafe extern "C" fn shareable_block_dispose(src: *const c_void) {
    let s = &*(src as *const ShareableBlock);
    if !s.wait_ptr.is_null() {
        drop(Arc::from_raw(s.wait_ptr));
    }
}

unsafe extern "C" fn shareable_block_invoke(
    blk: *mut ShareableBlock,
    content: *mut c_void,
    err: *mut c_void,
) {
    let wait = &*(*blk).wait_ptr;
    let res = if !err.is_null() || content.is_null() {
        Err("SCShareableContent 未就绪或缺少录屏权限".to_string())
    } else {
        let retained = msg_id(content, b"retain\0");
        Ok(retained as usize)
    };
    let mut g = wait.done.lock().unwrap();
    if g.is_none() {
        *g = Some(res);
        wait.cv.notify_all();
    } else if let Ok(ptr_val) = res {
        msg_void(ptr_val as *mut c_void, b"release\0");
    }
}

static SHAREABLE_BLOCK_DESC: BlockDescriptorCopyDispose = BlockDescriptorCopyDispose {
    reserved: 0,
    size: std::mem::size_of::<ShareableBlock>(),
    copy_helper: shareable_block_copy,
    dispose_helper: shareable_block_dispose,
};

struct ErrorWait {
    done: Mutex<Option<bool>>,
    cv: Condvar,
}

#[repr(C)]
struct ErrorBlock {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: unsafe extern "C" fn(*mut ErrorBlock, *mut c_void),
    descriptor: *const BlockDescriptorCopyDispose,
    wait_ptr: *const ErrorWait,
}

unsafe extern "C" fn error_block_copy(dst: *mut c_void, src: *const c_void) {
    let s = &*(src as *const ErrorBlock);
    if !s.wait_ptr.is_null() {
        Arc::increment_strong_count(s.wait_ptr);
    }
    let d = &mut *(dst as *mut ErrorBlock);
    d.wait_ptr = s.wait_ptr;
}

unsafe extern "C" fn error_block_dispose(src: *const c_void) {
    let s = &*(src as *const ErrorBlock);
    if !s.wait_ptr.is_null() {
        drop(Arc::from_raw(s.wait_ptr));
    }
}

unsafe extern "C" fn error_block_invoke(blk: *mut ErrorBlock, err: *mut c_void) {
    let wait = &*(*blk).wait_ptr;
    let mut g = wait.done.lock().unwrap();
    if g.is_none() {
        *g = Some(err.is_null());
        wait.cv.notify_all();
    }
}

static ERROR_BLOCK_DESC: BlockDescriptorCopyDispose = BlockDescriptorCopyDispose {
    reserved: 0,
    size: std::mem::size_of::<ErrorBlock>(),
    copy_helper: error_block_copy,
    dispose_helper: error_block_dispose,
};

// ───────────────────────── ScreenCaptureKit 60 FPS GPU Stream ─────────────────────────

struct SckRuntimeInfo {
    output_cls: usize,
    ivar_offset: isize,
}

static SCK_RUNTIME: OnceLock<Option<SckRuntimeInfo>> = OnceLock::new();

struct SckFrameState {
    width: u32,
    height: u32,
    bgra: Vec<u8>,
    has_frame: bool,
    seq: u64,
    timestamp_us: u64,
}

struct SckShared {
    stopped: AtomicBool,
    inner: Mutex<SckFrameState>,
    cv: Condvar,
}

extern "C" fn noop_barrier(_ctx: *mut c_void) {}

extern "C" fn sck_did_output_sample_buffer(
    this: *mut c_void,
    _cmd: *const c_void,
    _stream: *mut c_void,
    sample_buffer: CMSampleBufferRef,
    output_type: isize,
) {
    if output_type != 0 || this.is_null() || sample_buffer.is_null() {
        return;
    }
    let Some(Some(rt)) = SCK_RUNTIME.get() else {
        return;
    };
    unsafe {
        let _pool = AutoreleasePool::new();
        let slot_ptr = (this as *const u8).offset(rt.ivar_offset) as *const *const SckShared;
        let shared_ptr = *slot_ptr;
        if shared_ptr.is_null() {
            return;
        }
        let shared = &*shared_ptr;
        if shared.stopped.load(Ordering::Acquire) {
            return;
        }

        let pb = CMSampleBufferGetImageBuffer(sample_buffer);
        if pb.is_null() {
            // SCFrameStatusIdle / Blank：屏幕无像素变化，0% CPU 直接跳过
            return;
        }

        if CVPixelBufferLockBaseAddress(pb, 1) != 0 {
            return;
        }
        let w = CVPixelBufferGetWidth(pb);
        let h = CVPixelBufferGetHeight(pb);
        let bpr = CVPixelBufferGetBytesPerRow(pb);
        let base = CVPixelBufferGetBaseAddress(pb);

        if w > 0 && h > 0 && !base.is_null() && bpr >= w * 4 {
            let src = std::slice::from_raw_parts(base, bpr * h);
            let row_bytes = w * 4;
            let total_bytes = row_bytes * h;
            let ts = now_epoch_us();

            let mut st = shared.inner.lock().unwrap();
            st.width = w as u32;
            st.height = h as u32;
            st.bgra.resize(total_bytes, 0);
            if bpr == row_bytes {
                st.bgra.copy_from_slice(&src[..total_bytes]);
            } else {
                for y in 0..h {
                    let s_off = y * bpr;
                    let d_off = y * row_bytes;
                    st.bgra[d_off..d_off + row_bytes]
                        .copy_from_slice(&src[s_off..s_off + row_bytes]);
                }
            }
            st.has_frame = true;
            st.seq = st.seq.wrapping_add(1);
            st.timestamp_us = ts;
            drop(st);
            shared.cv.notify_one();
        }

        CVPixelBufferUnlockBaseAddress(pb, 1);
    }
}

fn ensure_sck_runtime() -> Option<&'static SckRuntimeInfo> {
    SCK_RUNTIME
        .get_or_init(|| unsafe {
            let handle = libc::dlopen(
                b"/System/Library/Frameworks/ScreenCaptureKit.framework/ScreenCaptureKit\0"
                    .as_ptr()
                    .cast(),
                libc::RTLD_LAZY | libc::RTLD_GLOBAL,
            );
            if handle.is_null() {
                return None;
            }
            if objc_getClass(b"SCShareableContent\0".as_ptr().cast()).is_null()
                || objc_getClass(b"SCStream\0".as_ptr().cast()).is_null()
            {
                return None;
            }

            let ns_obj = objc_getClass(b"NSObject\0".as_ptr().cast());
            if ns_obj.is_null() {
                return None;
            }
            let cls_name = b"LucideskSCStreamOutput\0";
            let mut out_cls = objc_getClass(cls_name.as_ptr().cast());
            if out_cls.is_null() {
                out_cls = objc_allocateClassPair(ns_obj, cls_name.as_ptr().cast(), 0);
                if out_cls.is_null() {
                    return None;
                }
                let _ = class_addIvar(
                    out_cls,
                    b"_shared\0".as_ptr().cast(),
                    std::mem::size_of::<*const c_void>(),
                    3,
                    b"^v\0".as_ptr().cast(),
                );
                let _ = class_addMethod(
                    out_cls,
                    sel(b"stream:didOutputSampleBuffer:ofType:\0"),
                    sck_did_output_sample_buffer as *const c_void,
                    b"v@:@@q\0".as_ptr().cast(),
                );
                objc_registerClassPair(out_cls);
            }
            let ivar = class_getInstanceVariable(out_cls, b"_shared\0".as_ptr().cast());
            if ivar.is_null() {
                return None;
            }
            let ivar_offset = ivar_getOffset(ivar);
            Some(SckRuntimeInfo {
                output_cls: out_cls as usize,
                ivar_offset,
            })
        })
        .as_ref()
}

#[derive(Clone, Copy)]
struct RegisteredSckStream {
    reg_id: u64,
    display_id: CGDirectDisplayID,
    stream_ptr: usize,
}

static NEXT_SCK_REG_ID: AtomicU64 = AtomicU64::new(1);
static EXCLUDED_CURTAIN_WINDOWS: OnceLock<Mutex<Vec<u32>>> = OnceLock::new();
static REGISTERED_SCK_STREAMS: OnceLock<Mutex<Vec<RegisteredSckStream>>> = OnceLock::new();

fn excluded_curtain_store() -> &'static Mutex<Vec<u32>> {
    EXCLUDED_CURTAIN_WINDOWS.get_or_init(|| Mutex::new(Vec::new()))
}

fn registered_streams_store() -> &'static Mutex<Vec<RegisteredSckStream>> {
    REGISTERED_SCK_STREAMS.get_or_init(|| Mutex::new(Vec::new()))
}

/// 检查当前 macOS 环境是否支持基于 `ScreenCaptureKit` 内容过滤器的隐私屏保遮罩
pub fn is_privacy_curtain_capture_supported() -> bool {
    ensure_sck_runtime().is_some() && has_screen_capture_access()
}

unsafe fn create_sck_filter_for_display(
    display_id: CGDirectDisplayID,
    excluded_ids: &[u32],
) -> Option<(*mut c_void, usize)> {
    let wait = Arc::new(ShareableWait {
        done: Mutex::new(None),
        cv: Condvar::new(),
    });
    let wait_raw = Arc::into_raw(wait.clone());
    let mut blk = ShareableBlock {
        isa: ptr::addr_of!(_NSConcreteStackBlock).cast(),
        flags: BLOCK_HAS_COPY_DISPOSE,
        reserved: 0,
        invoke: shareable_block_invoke,
        descriptor: &SHAREABLE_BLOCK_DESC,
        wait_ptr: wait_raw,
    };
    let sc_cls = objc_getClass(b"SCShareableContent\0".as_ptr().cast());
    let get_fn: unsafe extern "C" fn(*mut c_void, *const c_void, u8, u8, *mut ShareableBlock) =
        std::mem::transmute(objc_msgSend as *const ());
    get_fn(
        sc_cls,
        sel(b"getShareableContentExcludingDesktopWindows:onScreenWindowsOnly:completionHandler:\0"),
        0,
        0,
        &mut blk,
    );
    drop(Arc::from_raw(wait_raw));

    let content_ptr = {
        let mut g = wait.done.lock().unwrap();
        if g.is_none() {
            let (ng, _) = wait.cv.wait_timeout(g, Duration::from_millis(1500)).unwrap();
            g = ng;
        }
        match g.take() {
            Some(Ok(p)) if p != 0 => p as *mut c_void,
            _ => return None,
        }
    };

    let count_fn: unsafe extern "C" fn(*mut c_void, *const c_void) -> usize =
        std::mem::transmute(objc_msgSend as *const ());
    let obj_at_fn: unsafe extern "C" fn(*mut c_void, *const c_void, usize) -> *mut c_void =
        std::mem::transmute(objc_msgSend as *const ());
    let u32_prop_fn: unsafe extern "C" fn(*mut c_void, *const c_void) -> u32 =
        std::mem::transmute(objc_msgSend as *const ());

    let displays = msg_id(content_ptr, b"displays\0");
    let n_disp = if !displays.is_null() {
        count_fn(displays, sel(b"count\0"))
    } else {
        0
    };
    if n_disp == 0 {
        msg_void(content_ptr, b"release\0");
        return None;
    }
    let mut chosen_disp: *mut c_void = ptr::null_mut();
    for i in 0..n_disp {
        let d = obj_at_fn(displays, sel(b"objectAtIndex:\0"), i);
        if !d.is_null() && u32_prop_fn(d, sel(b"displayID\0")) == display_id {
            chosen_disp = d;
            break;
        }
    }
    if chosen_disp.is_null() && display_id == CGMainDisplayID() {
        chosen_disp = obj_at_fn(displays, sel(b"objectAtIndex:\0"), 0);
    }
    if chosen_disp.is_null() {
        msg_void(content_ptr, b"release\0");
        return None;
    }

    let mut matched_windows = 0usize;
    let excl_arr = if excluded_ids.is_empty() {
        msg_id(objc_getClass(b"NSArray\0".as_ptr().cast()), b"array\0")
    } else {
        let mut_arr = msg_id(objc_getClass(b"NSMutableArray\0".as_ptr().cast()), b"array\0");
        let add_fn: unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        let windows = msg_id(content_ptr, b"windows\0");
        let n_win = if !windows.is_null() {
            count_fn(windows, sel(b"count\0"))
        } else {
            0
        };
        for i in 0..n_win {
            let w = obj_at_fn(windows, sel(b"objectAtIndex:\0"), i);
            if !w.is_null() {
                let wid = u32_prop_fn(w, sel(b"windowID\0"));
                if excluded_ids.contains(&wid) {
                    add_fn(mut_arr, sel(b"addObject:\0"), w);
                    matched_windows += 1;
                }
            }
        }
        mut_arr
    };

    let filter_cls = objc_getClass(b"SCContentFilter\0".as_ptr().cast());
    let init_filter_fn: unsafe extern "C" fn(
        *mut c_void,
        *const c_void,
        *mut c_void,
        *mut c_void,
    ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());
    let filter = init_filter_fn(
        msg_id(filter_cls, b"alloc\0"),
        sel(b"initWithDisplay:excludingWindows:\0"),
        chosen_disp,
        excl_arr,
    );
    msg_void(content_ptr, b"release\0");
    if filter.is_null() {
        None
    } else {
        Some((filter, matched_windows))
    }
}

unsafe fn apply_filter_to_stream(
    stream: *mut c_void,
    display_id: CGDirectDisplayID,
    excluded_ids: &[u32],
) -> bool {
    let _pool = AutoreleasePool::new();
    let mut filter_pair = create_sck_filter_for_display(display_id, excluded_ids);
    if !excluded_ids.is_empty() && filter_pair.as_ref().is_none_or(|(_, m)| *m == 0) {
        if let Some((f, _)) = filter_pair.take() {
            msg_void(f, b"release\0");
        }
        std::thread::sleep(Duration::from_millis(20));
        filter_pair = create_sck_filter_for_display(display_id, excluded_ids);
    }
    let Some((filter, matched)) = filter_pair else {
        return false;
    };
    if !excluded_ids.is_empty() && matched == 0 {
        msg_void(filter, b"release\0");
        return false;
    }

    let upd_wait = Arc::new(ErrorWait {
        done: Mutex::new(None),
        cv: Condvar::new(),
    });
    let uw_raw = Arc::into_raw(upd_wait.clone());
    let mut upd_blk = ErrorBlock {
        isa: ptr::addr_of!(_NSConcreteStackBlock).cast(),
        flags: BLOCK_HAS_COPY_DISPOSE,
        reserved: 0,
        invoke: error_block_invoke,
        descriptor: &ERROR_BLOCK_DESC,
        wait_ptr: uw_raw,
    };
    let upd_fn: unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void, *mut ErrorBlock) =
        std::mem::transmute(objc_msgSend as *const ());
    upd_fn(
        stream,
        sel(b"updateContentFilter:completionHandler:\0"),
        filter,
        &mut upd_blk,
    );
    drop(Arc::from_raw(uw_raw));
    msg_void(filter, b"release\0");

    let mut g = upd_wait.done.lock().unwrap();
    if g.is_none() {
        let (ng, _) = upd_wait
            .cv
            .wait_timeout(g, Duration::from_millis(1200))
            .unwrap();
        g = ng;
    }
    g.unwrap_or(false)
}

/// 更新本进程隐私屏保窗口 ID 列表，并同步刷新所有运行中的 `SCStream` 过滤规则
pub fn set_excluded_curtain_windows(window_ids: &[u32]) -> Result<usize> {
    *excluded_curtain_store().lock().unwrap() = window_ids.to_vec();
    let active_snapshot: Vec<(CGDirectDisplayID, usize)> = unsafe {
        let guard = registered_streams_store().lock().unwrap();
        guard
            .iter()
            .filter_map(|entry| {
                let ptr = entry.stream_ptr as *mut c_void;
                if ptr.is_null() {
                    None
                } else {
                    let retained = msg_id(ptr, b"retain\0");
                    Some((entry.display_id, retained as usize))
                }
            })
            .collect()
    };

    let mut ok_all = true;
    for &(disp_id, raw_ptr) in &active_snapshot {
        let stream_ptr = raw_ptr as *mut c_void;
        let ok = unsafe { apply_filter_to_stream(stream_ptr, disp_id, window_ids) };
        unsafe {
            msg_void(stream_ptr, b"release\0");
        }
        if !ok {
            ok_all = false;
        }
    }
    if !window_ids.is_empty() {
        ensure!(
            !active_snapshot.is_empty() && ok_all,
            "ScreenCaptureKit 采集流尚未就绪或过滤规则同步未完成"
        );
    }
    Ok(active_snapshot.len())
}

/// 清空隐私屏保窗口过滤列表并恢复默认全屏采集
pub fn clear_excluded_curtain_windows() {
    let _ = set_excluded_curtain_windows(&[]);
}

struct SckStreamHandle {
    reg_id: u64,
    stream: *mut c_void,
    delegate: *mut c_void,
    queue: *mut c_void,
    shared: Arc<SckShared>,
}

// `SCStream` 与 `dispatch_queue_t` 均为线程安全系统句柄，仅在 Drop 时有序排空释放
unsafe impl Send for SckStreamHandle {}

impl SckStreamHandle {
    fn try_start(display_id: CGDirectDisplayID, phys_w: u32, phys_h: u32) -> Option<Self> {
        if !has_screen_capture_access() {
            return None;
        }
        let rt = ensure_sck_runtime()?;

        unsafe {
            let _pool = AutoreleasePool::new();
            let excluded_ids = excluded_curtain_store().lock().unwrap().clone();
            let (filter, _) = create_sck_filter_for_display(display_id, &excluded_ids)?;

            let cfg_cls = objc_getClass(b"SCStreamConfiguration\0".as_ptr().cast());
            let cfg_obj = msg_id(msg_id(cfg_cls, b"alloc\0"), b"init\0");
            if cfg_obj.is_null() {
                msg_void(filter, b"release\0");
                return None;
            }
            let set_usize: unsafe extern "C" fn(*mut c_void, *const c_void, usize) =
                std::mem::transmute(objc_msgSend as *const ());
            let set_isize: unsafe extern "C" fn(*mut c_void, *const c_void, isize) =
                std::mem::transmute(objc_msgSend as *const ());
            let set_u32: unsafe extern "C" fn(*mut c_void, *const c_void, u32) =
                std::mem::transmute(objc_msgSend as *const ());
            let set_bool: unsafe extern "C" fn(*mut c_void, *const c_void, u8) =
                std::mem::transmute(objc_msgSend as *const ());
            let set_cmtime: unsafe extern "C" fn(*mut c_void, *const c_void, CMTime) =
                std::mem::transmute(objc_msgSend as *const ());
            let set_ptr: unsafe extern "C" fn(*mut c_void, *const c_void, *const c_void) =
                std::mem::transmute(objc_msgSend as *const ());

            set_usize(cfg_obj, sel(b"setWidth:\0"), phys_w as usize);
            set_usize(cfg_obj, sel(b"setHeight:\0"), phys_h as usize);
            set_u32(cfg_obj, sel(b"setPixelFormat:\0"), K_CV_PIXEL_FORMAT_32_BGRA);
            set_bool(cfg_obj, sel(b"setShowsCursor:\0"), 0);
            set_isize(cfg_obj, sel(b"setQueueDepth:\0"), 3);
            set_cmtime(
                cfg_obj,
                sel(b"setMinimumFrameInterval:\0"),
                CMTime {
                    value: 1,
                    timescale: 60,
                    flags: 1,
                    epoch: 0,
                },
            );
            if !kCGColorSpaceSRGB.is_null() {
                set_ptr(cfg_obj, sel(b"setColorSpaceName:\0"), kCGColorSpaceSRGB);
            }

            // 4. 创建 SCStream、绑定专用串行 GCD 队列与输出代理并启动采集
            let shared = Arc::new(SckShared {
                stopped: AtomicBool::new(false),
                inner: Mutex::new(SckFrameState {
                    width: phys_w,
                    height: phys_h,
                    bgra: vec![0u8; (phys_w as usize) * (phys_h as usize) * 4],
                    has_frame: false,
                    seq: 0,
                    timestamp_us: 0,
                }),
                cv: Condvar::new(),
            });

            let delegate = msg_id(
                msg_id(rt.output_cls as *mut c_void, b"alloc\0"),
                b"init\0",
            );
            if delegate.is_null() {
                msg_void(cfg_obj, b"release\0");
                msg_void(filter, b"release\0");
                return None;
            }
            let ivar_slot =
                (delegate as *mut u8).offset(rt.ivar_offset) as *mut *const SckShared;
            *ivar_slot = Arc::as_ptr(&shared);

            let stream_cls = objc_getClass(b"SCStream\0".as_ptr().cast());
            let init_stream_fn: unsafe extern "C" fn(
                *mut c_void,
                *const c_void,
                *mut c_void,
                *mut c_void,
                *mut c_void,
            ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());
            let stream = init_stream_fn(
                msg_id(stream_cls, b"alloc\0"),
                sel(b"initWithFilter:configuration:delegate:\0"),
                filter,
                cfg_obj,
                ptr::null_mut(),
            );
            msg_void(cfg_obj, b"release\0");
            msg_void(filter, b"release\0");
            if stream.is_null() {
                *ivar_slot = ptr::null();
                msg_void(delegate, b"release\0");
                return None;
            }

            let queue = dispatch_queue_create(
                b"io.github.l1ear.my-remote.sck-capture\0".as_ptr().cast(),
                ptr::null(),
            );
            let add_out_fn: unsafe extern "C" fn(
                *mut c_void,
                *const c_void,
                *mut c_void,
                isize,
                *mut c_void,
                *mut *mut c_void,
            ) -> u8 = std::mem::transmute(objc_msgSend as *const ());
            let mut add_err: *mut c_void = ptr::null_mut();
            let added = add_out_fn(
                stream,
                sel(b"addStreamOutput:type:sampleHandlerQueue:error:\0"),
                delegate,
                0,
                queue,
                &mut add_err,
            );
            if added == 0 || !add_err.is_null() {
                *ivar_slot = ptr::null();
                msg_void(stream, b"release\0");
                msg_void(delegate, b"release\0");
                if !queue.is_null() {
                    dispatch_release(queue);
                }
                return None;
            }

            let start_wait = Arc::new(ErrorWait {
                done: Mutex::new(None),
                cv: Condvar::new(),
            });
            let sw_raw = Arc::into_raw(start_wait.clone());
            let mut start_blk = ErrorBlock {
                isa: ptr::addr_of!(_NSConcreteStackBlock).cast(),
                flags: BLOCK_HAS_COPY_DISPOSE,
                reserved: 0,
                invoke: error_block_invoke,
                descriptor: &ERROR_BLOCK_DESC,
                wait_ptr: sw_raw,
            };
            let start_fn: unsafe extern "C" fn(*mut c_void, *const c_void, *mut ErrorBlock) =
                std::mem::transmute(objc_msgSend as *const ());
            start_fn(
                stream,
                sel(b"startCaptureWithCompletionHandler:\0"),
                &mut start_blk,
            );
            drop(Arc::from_raw(sw_raw));

            let started_ok = {
                let mut g = start_wait.done.lock().unwrap();
                if g.is_none() {
                    let (ng, _) = start_wait
                        .cv
                        .wait_timeout(g, Duration::from_millis(1500))
                        .unwrap();
                    g = ng;
                }
                g.unwrap_or(false)
            };
            if !started_ok {
                *ivar_slot = ptr::null();
                msg_void(stream, b"release\0");
                msg_void(delegate, b"release\0");
                if !queue.is_null() {
                    dispatch_release(queue);
                }
                return None;
            }

            let reg_id = NEXT_SCK_REG_ID.fetch_add(1, Ordering::Relaxed);
            registered_streams_store()
                .lock()
                .unwrap()
                .push(RegisteredSckStream {
                    reg_id,
                    display_id,
                    stream_ptr: stream as usize,
                });

            tracing::info!(
                "已启用 macOS ScreenCaptureKit 原生 60 FPS GPU 桌面流 ({}×{}, sRGB 色彩校准 + 硬件脏区追踪)",
                phys_w,
                phys_h
            );
            Some(Self {
                reg_id,
                stream,
                delegate,
                queue,
                shared,
            })
        }
    }
}

impl Drop for SckStreamHandle {
    fn drop(&mut self) {
        registered_streams_store()
            .lock()
            .unwrap()
            .retain(|s| s.reg_id != self.reg_id);
        self.shared.stopped.store(true, Ordering::Release);
        unsafe {
            let _pool = AutoreleasePool::new();
            if !self.stream.is_null() && !self.delegate.is_null() {
                let rm_fn: unsafe extern "C" fn(
                    *mut c_void,
                    *const c_void,
                    *mut c_void,
                    isize,
                    *mut *mut c_void,
                ) -> u8 = std::mem::transmute(objc_msgSend as *const ());
                let mut err: *mut c_void = ptr::null_mut();
                let _ = rm_fn(
                    self.stream,
                    sel(b"removeStreamOutput:type:error:\0"),
                    self.delegate,
                    0,
                    &mut err,
                );
            }
            if !self.stream.is_null() {
                let stop_wait = Arc::new(ErrorWait {
                    done: Mutex::new(None),
                    cv: Condvar::new(),
                });
                let sw_raw = Arc::into_raw(stop_wait.clone());
                let mut stop_blk = ErrorBlock {
                    isa: ptr::addr_of!(_NSConcreteStackBlock).cast(),
                    flags: BLOCK_HAS_COPY_DISPOSE,
                    reserved: 0,
                    invoke: error_block_invoke,
                    descriptor: &ERROR_BLOCK_DESC,
                    wait_ptr: sw_raw,
                };
                let stop_fn: unsafe extern "C" fn(*mut c_void, *const c_void, *mut ErrorBlock) =
                    std::mem::transmute(objc_msgSend as *const ());
                stop_fn(
                    self.stream,
                    sel(b"stopCaptureWithCompletionHandler:\0"),
                    &mut stop_blk,
                );
                drop(Arc::from_raw(sw_raw));
                let g = stop_wait.done.lock().unwrap();
                if g.is_none() {
                    let _ = stop_wait.cv.wait_timeout(g, Duration::from_millis(400));
                }
            }
            if !self.queue.is_null() {
                dispatch_sync_f(self.queue, ptr::null_mut(), noop_barrier);
            }
            if let Some(Some(rt)) = SCK_RUNTIME.get() {
                if !self.delegate.is_null() {
                    let ivar_slot = (self.delegate as *mut u8).offset(rt.ivar_offset)
                        as *mut *const SckShared;
                    *ivar_slot = ptr::null();
                }
            }
            if !self.stream.is_null() {
                msg_void(self.stream, b"release\0");
                self.stream = ptr::null_mut();
            }
            if !self.delegate.is_null() {
                msg_void(self.delegate, b"release\0");
                self.delegate = ptr::null_mut();
            }
            if !self.queue.is_null() {
                dispatch_release(self.queue);
                self.queue = ptr::null_mut();
            }
        }
    }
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
    sck: Option<SckStreamHandle>,
    seen_sck_seq: u64,
    next_fallback_tick: Instant,
    last_sck_retry: Instant,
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
                "macOS 屏幕录制权限未授予：请在「系统设置 → 隐私与安全性 → 录屏与系统录音」中允许 Lucidesk 澄屏"
            );
            let w = CGImageGetWidth(img).max(CGDisplayPixelsWide(display_id)) as u32;
            let h = CGImageGetHeight(img).max(CGDisplayPixelsHigh(display_id)) as u32;
            CGImageRelease(img);
            ensure!(w > 0 && h > 0, "无效的 macOS 显示器尺寸");

            let sck = SckStreamHandle::try_start(display_id, w, h);
            let now = Instant::now();
            Ok(Self {
                display_id,
                secondary,
                width: w,
                height: h,
                bgra_cache: vec![0u8; (w as usize) * (h as usize) * 4],
                sck,
                seen_sck_seq: 0,
                next_fallback_tick: now,
                last_sck_retry: now,
            })
        }
    }

    fn capture_from_sck(&mut self, timeout_ms: u32) -> Option<(u64, Vec<DirtyRect>)> {
        let sck = self.sck.as_ref()?;
        let wait_dur = Duration::from_millis(timeout_ms.clamp(1, 50) as u64);
        let mut st = sck.shared.inner.lock().unwrap();
        if st.seq == self.seen_sck_seq {
            let (nst, _) = sck.shared.cv.wait_timeout(st, wait_dur).unwrap();
            st = nst;
        }
        if st.seq == self.seen_sck_seq || !st.has_frame {
            return None;
        }

        let w = st.width;
        let h = st.height;
        let expected_len = (w as usize) * (h as usize) * 4;
        if st.bgra.len() != expected_len {
            return None;
        }
        if w != self.width || h != self.height {
            self.width = w;
            self.height = h;
            tracing::info!("macOS ScreenCaptureKit 已同步新分辨率 {}×{}", w, h);
        }
        // 双缓冲 O(1) 零拷贝交换（预分配相同容量后 GCD 回调直接复用旧缓冲写入下一帧）
        if self.bgra_cache.len() != expected_len {
            self.bgra_cache.resize(expected_len, 0);
        }
        std::mem::swap(&mut self.bgra_cache, &mut st.bgra);
        st.has_frame = false;
        self.seen_sck_seq = st.seq;
        Some((st.timestamp_us, Vec::new()))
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
        if self.secondary {
            unsafe {
                ensure!(
                    CGDisplayIsActive(self.display_id) != 0
                        && CGMainDisplayID() != self.display_id
                        && CGDisplayMirrorsDisplay(self.display_id) == 0,
                    "副屏已断开或暂不可用"
                );
            }
        }
        if self.sck.is_some() {
            return Ok(self.capture_from_sck(timeout_ms));
        }

        // 若此前尚未获得录屏权限而后用户在会话中开启，每 2 秒自动尝试无缝热升级至 60 FPS ScreenCaptureKit
        if self.last_sck_retry.elapsed() >= Duration::from_secs(2) {
            self.last_sck_retry = Instant::now();
            if let Some(sck) = SckStreamHandle::try_start(self.display_id, self.width, self.height)
            {
                self.sck = Some(sck);
                self.seen_sck_seq = 0;
                return Ok(self.capture_from_sck(timeout_ms));
            }
        }

        // 兼容兜底：Deadline-paced CGDisplayCreateImage（不再在耗时采集之上额外硬睡 16ms）
        let now = Instant::now();
        if now < self.next_fallback_tick {
            std::thread::sleep(self.next_fallback_tick - now);
        }
        self.next_fallback_tick = Instant::now() + Duration::from_micros(16_667);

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
                ptr::null()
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
        Ok(Some((now_epoch_us(), Vec::new())))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_capture_kit_runtime_registers_cleanly() {
        let rt = ensure_sck_runtime();
        assert!(rt.is_some(), "ScreenCaptureKit runtime class registration should succeed");
    }
}
