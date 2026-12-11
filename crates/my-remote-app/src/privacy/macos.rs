//! macOS 被控端隐私屏保（多显示器顶层黑幕 + `ScreenCaptureKit` 过滤同步）、
//! 本地物理外设防误触守卫（`CGEventTap`）与断开连接自动锁屏引擎。
//!
//! Phase 2 修复项：
//! 1. `CFRunLoopRef` 经 `CFRetain` 持有并在 `CFRunLoopStop` 后 `CFRelease`，彻底消灭 UAF；
//! 2. `run_on_main_queue` 采用 `while` + deadline 抵御 `Condvar` 虚假唤醒，并检查 `is_app_exiting()` 避免退出期主线程死锁；
//! 3. `CGEventTap` 工作线程启动失败时回滚已建遮罩窗并返回错误，不再静默 `.ok()` 吞错；
//! 4. `teardown_inner` 严格幂等（消除 `shutdown` + `Drop` 双重销毁），`SACLockScreenImmediate` 通过 `OnceLock` 缓存避免反复 `dlopen` 泄漏。

#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// 与 `my_remote_input::macos::LUCIDESK_MACOS_INJECTED_USER_DATA` 完全一致的事件签名常量
pub const MACOS_INJECTED_EVENT_TAG: i64 = 0x4C55_4349_4453_4B31;

const CG_FLAG_CONTROL: u64 = 0x0004_0000;
const CG_FLAG_ALTERNATE: u64 = 0x0008_0000;

const MAC_VK_ESCAPE: u16 = 0x35;
const MAC_VK_FORWARD_DELETE: u16 = 0x75;
const MAC_VK_END: u16 = 0x77;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacosInputDecision {
    PassThrough,
    Swallow,
    TriggerEmergencyExit,
}

/// 纯逻辑无锁 macOS 本地物理输入状态机（支持跨平台单元测试）
pub struct MacosLocalInputGuard {
    active: AtomicBool,
    pre_held_keys: [AtomicU64; 2],
}

impl MacosLocalInputGuard {
    pub const fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            pre_held_keys: [AtomicU64::new(0), AtomicU64::new(0)],
        }
    }

    pub fn activate_with_held_keys(&self, held_keycodes: &[u16]) {
        self.clear_held();
        for &kc in held_keycodes {
            self.insert_held(kc);
        }
        self.active.store(true, Ordering::Release);
    }

    pub fn deactivate(&self) {
        self.active.store(false, Ordering::Release);
        self.clear_held();
    }

    fn insert_held(&self, kc: u16) {
        if kc < 128 {
            let idx = (kc >> 6) as usize;
            let bit = 1u64 << (kc & 63);
            self.pre_held_keys[idx].fetch_or(bit, Ordering::Relaxed);
        }
    }

    fn remove_held(&self, kc: u16) -> bool {
        if kc >= 128 {
            return false;
        }
        let idx = (kc >> 6) as usize;
        let bit = 1u64 << (kc & 63);
        (self.pre_held_keys[idx].fetch_and(!bit, Ordering::Relaxed) & bit) != 0
    }

    fn clear_held(&self) {
        self.pre_held_keys[0].store(0, Ordering::Relaxed);
        self.pre_held_keys[1].store(0, Ordering::Relaxed);
    }

    pub fn decide_pointer_event(&self, user_data: i64) -> MacosInputDecision {
        if !self.active.load(Ordering::Acquire) || user_data == MACOS_INJECTED_EVENT_TAG {
            MacosInputDecision::PassThrough
        } else {
            MacosInputDecision::Swallow
        }
    }

    pub fn decide_key_event(
        &self,
        user_data: i64,
        keycode: u16,
        is_key_down: bool,
        is_flags_changed: bool,
        cg_flags: u64,
    ) -> MacosInputDecision {
        if !self.active.load(Ordering::Acquire) || user_data == MACOS_INJECTED_EVENT_TAG {
            return MacosInputDecision::PassThrough;
        }

        let ctrl_opt = (cg_flags & CG_FLAG_CONTROL) != 0 && (cg_flags & CG_FLAG_ALTERNATE) != 0;
        if is_key_down
            && ctrl_opt
            && matches!(keycode, MAC_VK_ESCAPE | MAC_VK_END | MAC_VK_FORWARD_DELETE)
        {
            return MacosInputDecision::TriggerEmergencyExit;
        }

        if !is_key_down && !is_flags_changed && self.remove_held(keycode) {
            return MacosInputDecision::PassThrough;
        }

        MacosInputDecision::Swallow
    }
}

#[cfg(target_os = "macos")]
pub(crate) use imp::MacosPrivacyBackend;

#[cfg(target_os = "macos")]
mod imp {
    use super::{
        MacosInputDecision, MacosLocalInputGuard, CG_FLAG_CONTROL, MACOS_INJECTED_EVENT_TAG,
    };
    use crate::privacy::{is_app_exiting, CurtainCoverage, PrivacyBackend, PrivacyCurtainHandle};
    use anyhow::{anyhow, ensure, Result};
    use std::ffi::{c_char, c_void};
    use std::ptr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    type CGDirectDisplayID = u32;
    type CGEventRef = *mut c_void;
    type CGEventTapProxy = *mut c_void;
    type CFMachPortRef = *mut c_void;
    type CFRunLoopSourceRef = *mut c_void;
    type CFRunLoopRef = *mut c_void;
    type CFDictionaryRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFTypeRef = *const c_void;

    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_CG_HID_EVENT_TAP: u32 = 0;
    const K_CG_HEAD_INSERT_EVENT_TAP: u32 = 0;
    const K_CG_EVENT_TAP_OPTION_DEFAULT: u32 = 0;
    const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;

    const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
    const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
    const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
    const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
    const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
    const K_CG_EVENT_LEFT_MOUSE_DRAGGED: u32 = 6;
    const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: u32 = 7;
    const K_CG_EVENT_KEY_DOWN: u32 = 10;
    const K_CG_EVENT_KEY_UP: u32 = 11;
    const K_CG_EVENT_FLAGS_CHANGED: u32 = 12;
    const K_CG_EVENT_SCROLL_WHEEL: u32 = 22;
    const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
    const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
    const K_CG_EVENT_OTHER_MOUSE_DRAGGED: u32 = 27;
    const K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
    const K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

    const K_CG_KEYBOARD_EVENT_KEYCODE: u32 = 9;
    const K_CG_EVENT_SOURCE_USER_DATA: u32 = 42;
    const CG_FLAG_COMMAND: u64 = 0x0010_0000;

    const CURTAIN_COLLECTION_BEHAVIOR: usize = (1 << 0) | (1 << 4) | (1 << 6) | (1 << 8);
    const NS_BACKING_STORE_BUFFERED: usize = 2;

    pub(crate) struct MacosPrivacyBackend;

    impl PrivacyBackend for MacosPrivacyBackend {
        fn supports_privacy_curtain(&self) -> bool {
            supports_privacy_curtain()
        }

        fn supports_auto_lock(&self) -> bool {
            true
        }

        fn curtain_unsupported_reason(&self) -> &'static str {
            "被控端需 macOS 12.3+ 桌面界面运行且已授予「屏幕录制」权限才能开启无黑屏隐私屏保"
        }

        fn auto_lock_unsupported_reason(&self) -> &'static str {
            "当前仅 Windows 与 macOS 被控端支持断开自动锁屏"
        }

        fn start_curtain(
            &self,
            local_abort: Arc<AtomicBool>,
        ) -> Result<(Box<dyn PrivacyCurtainHandle>, String)> {
            let (rt, mon_count) = CurtainRuntime::start(local_abort)?;
            let notice = format!(
                "已在 {mon_count} 块物理屏幕开启隐私遮挡（现场按 Ctrl+Option+Esc 可立即结束并锁屏）"
            );
            Ok((Box::new(rt), notice))
        }

        fn lock_and_confirm(&self) -> Result<bool> {
            lock_screen_and_confirm(Duration::from_millis(1200))
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq)]
    struct CGSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, PartialEq)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    type CGEventTapCallBack = unsafe extern "C" fn(
        proxy: CGEventTapProxy,
        event_type: u32,
        event: CGEventRef,
        user_info: *mut c_void,
    ) -> CGEventRef;

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {
        static NSApp: *mut c_void;
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGMainDisplayID() -> CGDirectDisplayID;
        fn CGGetActiveDisplayList(
            max_displays: u32,
            active_displays: *mut CGDirectDisplayID,
            display_count: *mut u32,
        ) -> i32;
        fn CGDisplayMirrorsDisplay(display: CGDirectDisplayID) -> CGDirectDisplayID;
        fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
        fn CGShieldingWindowLevel() -> i32;
        fn CGSessionCopyCurrentDictionary() -> CFDictionaryRef;
        fn CGEventSourceKeyState(state_id: i32, key: u16) -> bool;
        fn CGEventTapCreate(
            tap: u32,
            place: u32,
            options: u32,
            events_of_interest: u64,
            callback: CGEventTapCallBack,
            user_info: *mut c_void,
        ) -> CFMachPortRef;
        fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
        fn CGEventGetIntegerValueField(event: CGEventRef, field: u32) -> i64;
        fn CGEventGetFlags(event: CGEventRef) -> u64;
        fn CGEventCreateKeyboardEvent(
            source: *mut c_void,
            virtual_key: u16,
            key_down: bool,
        ) -> CGEventRef;
        fn CGEventSetFlags(event: CGEventRef, flags: u64);
        fn CGEventSetIntegerValueField(event: CGEventRef, field: u32, value: i64);
        fn CGEventPost(tap: u32, event: CGEventRef);
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFBooleanTrue: CFTypeRef;
        static kCFRunLoopCommonModes: CFStringRef;
        static kCFRunLoopDefaultMode: CFStringRef;

        fn CFMachPortCreateRunLoopSource(
            allocator: CFTypeRef,
            port: CFMachPortRef,
            order: isize,
        ) -> CFRunLoopSourceRef;
        fn CFMachPortInvalidate(port: CFMachPortRef);
        fn CFRunLoopGetCurrent() -> CFRunLoopRef;
        fn CFRunLoopAddSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRemoveSource(rl: CFRunLoopRef, source: CFRunLoopSourceRef, mode: CFStringRef);
        fn CFRunLoopRunInMode(
            mode: CFStringRef,
            seconds: f64,
            return_after_source_handled: u8,
        ) -> i32;
        fn CFRunLoopStop(rl: CFRunLoopRef);
        fn CFDictionaryGetValue(the_dict: CFDictionaryRef, key: CFTypeRef) -> CFTypeRef;
        fn CFStringCreateWithCString(
            alloc: CFTypeRef,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFStringRef;
        fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
        fn CFRelease(cf: CFTypeRef);
    }

    #[link(name = "objc", kind = "dylib")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *const c_void;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    extern "C" {
        static _dispatch_main_q: c_void;
        fn dispatch_async_f(
            queue: *mut c_void,
            context: *mut c_void,
            work: extern "C" fn(*mut c_void),
        );
        fn pthread_main_np() -> i32;
    }

    static INPUT_GUARD: MacosLocalInputGuard = MacosLocalInputGuard::new();
    static SAC_LOCK_FN: OnceLock<Option<usize>> = OnceLock::new();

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

    #[inline]
    unsafe fn msg_bool(obj: *mut c_void, name: &[u8]) -> u8 {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void) -> u8 =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel(name))
    }

    fn is_cocoa_app_running() -> bool {
        !is_app_exiting() && unsafe { !NSApp.is_null() && msg_bool(NSApp, b"isRunning\0") != 0 }
    }

    fn supports_privacy_curtain() -> bool {
        is_cocoa_app_running()
            && my_remote_media::macos_capture::is_privacy_curtain_capture_supported()
    }

    fn is_session_screen_locked() -> bool {
        unsafe {
            let dict = CGSessionCopyCurrentDictionary();
            if dict.is_null() {
                return false;
            }
            let key = CFStringCreateWithCString(
                ptr::null(),
                c"CGSSessionScreenIsLocked".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let mut locked = false;
            if !key.is_null() {
                let val = CFDictionaryGetValue(dict, key);
                locked = !val.is_null() && val == kCFBooleanTrue;
                CFRelease(key);
            }
            CFRelease(dict);
            locked
        }
    }

    fn resolve_sac_lock_fn() -> Option<unsafe extern "C" fn()> {
        let addr = *SAC_LOCK_FN.get_or_init(|| unsafe {
            for path in [
                c"/System/Library/PrivateFrameworks/login.framework/Versions/Current/login"
                    .as_ptr(),
                c"/System/Library/PrivateFrameworks/login.framework/login".as_ptr(),
            ] {
                let handle = libc::dlopen(path, libc::RTLD_LAZY | libc::RTLD_NODELETE);
                if !handle.is_null() {
                    let sym = libc::dlsym(handle, c"SACLockScreenImmediate".as_ptr());
                    if !sym.is_null() {
                        return Some(sym as usize);
                    }
                    libc::dlclose(handle);
                }
            }
            None
        });
        addr.map(|p| unsafe { std::mem::transmute(p) })
    }

    fn lock_screen_and_confirm(timeout: Duration) -> Result<bool> {
        unsafe {
            let invoked_sac = if let Some(lock_fn) = resolve_sac_lock_fn() {
                lock_fn();
                true
            } else {
                false
            };

            let deadline = Instant::now() + timeout;
            let mut sent_hotkey_fallback = false;
            while Instant::now() < deadline {
                if is_session_screen_locked() {
                    return Ok(true);
                }
                if !invoked_sac && !sent_hotkey_fallback {
                    post_lock_shortcut_fallback();
                    sent_hotkey_fallback = true;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            if !sent_hotkey_fallback && !is_session_screen_locked() {
                post_lock_shortcut_fallback();
                std::thread::sleep(Duration::from_millis(120));
            }
            Ok(is_session_screen_locked())
        }
    }

    unsafe fn post_lock_shortcut_fallback() {
        let down = CGEventCreateKeyboardEvent(ptr::null_mut(), 0x0C, true);
        if !down.is_null() {
            CGEventSetFlags(down, CG_FLAG_CONTROL | CG_FLAG_COMMAND);
            CGEventSetIntegerValueField(down, K_CG_EVENT_SOURCE_USER_DATA, MACOS_INJECTED_EVENT_TAG);
            CGEventPost(K_CG_HID_EVENT_TAP, down);
            CFRelease(down.cast());
        }
        let up = CGEventCreateKeyboardEvent(ptr::null_mut(), 0x0C, false);
        if !up.is_null() {
            CGEventSetFlags(up, 0);
            CGEventSetIntegerValueField(up, K_CG_EVENT_SOURCE_USER_DATA, MACOS_INJECTED_EVENT_TAG);
            CGEventPost(K_CG_HID_EVENT_TAP, up);
            CFRelease(up.cast());
        }
    }

    struct MainQueueCall<T> {
        func: Mutex<Option<Box<dyn FnOnce() -> T + Send>>>,
        result: Mutex<Option<T>>,
        cv: Condvar,
    }

    extern "C" fn run_main_queue_trampoline<T: Send + 'static>(raw: *mut c_void) {
        let arc = unsafe { Arc::from_raw(raw as *const MainQueueCall<T>) };
        let f_opt = arc.func.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(f) = f_opt {
            let out = f();
            *arc.result.lock().unwrap_or_else(|e| e.into_inner()) = Some(out);
            arc.cv.notify_all();
        }
    }

    fn run_on_main_queue<T: Send + 'static>(
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T> {
        ensure!(
            is_cocoa_app_running(),
            "当前非 macOS 图形主循环运行态（或正在退出），跳过主线程隐私遮罩操作"
        );
        if unsafe { pthread_main_np() } != 0 {
            return Ok(f());
        }
        let state = Arc::new(MainQueueCall {
            func: Mutex::new(Some(Box::new(f))),
            result: Mutex::new(None),
            cv: Condvar::new(),
        });
        let raw = Arc::into_raw(state.clone()) as *mut c_void;
        unsafe {
            let main_q = ptr::addr_of!(_dispatch_main_q).cast_mut();
            dispatch_async_f(main_q, raw, run_main_queue_trampoline::<T>);
        }
        let deadline = Instant::now() + Duration::from_millis(1200);
        let mut guard = state.result.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            if is_app_exiting() {
                break;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let wait_slice = remaining.min(Duration::from_millis(150));
            let (ng, _) = state
                .cv
                .wait_timeout(guard, wait_slice)
                .unwrap_or_else(|e| e.into_inner());
            guard = ng;
        }
        guard
            .take()
            .ok_or_else(|| anyhow!("等待 macOS 主线程执行隐私遮罩操作超时或应用正在退出"))
    }

    fn query_appkit_display_rects() -> Vec<(CGDirectDisplayID, CGRect)> {
        let mut ids = [0u32; 16];
        let mut count = 0u32;
        unsafe {
            if CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) != 0
                || count == 0
            {
                return Vec::new();
            }
            let main_bounds = CGDisplayBounds(CGMainDisplayID());
            let main_h = main_bounds.size.height;
            ids.into_iter()
                .take(count as usize)
                .filter(|&id| CGDisplayMirrorsDisplay(id) == 0)
                .filter_map(|id| {
                    let b = CGDisplayBounds(id);
                    if b.size.width <= 0.0 || b.size.height <= 0.0 {
                        return None;
                    }
                    let appkit_rect = CGRect {
                        origin: CGPoint {
                            x: b.origin.x,
                            y: main_h - (b.origin.y + b.size.height),
                        },
                        size: b.size,
                    };
                    Some((id, appkit_rect))
                })
                .collect()
        }
    }

    #[derive(Clone, Copy)]
    struct CurtainWindowEntry {
        display_id: CGDirectDisplayID,
        window_id: u32,
        ns_window: usize,
        rect: CGRect,
    }

    unsafe fn create_transparent_curtain_on_main(
        display_id: CGDirectDisplayID,
        rect: CGRect,
    ) -> Option<CurtainWindowEntry> {
        let _pool = AutoreleasePool::new();
        let win_cls = objc_getClass(b"NSWindow\0".as_ptr().cast());
        let color_cls = objc_getClass(b"NSColor\0".as_ptr().cast());
        if win_cls.is_null() || color_cls.is_null() {
            return None;
        }

        let init_fn: unsafe extern "C" fn(
            *mut c_void,
            *const c_void,
            CGRect,
            usize,
            usize,
            u8,
        ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());
        let set_bool_fn: unsafe extern "C" fn(*mut c_void, *const c_void, u8) =
            std::mem::transmute(objc_msgSend as *const ());
        let set_usize_fn: unsafe extern "C" fn(*mut c_void, *const c_void, usize) =
            std::mem::transmute(objc_msgSend as *const ());
        let set_isize_fn: unsafe extern "C" fn(*mut c_void, *const c_void, isize) =
            std::mem::transmute(objc_msgSend as *const ());
        let set_f64_fn: unsafe extern "C" fn(*mut c_void, *const c_void, f64) =
            std::mem::transmute(objc_msgSend as *const ());
        let set_obj_fn: unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        let get_isize_fn: unsafe extern "C" fn(*mut c_void, *const c_void) -> isize =
            std::mem::transmute(objc_msgSend as *const ());

        let win = init_fn(
            msg_id(win_cls, b"alloc\0"),
            sel(b"initWithContentRect:styleMask:backing:defer:\0"),
            rect,
            0,
            NS_BACKING_STORE_BUFFERED,
            0,
        );
        if win.is_null() {
            return None;
        }

        let black = msg_id(color_cls, b"blackColor\0");
        set_bool_fn(win, sel(b"setReleasedWhenClosed:\0"), 0);
        set_bool_fn(win, sel(b"setOpaque:\0"), 0);
        set_f64_fn(win, sel(b"setAlphaValue:\0"), 0.0);
        set_obj_fn(win, sel(b"setBackgroundColor:\0"), black);
        set_bool_fn(win, sel(b"setIgnoresMouseEvents:\0"), 1);
        set_bool_fn(win, sel(b"setHidesOnDeactivate:\0"), 0);
        set_bool_fn(win, sel(b"setHasShadow:\0"), 0);
        set_usize_fn(win, sel(b"setCollectionBehavior:\0"), CURTAIN_COLLECTION_BEHAVIOR);
        let shield_lvl = (CGShieldingWindowLevel() as isize).max(1000);
        set_isize_fn(win, sel(b"setLevel:\0"), shield_lvl);

        attach_subtle_hint_label(win, rect);
        msg_void(win, b"orderFrontRegardless\0");

        let win_num = get_isize_fn(win, sel(b"windowNumber\0"));
        if win_num <= 0 {
            msg_void(win, b"close\0");
            msg_void(win, b"release\0");
            return None;
        }

        Some(CurtainWindowEntry {
            display_id,
            window_id: win_num as u32,
            ns_window: win as usize,
            rect,
        })
    }

    unsafe fn attach_subtle_hint_label(win: *mut c_void, rect: CGRect) {
        let tf_cls = objc_getClass(b"NSTextField\0".as_ptr().cast());
        let str_cls = objc_getClass(b"NSString\0".as_ptr().cast());
        let color_cls = objc_getClass(b"NSColor\0".as_ptr().cast());
        let content = msg_id(win, b"contentView\0");
        if tf_cls.is_null() || str_cls.is_null() || color_cls.is_null() || content.is_null() {
            return;
        }

        let utf8_fn: unsafe extern "C" fn(*mut c_void, *const c_void, *const c_char) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let label_fn: unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let white_alpha_fn: unsafe extern "C" fn(*mut c_void, *const c_void, f64, f64) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let set_obj_fn: unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        let set_frame_fn: unsafe extern "C" fn(*mut c_void, *const c_void, CGRect) =
            std::mem::transmute(objc_msgSend as *const ());
        let set_isize_fn: unsafe extern "C" fn(*mut c_void, *const c_void, isize) =
            std::mem::transmute(objc_msgSend as *const ());

        let ns_str = utf8_fn(
            str_cls,
            sel(b"stringWithUTF8String:\0"),
            c"Lucidesk 隐私屏保开启中 · 现场按 Ctrl + Option + Esc 退出并锁屏".as_ptr(),
        );
        if ns_str.is_null() {
            return;
        }
        let label = label_fn(tf_cls, sel(b"labelWithString:\0"), ns_str);
        if label.is_null() {
            return;
        }
        let dim_gray =
            white_alpha_fn(color_cls, sel(b"colorWithCalibratedWhite:alpha:\0"), 0.42, 1.0);
        if !dim_gray.is_null() {
            set_obj_fn(label, sel(b"setTextColor:\0"), dim_gray);
        }
        set_isize_fn(label, sel(b"setAlignment:\0"), 1);
        let lw = rect.size.width.min(640.0);
        let lh = 28.0;
        set_frame_fn(
            label,
            sel(b"setFrame:\0"),
            CGRect {
                origin: CGPoint {
                    x: ((rect.size.width - lw) * 0.5).max(0.0),
                    y: (rect.size.height * 0.5 - lh * 0.5).max(0.0),
                },
                size: CGSize {
                    width: lw,
                    height: lh,
                },
            },
        );
        set_obj_fn(content, sel(b"addSubview:\0"), label);
    }

    unsafe fn reveal_curtain_windows_on_main(entries: &[CurtainWindowEntry]) {
        let _pool = AutoreleasePool::new();
        let set_bool_fn: unsafe extern "C" fn(*mut c_void, *const c_void, u8) =
            std::mem::transmute(objc_msgSend as *const ());
        let set_f64_fn: unsafe extern "C" fn(*mut c_void, *const c_void, f64) =
            std::mem::transmute(objc_msgSend as *const ());
        for e in entries {
            let win = e.ns_window as *mut c_void;
            if !win.is_null() {
                set_bool_fn(win, sel(b"setOpaque:\0"), 1);
                set_f64_fn(win, sel(b"setAlphaValue:\0"), 1.0);
            }
        }
    }

    unsafe fn destroy_curtain_windows_on_main(entries: &[CurtainWindowEntry]) {
        let _pool = AutoreleasePool::new();
        let order_out_fn: unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        for e in entries {
            let win = e.ns_window as *mut c_void;
            if !win.is_null() {
                order_out_fn(win, sel(b"orderOut:\0"), ptr::null_mut());
                msg_void(win, b"close\0");
                msg_void(win, b"release\0");
            }
        }
    }

    struct TapCallbackCtx {
        tap_port: Mutex<usize>,
        local_abort: Arc<AtomicBool>,
    }

    unsafe extern "C" fn privacy_event_tap_cb(
        _proxy: CGEventTapProxy,
        event_type: u32,
        event: CGEventRef,
        user_info: *mut c_void,
    ) -> CGEventRef {
        if user_info.is_null() || event.is_null() {
            return event;
        }
        let ctx = &*(user_info as *const TapCallbackCtx);
        if event_type == K_CG_EVENT_TAP_DISABLED_BY_TIMEOUT
            || event_type == K_CG_EVENT_TAP_DISABLED_BY_USER_INPUT
        {
            let port = *ctx.tap_port.lock().unwrap_or_else(|e| e.into_inner()) as CFMachPortRef;
            if !port.is_null() {
                CGEventTapEnable(port, true);
            }
            return event;
        }

        let user_data = CGEventGetIntegerValueField(event, K_CG_EVENT_SOURCE_USER_DATA);
        let decision = match event_type {
            K_CG_EVENT_KEY_DOWN | K_CG_EVENT_KEY_UP | K_CG_EVENT_FLAGS_CHANGED => {
                let kc = CGEventGetIntegerValueField(event, K_CG_KEYBOARD_EVENT_KEYCODE) as u16;
                let flags = CGEventGetFlags(event);
                INPUT_GUARD.decide_key_event(
                    user_data,
                    kc,
                    event_type == K_CG_EVENT_KEY_DOWN,
                    event_type == K_CG_EVENT_FLAGS_CHANGED,
                    flags,
                )
            }
            _ => INPUT_GUARD.decide_pointer_event(user_data),
        };

        match decision {
            MacosInputDecision::PassThrough => event,
            MacosInputDecision::Swallow => ptr::null_mut(),
            MacosInputDecision::TriggerEmergencyExit => {
                ctx.local_abort.store(true, Ordering::SeqCst);
                ptr::null_mut()
            }
        }
    }

    fn snapshot_currently_held_keys() -> Vec<u16> {
        let mut held = Vec::new();
        unsafe {
            for kc in 0u16..128 {
                if CGEventSourceKeyState(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE, kc) {
                    held.push(kc);
                }
            }
        }
        held
    }

    struct CurtainRuntime {
        entries: Arc<Mutex<Vec<CurtainWindowEntry>>>,
        stop_flag: Arc<AtomicBool>,
        worker_runloop: Arc<Mutex<usize>>,
        worker_handle: Option<JoinHandle<()>>,
        torn_down: bool,
    }

    impl CurtainRuntime {
        fn start(local_abort_flag: Arc<AtomicBool>) -> Result<(Self, usize)> {
            ensure!(
                supports_privacy_curtain(),
                "被控端需 macOS 12.3+ 且已授予「屏幕录制」权限才能开启无黑屏隐私屏保"
            );

            let disp_rects = query_appkit_display_rects();
            ensure!(!disp_rects.is_empty(), "未检测到可用物理显示器");

            let created: Vec<CurtainWindowEntry> = run_on_main_queue(move || unsafe {
                disp_rects
                    .into_iter()
                    .filter_map(|(did, r)| create_transparent_curtain_on_main(did, r))
                    .collect()
            })?;
            ensure!(!created.is_empty(), "创建 macOS 隐私遮罩窗口失败");

            let win_ids: Vec<u32> = created.iter().map(|e| e.window_id).collect();
            if let Err(err) = my_remote_media::macos_capture::set_excluded_curtain_windows(&win_ids)
            {
                let cleanup = created;
                let _ = run_on_main_queue(move || unsafe {
                    destroy_curtain_windows_on_main(&cleanup);
                });
                my_remote_media::macos_capture::clear_excluded_curtain_windows();
                return Err(err);
            }

            let to_reveal = created.clone();
            if let Err(err) = run_on_main_queue(move || unsafe {
                reveal_curtain_windows_on_main(&to_reveal);
            }) {
                let cleanup = created;
                let _ = run_on_main_queue(move || unsafe {
                    destroy_curtain_windows_on_main(&cleanup);
                });
                my_remote_media::macos_capture::clear_excluded_curtain_windows();
                return Err(err);
            }

            let mon_count = created.len();
            let entries = Arc::new(Mutex::new(created));
            let stop_flag = Arc::new(AtomicBool::new(false));
            let worker_runloop = Arc::new(Mutex::new(0usize));

            INPUT_GUARD.activate_with_held_keys(&snapshot_currently_held_keys());

            let entries_bg = entries.clone();
            let stop_bg = stop_flag.clone();
            let rl_bg = worker_runloop.clone();
            let worker_handle = match std::thread::Builder::new()
                .name("lucidesk-macos-privacy".to_string())
                .spawn(move || {
                    run_privacy_worker_loop(entries_bg, stop_bg, rl_bg, local_abort_flag);
                }) {
                Ok(h) => Some(h),
                Err(e) => {
                    INPUT_GUARD.deactivate();
                    let remaining =
                        std::mem::take(&mut *entries.lock().unwrap_or_else(|p| p.into_inner()));
                    if !remaining.is_empty() {
                        let _ = run_on_main_queue(move || unsafe {
                            destroy_curtain_windows_on_main(&remaining);
                        });
                    }
                    my_remote_media::macos_capture::clear_excluded_curtain_windows();
                    return Err(anyhow!("启动 macOS 隐私屏保事件监听线程失败: {e}"));
                }
            };

            Ok((
                Self {
                    entries,
                    stop_flag,
                    worker_runloop,
                    worker_handle,
                    torn_down: false,
                },
                mon_count,
            ))
        }

        fn teardown_inner(&mut self) {
            if self.torn_down {
                return;
            }
            self.torn_down = true;
            self.stop_flag.store(true, Ordering::Release);
            INPUT_GUARD.deactivate();

            // 在锁内 CFRetain 后释放锁再 CFRunLoopStop + CFRelease，彻底消除与 worker 退出的 UAF 竞态
            let retained_rl = {
                let guard = self.worker_runloop.lock().unwrap_or_else(|e| e.into_inner());
                let ptr = *guard as CFRunLoopRef;
                if !ptr.is_null() {
                    unsafe {
                        CFRetain(ptr.cast());
                    }
                    ptr
                } else {
                    ptr::null_mut()
                }
            };
            if !retained_rl.is_null() {
                unsafe {
                    CFRunLoopStop(retained_rl);
                    CFRelease(retained_rl.cast());
                }
            }

            if let Some(h) = self.worker_handle.take() {
                let _ = h.join();
            }
            let remaining = std::mem::take(
                &mut *self.entries.lock().unwrap_or_else(|e| e.into_inner()),
            );
            if !remaining.is_empty() && !is_app_exiting() {
                let _ = run_on_main_queue(move || unsafe {
                    destroy_curtain_windows_on_main(&remaining);
                });
            }
            my_remote_media::macos_capture::clear_excluded_curtain_windows();
        }
    }

    impl PrivacyCurtainHandle for CurtainRuntime {
        fn coverage(&self) -> CurtainCoverage {
            let has_entries = !self
                .entries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty();
            if !is_session_screen_locked() && has_entries {
                CurtainCoverage::Covering
            } else {
                CurtainCoverage::Suspended {
                    notice: "当前处于 macOS 锁屏界面，解锁返回桌面后自动维持遮罩".to_string(),
                }
            }
        }

        fn prepare_for_system_lock(&self) {
            INPUT_GUARD.deactivate();
        }

        fn shutdown(mut self: Box<Self>) {
            self.teardown_inner();
        }
    }

    impl Drop for CurtainRuntime {
        fn drop(&mut self) {
            self.teardown_inner();
        }
    }

    fn run_privacy_worker_loop(
        entries: Arc<Mutex<Vec<CurtainWindowEntry>>>,
        stop_flag: Arc<AtomicBool>,
        rl_slot: Arc<Mutex<usize>>,
        local_abort: Arc<AtomicBool>,
    ) {
        let mask: u64 = (1u64 << K_CG_EVENT_LEFT_MOUSE_DOWN)
            | (1u64 << K_CG_EVENT_LEFT_MOUSE_UP)
            | (1u64 << K_CG_EVENT_RIGHT_MOUSE_DOWN)
            | (1u64 << K_CG_EVENT_RIGHT_MOUSE_UP)
            | (1u64 << K_CG_EVENT_MOUSE_MOVED)
            | (1u64 << K_CG_EVENT_LEFT_MOUSE_DRAGGED)
            | (1u64 << K_CG_EVENT_RIGHT_MOUSE_DRAGGED)
            | (1u64 << K_CG_EVENT_KEY_DOWN)
            | (1u64 << K_CG_EVENT_KEY_UP)
            | (1u64 << K_CG_EVENT_FLAGS_CHANGED)
            | (1u64 << K_CG_EVENT_SCROLL_WHEEL)
            | (1u64 << K_CG_EVENT_OTHER_MOUSE_DOWN)
            | (1u64 << K_CG_EVENT_OTHER_MOUSE_UP)
            | (1u64 << K_CG_EVENT_OTHER_MOUSE_DRAGGED);

        let ctx = Box::new(TapCallbackCtx {
            tap_port: Mutex::new(0),
            local_abort,
        });
        let ctx_ptr = (&*ctx as *const TapCallbackCtx) as *mut c_void;

        unsafe {
            let rl = CFRunLoopGetCurrent();
            {
                let mut slot = rl_slot.lock().unwrap_or_else(|e| e.into_inner());
                if !rl.is_null() {
                    CFRetain(rl.cast());
                    *slot = rl as usize;
                }
            }

            let mut tap_port: CFMachPortRef = ptr::null_mut();
            let mut tap_source: CFRunLoopSourceRef = ptr::null_mut();

            let try_install_tap =
                |tap_port: &mut CFMachPortRef, tap_source: &mut CFRunLoopSourceRef| {
                    if !tap_port.is_null() {
                        return;
                    }
                    let port = CGEventTapCreate(
                        K_CG_HID_EVENT_TAP,
                        K_CG_HEAD_INSERT_EVENT_TAP,
                        K_CG_EVENT_TAP_OPTION_DEFAULT,
                        mask,
                        privacy_event_tap_cb,
                        ctx_ptr,
                    );
                    if !port.is_null() {
                        let src = CFMachPortCreateRunLoopSource(ptr::null(), port, 0);
                        if !src.is_null() {
                            *ctx.tap_port.lock().unwrap_or_else(|e| e.into_inner()) = port as usize;
                            CFRunLoopAddSource(rl, src, kCFRunLoopCommonModes);
                            CGEventTapEnable(port, true);
                            *tap_port = port;
                            *tap_source = src;
                        } else {
                            CFMachPortInvalidate(port);
                            CFRelease(port.cast());
                        }
                    }
                };

            try_install_tap(&mut tap_port, &mut tap_source);

            while !stop_flag.load(Ordering::Acquire) {
                let _ = CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.5, 0);
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                try_install_tap(&mut tap_port, &mut tap_source);
                reconcile_display_topology(&entries);
            }

            let stored_rl = {
                let mut slot = rl_slot.lock().unwrap_or_else(|e| e.into_inner());
                let prev = *slot as CFRunLoopRef;
                *slot = 0;
                prev
            };
            if !tap_source.is_null() {
                CFRunLoopRemoveSource(rl, tap_source, kCFRunLoopCommonModes);
                CFRelease(tap_source.cast());
            }
            if !tap_port.is_null() {
                *ctx.tap_port.lock().unwrap_or_else(|e| e.into_inner()) = 0;
                CGEventTapEnable(tap_port, false);
                CFMachPortInvalidate(tap_port);
                CFRelease(tap_port.cast());
            }
            if !stored_rl.is_null() {
                CFRelease(stored_rl.cast());
            }
        }
    }

    fn reconcile_display_topology(entries_arc: &Arc<Mutex<Vec<CurtainWindowEntry>>>) {
        if is_app_exiting() {
            return;
        }
        let desired = query_appkit_display_rects();
        if desired.is_empty() {
            return;
        }
        let current = entries_arc.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let same = current.len() == desired.len()
            && current
                .iter()
                .zip(desired.iter())
                .all(|(c, &(did, r))| c.display_id == did && c.rect == r);
        if same {
            return;
        }

        let Ok(new_entries) = run_on_main_queue(move || unsafe {
            desired
                .into_iter()
                .filter_map(|(did, r)| create_transparent_curtain_on_main(did, r))
                .collect::<Vec<_>>()
        }) else {
            return;
        };
        if new_entries.is_empty() {
            return;
        }
        let ids: Vec<u32> = new_entries.iter().map(|e| e.window_id).collect();
        if my_remote_media::macos_capture::set_excluded_curtain_windows(&ids).is_ok() {
            let reveal_copy = new_entries.clone();
            let old_entries = std::mem::replace(
                &mut *entries_arc.lock().unwrap_or_else(|e| e.into_inner()),
                new_entries,
            );
            let _ = run_on_main_queue(move || unsafe {
                reveal_curtain_windows_on_main(&reveal_copy);
                destroy_curtain_windows_on_main(&old_entries);
            });
        } else {
            let _ = run_on_main_queue(move || unsafe {
                destroy_curtain_windows_on_main(&new_entries);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_input_guard_passes_injected_and_swallows_physical_noise() {
        let guard = MacosLocalInputGuard::new();
        guard.activate_with_held_keys(&[]);

        assert_eq!(
            guard.decide_pointer_event(MACOS_INJECTED_EVENT_TAG),
            MacosInputDecision::PassThrough
        );
        assert_eq!(
            guard.decide_key_event(MACOS_INJECTED_EVENT_TAG, 0x00, true, false, 0),
            MacosInputDecision::PassThrough
        );
        assert_eq!(guard.decide_pointer_event(0), MacosInputDecision::Swallow);
        assert_eq!(
            guard.decide_key_event(0, 0x00, true, false, 0),
            MacosInputDecision::Swallow
        );
        assert_eq!(
            guard.decide_key_event(0, MAC_VK_ESCAPE, true, false, 0),
            MacosInputDecision::Swallow
        );

        guard.deactivate();
        assert_eq!(
            guard.decide_pointer_event(0),
            MacosInputDecision::PassThrough
        );
    }

    #[test]
    fn macos_input_guard_releases_pre_held_keys_once_and_fires_ctrl_option_esc() {
        let guard = MacosLocalInputGuard::new();
        guard.activate_with_held_keys(&[0x08]);

        assert_eq!(
            guard.decide_key_event(0, 0x08, false, false, 0),
            MacosInputDecision::PassThrough
        );
        assert_eq!(
            guard.decide_key_event(0, 0x08, false, false, 0),
            MacosInputDecision::Swallow
        );

        let chord = CG_FLAG_CONTROL | CG_FLAG_ALTERNATE;
        assert_eq!(
            guard.decide_key_event(0, MAC_VK_ESCAPE, true, false, chord),
            MacosInputDecision::TriggerEmergencyExit
        );
        assert_eq!(
            guard.decide_key_event(0, MAC_VK_END, true, false, chord),
            MacosInputDecision::TriggerEmergencyExit
        );
    }
}
