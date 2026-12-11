//! Windows 原生 Win32 剪贴板后端：
//! - 复用公共底座 `WinSessionImpersonator` 模拟同会话交互用户；
//! - 线程内注册隐藏 `HWND_MESSAGE` 窗口 + `AddClipboardFormatListener` (`WM_CLIPBOARDUPDATE`) 实现毫秒级事件唤醒，
//!   在受限 WindowStation 上自动降级为 `GetClipboardSequenceNumber()` 轮询；
//! - 原生读取顺序 `CF_HDROP` -> `PNG / CF_DIBV5 / CF_DIB / CF_BITMAP` -> `CF_UNICODETEXT`，彻底规避 `arboard` DIBV5 缺陷。

use super::{ClipboardBackend, LocalClipboardItem, OsPollDecision, SignalBatch};
use crate::clipboard::dib_codec::{build_windows_dibv5_bytes, decode_windows_dib_to_rgba};
use crate::clipboard::sync_engine::canonical_rgba_sha256;
use crate::clipboard::ClipSignal;
use anyhow::{anyhow, ensure, Context, Result};
use my_remote_common::win_impersonate::{ImpersonationGuard, WinSessionImpersonator};
use my_remote_proto::MAX_CLIPBOARD_IMAGE_RAW_BYTES;
use std::ffi::OsString;
use std::io::Cursor;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, OnceLock};
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardSequenceNumber, GetOpenClipboardWindow, IsClipboardFormatAvailable, OpenClipboard,
    RegisterClipboardFormatW, RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
};
use windows::Win32::System::Ole::{CF_BITMAP, CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetWindowLongPtrW,
    MsgWaitForMultipleObjectsEx, PeekMessageW, RegisterClassW, SetWindowLongPtrW, TranslateMessage,
    GWLP_USERDATA, HWND_MESSAGE, MSG, MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLIPBOARDUPDATE, WNDCLASSW,
};

struct WinWakeEvent(HANDLE);

// Win32 Event HANDLE 可跨线程安全调用 SetEvent / MsgWaitForMultipleObjectsEx
unsafe impl Send for WinWakeEvent {}
unsafe impl Sync for WinWakeEvent {}

impl Drop for WinWakeEvent {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

#[derive(Clone)]
pub(super) struct WinWakeNotifier {
    event: Option<Arc<WinWakeEvent>>,
}

impl WinWakeNotifier {
    pub(super) fn new() -> Self {
        let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.ok();
        Self {
            event: handle.map(|h| Arc::new(WinWakeEvent(h))),
        }
    }

    pub(super) fn wake(&self) {
        if let Some(ev) = &self.event {
            let _ = unsafe { SetEvent(ev.0) };
        }
    }

    fn raw_handle(&self) -> Option<HANDLE> {
        self.event.as_ref().map(|e| e.0)
    }
}

/// 隐藏 `HWND_MESSAGE` 剪贴板变更监听窗口（事件驱动唤醒，Drop 时严格先注销并销毁窗口再释放标记指针）
struct ClipboardEventWindow {
    hwnd: HWND,
    updated_ptr: *mut AtomicBool,
}

unsafe impl Send for ClipboardEventWindow {}

impl ClipboardEventWindow {
    fn try_create() -> Option<Self> {
        static CLASS_REGISTERED: OnceLock<bool> = OnceLock::new();
        let class_name: Vec<u16> = "LucideskClipListenerWnd\0".encode_utf16().collect();

        let hinstance = unsafe { GetModuleHandleW(None) }.ok()?;
        let registered = *CLASS_REGISTERED.get_or_init(|| {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(clip_listener_wnd_proc),
                hInstance: hinstance.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let atom = unsafe { RegisterClassW(&wc) };
            atom != 0 || unsafe { GetLastError().0 } == 1410 // ERROR_CLASS_ALREADY_EXISTS
        });
        if !registered {
            return None;
        }

        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name.as_ptr()),
                PCWSTR::null(),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(hinstance.into()),
                None,
            )
        }
        .ok()?;

        let updated_ptr = Box::into_raw(Box::new(AtomicBool::new(false)));
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, updated_ptr as isize);
        }

        if unsafe { AddClipboardFormatListener(hwnd) }.is_err() {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(hwnd);
                drop(Box::from_raw(updated_ptr));
            }
            return None;
        }

        Some(Self { hwnd, updated_ptr })
    }

    fn pump_and_take_changed(&self) -> bool {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            (*self.updated_ptr).swap(false, Ordering::AcqRel)
        }
    }
}

impl Drop for ClipboardEventWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = RemoveClipboardFormatListener(self.hwnd);
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
            drop(Box::from_raw(self.updated_ptr));
        }
    }
}

unsafe extern "system" fn clip_listener_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLIPBOARDUPDATE {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const AtomicBool;
        if !ptr.is_null() {
            (*ptr).store(true, Ordering::Release);
        }
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

pub(super) struct WindowsClipboardBackend {
    role: &'static str,
    wake: WinWakeNotifier,
    listener_wnd: Option<ClipboardEventWindow>,
    err_throttle: WinClipErrorThrottle,
    last_seq: u32,
    zero_seq_warned: bool,
    last_zero_seq_read: Instant,
}

impl WindowsClipboardBackend {
    pub(super) fn new(role: &'static str, wake: WinWakeNotifier) -> Result<Self> {
        let listener_wnd = ClipboardEventWindow::try_create();
        if listener_wnd.is_some() {
            tracing::debug!("Windows 剪贴板已启用事件监听 (AddClipboardFormatListener, {role})");
        } else {
            tracing::debug!("Windows 剪贴板事件监听不可用，使用序号轮询模式 ({role})");
        }
        Ok(Self {
            role,
            wake,
            listener_wnd,
            err_throttle: WinClipErrorThrottle::new(),
            last_seq: clipboard_seq_num(),
            zero_seq_warned: false,
            last_zero_seq_read: Instant::now(),
        })
    }
}

impl ClipboardBackend for WindowsClipboardBackend {
    fn poll_interval(&self) -> Duration {
        if self.listener_wnd.is_some() {
            // 事件驱动为主（<1ms 唤醒），500ms 仅作序号兜底防漏
            Duration::from_millis(500)
        } else {
            Duration::from_millis(120)
        }
    }

    fn wait_for_signal(
        &mut self,
        signal_rx: &std_mpsc::Receiver<ClipSignal>,
        timeout: Duration,
    ) -> SignalBatch {
        let mut batch = SignalBatch::default();

        if let Some(wnd) = &self.listener_wnd {
            if wnd.pump_and_take_changed() {
                batch.os_clipboard_event = true;
            }
            if batch.drain_nonblocking(signal_rx) || batch.disconnected || batch.os_clipboard_event {
                return batch;
            }
            let wait_ms = timeout.as_millis().min(u32::MAX as u128 - 1) as u32;
            if wait_ms > 0 {
                if let Some(handle) = self.wake.raw_handle() {
                    let handles = [handle];
                    unsafe {
                        let _ = MsgWaitForMultipleObjectsEx(
                            Some(&handles),
                            wait_ms,
                            QS_ALLINPUT,
                            MWMO_INPUTAVAILABLE,
                        );
                    }
                } else {
                    unsafe {
                        let _ = MsgWaitForMultipleObjectsEx(
                            None,
                            wait_ms.min(80),
                            QS_ALLINPUT,
                            MWMO_INPUTAVAILABLE,
                        );
                    }
                }
            }
            if wnd.pump_and_take_changed() {
                batch.os_clipboard_event = true;
            }
            batch.drain_nonblocking(signal_rx);
            return batch;
        }

        // 无事件监听窗口时直接阻塞在 signal_rx.recv_timeout
        match signal_rx.recv_timeout(timeout) {
            Ok(first) => {
                batch.absorb(first);
                batch.drain_nonblocking(signal_rx);
            }
            Err(std_mpsc::RecvTimeoutError::Timeout) => {}
            Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                batch.disconnected = true;
            }
        }
        batch
    }

    fn check_os_change(&mut self, poked_or_retry: bool, os_event: bool) -> OsPollDecision {
        let seq = clipboard_seq_num();
        if seq == 0 {
            if !self.zero_seq_warned {
                self.zero_seq_warned = true;
                tracing::warn!(
                    "GetClipboardSequenceNumber 返回 0 ({})，当前窗口站可能缺少 WINSTA_ACCESSCLIPBOARD 权限，降级为低频轮询",
                    self.role
                );
            }
            if os_event
                || poked_or_retry
                || self.last_zero_seq_read.elapsed() >= Duration::from_secs(1)
            {
                self.last_zero_seq_read = Instant::now();
                OsPollDecision {
                    should_read: true,
                    os_changed: os_event,
                }
            } else {
                OsPollDecision {
                    should_read: false,
                    os_changed: false,
                }
            }
        } else if seq != self.last_seq {
            self.last_seq = seq;
            OsPollDecision {
                should_read: true,
                os_changed: true,
            }
        } else {
            OsPollDecision {
                should_read: poked_or_retry || os_event,
                os_changed: os_event,
            }
        }
    }

    fn sync_os_change_baseline(&mut self) {
        self.last_seq = clipboard_seq_num();
        if let Some(wnd) = &self.listener_wnd {
            // 吸收我们自己刚写入系统剪贴板所产生的 WM_CLIPBOARDUPDATE，避免多余回读
            let _ = wnd.pump_and_take_changed();
        }
    }

    fn read_with_retry(&mut self) -> LocalClipboardItem {
        read_local_clipboard_windows(self.role, &mut self.err_throttle)
    }

    fn write_text_with_retry(&mut self, text: &str) -> bool {
        write_windows_text_with_retry(text)
    }

    fn write_image_with_retry(&mut self, width: u32, height: u32, rgba: &[u8]) -> bool {
        write_windows_image_with_retry(width, height, rgba)
    }

    fn readback_image_sha256(&mut self) -> Option<[u8; 32]> {
        readback_windows_image_sha256()
    }

    fn write_files_with_retry(&mut self, paths: &[PathBuf]) -> bool {
        write_windows_files_with_retry(paths)
    }
}

fn clipboard_seq_num() -> u32 {
    unsafe { GetClipboardSequenceNumber() }
}

/// RAII 交互用户令牌模拟守卫：复用公共底座 `WinSessionImpersonator`
pub(super) struct InteractiveUserImpersonationGuard {
    guard: Option<ImpersonationGuard>,
}

impl InteractiveUserImpersonationGuard {
    pub(super) fn acquire() -> Self {
        Self {
            guard: WinSessionImpersonator::try_enter_same_session_user(),
        }
    }

    fn is_active(&self) -> bool {
        self.guard.is_some()
    }
}

struct ClipboardLock;

impl ClipboardLock {
    fn open() -> std::result::Result<Self, windows::core::Error> {
        unsafe { OpenClipboard(None)? };
        Ok(Self)
    }
}

impl Drop for ClipboardLock {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

pub(super) struct WinClipErrorThrottle {
    last_msg: String,
    last_logged_at: Option<Instant>,
}

impl WinClipErrorThrottle {
    pub(super) fn new() -> Self {
        Self {
            last_msg: String::new(),
            last_logged_at: None,
        }
    }

    pub(super) fn warn(&mut self, msg: String) {
        let should_log = self.last_msg != msg
            || self
                .last_logged_at
                .map_or(true, |t| t.elapsed() >= Duration::from_secs(5));
        if should_log {
            tracing::warn!("{msg}");
            self.last_msg = msg;
            self.last_logged_at = Some(Instant::now());
        }
    }
}

fn register_format_cached(slot: &'static OnceLock<u32>, name: &str) -> u32 {
    *slot.get_or_init(|| {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
    })
}

fn png_clipboard_format() -> u32 {
    static FMT: OnceLock<u32> = OnceLock::new();
    register_format_cached(&FMT, "PNG")
}

fn preferred_drop_effect_format() -> u32 {
    static FMT: OnceLock<u32> = OnceLock::new();
    register_format_cached(&FMT, "Preferred DropEffect")
}

fn copy_hglobal_bytes(handle: HANDLE) -> Result<Vec<u8>> {
    let hglobal = HGLOBAL(handle.0);
    unsafe {
        let size = GlobalSize(hglobal);
        ensure!(size > 0, "GlobalSize 返回 0 (err={:?})", GetLastError());
        let ptr = GlobalLock(hglobal);
        ensure!(!ptr.is_null(), "GlobalLock 返回空指针 (err={:?})", GetLastError());
        let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec();
        let _ = GlobalUnlock(hglobal);
        Ok(bytes)
    }
}

fn alloc_hglobal_bytes(bytes: &[u8]) -> Result<HGLOBAL> {
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len())
            .context("GlobalAlloc 失败")?;
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let err = GetLastError();
            let _ = GlobalFree(Some(hmem));
            return Err(anyhow!("GlobalLock 失败 ({err:?})"));
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(hmem);
        Ok(hmem)
    }
}

fn decode_png_to_rgba(png_bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    use image::ImageDecoder;
    let decoder = image::codecs::png::PngDecoder::new(Cursor::new(png_bytes))
        .context("解析剪贴板 PNG 头失败")?;
    let (w, h) = decoder.dimensions();
    let raw_bytes = (w as u64)
        .checked_mul(h as u64)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| anyhow!("PNG 尺寸溢出: {w}×{h}"))?;
    ensure!(
        w > 0 && h > 0 && raw_bytes <= MAX_CLIPBOARD_IMAGE_RAW_BYTES,
        "PNG 图像尺寸非法或超限 ({w}×{h})"
    );
    let dyn_img = image::DynamicImage::from_decoder(decoder).context("解码剪贴板 PNG 失败")?;
    let rgba = dyn_img.into_rgba8().into_raw();
    Ok((w, h, rgba))
}

fn encode_rgba_to_png_fast(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::ImageEncoder;
    let mut out = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Sub);
    encoder
        .write_image(rgba, width, height, image::ExtendedColorType::Rgba8)
        .context("编码剪贴板 PNG 失败")?;
    Ok(out)
}

fn read_cf_hdrop_files(handle: HANDLE) -> Result<Vec<PathBuf>> {
    let hdrop = HDROP(handle.0);
    unsafe {
        let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
        ensure!(
            count > 0,
            "DragQueryFileW 返回 0 个文件 (err={:?})",
            GetLastError()
        );
        let mut files = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = DragQueryFileW(hdrop, i, None);
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; len as usize + 1];
            let written = DragQueryFileW(hdrop, i, Some(&mut buf));
            if written > 0 {
                let s = OsString::from_wide(&buf[..written as usize]);
                files.push(PathBuf::from(s));
            }
        }
        ensure!(!files.is_empty(), "DragQueryFileW 未提取到有效路径");
        Ok(files)
    }
}

fn read_cf_bitmap_to_rgba(handle: HANDLE) -> Result<(u32, u32, Vec<u8>)> {
    let hbmp = HBITMAP(handle.0);
    unsafe {
        let mut bmp = BITMAP::default();
        let got = GetObjectW(
            HGDIOBJ(hbmp.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some((&mut bmp as *mut BITMAP).cast()),
        );
        ensure!(got != 0, "GetObjectW(CF_BITMAP) 失败 ({:?})", GetLastError());
        ensure!(
            bmp.bmWidth > 0 && bmp.bmHeight > 0,
            "CF_BITMAP 尺寸非法 ({}×{})",
            bmp.bmWidth,
            bmp.bmHeight
        );
        let width = bmp.bmWidth as u32;
        let height = bmp.bmHeight as u32;
        let raw_bytes = (width as u64)
            .checked_mul(height as u64)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| anyhow!("CF_BITMAP 尺寸溢出"))?;
        ensure!(
            raw_bytes <= MAX_CLIPBOARD_IMAGE_RAW_BYTES,
            "CF_BITMAP 超出上限 ({width}×{height})"
        );

        let hdc = GetDC(None);
        ensure!(!hdc.is_invalid(), "GetDC(NULL) 失败 ({:?})", GetLastError());
        struct ScreenDcGuard(windows::Win32::Graphics::Gdi::HDC);
        impl Drop for ScreenDcGuard {
            fn drop(&mut self) {
                let _ = unsafe { ReleaseDC(None, self.0) };
            }
        }
        let _dc_guard = ScreenDcGuard(hdc);

        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; raw_bytes as usize];
        let lines = GetDIBits(
            hdc,
            hbmp,
            0,
            height,
            Some(buf.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        ensure!(lines != 0, "GetDIBits(CF_BITMAP) 失败 ({:?})", GetLastError());

        let mut any_alpha_nonzero = false;
        for px in buf.chunks_exact_mut(4) {
            px.swap(0, 2);
            if px[3] != 0 {
                any_alpha_nonzero = true;
            }
        }
        if !any_alpha_nonzero {
            for px in buf.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
        Ok((width, height, buf))
    }
}

fn read_cf_unicodetext(handle: HANDLE) -> Result<String> {
    let bytes = copy_hglobal_bytes(handle)?;
    let u16_count = bytes.len() / 2;
    let mut units = Vec::with_capacity(u16_count);
    for ch in bytes.chunks_exact(2) {
        let v = u16::from_le_bytes([ch[0], ch[1]]);
        if v == 0 {
            break;
        }
        units.push(v);
    }
    Ok(String::from_utf16_lossy(&units))
}

fn read_locked_windows_image() -> Option<Result<(u32, u32, Vec<u8>)>> {
    let png_fmt = png_clipboard_format();
    let png_avail = png_fmt != 0 && unsafe { IsClipboardFormatAvailable(png_fmt).is_ok() };
    let dibv5_avail = unsafe { IsClipboardFormatAvailable(CF_DIBV5.0 as u32).is_ok() };
    let dib_avail = unsafe { IsClipboardFormatAvailable(CF_DIB.0 as u32).is_ok() };
    let bmp_avail = unsafe { IsClipboardFormatAvailable(CF_BITMAP.0 as u32).is_ok() };

    if !png_avail && !dibv5_avail && !dib_avail && !bmp_avail {
        return None;
    }

    let mut errs: Vec<String> = Vec::new();
    if png_avail {
        match unsafe { GetClipboardData(png_fmt) }
            .context("GetClipboardData(PNG) 失败")
            .and_then(copy_hglobal_bytes)
            .and_then(|b| decode_png_to_rgba(&b))
        {
            Ok(img) => return Some(Ok(img)),
            Err(e) => errs.push(format!("PNG: {e:#}")),
        }
    }
    if dibv5_avail {
        match unsafe { GetClipboardData(CF_DIBV5.0 as u32) }
            .context("GetClipboardData(CF_DIBV5) 失败")
            .and_then(copy_hglobal_bytes)
            .and_then(|b| decode_windows_dib_to_rgba(&b))
        {
            Ok(img) => return Some(Ok(img)),
            Err(e) => errs.push(format!("CF_DIBV5: {e:#}")),
        }
    }
    if dib_avail {
        match unsafe { GetClipboardData(CF_DIB.0 as u32) }
            .context("GetClipboardData(CF_DIB) 失败")
            .and_then(copy_hglobal_bytes)
            .and_then(|b| decode_windows_dib_to_rgba(&b))
        {
            Ok(img) => return Some(Ok(img)),
            Err(e) => errs.push(format!("CF_DIB: {e:#}")),
        }
    }
    if bmp_avail {
        match unsafe { GetClipboardData(CF_BITMAP.0 as u32) }
            .context("GetClipboardData(CF_BITMAP) 失败")
            .and_then(read_cf_bitmap_to_rgba)
        {
            Ok(img) => return Some(Ok(img)),
            Err(e) => errs.push(format!("CF_BITMAP: {e:#}")),
        }
    }
    Some(Err(anyhow!(
        "[png={png_avail}, dibv5={dibv5_avail}, dib={dib_avail}, bmp={bmp_avail}] {}",
        errs.join(" | ")
    )))
}

pub(super) fn read_local_clipboard_windows(
    role: &str,
    throttle: &mut WinClipErrorThrottle,
) -> LocalClipboardItem {
    let imp = InteractiveUserImpersonationGuard::acquire();

    let mut last_open_err: Option<windows::core::Error> = None;
    let mut lock = None;
    for attempt in 0..3 {
        match ClipboardLock::open() {
            Ok(l) => {
                lock = Some(l);
                break;
            }
            Err(e) => {
                last_open_err = Some(e);
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(12));
                }
            }
        }
    }
    let Some(_lock) = lock else {
        let owner = unsafe { GetOpenClipboardWindow() }
            .ok()
            .filter(|h| !h.0.is_null());
        if owner.is_none() {
            if let Some(err) = last_open_err {
                throttle.warn(format!(
                    "读取 Windows 剪贴板 OpenClipboard 失败 ({role}, impersonating={}, owner=null): {err}",
                    imp.is_active()
                ));
            }
        }
        return LocalClipboardItem::Occupied;
    };

    if unsafe { IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_ok() } {
        match unsafe { GetClipboardData(CF_HDROP.0 as u32) }
            .map_err(|e| anyhow!("GetClipboardData(CF_HDROP) 失败: {e}"))
            .and_then(read_cf_hdrop_files)
        {
            Ok(files) => return LocalClipboardItem::Files(files),
            Err(e) => {
                throttle.warn(format!(
                    "读取 Windows 文件剪贴板失败 ({role}, impersonating={}): {e:#}",
                    imp.is_active()
                ));
                return LocalClipboardItem::Empty;
            }
        }
    }

    if let Some(img_res) = read_locked_windows_image() {
        match img_res {
            Ok((width, height, rgba)) => {
                return LocalClipboardItem::Image {
                    width,
                    height,
                    rgba,
                };
            }
            Err(e) => {
                throttle.warn(format!(
                    "读取 Windows 图片剪贴板失败 ({role}, impersonating={}): {e:#}",
                    imp.is_active()
                ));
                return LocalClipboardItem::Empty;
            }
        }
    }

    if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_ok() } {
        match unsafe { GetClipboardData(CF_UNICODETEXT.0 as u32) }
            .map_err(|e| anyhow!("GetClipboardData(CF_UNICODETEXT) 失败: {e}"))
            .and_then(read_cf_unicodetext)
        {
            Ok(text) if !text.is_empty() => return LocalClipboardItem::Text(text),
            Ok(_) => {}
            Err(e) => {
                throttle.warn(format!(
                    "读取 Windows 文本剪贴板失败 ({role}, impersonating={}): {e:#}",
                    imp.is_active()
                ));
            }
        }
    }

    LocalClipboardItem::Empty
}

pub(super) fn readback_windows_image_sha256() -> Option<[u8; 32]> {
    let _imp = InteractiveUserImpersonationGuard::acquire();
    let _lock = ClipboardLock::open().ok()?;
    let Ok((w, h, rgba)) = read_locked_windows_image()? else {
        return None;
    };
    Some(canonical_rgba_sha256(w, h, &rgba))
}

pub(super) fn write_windows_text_with_retry(text: &str) -> bool {
    let imp = InteractiveUserImpersonationGuard::acquire();
    let wide_bytes: Vec<u8> = text
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect();
    let mut last_err = String::new();
    for attempt in 0..5 {
        match ClipboardLock::open() {
            Ok(_lock) => {
                let hmem = match alloc_hglobal_bytes(&wide_bytes) {
                    Ok(h) => h,
                    Err(e) => {
                        last_err = format!("{e:#}");
                        break;
                    }
                };
                let res = unsafe {
                    EmptyClipboard()
                        .context("EmptyClipboard 失败")
                        .and_then(|()| {
                            SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hmem.0)))
                                .context("SetClipboardData(CF_UNICODETEXT) 失败")
                        })
                };
                match res {
                    Ok(_) => return true,
                    Err(e) => {
                        let _ = unsafe { GlobalFree(Some(hmem)) };
                        last_err = format!("{e:#}");
                    }
                }
            }
            Err(e) => {
                last_err = format!("OpenClipboard 失败: {e}");
            }
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    tracing::warn!(
        "写入本机文本剪贴板失败 (impersonating={}): {last_err}",
        imp.is_active()
    );
    false
}

pub(super) fn write_windows_image_with_retry(width: u32, height: u32, rgba: &[u8]) -> bool {
    let imp = InteractiveUserImpersonationGuard::acquire();
    let dibv5_bytes = match build_windows_dibv5_bytes(width, height, rgba) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!("构造本机剪贴板 DIBV5 数据失败: {e:#}");
            return false;
        }
    };
    let png_bytes = encode_rgba_to_png_fast(width, height, rgba).ok();
    let png_fmt = png_clipboard_format();

    let mut last_err = String::new();
    for attempt in 0..5 {
        match ClipboardLock::open() {
            Ok(_lock) => {
                let h_dib = match alloc_hglobal_bytes(&dibv5_bytes) {
                    Ok(h) => h,
                    Err(e) => {
                        last_err = format!("{e:#}");
                        break;
                    }
                };
                let res = unsafe {
                    EmptyClipboard()
                        .context("EmptyClipboard 失败")
                        .and_then(|()| {
                            SetClipboardData(CF_DIBV5.0 as u32, Some(HANDLE(h_dib.0)))
                                .context("SetClipboardData(CF_DIBV5) 失败")
                        })
                };
                match res {
                    Ok(_) => {
                        if png_fmt != 0 {
                            if let Some(ref png) = png_bytes {
                                if let Ok(h_png) = alloc_hglobal_bytes(png) {
                                    if unsafe {
                                        SetClipboardData(png_fmt, Some(HANDLE(h_png.0)))
                                    }
                                    .is_err()
                                    {
                                        let _ = unsafe { GlobalFree(Some(h_png)) };
                                    }
                                }
                            }
                        }
                        return true;
                    }
                    Err(e) => {
                        let _ = unsafe { GlobalFree(Some(h_dib)) };
                        last_err = format!("{e:#}");
                    }
                }
            }
            Err(e) => {
                last_err = format!("OpenClipboard 失败: {e}");
            }
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    let owner = unsafe { GetOpenClipboardWindow() }.ok().map(|h| h.0);
    tracing::warn!(
        "写入本机图片剪贴板失败 ({width}×{height}, impersonating={}, owner_hwnd={owner:?}): {last_err}",
        imp.is_active()
    );
    false
}

pub(super) fn write_windows_files_with_retry(paths: &[PathBuf]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let imp = InteractiveUserImpersonationGuard::acquire();

    let mut drop_buf = Vec::with_capacity(20 + paths.len() * 64);
    drop_buf.extend_from_slice(&20u32.to_le_bytes());
    drop_buf.extend_from_slice(&0i32.to_le_bytes());
    drop_buf.extend_from_slice(&0i32.to_le_bytes());
    drop_buf.extend_from_slice(&0i32.to_le_bytes());
    drop_buf.extend_from_slice(&1i32.to_le_bytes());
    for p in paths {
        for u in p.as_os_str().encode_wide() {
            drop_buf.extend_from_slice(&u.to_le_bytes());
        }
        drop_buf.extend_from_slice(&0u16.to_le_bytes());
    }
    drop_buf.extend_from_slice(&0u16.to_le_bytes());

    const DROPEFFECT_COPY: u32 = 1;
    let effect_bytes = DROPEFFECT_COPY.to_le_bytes();
    let effect_fmt = preferred_drop_effect_format();

    let mut last_err = String::new();
    for attempt in 0..5 {
        match ClipboardLock::open() {
            Ok(_lock) => {
                let h_drop = match alloc_hglobal_bytes(&drop_buf) {
                    Ok(h) => h,
                    Err(e) => {
                        last_err = format!("{e:#}");
                        break;
                    }
                };
                let res = unsafe {
                    EmptyClipboard()
                        .context("EmptyClipboard 失败")
                        .and_then(|()| {
                            SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(h_drop.0)))
                                .context("SetClipboardData(CF_HDROP) 失败")
                        })
                };
                match res {
                    Ok(_) => {
                        if effect_fmt != 0 {
                            if let Ok(h_eff) = alloc_hglobal_bytes(&effect_bytes) {
                                if unsafe {
                                    SetClipboardData(effect_fmt, Some(HANDLE(h_eff.0)))
                                }
                                .is_err()
                                {
                                    let _ = unsafe { GlobalFree(Some(h_eff)) };
                                }
                            }
                        }
                        return true;
                    }
                    Err(e) => {
                        let _ = unsafe { GlobalFree(Some(h_drop)) };
                        last_err = format!("{e:#}");
                    }
                }
            }
            Err(e) => {
                last_err = format!("OpenClipboard 失败: {e}");
            }
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(15));
        }
    }
    let owner = unsafe { GetOpenClipboardWindow() }.ok().map(|h| h.0);
    tracing::warn!(
        "写入本机文件剪贴板失败 ({} 项, impersonating={}, owner_hwnd={owner:?}): {last_err}",
        paths.len(),
        imp.is_active()
    );
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clipboard::staging::build_outbound_file_plan;
    use std::fs;

    #[test]
    #[ignore]
    fn windows_live_clipboard_dibv5_and_hdrop_roundtrip() {
        let mut throttle = WinClipErrorThrottle::new();
        let prev_text = match read_local_clipboard_windows("live-test", &mut throttle) {
            LocalClipboardItem::Text(t) => Some(t),
            _ => None,
        };

        let mut dibv5_bug_payload = [0u8; 124 + 2 * 2 * 4];
        dibv5_bug_payload[0..4].copy_from_slice(&124u32.to_le_bytes());
        dibv5_bug_payload[4..8].copy_from_slice(&2i32.to_le_bytes());
        dibv5_bug_payload[8..12].copy_from_slice(&2i32.to_le_bytes());
        dibv5_bug_payload[12..14].copy_from_slice(&1u16.to_le_bytes());
        dibv5_bug_payload[14..16].copy_from_slice(&32u16.to_le_bytes());
        dibv5_bug_payload[16..20].copy_from_slice(&0u32.to_le_bytes());
        dibv5_bug_payload[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes());
        dibv5_bug_payload[124..140].copy_from_slice(&[
            30, 20, 10, 128, 60, 50, 40, 255, 90, 80, 70, 255, 120, 110, 100, 200,
        ]);
        unsafe {
            OpenClipboard(None).expect("OpenClipboard failed");
            EmptyClipboard().expect("EmptyClipboard failed");
            let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, dibv5_bug_payload.len())
                .expect("GlobalAlloc failed");
            let ptr = GlobalLock(hmem);
            assert!(!ptr.is_null());
            std::ptr::copy_nonoverlapping(
                dibv5_bug_payload.as_ptr(),
                ptr.cast::<u8>(),
                dibv5_bug_payload.len(),
            );
            let _ = GlobalUnlock(hmem);
            if SetClipboardData(CF_DIBV5.0 as u32, Some(HANDLE(hmem.0))).is_err() {
                let _ = GlobalFree(Some(hmem));
                let _ = CloseClipboard();
                panic!("SetClipboardData(CF_DIBV5) failed");
            }
            let _ = CloseClipboard();
        }

        match read_local_clipboard_windows("live-test", &mut throttle) {
            LocalClipboardItem::Image {
                width,
                height,
                rgba,
            } => {
                assert_eq!((width, height), (2, 2));
                assert_eq!(
                    rgba,
                    vec![
                        70, 80, 90, 255, 100, 110, 120, 200, 10, 20, 30, 128, 40, 50, 60, 255,
                    ]
                );
            }
            _ => panic!("expected Image from native Windows CF_DIBV5 reader"),
        }

        let sample_rgba = vec![
            12, 34, 56, 255, 78, 90, 123, 180, 200, 150, 100, 255, 5, 10, 15, 0,
        ];
        assert!(write_windows_image_with_retry(2, 2, &sample_rgba));
        let expected_sha = canonical_rgba_sha256(2, 2, &sample_rgba);
        assert_eq!(readback_windows_image_sha256(), Some(expected_sha));

        let test_dir = std::env::temp_dir().join(format!(
            "lucidesk_live_clip_{:08x}",
            rand::random::<u32>()
        ));
        fs::create_dir_all(&test_dir).unwrap();
        let test_file = test_dir.join("真机测试文件.txt");
        fs::write(&test_file, b"lucidesk live hdrop clipboard verification").unwrap();
        assert!(write_windows_files_with_retry(&[test_file.clone()]));
        match read_local_clipboard_windows("live-test", &mut throttle) {
            LocalClipboardItem::Files(files) => {
                assert_eq!(files, vec![test_file.clone()]);
                let plan = build_outbound_file_plan(&files).expect("outbound file plan failed");
                assert_eq!(plan.entries.len(), 1);
                assert_eq!(plan.total_bytes, 42);
            }
            _ => panic!("expected Files from native Windows CF_HDROP reader"),
        }
        let _ = fs::remove_dir_all(&test_dir);

        if let Some(t) = prev_text {
            let _ = write_windows_text_with_retry(&t);
        }
    }
}
