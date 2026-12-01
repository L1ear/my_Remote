//! macOS 原生键鼠注入器（CoreGraphics `CGEvent` + ApplicationServices 辅助功能权限检测 + IOKit 亮屏唤醒）

use crate::{keymap::CoderKeymapTranslator, InputInjector};
use anyhow::{bail, ensure, Result};
use my_remote_proto::{DisplayInputArea, InputEvent, KeymapProfile, LogicalKey, MouseButton};
use std::ffi::c_void;
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

type CGDirectDisplayID = u32;
type CGEventRef = *mut c_void;
type CGEventSourceRef = *mut c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type CFTypeRef = *const c_void;
type CGKeyCode = u16;
type CGEventFlags = u64;
type CGEventType = u32;
type CGMouseButton = u32;
type CGEventField = u32;
type CGScrollEventUnit = u32;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

// CGEventTapLocation
const K_CG_HID_EVENT_TAP: u32 = 0;
const K_CG_SESSION_EVENT_TAP: u32 = 1;
// CGEventSourceStateID
const K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE: i32 = 1;

// CGEventType
const K_CG_EVENT_LEFT_MOUSE_DOWN: CGEventType = 1;
const K_CG_EVENT_LEFT_MOUSE_UP: CGEventType = 2;
const K_CG_EVENT_RIGHT_MOUSE_DOWN: CGEventType = 3;
const K_CG_EVENT_RIGHT_MOUSE_UP: CGEventType = 4;
const K_CG_EVENT_MOUSE_MOVED: CGEventType = 5;
const K_CG_EVENT_LEFT_MOUSE_DRAGGED: CGEventType = 6;
const K_CG_EVENT_RIGHT_MOUSE_DRAGGED: CGEventType = 7;
const K_CG_EVENT_KEY_DOWN: CGEventType = 10;
const K_CG_EVENT_KEY_UP: CGEventType = 11;
const K_CG_EVENT_FLAGS_CHANGED: CGEventType = 12;
const K_CG_EVENT_OTHER_MOUSE_DOWN: CGEventType = 25;
const K_CG_EVENT_OTHER_MOUSE_UP: CGEventType = 26;
const K_CG_EVENT_OTHER_MOUSE_DRAGGED: CGEventType = 27;

// CGMouseButton
const K_CG_MOUSE_BUTTON_LEFT: CGMouseButton = 0;
const K_CG_MOUSE_BUTTON_RIGHT: CGMouseButton = 1;
const K_CG_MOUSE_BUTTON_CENTER: CGMouseButton = 2;

// CGEventField
const K_CG_MOUSE_EVENT_CLICK_STATE: CGEventField = 1;
const K_CG_MOUSE_EVENT_BUTTON_NUMBER: CGEventField = 3;
const K_CG_MOUSE_EVENT_DELTA_X: CGEventField = 4;
const K_CG_MOUSE_EVENT_DELTA_Y: CGEventField = 5;
const K_CG_EVENT_SOURCE_USER_DATA: CGEventField = 42;

/// 写入远控合成 `CGEvent` (`kCGEventSourceUserData`) 的专属 64 位签名，供 macOS 隐私屏保 `CGEventTap` 识别并零延迟放行。
pub const LUCIDESK_MACOS_INJECTED_USER_DATA: i64 = 0x4C55_4349_4453_4B31;

// CGScrollEventUnit
const K_CG_SCROLL_EVENT_UNIT_PIXEL: CGScrollEventUnit = 0;

// CGEventFlags
const K_CG_EVENT_FLAG_MASK_SHIFT: CGEventFlags = 0x0002_0000;
const K_CG_EVENT_FLAG_MASK_CONTROL: CGEventFlags = 0x0004_0000;
const K_CG_EVENT_FLAG_MASK_ALTERNATE: CGEventFlags = 0x0008_0000;
const K_CG_EVENT_FLAG_MASK_COMMAND: CGEventFlags = 0x0010_0000;
const ALL_MODIFIER_MASKS: CGEventFlags = K_CG_EVENT_FLAG_MASK_SHIFT
    | K_CG_EVENT_FLAG_MASK_CONTROL
    | K_CG_EVENT_FLAG_MASK_ALTERNATE
    | K_CG_EVENT_FLAG_MASK_COMMAND;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> CGDirectDisplayID;
    fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
    fn CGDisplayShowCursor(display: CGDirectDisplayID) -> i32;
    fn CGAssociateMouseAndMouseCursorPosition(connected: i32) -> i32;
    fn CGPreflightPostEventAccess() -> bool;
    fn CGRequestPostEventAccess() -> bool;
    fn CGEventSourceCreate(state_id: i32) -> CGEventSourceRef;
    fn CGEventSourceSetUserData(source: CGEventSourceRef, user_data: i64);
    fn CGEventCreateMouseEvent(
        source: CGEventSourceRef,
        mouse_type: CGEventType,
        mouse_cursor_position: CGPoint,
        mouse_button: CGMouseButton,
    ) -> CGEventRef;
    fn CGEventCreateKeyboardEvent(
        source: CGEventSourceRef,
        virtual_key: CGKeyCode,
        key_down: bool,
    ) -> CGEventRef;
    fn CGEventCreateScrollWheelEvent2(
        source: CGEventSourceRef,
        units: CGScrollEventUnit,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> CGEventRef;
    fn CGEventSetType(event: CGEventRef, event_type: CGEventType);
    fn CGEventGetFlags(event: CGEventRef) -> CGEventFlags;
    fn CGEventSetFlags(event: CGEventRef, flags: CGEventFlags);
    fn CGEventSetIntegerValueField(event: CGEventRef, field: CGEventField, value: i64);
    fn CGEventPost(tap: u32, event: CGEventRef);
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> u8;
    static kAXTrustedCheckOptionPrompt: CFStringRef;
}

#[repr(C)]
struct CFDictionaryKeyCallBacks {
    _opaque: [usize; 6],
}

#[repr(C)]
struct CFDictionaryValueCallBacks {
    _opaque: [usize; 5],
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFBooleanTrue: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: CFDictionaryKeyCallBacks;
    static kCFTypeDictionaryValueCallBacks: CFDictionaryValueCallBacks;
    fn CFDictionaryCreate(
        allocator: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        num_values: isize,
        key_callbacks: *const CFDictionaryKeyCallBacks,
        value_callbacks: *const CFDictionaryValueCallBacks,
    ) -> CFDictionaryRef;
    fn CFStringCreateWithCString(
        alloc: CFTypeRef,
        c_str: *const i8,
        encoding: u32,
    ) -> CFStringRef;
    fn CFRelease(cf: CFTypeRef);
}

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOPMAssertionDeclareUserActivity(
        assertion_name: CFStringRef,
        user_active: u32,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionCreateWithName(
        assertion_type: CFStringRef,
        assertion_level: u32,
        assertion_name: CFStringRef,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(assertion_id: u32) -> i32;
}

pub const MACOS_BUNDLE_ID: &str = "io.github.l1ear.my-remote";

static PROMPTED_AX_ONCE: AtomicBool = AtomicBool::new(false);
static OPENED_AX_SETTINGS_ONCE: AtomicBool = AtomicBool::new(false);

/// 检查当前进程是否已获得 macOS「辅助功能 (Accessibility) / 事件合成 (PostEvent)」键鼠控制授权
pub fn is_accessibility_trusted() -> bool {
    unsafe { AXIsProcessTrusted() != 0 || CGPreflightPostEventAccess() }
}

/// 主动向 macOS 发起一次辅助功能 / 事件合成授权请求（不受单次标志限制，供前端按钮手动触发）
pub fn request_accessibility_prompt() -> bool {
    unsafe {
        if is_accessibility_trusted() {
            return true;
        }
        let keys = [kAXTrustedCheckOptionPrompt];
        let vals = [kCFBooleanTrue];
        let dict = CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            vals.as_ptr(),
            1,
            ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
            ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
        );
        let mut trusted = false;
        if !dict.is_null() {
            trusted = AXIsProcessTrustedWithOptions(dict) != 0;
            CFRelease(dict);
        }
        if !trusted {
            trusted = CGRequestPostEventAccess();
        }
        trusted || is_accessibility_trusted()
    }
}

/// 打开 macOS「系统设置 → 隐私与安全性 → 辅助功能」面板
pub fn open_accessibility_settings() {
    let _ = Command::new("/usr/bin/open")
        .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
        .spawn();
}

/// 清理因 ad-hoc 重签名 (`cdhash` 变更) 导致的旧辅助功能 TCC 残留条目，使系统可重新干净弹窗绑定当前二进制
pub fn reset_stale_accessibility_tcc() {
    for svc in ["Accessibility", "PostEvent"] {
        let _ = Command::new("/usr/bin/tccutil")
            .args(["reset", svc, MACOS_BUNDLE_ID])
            .output();
    }
}

/// 若尚未获得辅助功能权限，向用户弹出一次 macOS 系统级授权引导弹窗（每进程生命周期最多自动弹一次）
pub fn prompt_accessibility_if_needed() -> bool {
    if is_accessibility_trusted() {
        return true;
    }
    if PROMPTED_AX_ONCE.swap(true, Ordering::SeqCst) {
        return false;
    }
    request_accessibility_prompt()
}

/// 被控会话就绪时的非冲突权限引导：
/// - 若「录屏与系统录音」尚未开启（`screen_capture_ready == false`），暂不弹出辅助功能弹窗，
///   避免双弹窗叠加后用户因录屏重启应用导致 TCC 写入未勾选的辅助功能记录并永久静默抑制后续弹窗；
/// - 若录屏已就绪而辅助功能仍未开启，尝试请求系统弹窗，并在系统静默抑制弹窗时自动打开一次「辅助功能」设置页。
pub fn ensure_accessibility_or_open_settings(screen_capture_ready: bool) -> bool {
    if is_accessibility_trusted() {
        return true;
    }
    if !screen_capture_ready {
        return false;
    }
    let trusted = prompt_accessibility_if_needed();
    if !trusted && !OPENED_AX_SETTINGS_ONCE.swap(true, Ordering::SeqCst) {
        open_accessibility_settings();
    }
    trusted
}

/// 唤醒可能已息屏的 macOS 显示器并恢复鼠标与系统光标关联
pub fn wake_display() {
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    const K_IOPM_USER_ACTIVE_LOCAL: u32 = 0;
    unsafe {
        let name = CFStringCreateWithCString(
            ptr::null(),
            b"Lucidesk Remote Desktop Session\0".as_ptr().cast(),
            K_CF_STRING_ENCODING_UTF8,
        );
        if !name.is_null() {
            let mut assertion_id: u32 = 0;
            let _ = IOPMAssertionDeclareUserActivity(name, K_IOPM_USER_ACTIVE_LOCAL, &mut assertion_id);
            CFRelease(name);
        }
        let _ = CGAssociateMouseAndMouseCursorPosition(1);
        let _ = CGDisplayShowCursor(CGMainDisplayID());
    }
}

/// 会话期间阻止 macOS 空闲息屏休眠的 RAII 电源断言守卫（尤其在开启隐私屏保拦截现场物理输入时防止系统误判无人操作息屏）
pub struct DisplayAwakeGuard {
    assertion_id: Option<u32>,
}

impl DisplayAwakeGuard {
    pub fn acquire() -> Self {
        const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
        const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;
        unsafe {
            let kind = CFStringCreateWithCString(
                ptr::null(),
                b"PreventUserIdleDisplaySleep\0".as_ptr().cast(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let name = CFStringCreateWithCString(
                ptr::null(),
                b"Lucidesk Active Remote Session\0".as_ptr().cast(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let mut id: u32 = 0;
            let ok = if !kind.is_null() && !name.is_null() {
                IOPMAssertionCreateWithName(kind, K_IOPM_ASSERTION_LEVEL_ON, name, &mut id) == 0
            } else {
                false
            };
            if !kind.is_null() {
                CFRelease(kind);
            }
            if !name.is_null() {
                CFRelease(name);
            }
            Self {
                assertion_id: ok.then_some(id),
            }
        }
    }
}

impl Drop for DisplayAwakeGuard {
    fn drop(&mut self) {
        if let Some(id) = self.assertion_id.take() {
            unsafe {
                let _ = IOPMAssertionRelease(id);
            }
        }
    }
}

#[derive(Default, Clone, Copy)]
struct ModifierTrack {
    shift_l: bool,
    shift_r: bool,
    ctrl_l: bool,
    ctrl_r: bool,
    alt_l: bool,
    alt_r: bool,
    meta_l: bool,
    meta_r: bool,
}

impl ModifierTrack {
    fn update(&mut self, key: LogicalKey, pressed: bool) -> bool {
        match key {
            LogicalKey::ShiftLeft => self.shift_l = pressed,
            LogicalKey::ShiftRight => self.shift_r = pressed,
            LogicalKey::ControlLeft => self.ctrl_l = pressed,
            LogicalKey::ControlRight => self.ctrl_r = pressed,
            LogicalKey::AltLeft => self.alt_l = pressed,
            LogicalKey::AltRight => self.alt_r = pressed,
            LogicalKey::MetaLeft => self.meta_l = pressed,
            LogicalKey::MetaRight => self.meta_r = pressed,
            _ => return false,
        }
        true
    }

    fn flags(self) -> CGEventFlags {
        let mut f: CGEventFlags = 0;
        if self.shift_l || self.shift_r {
            f |= K_CG_EVENT_FLAG_MASK_SHIFT;
        }
        if self.ctrl_l || self.ctrl_r {
            f |= K_CG_EVENT_FLAG_MASK_CONTROL;
        }
        if self.alt_l || self.alt_r {
            f |= K_CG_EVENT_FLAG_MASK_ALTERNATE;
        }
        if self.meta_l || self.meta_r {
            f |= K_CG_EVENT_FLAG_MASK_COMMAND;
        }
        f
    }
}

pub struct MacOsInjector {
    event_source: CGEventSourceRef,
    translator: CoderKeymapTranslator,
    size: (u32, u32),
    releases: Vec<InputEvent>,
    modifiers: ModifierTrack,
    last_cursor_pt: CGPoint,
    buttons_down: [bool; 5],
    last_click_btn: Option<MouseButton>,
    last_click_at: Option<Instant>,
    last_click_pt: CGPoint,
    click_count: i64,
}

// `CGEventSourceRef` 为 CoreFoundation 引用计数对象，仅在独占键鼠注入线程内持有并在 Drop 释放
unsafe impl Send for MacOsInjector {}

impl MacOsInjector {
    pub fn new(profile: KeymapProfile, size: (u32, u32)) -> Self {
        if !is_accessibility_trusted() {
            tracing::warn!(
                "macOS 辅助功能权限尚未就绪：请在「系统设置 → 隐私与安全性 → 辅助功能」中开启 Lucidesk 澄屏（开启后当前会话立即生效，无需重启应用）"
            );
        }
        let event_source = unsafe {
            let src = CGEventSourceCreate(K_CG_EVENT_SOURCE_STATE_HID_SYSTEM_STATE);
            if !src.is_null() {
                CGEventSourceSetUserData(src, LUCIDESK_MACOS_INJECTED_USER_DATA);
            }
            src
        };
        let bounds = unsafe { CGDisplayBounds(CGMainDisplayID()) };
        let center = CGPoint {
            x: bounds.origin.x + bounds.size.width * 0.5,
            y: bounds.origin.y + bounds.size.height * 0.5,
        };
        Self {
            event_source,
            translator: CoderKeymapTranslator::new(profile),
            size,
            releases: Vec::new(),
            modifiers: ModifierTrack::default(),
            last_cursor_pt: center,
            buttons_down: [false; 5],
            last_click_btn: None,
            last_click_at: None,
            last_click_pt: center,
            click_count: 1,
        }
    }

    fn map_pixel_to_global_point(&self, x: i32, y: i32) -> Result<CGPoint> {
        ensure!(
            x >= 0 && y >= 0 && (x as u32) < self.size.0 && (y as u32) < self.size.1,
            "鼠标超出采集屏幕"
        );
        let bounds = unsafe { CGDisplayBounds(CGMainDisplayID()) };
        ensure!(
            bounds.size.width > 0.0 && bounds.size.height > 0.0,
            "无可用 macOS 主显示器边界"
        );
        let scale_x = bounds.size.width / (self.size.0.max(1) as f64);
        let scale_y = bounds.size.height / (self.size.1.max(1) as f64);
        let lx = ((x as f64 + 0.5) * scale_x).clamp(0.0, (bounds.size.width - 0.01).max(0.0));
        let ly = ((y as f64 + 0.5) * scale_y).clamp(0.0, (bounds.size.height - 0.01).max(0.0));
        Ok(CGPoint {
            x: bounds.origin.x + lx,
            y: bounds.origin.y + ly,
        })
    }

    fn button_index_and_cg(button: MouseButton) -> (usize, CGMouseButton) {
        match button {
            MouseButton::Left => (0, K_CG_MOUSE_BUTTON_LEFT),
            MouseButton::Right => (1, K_CG_MOUSE_BUTTON_RIGHT),
            MouseButton::Middle => (2, K_CG_MOUSE_BUTTON_CENTER),
            MouseButton::Back => (3, 3),
            MouseButton::Forward => (4, 4),
        }
    }

    fn post_at_tap_with_flags(&self, tap: u32, ev: CGEventRef) {
        unsafe {
            let preserved = CGEventGetFlags(ev) & !ALL_MODIFIER_MASKS;
            CGEventSetFlags(ev, preserved | self.modifiers.flags());
            CGEventSetIntegerValueField(
                ev,
                K_CG_EVENT_SOURCE_USER_DATA,
                LUCIDESK_MACOS_INJECTED_USER_DATA,
            );
            CGEventPost(tap, ev);
            CFRelease(ev.cast());
        }
    }

    fn post_with_flags(&self, ev: CGEventRef) {
        self.post_at_tap_with_flags(K_CG_HID_EVENT_TAP, ev);
    }

    fn release_all(&mut self) -> Result<()> {
        let mut error = None;
        for event in self.releases.clone().into_iter().rev() {
            match self.send(&event) {
                Ok(()) => self.releases.retain(|e| *e != event),
                Err(e) => error = Some(e),
            }
        }
        self.modifiers = ModifierTrack::default();
        self.buttons_down = [false; 5];
        self.translator.set_profile(self.translator.profile());
        error.map_or(Ok(()), Err)
    }

    fn move_pointer(&mut self, pt: CGPoint) -> Result<()> {
        unsafe {
            let dx = (pt.x - self.last_cursor_pt.x).round() as i64;
            let dy = (pt.y - self.last_cursor_pt.y).round() as i64;
            self.last_cursor_pt = pt;
            if self.buttons_down.iter().any(|&b| b)
                && ((pt.x - self.last_click_pt.x).abs() > 6.0
                    || (pt.y - self.last_click_pt.y).abs() > 6.0)
            {
                self.click_count = 1;
            }
            let (ev_type, cg_btn) = if self.buttons_down[0] {
                (K_CG_EVENT_LEFT_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_LEFT)
            } else if self.buttons_down[1] {
                (K_CG_EVENT_RIGHT_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_RIGHT)
            } else if self.buttons_down[2] {
                (K_CG_EVENT_OTHER_MOUSE_DRAGGED, K_CG_MOUSE_BUTTON_CENTER)
            } else if self.buttons_down[3] {
                (K_CG_EVENT_OTHER_MOUSE_DRAGGED, 3)
            } else if self.buttons_down[4] {
                (K_CG_EVENT_OTHER_MOUSE_DRAGGED, 4)
            } else {
                (K_CG_EVENT_MOUSE_MOVED, K_CG_MOUSE_BUTTON_LEFT)
            };

            let ev = CGEventCreateMouseEvent(self.event_source, ev_type, pt, cg_btn);
            ensure!(!ev.is_null(), "CGEventCreateMouseEvent 返回空");
            CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_X, dx);
            CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_DELTA_Y, dy);
            if cg_btn >= 2 {
                CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_BUTTON_NUMBER, i64::from(cg_btn));
            }
            self.post_with_flags(ev);
            Ok(())
        }
    }

    fn send(&mut self, event: &InputEvent) -> Result<()> {
        // 注意：切勿在此处用 `is_accessibility_trusted()` (`AXIsProcessTrusted`) 拦截返回错误！
        // macOS `HIServices` / `TCC.framework` 会在进程内缓存初始 `authValue=0`，若提前 bail 会导致用户在
        // 「系统设置 → 辅助功能」现场打开开关后仍无法控制、被迫重启应用。直接向 `WindowServer` 投递
        // `CGEventPost`，由 `WindowServer` 按实时 TCC 状态动态放行，用户开启开关后 0 秒即刻生效。
        unsafe {
            let source = self.event_source;

            match *event {
                InputEvent::MouseMoveAbs { x, y } => {
                    self.move_pointer(self.map_pixel_to_global_point(x, y)?)
                }
                InputEvent::MouseMoveOnDisplay { .. } => anyhow::bail!("副屏坐标需要显示器边界"),
                InputEvent::MouseButton { button, pressed } => {
                    let (idx, cg_btn) = Self::button_index_and_cg(button);
                    self.buttons_down[idx] = pressed;

                    if pressed {
                        let now = Instant::now();
                        let same_spot = (self.last_cursor_pt.x - self.last_click_pt.x).abs() <= 6.0
                            && (self.last_cursor_pt.y - self.last_click_pt.y).abs() <= 6.0;
                        let within_window = self
                            .last_click_at
                            .map(|t| now.duration_since(t) <= Duration::from_millis(500))
                            .unwrap_or(false);
                        if self.last_click_btn == Some(button) && same_spot && within_window {
                            self.click_count = (self.click_count % 3) + 1;
                        } else {
                            self.click_count = 1;
                        }
                        self.last_click_btn = Some(button);
                        self.last_click_at = Some(now);
                        self.last_click_pt = self.last_cursor_pt;
                    }

                    let ev_type = match (button, pressed) {
                        (MouseButton::Left, true) => K_CG_EVENT_LEFT_MOUSE_DOWN,
                        (MouseButton::Left, false) => K_CG_EVENT_LEFT_MOUSE_UP,
                        (MouseButton::Right, true) => K_CG_EVENT_RIGHT_MOUSE_DOWN,
                        (MouseButton::Right, false) => K_CG_EVENT_RIGHT_MOUSE_UP,
                        (_, true) => K_CG_EVENT_OTHER_MOUSE_DOWN,
                        (_, false) => K_CG_EVENT_OTHER_MOUSE_UP,
                    };

                    let ev =
                        CGEventCreateMouseEvent(source, ev_type, self.last_cursor_pt, cg_btn);
                    ensure!(!ev.is_null(), "CGEventCreateMouseEvent(Button) 返回空");
                    CGEventSetIntegerValueField(ev, K_CG_MOUSE_EVENT_CLICK_STATE, self.click_count);
                    if cg_btn >= 2 {
                        CGEventSetIntegerValueField(
                            ev,
                            K_CG_MOUSE_EVENT_BUTTON_NUMBER,
                            i64::from(cg_btn),
                        );
                    }
                    self.post_with_flags(ev);
                    Ok(())
                }
                InputEvent::MouseWheel { dx, dy } => {
                    let scale_scroll = |delta: i32| -> i32 {
                        if delta == 0 {
                            0
                        } else {
                            let px = ((delta as f64) / 3.0).round() as i32;
                            if px == 0 {
                                delta.signum()
                            } else {
                                px
                            }
                        }
                    };
                    let wheel_y = scale_scroll(dy);
                    let wheel_x = scale_scroll(-dx);
                    if wheel_y != 0 || wheel_x != 0 {
                        let ev = CGEventCreateScrollWheelEvent2(
                            source,
                            K_CG_SCROLL_EVENT_UNIT_PIXEL,
                            2,
                            wheel_y,
                            wheel_x,
                            0,
                        );
                        ensure!(!ev.is_null(), "CGEventCreateScrollWheelEvent2 返回空");
                        // 滚轮事件投递至 Session 层（kCGSessionEventTap），绕过本机触控板「自然滚动」反向翻转，
                        // 确保 Windows/Linux 物理鼠标滚轮向下滚时 Mac 页面稳定向下滚，与本地直觉 100% 一致。
                        self.post_at_tap_with_flags(K_CG_SESSION_EVENT_TAP, ev);
                    }
                    Ok(())
                }
                InputEvent::Key { key, pressed } => {
                    let keycode = logical_key_to_macos_keycode(key)?;
                    let is_modifier = self.modifiers.update(key, pressed);
                    let ev = CGEventCreateKeyboardEvent(source, keycode, pressed);
                    ensure!(!ev.is_null(), "CGEventCreateKeyboardEvent 返回空");
                    if is_modifier {
                        CGEventSetType(ev, K_CG_EVENT_FLAGS_CHANGED);
                    } else if !pressed {
                        CGEventSetType(ev, K_CG_EVENT_KEY_UP);
                    } else {
                        CGEventSetType(ev, K_CG_EVENT_KEY_DOWN);
                    }
                    self.post_with_flags(ev);
                    Ok(())
                }
                InputEvent::ReleaseAll => Ok(()),
            }
        }
    }
}

impl InputInjector for MacOsInjector {
    fn set_keymap_profile(&mut self, profile: KeymapProfile) {
        if self.release_all().is_ok() {
            self.translator.set_profile(profile);
        }
    }

    fn set_display_size(&mut self, size: (u32, u32)) {
        if size.0 > 0 && size.1 > 0 {
            self.size = size;
        }
    }

    fn move_on_display(&mut self, area: DisplayInputArea, x: i32, y: i32) -> Result<()> {
        let (x, y) = area.map_pixel(x, y)?;
        self.move_pointer(CGPoint { x, y })
    }

    fn inject(&mut self, event: InputEvent) -> Result<()> {
        if event == InputEvent::ReleaseAll {
            return self.release_all();
        }
        for translated in self.translator.translate(event) {
            let transition = match translated {
                InputEvent::Key { key, pressed } => Some((
                    pressed,
                    InputEvent::Key {
                        key,
                        pressed: false,
                    },
                )),
                InputEvent::MouseButton { button, pressed } => Some((
                    pressed,
                    InputEvent::MouseButton {
                        button,
                        pressed: false,
                    },
                )),
                _ => None,
            };
            if let Some((pressed, release)) = transition {
                let held = self.releases.contains(&release);
                if !pressed && !held {
                    continue;
                }
                self.send(&translated)?;
                if pressed && !held {
                    self.releases.push(release);
                } else if !pressed {
                    self.releases.retain(|e| *e != release);
                }
            } else {
                self.send(&translated)?;
            }
        }
        Ok(())
    }
}

impl Drop for MacOsInjector {
    fn drop(&mut self) {
        let _ = self.release_all();
        if !self.event_source.is_null() {
            unsafe {
                CFRelease(self.event_source.cast());
            }
            self.event_source = ptr::null_mut();
        }
    }
}

/// 将跨平台 `LogicalKey` 映射为 macOS Carbon `CGKeyCode` (`Events.h` `kVK_*`)
pub fn logical_key_to_macos_keycode(key: LogicalKey) -> Result<CGKeyCode> {
    use LogicalKey::*;
    let code: CGKeyCode = match key {
        Char(ch) => match ch.to_ascii_lowercase() {
            'a' => 0x00,
            's' => 0x01,
            'd' => 0x02,
            'f' => 0x03,
            'h' => 0x04,
            'g' => 0x05,
            'z' => 0x06,
            'x' => 0x07,
            'c' => 0x08,
            'v' => 0x09,
            'b' => 0x0B,
            'q' => 0x0C,
            'w' => 0x0D,
            'e' => 0x0E,
            'r' => 0x0F,
            'y' => 0x10,
            't' => 0x11,
            '1' | '!' => 0x12,
            '2' | '@' => 0x13,
            '3' | '#' => 0x14,
            '4' | '$' => 0x15,
            '6' | '^' => 0x16,
            '5' | '%' => 0x17,
            '=' | '+' => 0x18,
            '9' | '(' => 0x19,
            '7' | '&' => 0x1A,
            '-' | '_' => 0x1B,
            '8' | '*' => 0x1C,
            '0' | ')' => 0x1D,
            ']' | '}' => 0x1E,
            'o' => 0x1F,
            'u' => 0x20,
            '[' | '{' => 0x21,
            'i' => 0x22,
            'p' => 0x23,
            'l' => 0x25,
            'j' => 0x26,
            '\'' | '"' => 0x27,
            'k' => 0x28,
            ';' | ':' => 0x29,
            '\\' | '|' => 0x2A,
            ',' | '<' => 0x2B,
            '/' | '?' => 0x2C,
            'n' => 0x2D,
            'm' => 0x2E,
            '.' | '>' => 0x2F,
            '`' | '~' => 0x32,
            ' ' => 0x31,
            _ => bail!("macOS 键盘布局暂不支持字符键: {:?}", ch),
        },
        Enter => 0x24,
        Tab => 0x30,
        Space => 0x31,
        Backspace => 0x33,
        Escape => 0x35,
        MetaRight => 0x36,
        MetaLeft => 0x37,
        ShiftLeft => 0x38,
        AltLeft => 0x3A,
        ControlLeft => 0x3B,
        ShiftRight => 0x3C,
        AltRight => 0x3D,
        ControlRight => 0x3E,
        Delete => 0x75,
        Home => 0x73,
        End => 0x77,
        PageUp => 0x74,
        PageDown => 0x79,
        ArrowLeft => 0x7B,
        ArrowRight => 0x7C,
        ArrowDown => 0x7D,
        ArrowUp => 0x7E,
        Function(n) => match n {
            1 => 0x7A,
            2 => 0x78,
            3 => 0x63,
            4 => 0x76,
            5 => 0x60,
            6 => 0x61,
            7 => 0x62,
            8 => 0x64,
            9 => 0x65,
            10 => 0x6D,
            11 => 0x67,
            12 => 0x6F,
            13 => 0x69,
            14 => 0x6B,
            15 => 0x71,
            16 => 0x6A,
            17 => 0x40,
            18 => 0x4F,
            19 => 0x50,
            20 => 0x5A,
            _ => bail!("macOS 暂不支持 F{n}"),
        },
        // 兼容控制端发来的标准 PS/2 Set-1 扫描码（小键盘、CapsLock、ISO 键等）
        Raw(scan) => match scan {
            0x003A => 0x39, // CapsLock
            0xE045 => 0x47, // NumLock / KeypadClear
            0x0056 => 0x0A, // ISO Section
            0x0052 => 0x52, // Numpad0
            0x004F => 0x53, // Numpad1
            0x0050 => 0x54, // Numpad2
            0x0051 => 0x55, // Numpad3
            0x004B => 0x56, // Numpad4
            0x004C => 0x57, // Numpad5
            0x004D => 0x58, // Numpad6
            0x0047 => 0x59, // Numpad7
            0x0048 => 0x5B, // Numpad8
            0x0049 => 0x5C, // Numpad9
            0x0053 => 0x41, // NumpadDecimal
            0x004E => 0x45, // NumpadAdd
            0x004A => 0x4E, // NumpadSubtract
            0x0037 => 0x43, // NumpadMultiply
            0xE035 => 0x4B, // NumpadDivide
            0xE01C => 0x4C, // NumpadEnter
            0xE052 => 0x72, // Insert -> Help
            0x0046 | 0xE037 => 0x69, // ScrollLock / PrintScreen -> F13
            0x0045 | 0xE046 => 0x71, // Pause -> F15
            _ => bail!("不支持的扫描码: 0x{scan:04x}"),
        },
    };
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_core_keys_and_win_to_mac_shortcuts_accurately() {
        assert_eq!(logical_key_to_macos_keycode(LogicalKey::Char('c')).unwrap(), 0x08);
        assert_eq!(logical_key_to_macos_keycode(LogicalKey::Char('v')).unwrap(), 0x09);
        assert_eq!(logical_key_to_macos_keycode(LogicalKey::Enter).unwrap(), 0x24);
        assert_eq!(logical_key_to_macos_keycode(LogicalKey::MetaLeft).unwrap(), 0x37);
        assert_eq!(logical_key_to_macos_keycode(LogicalKey::ControlLeft).unwrap(), 0x3B);
        assert_eq!(logical_key_to_macos_keycode(LogicalKey::Function(12)).unwrap(), 0x6F);
        assert_eq!(logical_key_to_macos_keycode(LogicalKey::Raw(0xE01C)).unwrap(), 0x4C);

        let mut m = ModifierTrack::default();
        assert!(m.update(LogicalKey::MetaLeft, true));
        assert_eq!(m.flags(), K_CG_EVENT_FLAG_MASK_COMMAND);
        assert!(m.update(LogicalKey::ShiftRight, true));
        assert_eq!(
            m.flags(),
            K_CG_EVENT_FLAG_MASK_COMMAND | K_CG_EVENT_FLAG_MASK_SHIFT
        );
        assert!(m.update(LogicalKey::MetaLeft, false));
        assert_eq!(m.flags(), K_CG_EVENT_FLAG_MASK_SHIFT);
    }
}
