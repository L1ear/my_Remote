//! Windows 隐私屏保 (`WDA_EXCLUDEFROMCAPTURE`)、本地防误触钩子与双模式可靠锁屏后端。
//!
//! Phase 2 修复项：
//! 1. `WM_TIMER` 500ms 巡检尊重 `preparing_lock` 标志，绝不在 `WM_PREPARE_LOCK` 后重新开启物理输入拦截；
//! 2. `CurtainRuntime::start` 3s 超时时取消并投递 `WM_QUIT` + 回收线程与钩子状态，杜绝泄漏；
//! 3. `is_input_desktop_winlogon` 仅将 `ERROR_ACCESS_DENIED (5)` 或显式 `Winlogon` 桌面视为安全桌面；
//! 4. `HOOK_STATE` 采用 `Arc::ptr_eq` 代际安全清理，避免旧会话收尾误清空新会话钩子。

#![cfg_attr(not(windows), allow(dead_code))]

use my_remote_common::atomic_vk::AtomicVkBitset;
use std::sync::atomic::{AtomicU8, Ordering};

const MOD_LCTRL: u8 = 1 << 0;
const MOD_RCTRL: u8 = 1 << 1;
const MOD_LALT: u8 = 1 << 2;
const MOD_RALT: u8 = 1 << 3;

const VK_END_CODE: u32 = 0x23;
const VK_DELETE_CODE: u32 = 0x2E;
const VK_LCONTROL_CODE: u32 = 0xA2;
const VK_RCONTROL_CODE: u32 = 0xA3;
const VK_LMENU_CODE: u32 = 0xA4;
const VK_RMENU_CODE: u32 = 0xA5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalInputDecision {
    PassThrough,
    Swallow,
    TriggerEmergencyExit,
}

/// 纯逻辑无锁 Windows 本地物理输入守卫状态机（支持全平台无头单测）
pub(crate) struct PrivacyLocalInputGuard {
    phys_mods: AtomicU8,
    swallowed_down: AtomicVkBitset,
}

impl PrivacyLocalInputGuard {
    pub(crate) const fn new() -> Self {
        Self {
            phys_mods: AtomicU8::new(0),
            swallowed_down: AtomicVkBitset::new(),
        }
    }

    pub(crate) fn reset(&self) {
        self.phys_mods.store(0, Ordering::Relaxed);
        self.swallowed_down.clear_all();
    }

    fn update_phys_mod(&self, vk: u32, pressed: bool) -> u8 {
        let bit = match vk {
            VK_LCONTROL_CODE => MOD_LCTRL,
            VK_RCONTROL_CODE => MOD_RCTRL,
            VK_LMENU_CODE => MOD_LALT,
            VK_RMENU_CODE => MOD_RALT,
            _ => return self.phys_mods.load(Ordering::Relaxed),
        };
        if pressed {
            self.phys_mods.fetch_or(bit, Ordering::Relaxed) | bit
        } else {
            self.phys_mods.fetch_and(!bit, Ordering::Relaxed) & !bit
        }
    }

    pub(crate) fn decide_key(
        &self,
        vk: u32,
        pressed: bool,
        injected: bool,
        curtain_active: bool,
    ) -> LocalInputDecision {
        if injected {
            return LocalInputDecision::PassThrough;
        }
        if !curtain_active {
            self.reset();
            return LocalInputDecision::PassThrough;
        }

        let mask = self.update_phys_mod(vk, pressed);
        let ctrl_down = (mask & (MOD_LCTRL | MOD_RCTRL)) != 0;
        let alt_down = (mask & (MOD_LALT | MOD_RALT)) != 0;

        if !pressed {
            return if self.swallowed_down.clear_and_get_prev(vk) {
                LocalInputDecision::Swallow
            } else {
                LocalInputDecision::PassThrough
            };
        }

        // 绝不拦截系统安全组合键 Ctrl+Alt+Del
        if ctrl_down && alt_down && vk == VK_DELETE_CODE {
            return LocalInputDecision::PassThrough;
        }

        // 现场物理快捷键 Ctrl+Alt+End：立即终止远控并锁定本机
        if ctrl_down && alt_down && vk == VK_END_CODE {
            let already = self.swallowed_down.set_and_get_prev(vk);
            return if !already {
                LocalInputDecision::TriggerEmergencyExit
            } else {
                LocalInputDecision::Swallow
            };
        }

        let _ = self.swallowed_down.set_and_get_prev(vk);
        LocalInputDecision::Swallow
    }

    pub(crate) fn decide_mouse(&self, injected: bool, curtain_active: bool) -> LocalInputDecision {
        if injected || !curtain_active {
            LocalInputDecision::PassThrough
        } else {
            LocalInputDecision::Swallow
        }
    }
}

/// 纯逻辑判定：`WM_TIMER` / 拓扑刷新期间是否应当激活本地键鼠拦截。
/// 当 `preparing_lock == true` 时绝不重新激活拦截，修复 `WM_TIMER` 覆盖 `WM_PREPARE_LOCK` 的竞态 Bug。
#[inline]
pub(crate) fn should_block_local_input_on_refresh(
    on_secure_desktop: bool,
    preparing_lock: bool,
) -> bool {
    !on_secure_desktop && !preparing_lock
}

#[cfg(windows)]
pub(crate) use imp::WindowsPrivacyBackend;

#[cfg(windows)]
mod imp {
    use super::{
        should_block_local_input_on_refresh, LocalInputDecision, PrivacyLocalInputGuard,
    };
    use crate::privacy::{CurtainCoverage, PrivacyBackend, PrivacyCurtainHandle};
    use anyhow::{anyhow, bail, Result};
    use my_remote_common::win_impersonate::WinSessionImpersonator;
    use my_remote_input::win32::LUCIDESK_INJECTED_EXTRA_INFO;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{mpsc, Arc, Once, OnceLock, RwLock};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};
    use windows::core::{w, BOOL, PCWSTR};
    use windows::Win32::Foundation::{
        COLORREF, ERROR_ACCESS_DENIED, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
        EnumDisplayMonitors, FillRect, GetMonitorInfoW, RoundRect, SelectObject, SetBkMode,
        SetTextColor, UpdateWindow, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
        DT_CENTER, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FW_BOLD, FW_NORMAL, FW_SEMIBOLD, HDC,
        HGDIOBJ, HMONITOR, MONITORINFO, MONITORINFOEXW, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID,
        TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::RemoteDesktop::{
        ProcessIdToSessionId, WTSDisconnectSession, WTSFreeMemory, WTSQuerySessionInformationW,
        WTSSessionInfoEx, WTS_CURRENT_SERVER_HANDLE, WTSINFOEXW,
    };
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetUserObjectInformationW, OpenDesktopW, OpenInputDesktop, SetThreadDesktop,
        DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, HDESK, UOI_NAME,
    };
    use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetClientRect, GetMessageW, GetSystemMetrics, KillTimer, PeekMessageW, PostThreadMessageW,
        RegisterClassW, SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity,
        SetWindowPos, SetWindowsHookExW, ShowWindow, TranslateMessage, UnhookWindowsHookEx,
        HTTRANSPARENT, HWND_TOPMOST, KBDLLHOOKSTRUCT, LLKHF_INJECTED, LLMHF_INJECTED, LWA_ALPHA,
        MA_NOACTIVATE, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
        SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE,
        SWP_NOSIZE, SWP_SHOWWINDOW, SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WH_KEYBOARD_LL,
        WH_MOUSE_LL, WINDOWPOS, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_ERASEBKGND, WM_KEYDOWN,
        WM_KEYUP, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_PAINT, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
        WM_TIMER, WM_USER, WM_WINDOWPOSCHANGING, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };

    const CURTAIN_CLASS_NAME: PCWSTR = w!("Lucidesk_PrivacyCurtain_v1");
    const LISTENER_CLASS_NAME: PCWSTR = w!("Lucidesk_PrivacyDisplayListener_v1");
    const DESKTOP_INTERACTIVE_ACCESS: u32 = 0x01FF;
    const TIMER_ID_WATCHDOG: usize = 1;
    const WM_PREPARE_LOCK: u32 = WM_USER + 42;
    const WM_REFRESH_CURTAIN: u32 = WM_USER + 43;
    const WTS_SESSIONSTATE_LOCK_VAL: i32 = 0x0000_0000;
    const HRESULT_ACCESS_DENIED: i32 = 0x8007_0005u32 as i32;

    pub(crate) struct WindowsPrivacyBackend;

    impl PrivacyBackend for WindowsPrivacyBackend {
        fn supports_privacy_curtain(&self) -> bool {
            supports_privacy_curtain()
        }

        fn supports_auto_lock(&self) -> bool {
            true
        }

        fn curtain_unsupported_reason(&self) -> &'static str {
            "被控端需 Windows 10 2004 (Build 19041) 及以上且开启 DWM 才能使用无黑屏隐私屏保"
        }

        fn auto_lock_unsupported_reason(&self) -> &'static str {
            "当前仅 Windows 与 macOS 被控端支持断开自动锁屏"
        }

        fn start_curtain(
            &self,
            local_abort: Arc<AtomicBool>,
        ) -> Result<(Box<dyn PrivacyCurtainHandle>, String)> {
            let (rt, mon_count) = CurtainRuntime::start(local_abort)?;
            let notice = if mon_count > 0 {
                format!(
                    "已在 {mon_count} 块物理屏幕开启隐私遮挡（现场按 Ctrl+Alt+End 可立即结束并锁屏）"
                )
            } else {
                "当前仅使用虚拟显示器（无活动物理屏），本地键鼠防误触保护已生效（现场按 Ctrl+Alt+End 可立即结束并锁屏）"
                    .to_string()
            };
            Ok((Box::new(rt), notice))
        }

        fn lock_and_confirm(&self) -> Result<bool> {
            // 1200ms 确认窗口（350ms 后兜底 WTSDisconnectSession），对齐 Phase 2 会话关闭超时预算
            lock_workstation_and_confirm(Duration::from_millis(1200))
        }
    }

    #[repr(C)]
    struct RtlOsVersionInfoW {
        dw_os_version_info_size: u32,
        dw_major_version: u32,
        dw_minor_version: u32,
        dw_build_number: u32,
        dw_platform_id: u32,
        sz_csd_version: [u16; 128],
    }

    #[link(name = "ntdll")]
    extern "system" {
        fn RtlGetVersion(lp_version_information: *mut RtlOsVersionInfoW) -> i32;
    }

    #[link(name = "dwmapi")]
    extern "system" {
        fn DwmIsCompositionEnabled(pf_enabled: *mut i32) -> i32;
    }

    #[link(name = "user32")]
    extern "system" {
        fn LockWorkStation() -> i32;
    }

    fn windows_build_number() -> (u32, u32) {
        unsafe {
            let mut info = RtlOsVersionInfoW {
                dw_os_version_info_size: std::mem::size_of::<RtlOsVersionInfoW>() as u32,
                dw_major_version: 0,
                dw_minor_version: 0,
                dw_build_number: 0,
                dw_platform_id: 0,
                sz_csd_version: [0; 128],
            };
            if RtlGetVersion(&mut info) == 0 {
                (info.dw_major_version, info.dw_build_number)
            } else {
                (0, 0)
            }
        }
    }

    fn supports_privacy_curtain() -> bool {
        let (major, build) = windows_build_number();
        if !(major > 10 || (major == 10 && build >= 19041)) {
            return false;
        }
        unsafe {
            let mut enabled: i32 = 0;
            DwmIsCompositionEnabled(&mut enabled) == 0 && enabled != 0
        }
    }

    fn desktop_name(hdesk: HDESK) -> Option<String> {
        if hdesk.is_invalid() {
            return None;
        }
        let mut buf = [0u16; 128];
        let mut needed = 0u32;
        let ok = unsafe {
            GetUserObjectInformationW(
                HANDLE(hdesk.0),
                UOI_NAME,
                Some(buf.as_mut_ptr().cast::<c_void>()),
                (buf.len() * std::mem::size_of::<u16>()) as u32,
                Some(&mut needed),
            )
        };
        if ok.is_err() {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..len]))
    }

    /// 精确判断当前活动输入桌面是否为安全桌面 (`Winlogon`)：
    /// 仅当打开成功且名称为 `Winlogon`、或普通用户进程收到 `ERROR_ACCESS_DENIED (5)` 时返回 `true`，
    /// 不再将瞬态桌面切换/句柄错误误判为已锁屏。
    fn is_input_desktop_winlogon() -> bool {
        unsafe {
            match OpenInputDesktop(
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_ACCESS_FLAGS(DESKTOP_INTERACTIVE_ACCESS),
            ) {
                Ok(hdesk) => {
                    let name = desktop_name(hdesk).unwrap_or_default();
                    let _ = CloseDesktop(hdesk);
                    name.eq_ignore_ascii_case("Winlogon")
                }
                Err(e) => {
                    let code = e.code().0;
                    code == HRESULT_ACCESS_DENIED || (code as u32) == ERROR_ACCESS_DENIED.0
                }
            }
        }
    }

    fn attach_current_thread_to_default_desktop() {
        unsafe {
            if let Ok(hdesk) = OpenDesktopW(
                w!("Default"),
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_INTERACTIVE_ACCESS,
            ) {
                let _ = SetThreadDesktop(hdesk);
                let _ = CloseDesktop(hdesk);
            }
        }
    }

    struct HookSharedState {
        block_local_input: AtomicBool,
        preparing_lock: AtomicBool,
        local_abort: Arc<AtomicBool>,
    }

    static GUARD: PrivacyLocalInputGuard = PrivacyLocalInputGuard::new();
    static HOOK_STATE: OnceLock<RwLock<Option<Arc<HookSharedState>>>> = OnceLock::new();
    static ALLOW_DESTROY_CURTAIN: AtomicBool = AtomicBool::new(false);

    fn hook_state_slot() -> &'static RwLock<Option<Arc<HookSharedState>>> {
        HOOK_STATE.get_or_init(|| RwLock::new(None))
    }

    fn clear_hook_state_if_same(expected: &Arc<HookSharedState>) {
        if let Ok(mut slot) = hook_state_slot().write() {
            if slot.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, expected)) {
                *slot = None;
            }
        }
    }

    unsafe extern "system" fn privacy_ll_kbd_proc(
        n_code: i32,
        w_param: WPARAM,
        l_param: LPARAM,
    ) -> LRESULT {
        if n_code < 0 {
            return CallNextHookEx(None, n_code, w_param, l_param);
        }
        let kb = *(l_param.0 as *const KBDLLHOOKSTRUCT);
        let injected = (kb.flags.0 & LLKHF_INJECTED.0) != 0
            || kb.dwExtraInfo == LUCIDESK_INJECTED_EXTRA_INFO;

        let pressed = match w_param.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => true,
            WM_KEYUP | WM_SYSKEYUP => false,
            _ => return CallNextHookEx(None, n_code, w_param, l_param),
        };

        let st = hook_state_slot()
            .try_read()
            .ok()
            .and_then(|g| g.as_ref().cloned());
        let active = st
            .as_ref()
            .map(|s| s.block_local_input.load(Ordering::Relaxed))
            .unwrap_or(false);

        match GUARD.decide_key(kb.vkCode, pressed, injected, active) {
            LocalInputDecision::PassThrough => CallNextHookEx(None, n_code, w_param, l_param),
            LocalInputDecision::Swallow => LRESULT(1),
            LocalInputDecision::TriggerEmergencyExit => {
                if let Some(s) = st {
                    s.local_abort.store(true, Ordering::SeqCst);
                }
                LRESULT(1)
            }
        }
    }

    unsafe extern "system" fn privacy_ll_mouse_proc(
        n_code: i32,
        w_param: WPARAM,
        l_param: LPARAM,
    ) -> LRESULT {
        if n_code < 0 {
            return CallNextHookEx(None, n_code, w_param, l_param);
        }
        let ms = *(l_param.0 as *const MSLLHOOKSTRUCT);
        let injected = (ms.flags & LLMHF_INJECTED) != 0
            || ms.dwExtraInfo == LUCIDESK_INJECTED_EXTRA_INFO;
        let active = hook_state_slot()
            .try_read()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.block_local_input.load(Ordering::Relaxed)))
            .unwrap_or(false);

        match GUARD.decide_mouse(injected, active) {
            LocalInputDecision::PassThrough => CallNextHookEx(None, n_code, w_param, l_param),
            _ => LRESULT(1),
        }
    }

    struct MonitorEnumAcc {
        physical_rects: Vec<RECT>,
        total_monitors: usize,
    }

    unsafe extern "system" fn enum_monitors_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _clip: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let acc = &mut *(data.0 as *mut MonitorEnumAcc);
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, (&mut mi as *mut MONITORINFOEXW).cast::<MONITORINFO>()).as_bool() {
            let r = mi.monitorInfo.rcMonitor;
            if r.right > r.left && r.bottom > r.top {
                acc.total_monitors += 1;
                if my_remote_media::win_vdd::is_virtual_display_device_name(&mi.szDevice)
                    || my_remote_media::win_vdd::is_simulated_display_device_name(&mi.szDevice)
                {
                    return BOOL(1);
                }
                acc.physical_rects.push(r);
            }
        }
        BOOL(1)
    }

    fn enumerate_monitor_rects() -> Vec<RECT> {
        let mut acc = MonitorEnumAcc {
            physical_rects: Vec::with_capacity(4),
            total_monitors: 0,
        };
        unsafe {
            let _ = EnumDisplayMonitors(
                None,
                None,
                Some(enum_monitors_proc),
                LPARAM((&mut acc as *mut MonitorEnumAcc) as isize),
            );
            if acc.total_monitors == 0 && acc.physical_rects.is_empty() {
                let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
                let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
                let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(800);
                let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(600);
                acc.physical_rects.push(RECT {
                    left: x,
                    top: y,
                    right: x + w,
                    bottom: y + h,
                });
            }
        }
        acc.physical_rects
    }

    unsafe fn paint_curtain_card(hdc: HDC, rc: RECT) {
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);

        let bg_brush = CreateSolidBrush(COLORREF(0x0012_0B07));
        let _ = FillRect(hdc, &rc, bg_brush);
        let _ = DeleteObject(HGDIOBJ(bg_brush.0));

        let card_w = 520.min((w - 48).max(280));
        let card_h = 196.min((h - 48).max(140));
        let cx = rc.left + w / 2;
        let cy = rc.top + h / 2;
        let card_l = cx - card_w / 2;
        let card_t = cy - card_h / 2;
        let card_r = card_l + card_w;
        let card_b = card_t + card_h;

        let card_brush = CreateSolidBrush(COLORREF(0x0024_150E));
        let card_pen = CreatePen(PS_SOLID, 1, COLORREF(0x003B_291E));
        let old_brush = SelectObject(hdc, HGDIOBJ(card_brush.0));
        let old_pen = SelectObject(hdc, HGDIOBJ(card_pen.0));
        let _ = RoundRect(hdc, card_l, card_t, card_r, card_b, 20, 20);
        let _ = SelectObject(hdc, old_brush);
        let _ = SelectObject(hdc, old_pen);
        let _ = DeleteObject(HGDIOBJ(card_brush.0));
        let _ = DeleteObject(HGDIOBJ(card_pen.0));

        let accent_brush = CreateSolidBrush(COLORREF(0x00F8_BD38));
        let accent_rc = RECT {
            left: cx - 36,
            top: card_t + 22,
            right: cx + 36,
            bottom: card_t + 26,
        };
        let _ = FillRect(hdc, &accent_rc, accent_brush);
        let _ = DeleteObject(HGDIOBJ(accent_brush.0));

        let _ = SetBkMode(hdc, TRANSPARENT);

        let title_font = CreateFontW(
            -22,
            0,
            0,
            0,
            FW_BOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Microsoft YaHei UI"),
        );
        let sub_font = CreateFontW(
            -14,
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Microsoft YaHei UI"),
        );
        let kbd_font = CreateFontW(
            -13,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Microsoft YaHei UI"),
        );

        let old_font = SelectObject(hdc, HGDIOBJ(title_font.0));
        let _ = SetTextColor(hdc, COLORREF(0x00F8_F1EC));
        let mut title_txt: Vec<u16> = "Lucidesk 远控隐私保护开启中".encode_utf16().collect();
        let mut title_rc = RECT {
            left: card_l + 20,
            top: card_t + 40,
            right: card_r - 20,
            bottom: card_t + 78,
        };
        let _ = DrawTextW(
            hdc,
            &mut title_txt,
            &mut title_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );

        let _ = SelectObject(hdc, HGDIOBJ(sub_font.0));
        let _ = SetTextColor(hdc, COLORREF(0x00B8_A394));
        let mut sub_txt: Vec<u16> = "本机物理画面已隐藏，本地键鼠防误触保护生效中"
            .encode_utf16()
            .collect();
        let mut sub_rc = RECT {
            left: card_l + 20,
            top: card_t + 84,
            right: card_r - 20,
            bottom: card_t + 116,
        };
        let _ = DrawTextW(
            hdc,
            &mut sub_txt,
            &mut sub_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );

        let pill_l = cx - 190;
        let pill_r = cx + 190;
        let pill_t = card_t + 130;
        let pill_b = card_t + 166;
        let pill_brush = CreateSolidBrush(COLORREF(0x0033_2016));
        let pill_pen = CreatePen(PS_SOLID, 1, COLORREF(0x0052_3826));
        let ob2 = SelectObject(hdc, HGDIOBJ(pill_brush.0));
        let op2 = SelectObject(hdc, HGDIOBJ(pill_pen.0));
        let _ = RoundRect(hdc, pill_l, pill_t, pill_r, pill_b, 12, 12);
        let _ = SelectObject(hdc, ob2);
        let _ = SelectObject(hdc, op2);
        let _ = DeleteObject(HGDIOBJ(pill_brush.0));
        let _ = DeleteObject(HGDIOBJ(pill_pen.0));

        let _ = SelectObject(hdc, HGDIOBJ(kbd_font.0));
        let _ = SetTextColor(hdc, COLORREF(0x00F8_BD38));
        let mut kbd_txt: Vec<u16> = "现场按  Ctrl + Alt + End  立即结束远控并锁屏"
            .encode_utf16()
            .collect();
        let mut kbd_rc = RECT {
            left: pill_l + 10,
            top: pill_t,
            right: pill_r - 10,
            bottom: pill_b,
        };
        let _ = DrawTextW(
            hdc,
            &mut kbd_txt,
            &mut kbd_rc,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );

        let _ = SelectObject(hdc, old_font);
        let _ = DeleteObject(HGDIOBJ(title_font.0));
        let _ = DeleteObject(HGDIOBJ(sub_font.0));
        let _ = DeleteObject(HGDIOBJ(kbd_font.0));
    }

    unsafe extern "system" fn curtain_wnd_proc(
        hwnd: HWND,
        msg: u32,
        w_param: WPARAM,
        l_param: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            WM_WINDOWPOSCHANGING => {
                if !ALLOW_DESTROY_CURTAIN.load(Ordering::Relaxed) && l_param.0 != 0 {
                    let wp = &mut *(l_param.0 as *mut WINDOWPOS);
                    wp.flags &= !SWP_HIDEWINDOW;
                    wp.hwndInsertAfter = HWND_TOPMOST;
                }
                DefWindowProcW(hwnd, msg, w_param, l_param)
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                paint_curtain_card(hdc, rc);
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, w_param, l_param),
        }
    }

    unsafe extern "system" fn listener_wnd_proc(
        hwnd: HWND,
        msg: u32,
        w_param: WPARAM,
        l_param: LPARAM,
    ) -> LRESULT {
        if msg == WM_DISPLAYCHANGE || msg == WM_DPICHANGED {
            let _ =
                PostThreadMessageW(GetCurrentThreadId(), WM_REFRESH_CURTAIN, WPARAM(0), LPARAM(0));
        }
        DefWindowProcW(hwnd, msg, w_param, l_param)
    }

    fn ensure_curtain_class_registered(hinst: HINSTANCE) {
        static REGISTER_ONCE: Once = Once::new();
        REGISTER_ONCE.call_once(|| unsafe {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(curtain_wnd_proc),
                hInstance: hinst,
                lpszClassName: CURTAIN_CLASS_NAME,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            let lwc = WNDCLASSW {
                lpfnWndProc: Some(listener_wnd_proc),
                hInstance: hinst,
                lpszClassName: LISTENER_CLASS_NAME,
                ..Default::default()
            };
            let _ = RegisterClassW(&lwc);
        });
    }

    unsafe fn build_display_listener_window(hinst: HINSTANCE) -> Option<HWND> {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            LISTENER_CLASS_NAME,
            w!("Lucidesk Privacy Display Listener"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst),
            None,
        )
        .ok()
    }

    unsafe fn build_curtain_windows(hinst: HINSTANCE, rects: &[RECT]) -> Result<Vec<HWND>> {
        let mut hwnds = Vec::with_capacity(rects.len());
        for r in rects {
            let w = (r.right - r.left).max(1);
            let h = (r.bottom - r.top).max(1);
            let hwnd_res = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE,
                CURTAIN_CLASS_NAME,
                w!("Lucidesk Privacy Curtain"),
                WS_POPUP,
                r.left,
                r.top,
                w,
                h,
                None,
                None,
                Some(hinst),
                None,
            );
            let Ok(hwnd) = hwnd_res else {
                ALLOW_DESTROY_CURTAIN.store(true, Ordering::Relaxed);
                for old in hwnds {
                    let _ = DestroyWindow(old);
                }
                bail!("创建隐私屏保遮挡窗口失败");
            };

            if let Err(e) = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) {
                ALLOW_DESTROY_CURTAIN.store(true, Ordering::Relaxed);
                let _ = DestroyWindow(hwnd);
                for old in hwnds {
                    let _ = DestroyWindow(old);
                }
                return Err(anyhow!("配置隐私遮罩不透明度失败: {e}"));
            }

            if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
                ALLOW_DESTROY_CURTAIN.store(true, Ordering::Relaxed);
                let _ = DestroyWindow(hwnd);
                for old in hwnds {
                    let _ = DestroyWindow(old);
                }
                return Err(anyhow!(
                    "当前显卡驱动不支持 WDA_EXCLUDEFROMCAPTURE 无黑屏防录制属性: {e}"
                ));
            }

            hwnds.push(hwnd);
        }

        ALLOW_DESTROY_CURTAIN.store(false, Ordering::Relaxed);
        for &hwnd in &hwnds {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = UpdateWindow(hwnd);
        }
        Ok(hwnds)
    }

    fn rects_equal(a: &[RECT], b: &[RECT]) -> bool {
        a.len() == b.len()
            && a.iter().zip(b.iter()).all(|(x, y)| {
                x.left == y.left && x.top == y.top && x.right == y.right && x.bottom == y.bottom
            })
    }

    struct CurtainRuntime {
        thread_id: u32,
        shared: Arc<HookSharedState>,
        covering_default_desktop: Arc<AtomicBool>,
        join: Option<JoinHandle<()>>,
    }

    impl CurtainRuntime {
        fn start(local_abort: Arc<AtomicBool>) -> Result<(Self, usize)> {
            let covering = Arc::new(AtomicBool::new(true));
            let covering_thread = covering.clone();
            let start_cancelled = Arc::new(AtomicBool::new(false));
            let start_cancelled_bg = start_cancelled.clone();
            let published_tid = Arc::new(AtomicU32::new(0));
            let published_tid_bg = published_tid.clone();

            let shared = Arc::new(HookSharedState {
                block_local_input: AtomicBool::new(true),
                preparing_lock: AtomicBool::new(false),
                local_abort,
            });
            let shared_bg = shared.clone();
            GUARD.reset();
            if let Ok(mut slot) = hook_state_slot().write() {
                *slot = Some(shared.clone());
            }

            let (tx, rx) = mpsc::sync_channel::<Result<(u32, usize), anyhow::Error>>(1);
            let join = std::thread::Builder::new()
                .name("lucidesk-privacy-curtain".to_string())
                .spawn(move || unsafe {
                    attach_current_thread_to_default_desktop();
                    let tid = GetCurrentThreadId();
                    let mut init_msg = MSG::default();
                    let _ = PeekMessageW(&mut init_msg, None, WM_USER, WM_USER, PM_NOREMOVE);
                    published_tid_bg.store(tid, Ordering::Release);

                    if start_cancelled_bg.load(Ordering::Acquire) {
                        clear_hook_state_if_same(&shared_bg);
                        return;
                    }

                    let hmod = GetModuleHandleW(None).ok();
                    let hinst = hmod.map(|m| HINSTANCE(m.0)).unwrap_or_default();
                    ensure_curtain_class_registered(hinst);
                    let listener_hwnd = build_display_listener_window(hinst);

                    let mut cur_rects = enumerate_monitor_rects();
                    let mut hwnds = match build_curtain_windows(hinst, &cur_rects) {
                        Ok(list) => list,
                        Err(e) => {
                            if let Some(lh) = listener_hwnd {
                                let _ = DestroyWindow(lh);
                            }
                            clear_hook_state_if_same(&shared_bg);
                            let _ = tx.send(Err(e));
                            return;
                        }
                    };

                    let kbd_hook =
                        SetWindowsHookExW(WH_KEYBOARD_LL, Some(privacy_ll_kbd_proc), Some(hinst), 0)
                            .ok();
                    let mouse_hook =
                        SetWindowsHookExW(WH_MOUSE_LL, Some(privacy_ll_mouse_proc), Some(hinst), 0)
                            .ok();

                    let on_winlogon = is_input_desktop_winlogon();
                    covering_thread.store(!on_winlogon, Ordering::Relaxed);
                    shared_bg.block_local_input.store(
                        should_block_local_input_on_refresh(
                            on_winlogon,
                            shared_bg.preparing_lock.load(Ordering::Acquire),
                        ),
                        Ordering::Relaxed,
                    );

                    let timer_id = SetTimer(None, TIMER_ID_WATCHDOG, 500, None);
                    let _ = tx.send(Ok((tid, hwnds.len())));

                    if !start_cancelled_bg.load(Ordering::Acquire) {
                        let mut msg = MSG::default();
                        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                            if start_cancelled_bg.load(Ordering::Acquire) {
                                break;
                            }
                            if msg.message == WM_PREPARE_LOCK {
                                shared_bg.preparing_lock.store(true, Ordering::Release);
                                shared_bg.block_local_input.store(false, Ordering::Release);
                                GUARD.reset();
                                continue;
                            }
                            if msg.message == WM_TIMER
                                || msg.message == WM_DISPLAYCHANGE
                                || msg.message == WM_DPICHANGED
                                || msg.message == WM_REFRESH_CURTAIN
                            {
                                let secure = is_input_desktop_winlogon();
                                covering_thread.store(!secure, Ordering::Relaxed);
                                let preparing = shared_bg.preparing_lock.load(Ordering::Acquire);
                                shared_bg.block_local_input.store(
                                    should_block_local_input_on_refresh(secure, preparing),
                                    Ordering::Relaxed,
                                );

                                if !secure {
                                    let latest_rects = enumerate_monitor_rects();
                                    if !rects_equal(&cur_rects, &latest_rects) {
                                        if let Ok(new_hwnds) =
                                            build_curtain_windows(hinst, &latest_rects)
                                        {
                                            ALLOW_DESTROY_CURTAIN.store(true, Ordering::Relaxed);
                                            for old in hwnds {
                                                let _ = DestroyWindow(old);
                                            }
                                            ALLOW_DESTROY_CURTAIN.store(false, Ordering::Relaxed);
                                            hwnds = new_hwnds;
                                            cur_rects = latest_rects;
                                        }
                                    } else if !hwnds.is_empty() {
                                        for &h in &hwnds {
                                            let _ = SetWindowPos(
                                                h,
                                                Some(HWND_TOPMOST),
                                                0,
                                                0,
                                                0,
                                                0,
                                                SWP_NOMOVE
                                                    | SWP_NOSIZE
                                                    | SWP_NOACTIVATE
                                                    | SWP_SHOWWINDOW,
                                            );
                                        }
                                    }
                                }
                            }
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                    }

                    if timer_id != 0 {
                        let _ = KillTimer(None, timer_id);
                    }
                    shared_bg.block_local_input.store(false, Ordering::Release);
                    GUARD.reset();
                    clear_hook_state_if_same(&shared_bg);
                    if let Some(hk) = kbd_hook {
                        let _ = UnhookWindowsHookEx(hk);
                    }
                    if let Some(hm) = mouse_hook {
                        let _ = UnhookWindowsHookEx(hm);
                    }
                    ALLOW_DESTROY_CURTAIN.store(true, Ordering::Relaxed);
                    for h in hwnds {
                        let _ = DestroyWindow(h);
                    }
                    if let Some(lh) = listener_hwnd {
                        let _ = DestroyWindow(lh);
                    }
                })
                .map_err(|e| {
                    clear_hook_state_if_same(&shared);
                    anyhow!("启动隐私屏保线程失败: {e}")
                })?;

            match rx.recv_timeout(Duration::from_secs(3)) {
                Ok(Ok((thread_id, mon_count))) => Ok((
                    Self {
                        thread_id,
                        shared,
                        covering_default_desktop: covering,
                        join: Some(join),
                    },
                    mon_count,
                )),
                Ok(Err(e)) => {
                    let _ = join.join();
                    Err(e)
                }
                Err(e) => {
                    // 超时取消：立刻通知线程退出、投递 WM_QUIT 并回收资源，杜绝钩子与黑幕泄漏！
                    start_cancelled.store(true, Ordering::SeqCst);
                    shared.block_local_input.store(false, Ordering::SeqCst);
                    clear_hook_state_if_same(&shared);
                    for _ in 0..10 {
                        let tid = published_tid.load(Ordering::Acquire);
                        if tid != 0 {
                            unsafe {
                                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
                            }
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    let _ = std::thread::Builder::new()
                        .name("lucidesk-privacy-reaper".to_string())
                        .spawn(move || {
                            let _ = join.join();
                        });
                    Err(anyhow!("等待隐私屏保窗口就绪超时: {e}"))
                }
            }
        }

        fn teardown_inner(&mut self) {
            self.shared.block_local_input.store(false, Ordering::Release);
            if let Some(join) = self.join.take() {
                unsafe {
                    let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                }
                let _ = join.join();
            }
            clear_hook_state_if_same(&self.shared);
        }
    }

    impl PrivacyCurtainHandle for CurtainRuntime {
        fn coverage(&self) -> CurtainCoverage {
            if self.covering_default_desktop.load(Ordering::Relaxed) {
                CurtainCoverage::Covering
            } else {
                CurtainCoverage::Suspended {
                    notice: "当前处于 Windows 安全桌面 (锁屏/UAC)，返回普通桌面后自动恢复遮罩"
                        .to_string(),
                }
            }
        }

        fn prepare_for_system_lock(&self) {
            self.shared.preparing_lock.store(true, Ordering::SeqCst);
            self.shared.block_local_input.store(false, Ordering::SeqCst);
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_PREPARE_LOCK, WPARAM(0), LPARAM(0));
            }
        }

        fn refresh_now(&self) {
            unsafe {
                let _ =
                    PostThreadMessageW(self.thread_id, WM_REFRESH_CURTAIN, WPARAM(0), LPARAM(0));
            }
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

    fn current_process_session_id() -> Option<u32> {
        unsafe {
            let mut sid = 0u32;
            if ProcessIdToSessionId(GetCurrentProcessId(), &mut sid).is_ok()
                && sid != 0xFFFF_FFFF
            {
                Some(sid)
            } else {
                None
            }
        }
    }

    fn is_session_locked(session_id: u32) -> bool {
        if is_input_desktop_winlogon() {
            return true;
        }
        unsafe {
            let mut buf = PWSTR_NULL;
            let mut bytes = 0u32;
            if WTSQuerySessionInformationW(
                Some(WTS_CURRENT_SERVER_HANDLE),
                session_id,
                WTSSessionInfoEx,
                &mut buf.0,
                &mut bytes,
            )
            .is_ok()
                && !buf.0.is_null()
                && (bytes as usize) >= std::mem::size_of::<WTSINFOEXW>()
            {
                let info = &*(buf.0 .0 as *const WTSINFOEXW);
                let flags = info.Data.WTSInfoExLevel1.SessionFlags;
                WTSFreeMemory(buf.0 .0.cast());
                if flags == WTS_SESSIONSTATE_LOCK_VAL {
                    return true;
                }
            } else if !buf.0.is_null() {
                WTSFreeMemory(buf.0 .0.cast());
            }
        }
        false
    }

    struct PwstrWrap(windows::core::PWSTR);
    const PWSTR_NULL: PwstrWrap = PwstrWrap(windows::core::PWSTR::null());

    fn lock_workstation_and_confirm(max_wait: Duration) -> Result<bool> {
        let Some(sid) = current_process_session_id() else {
            bail!("无法获取当前进程所属 Windows Session ID");
        };

        if is_session_locked(sid) {
            return Ok(true);
        }

        let invoked = std::thread::spawn(move || unsafe {
            attach_current_thread_to_default_desktop();
            let guard = WinSessionImpersonator::try_enter_same_session_user();
            let has_user_tok = guard.is_some();
            let mut ok = false;
            if has_user_tok {
                ok = LockWorkStation() != 0;
            }
            drop(guard);
            if !ok {
                ok = LockWorkStation() != 0;
            }
            (ok, has_user_tok)
        })
        .join()
        .unwrap_or((false, false));

        let start = Instant::now();
        let mut tried_wts_disconnect = false;

        while start.elapsed() < max_wait {
            if is_session_locked(sid) {
                return Ok(true);
            }
            if !tried_wts_disconnect
                && (!invoked.0 || start.elapsed() >= Duration::from_millis(350))
            {
                tried_wts_disconnect = true;
                unsafe {
                    let _ = WTSDisconnectSession(Some(WTS_CURRENT_SERVER_HANDLE), sid, false);
                }
            }
            std::thread::sleep(Duration::from_millis(35));
        }

        Ok(is_session_locked(sid))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guard_allows_all_injected_events_and_swallows_physical_noise() {
        let guard = PrivacyLocalInputGuard::new();
        assert_eq!(
            guard.decide_key(0x41, true, true, true),
            LocalInputDecision::PassThrough
        );
        assert_eq!(
            guard.decide_mouse(true, true),
            LocalInputDecision::PassThrough
        );
        assert_eq!(
            guard.decide_mouse(false, true),
            LocalInputDecision::Swallow
        );
        assert_eq!(
            guard.decide_key(0x41, true, false, true),
            LocalInputDecision::Swallow
        );
        assert_eq!(
            guard.decide_key(0x41, false, false, true),
            LocalInputDecision::Swallow
        );
    }

    #[test]
    fn guard_releases_pre_held_physical_keys_and_fires_ctrl_alt_end() {
        let guard = PrivacyLocalInputGuard::new();
        assert_eq!(
            guard.decide_key(VK_LCONTROL_CODE, false, false, true),
            LocalInputDecision::PassThrough
        );
        assert_eq!(
            guard.decide_key(VK_LCONTROL_CODE, true, false, true),
            LocalInputDecision::Swallow
        );
        assert_eq!(
            guard.decide_key(VK_LMENU_CODE, true, false, true),
            LocalInputDecision::Swallow
        );
        assert_eq!(
            guard.decide_key(VK_END_CODE, true, false, true),
            LocalInputDecision::TriggerEmergencyExit
        );
        assert_eq!(
            guard.decide_key(VK_END_CODE, true, false, true),
            LocalInputDecision::Swallow
        );
        assert_eq!(
            guard.decide_key(VK_DELETE_CODE, true, false, true),
            LocalInputDecision::PassThrough
        );
    }

    #[test]
    fn refresh_never_reenables_input_block_while_preparing_lock() {
        assert!(should_block_local_input_on_refresh(false, false));
        assert!(!should_block_local_input_on_refresh(true, false));
        assert!(!should_block_local_input_on_refresh(false, true));
        assert!(!should_block_local_input_on_refresh(true, true));
    }
}
