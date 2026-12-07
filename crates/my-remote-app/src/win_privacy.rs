//! Windows 被控端「隐私屏保 (Privacy Screen Curtain)」与「断开后自动锁屏 (Auto-Lock on Disconnect)」引擎。
//!
//! 核心保障：
//! 1. **零黑屏防录制遮罩 (`WDA_EXCLUDEFROMCAPTURE`)**：
//!    - 仅在检测到 Windows 10 2004 (Build 19041+) 且 DWM 合成启用时允许开启；
//!    - 为每一块物理显示器先以隐藏态创建 `WS_POPUP` + `WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE` 窗口，
//!      完成 `SetLayeredWindowAttributes(255)` 与 `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` 校验成功后再 `SW_SHOWNOACTIVATE`，
//!      彻底杜绝任何一帧遮罩混入 DXGI 或 GDI 桌面采集中；
//!    - 拦截 `WM_WINDOWPOSCHANGING` 阻止 `Win+D` 显示桌面最小化/隐藏遮罩，并通过 500ms 拓扑巡检自适应热插拔显示器与分辨率切换。
//! 2. **现场物理键鼠防误触 + 本地紧急退出热键 (`Ctrl + Alt + End`)**：
//!    - 遮罩线程同时挂载 `WH_KEYBOARD_LL` 与 `WH_MOUSE_LL`，精准放行携带 `LLKHF_INJECTED` / `LLMHF_INJECTED` 或 `LUCIDESK_INJECTED_EXTRA_INFO` 的远程输入；
//!    - 吞掉被控端现场物理鼠标移动/点击与普通物理按键，防止路人盲点盲打误操作底层窗口；
//!    - 现场使用者按下物理快捷键 `Ctrl + Alt + End` 时立即触发本地紧急中止，撤销远程控制并进入系统锁屏。
//! 3. **双模式 100% 可靠锁屏与零闪现收尾**：
//!    - 同时兼容普通桌面用户进程（直调 `LockWorkStation`）与 `NT AUTHORITY\SYSTEM` 系统服务助手进程
//!      （通过 `WTSQueryUserToken` + `ImpersonateLoggedOnUser` 模拟当前交互用户调用 `LockWorkStation`，超时未锁则以 `WTSDisconnectSession` 内核级兜底）；
//!    - 会话收尾时先保持物理屏隐私遮罩不撤除，轮询确认系统进入 `WTSSessionInfoEx(WTS_SESSIONSTATE_LOCK)` 或 `Winlogon` 安全桌面后再销毁遮罩窗，
//!      确保物理屏幕从隐私屏保无缝切入 Windows 锁屏，全程 0ms 桌面画面闪现。

use my_remote_proto::RemotePrivacyState;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;

#[cfg_attr(not(windows), allow(dead_code))]
const MOD_LCTRL: u8 = 1 << 0;
#[cfg_attr(not(windows), allow(dead_code))]
const MOD_RCTRL: u8 = 1 << 1;
#[cfg_attr(not(windows), allow(dead_code))]
const MOD_LALT: u8 = 1 << 2;
#[cfg_attr(not(windows), allow(dead_code))]
const MOD_RALT: u8 = 1 << 3;

#[cfg_attr(not(windows), allow(dead_code))]
const VK_END_CODE: u32 = 0x23;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_DELETE_CODE: u32 = 0x2E;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_LCONTROL_CODE: u32 = 0xA2;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_RCONTROL_CODE: u32 = 0xA3;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_LMENU_CODE: u32 = 0xA4;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_RMENU_CODE: u32 = 0xA5;

#[cfg_attr(not(windows), allow(dead_code))]
struct AtomicVkSet([AtomicU64; 4]);

#[cfg_attr(not(windows), allow(dead_code))]
impl AtomicVkSet {
    const fn new() -> Self {
        Self([
            AtomicU64::new(0),
            AtomicU64::new(0),
            AtomicU64::new(0),
            AtomicU64::new(0),
        ])
    }

    fn insert(&self, vk: u32) -> bool {
        if vk >= 256 {
            return false;
        }
        let idx = (vk >> 6) as usize;
        let bit = 1u64 << (vk & 63);
        (self.0[idx].fetch_or(bit, Ordering::Relaxed) & bit) != 0
    }

    fn remove(&self, vk: u32) -> bool {
        if vk >= 256 {
            return false;
        }
        let idx = (vk >> 6) as usize;
        let bit = 1u64 << (vk & 63);
        (self.0[idx].fetch_and(!bit, Ordering::Relaxed) & bit) != 0
    }

    fn clear_all(&self) {
        for w in &self.0 {
            w.store(0, Ordering::Relaxed);
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalInputDecision {
    PassThrough,
    Swallow,
    TriggerEmergencyExit,
}

/// 纯逻辑无锁本地物理输入守卫状态机（支持全平台无头单测）
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct PrivacyLocalInputGuard {
    phys_mods: AtomicU8,
    swallowed_down: AtomicVkSet,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl PrivacyLocalInputGuard {
    pub(crate) const fn new() -> Self {
        Self {
            phys_mods: AtomicU8::new(0),
            swallowed_down: AtomicVkSet::new(),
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
            // 若该物理按键在遮罩激活前已经按住，必须放行其 KEYUP 给系统，杜绝物理修饰键卡死
            return if self.swallowed_down.remove(vk) {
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
            let already = self.swallowed_down.insert(vk);
            return if !already {
                LocalInputDecision::TriggerEmergencyExit
            } else {
                LocalInputDecision::Swallow
            };
        }

        let _ = self.swallowed_down.insert(vk);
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

/// 单个已鉴权远控会话的隐私屏保与自动锁屏生命周期管理器
pub struct SessionPrivacyController {
    supports_privacy_curtain: bool,
    supports_auto_lock: bool,
    privacy_curtain_enabled: bool,
    auto_lock_on_disconnect: bool,
    force_lock_now: bool,
    last_notice: Option<String>,
    local_abort_flag: Arc<AtomicBool>,
    finished: bool,
    #[cfg(windows)]
    curtain_runtime: Option<imp::CurtainRuntime>,
    #[cfg(target_os = "macos")]
    curtain_runtime: Option<crate::macos_privacy::imp::CurtainRuntime>,
}

impl SessionPrivacyController {
    pub fn new(
        initial_privacy_curtain: bool,
        initial_auto_lock: bool,
        local_abort_flag: Arc<AtomicBool>,
    ) -> Self {
        let supports_privacy_curtain = platform_supports_privacy_curtain();
        let supports_auto_lock = platform_supports_auto_lock();

        let mut ctrl = Self {
            supports_privacy_curtain,
            supports_auto_lock,
            privacy_curtain_enabled: false,
            auto_lock_on_disconnect: initial_auto_lock && supports_auto_lock,
            force_lock_now: false,
            last_notice: None,
            local_abort_flag,
            finished: false,
            #[cfg(windows)]
            curtain_runtime: None,
            #[cfg(target_os = "macos")]
            curtain_runtime: None,
        };

        if initial_privacy_curtain {
            ctrl.set_curtain_internal(true);
        }
        ctrl
    }

    fn set_curtain_internal(&mut self, want: bool) {
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            self.privacy_curtain_enabled = false;
            if want {
                self.last_notice =
                    Some("当前仅 Windows 10 2004+ 与 macOS 12.3+ 被控端支持隐私屏保".to_string());
            } else {
                self.last_notice = None;
            }
        }

        #[cfg(target_os = "macos")]
        {
            if !want {
                if let Some(rt) = self.curtain_runtime.take() {
                    rt.shutdown();
                }
                self.privacy_curtain_enabled = false;
                self.last_notice = Some("已关闭隐私屏保，被控端物理屏幕已恢复显示".to_string());
                return;
            }

            if self.curtain_runtime.is_some() {
                self.privacy_curtain_enabled = true;
                return;
            }

            // 实时重探测一次（以防用户在会话刚连接时现场勾选了屏幕录制权限）
            self.supports_privacy_curtain = platform_supports_privacy_curtain();
            if !self.supports_privacy_curtain {
                self.privacy_curtain_enabled = false;
                self.last_notice = Some(
                    "被控端需 macOS 12.3+ 桌面界面运行且已授予「屏幕录制」权限才能开启无黑屏隐私屏保"
                        .to_string(),
                );
                return;
            }

            match crate::macos_privacy::imp::CurtainRuntime::start(self.local_abort_flag.clone()) {
                Ok((rt, mon_count)) => {
                    self.privacy_curtain_enabled = true;
                    self.last_notice = Some(format!(
                        "已在 {mon_count} 块物理屏幕开启隐私遮挡（现场按 Ctrl+Option+Esc 可立即结束并锁屏）"
                    ));
                    self.curtain_runtime = Some(rt);
                }
                Err(e) => {
                    self.privacy_curtain_enabled = false;
                    self.last_notice = Some(format!("开启隐私屏保失败: {e:#}"));
                }
            }
        }

        #[cfg(windows)]
        {
            if !want {
                if let Some(rt) = self.curtain_runtime.take() {
                    rt.shutdown();
                }
                self.privacy_curtain_enabled = false;
                self.last_notice = Some("已关闭隐私屏保，被控端物理屏幕已恢复显示".to_string());
                return;
            }

            if self.curtain_runtime.is_some() {
                self.privacy_curtain_enabled = true;
                return;
            }

            if !self.supports_privacy_curtain {
                self.privacy_curtain_enabled = false;
                self.last_notice = Some(
                    "被控端需 Windows 10 2004 (Build 19041) 及以上且开启 DWM 才能使用无黑屏隐私屏保"
                        .to_string(),
                );
                return;
            }

            match imp::CurtainRuntime::start(self.local_abort_flag.clone()) {
                Ok((rt, mon_count)) => {
                    self.privacy_curtain_enabled = true;
                    self.last_notice = Some(if mon_count > 0 {
                        format!(
                            "已在 {mon_count} 块物理屏幕开启隐私遮挡（现场按 Ctrl+Alt+End 可立即结束并锁屏）"
                        )
                    } else {
                        "当前仅使用虚拟显示器（无活动物理屏），本地键鼠防误触保护已生效（现场按 Ctrl+Alt+End 可立即结束并锁屏）"
                            .to_string()
                    });
                    self.curtain_runtime = Some(rt);
                }
                Err(e) => {
                    self.privacy_curtain_enabled = false;
                    self.last_notice = Some(format!("开启隐私屏保失败: {e:#}"));
                }
            }
        }
    }

    pub fn apply_config(
        &mut self,
        privacy_curtain: Option<bool>,
        auto_lock_on_disconnect: Option<bool>,
    ) -> RemotePrivacyState {
        if let Some(want_curtain) = privacy_curtain {
            self.set_curtain_internal(want_curtain);
        }
        if let Some(want_lock) = auto_lock_on_disconnect {
            if !self.supports_auto_lock && want_lock {
                self.auto_lock_on_disconnect = false;
                self.last_notice =
                    Some("当前仅 Windows 与 macOS 被控端支持断开自动锁屏".to_string());
            } else {
                self.auto_lock_on_disconnect = want_lock;
                if privacy_curtain.is_none() {
                    self.last_notice = Some(if want_lock {
                        "已开启断开后自动锁屏".to_string()
                    } else {
                        "已关闭断开后自动锁屏".to_string()
                    });
                }
            }
        }
        self.snapshot()
    }

    pub fn snapshot(&self) -> RemotePrivacyState {
        #[cfg(windows)]
        let (active, dynamic_notice) = if let Some(rt) = &self.curtain_runtime {
            if rt.is_covering_default_desktop() {
                (true, None)
            } else {
                (
                    false,
                    Some("当前处于 Windows 安全桌面 (锁屏/UAC)，返回普通桌面后自动恢复遮罩".to_string()),
                )
            }
        } else {
            (false, None)
        };

        #[cfg(target_os = "macos")]
        let (active, dynamic_notice) = if let Some(rt) = &self.curtain_runtime {
            if rt.is_covering_unlocked_desktop() {
                (true, None)
            } else {
                (
                    false,
                    Some("当前处于 macOS 锁屏界面，解锁返回桌面后自动维持遮罩".to_string()),
                )
            }
        } else {
            (false, None)
        };

        #[cfg(not(any(windows, target_os = "macos")))]
        let (active, dynamic_notice): (bool, Option<String>) = (false, None);

        RemotePrivacyState {
            supports_privacy_curtain: self.supports_privacy_curtain,
            supports_auto_lock: self.supports_auto_lock,
            privacy_curtain_enabled: self.privacy_curtain_enabled,
            privacy_curtain_active: active,
            auto_lock_on_disconnect: self.auto_lock_on_disconnect,
            last_notice: dynamic_notice.or_else(|| self.last_notice.clone()),
        }
    }

    /// 标记本次会话退出时必须立即锁屏（供主控端「锁屏并断开」或被控端现场紧急退出热键调用）
    pub fn arm_immediate_lock_on_exit(&mut self) {
        if self.supports_auto_lock {
            self.force_lock_now = true;
        }
    }

    /// 显示器拓扑发生主动切换（如启用/关闭独占虚拟屏、新增/移除虚拟副屏）后立即同步遮罩窗口，
    /// 确保虚拟屏瞬间免于 `WDA_EXCLUDEFROMCAPTURE` 遮罩开销，且物理屏恢复时立即无缝复盖。
    pub fn refresh_curtain_now(&self) {
        #[cfg(windows)]
        if let Some(rt) = &self.curtain_runtime {
            rt.refresh_now();
        }
    }

    /// 执行会话退出收尾：若需锁屏，先保持隐私遮罩不撤除，确认系统进入锁屏后再销毁遮罩窗，彻底杜绝桌面闪现。
    pub fn finish_session(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;

        let should_lock = self.supports_auto_lock
            && (self.auto_lock_on_disconnect
                || self.force_lock_now
                || self.local_abort_flag.load(Ordering::Relaxed));

        #[cfg(windows)]
        {
            if should_lock {
                // 先停止拦截键盘状态机但保留不透明物理遮罩窗口，直到系统切换至 Winlogon 锁屏桌面
                if let Some(rt) = &self.curtain_runtime {
                    rt.prepare_for_system_lock();
                }
                match imp::lock_workstation_and_confirm(std::time::Duration::from_millis(2200)) {
                    Ok(confirmed) => {
                        tracing::info!(
                            "远控会话结束自动锁屏执行完毕 (confirmed_lock_event={})",
                            confirmed
                        );
                    }
                    Err(e) => {
                        tracing::warn!("远控会话结束自动锁屏异常: {e:#}");
                    }
                }
            }
            if let Some(rt) = self.curtain_runtime.take() {
                rt.shutdown();
            }
        }

        #[cfg(target_os = "macos")]
        {
            if should_lock {
                if let Some(rt) = &self.curtain_runtime {
                    rt.prepare_for_system_lock();
                }
                match crate::macos_privacy::imp::lock_screen_and_confirm(
                    std::time::Duration::from_millis(1800),
                ) {
                    Ok(confirmed) => {
                        tracing::info!(
                            "macOS 远控会话结束自动锁屏执行完毕 (confirmed_lock_state={})",
                            confirmed
                        );
                    }
                    Err(e) => {
                        tracing::warn!("macOS 远控会话结束自动锁屏异常: {e:#}");
                    }
                }
            }
            if let Some(rt) = self.curtain_runtime.take() {
                rt.shutdown();
            }
        }

        #[cfg(not(any(windows, target_os = "macos")))]
        let _ = should_lock;
    }
}

impl Drop for SessionPrivacyController {
    fn drop(&mut self) {
        self.finish_session();
    }
}

fn platform_supports_privacy_curtain() -> bool {
    #[cfg(windows)]
    {
        imp::supports_privacy_curtain()
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos_privacy::imp::supports_privacy_curtain()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        false
    }
}

fn platform_supports_auto_lock() -> bool {
    #[cfg(windows)]
    {
        true
    }
    #[cfg(target_os = "macos")]
    {
        crate::macos_privacy::imp::supports_auto_lock()
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        false
    }
}

#[cfg(windows)]
mod imp {
    use super::{LocalInputDecision, PrivacyLocalInputGuard};
    use anyhow::{anyhow, bail, Result};
    use my_remote_input::win32::LUCIDESK_INJECTED_EXTRA_INFO;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, Once, OnceLock, RwLock};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};
    use windows::core::{w, BOOL, PCWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, COLORREF, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
    };
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
        EnumDisplayMonitors, FillRect, GetMonitorInfoW, RoundRect, SelectObject, SetBkMode,
        SetTextColor, UpdateWindow, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET,
        DT_CENTER, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, FW_BOLD, FW_NORMAL, FW_SEMIBOLD, HDC,
        HGDIOBJ, HMONITOR, MONITORINFO, MONITORINFOEXW, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID,
        TRANSPARENT,
    };
    use windows::Win32::Security::{ImpersonateLoggedOnUser, RevertToSelf};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::RemoteDesktop::{
        ProcessIdToSessionId, WTSDisconnectSession, WTSFreeMemory, WTSQuerySessionInformationW,
        WTSQueryUserToken, WTSSessionInfoEx, WTS_CURRENT_SERVER_HANDLE, WTSINFOEXW,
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

    pub(super) fn supports_privacy_curtain() -> bool {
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

    fn is_input_desktop_winlogon() -> bool {
        unsafe {
            let Ok(hdesk) = OpenInputDesktop(
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_ACCESS_FLAGS(DESKTOP_INTERACTIVE_ACCESS),
            ) else {
                // 普通用户进程在系统切入 Winlogon (锁屏/UAC) 时 OpenInputDesktop 因无权限失败，恰说明当前处于安全桌面
                return true;
            };
            let name = desktop_name(hdesk).unwrap_or_default();
            let _ = CloseDesktop(hdesk);
            name.eq_ignore_ascii_case("Winlogon")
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
        local_abort: Arc<AtomicBool>,
    }

    static GUARD: PrivacyLocalInputGuard = PrivacyLocalInputGuard::new();
    static HOOK_STATE: OnceLock<RwLock<Option<Arc<HookSharedState>>>> = OnceLock::new();
    static ALLOW_DESTROY_CURTAIN: AtomicBool = AtomicBool::new(false);

    fn hook_state_slot() -> &'static RwLock<Option<Arc<HookSharedState>>> {
        HOOK_STATE.get_or_init(|| RwLock::new(None))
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
                // 虚拟显示器（如 ParsecVDA / GameViewer / OrayIddDriver）无真实物理屏幕面板，
                // 跳过其 WDA_EXCLUDEFROMCAPTURE 顶层遮罩窗，彻底消除 DWM 双通道合成导致 9 FPS 卡顿与软光标双指针！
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
            // 仅在 EnumDisplayMonitors 完全未返回任何显示器时兜底虚拟桌面坐标；
            // 若检测到活动显示器且全部为虚拟显示器（如「仅用虚拟屏」模式），返回空列表，不创建任何遮罩窗。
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

        // 1. 深邃曜石黑全屏底色 (#070B12 -> BGR 0x00120B07)
        let bg_brush = CreateSolidBrush(COLORREF(0x0012_0B07));
        let _ = FillRect(hdc, &rc, bg_brush);
        let _ = DeleteObject(HGDIOBJ(bg_brush.0));

        // 2. 居中暗色圆角提示卡片 (#0E1524 底 + #1E293B 描边)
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

        // 顶部青蓝状态细条 (#38BDF8 -> BGR 0x00F8BD38)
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
        let _ = SetTextColor(hdc, COLORREF(0x00F8_F1EC)); // #ECF1F8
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
        let _ = SetTextColor(hdc, COLORREF(0x00B8_A394)); // #94A3B8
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

        // 底部快捷键胶囊提示框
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
                    // 阻止 Win+D 显示桌面或第三方管理器隐藏遮罩窗，并固定顶层置顶带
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
            let _ = PostThreadMessageW(GetCurrentThreadId(), WM_REFRESH_CURTAIN, WPARAM(0), LPARAM(0));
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
        // 不可见、非分层、非置顶的轻量顶层消息窗口，零 DWM 合成开销，用于在纯虚拟屏模式下毫秒级响应 WM_DISPLAYCHANGE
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
            // 先创建隐藏态窗口，待 WDA_EXCLUDEFROMCAPTURE 成功挂载后再显示，确保 0 帧泄漏进采集流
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

    pub(super) struct CurtainRuntime {
        thread_id: u32,
        covering_default_desktop: Arc<AtomicBool>,
        join: Option<JoinHandle<()>>,
    }

    impl CurtainRuntime {
        pub(super) fn start(local_abort: Arc<AtomicBool>) -> Result<(Self, usize)> {
            let covering = Arc::new(AtomicBool::new(true));
            let covering_thread = covering.clone();

            let shared = Arc::new(HookSharedState {
                block_local_input: AtomicBool::new(true),
                local_abort,
            });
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
                            if let Ok(mut slot) = hook_state_slot().write() {
                                *slot = None;
                            }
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
                    shared
                        .block_local_input
                        .store(!on_winlogon, Ordering::Relaxed);

                    let timer_id = SetTimer(None, TIMER_ID_WATCHDOG, 500, None);
                    let _ = tx.send(Ok((tid, hwnds.len())));

                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        if msg.message == WM_PREPARE_LOCK {
                            shared.block_local_input.store(false, Ordering::Relaxed);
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
                            shared.block_local_input.store(!secure, Ordering::Relaxed);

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

                    if timer_id != 0 {
                        let _ = KillTimer(None, timer_id);
                    }
                    shared.block_local_input.store(false, Ordering::Relaxed);
                    GUARD.reset();
                    if let Ok(mut slot) = hook_state_slot().write() {
                        *slot = None;
                    }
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
                .map_err(|e| anyhow!("启动隐私屏保线程失败: {e}"))?;

            match rx.recv_timeout(Duration::from_secs(3)) {
                Ok(Ok((thread_id, mon_count))) => Ok((
                    Self {
                        thread_id,
                        covering_default_desktop: covering,
                        join: Some(join),
                    },
                    mon_count,
                )),
                Ok(Err(e)) => {
                    let _ = join.join();
                    Err(e)
                }
                Err(e) => Err(anyhow!("等待隐私屏保窗口就绪超时: {e}")),
            }
        }

        pub(super) fn is_covering_default_desktop(&self) -> bool {
            self.covering_default_desktop.load(Ordering::Relaxed)
        }

        pub(super) fn prepare_for_system_lock(&self) {
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_PREPARE_LOCK, WPARAM(0), LPARAM(0));
            }
        }

        pub(super) fn refresh_now(&self) {
            unsafe {
                let _ =
                    PostThreadMessageW(self.thread_id, WM_REFRESH_CURTAIN, WPARAM(0), LPARAM(0));
            }
        }

        pub(super) fn shutdown(mut self) {
            if let Some(join) = self.join.take() {
                unsafe {
                    let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                }
                let _ = join.join();
            }
        }
    }

    impl Drop for CurtainRuntime {
        fn drop(&mut self) {
            if let Some(join) = self.join.take() {
                unsafe {
                    let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
                }
                let _ = join.join();
            }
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

    /// 在普通用户进程或 `SYSTEM` 服务助手进程中可靠锁定目标交互会话，并等待系统确认已切入锁屏界面
    pub(super) fn lock_workstation_and_confirm(max_wait: Duration) -> Result<bool> {
        let Some(sid) = current_process_session_id() else {
            bail!("无法获取当前进程所属 Windows Session ID");
        };

        if is_session_locked(sid) {
            return Ok(true);
        }

        // 在独立短生命周期系统线程内绑定 Default 桌面并（若为 SYSTEM 助手）模拟当前登录用户令牌调用 LockWorkStation，
        // 绝不污染 Tokio 工作线程池的安全上下文。
        let invoked = std::thread::spawn(move || unsafe {
            attach_current_thread_to_default_desktop();
            let mut user_token = HANDLE::default();
            let has_user_tok = WTSQueryUserToken(sid, &mut user_token).is_ok()
                && !user_token.is_invalid();
            let mut ok = false;
            if has_user_tok {
                if ImpersonateLoggedOnUser(user_token).is_ok() {
                    ok = LockWorkStation() != 0;
                    let _ = RevertToSelf();
                }
                let _ = CloseHandle(user_token);
            }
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
            // 若在 SYSTEM 服务助手下 LockWorkStation 未在 450ms 内完成切屏，使用内核级 WTSDisconnectSession 兜底强制回锁屏页
            if !tried_wts_disconnect
                && (!invoked.0 || start.elapsed() >= Duration::from_millis(450))
            {
                tried_wts_disconnect = true;
                unsafe {
                    let _ = WTSDisconnectSession(Some(WTS_CURRENT_SERVER_HANDLE), sid, false);
                }
            }
            std::thread::sleep(Duration::from_millis(40));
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
        // 远程注入按键与鼠标无条件直通
        assert_eq!(
            guard.decide_key(0x41, true, true, true),
            LocalInputDecision::PassThrough
        );
        assert_eq!(
            guard.decide_mouse(true, true),
            LocalInputDecision::PassThrough
        );

        // 本地物理鼠标与普通按键在遮罩激活期间被拦截防误触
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
        // 遮罩开启前已按下的物理键，在遮罩开启后松开时必须放行 KEYUP，杜绝卡键
        assert_eq!(
            guard.decide_key(VK_LCONTROL_CODE, false, false, true),
            LocalInputDecision::PassThrough
        );

        // 现场按下 Ctrl + Alt + End 触发一次紧急中止锁屏，长按连发不重复触发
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

        // Ctrl + Alt + Del 始终放行给操作系统内核
        assert_eq!(
            guard.decide_key(VK_DELETE_CODE, true, false, true),
            LocalInputDecision::PassThrough
        );
    }
}
