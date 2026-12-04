//! Windows 低级键盘钩子（`WH_KEYBOARD_LL`）：
//!
//! 解决远控窗口聚焦时本机全局热键（如 Snipaste `F1`/`F3`、PowerToys、系统 `Win+*`、`Alt+Tab`）
//! 在 `winit` 收到窗口消息前就把按键抢走的问题。
//!
//! 安全保障：
//! 1. 仅在远控连接中、非只读、非平移、开启热键透传、且 `GetForegroundWindow() == target_hwnd` 时拦截；
//! 2. 通过 256-bit `intercepted` 按下位图精确配对：切入窗口前已按住的键（如 `Win+1` / `Alt+Tab` / `Ctrl+点击`）
//!    其 `KEYUP` 必放行给本机，彻底杜绝本机修饰键卡死；
//! 3. 忽略所有 `LLKHF_INJECTED` 注入事件，杜绝本机回环死循环或干扰第三方合成输入；
//! 4. 永不吞掉 `Ctrl+Alt+Del` 与音量/媒体键；保留 `Ctrl+Alt+F11`（全屏）、`Ctrl+Alt+F10`（缩放）、
//!    `Ctrl+Alt+Pause`（兼容 `VK_PAUSE` 与 `VK_CANCEL`，开关热键透传）及可平移时的 `ScrollLock` 作为本地动作，
//!    并严格屏蔽长按自动连发（Auto-Repeat）；
//! 5. 独立消息泵线程先调用 `PeekMessageW` 确保消息队列已创建后再对外返回，回调内零阻塞锁、微秒级返回。

use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookLocalAction {
    ToggleFullscreen,
    CycleScaleMode,
    ToggleHotkeyCapture,
    TogglePanMode,
}

#[cfg_attr(not(windows), allow(dead_code))]
const MOD_LCTRL: u8 = 1 << 0;
#[cfg_attr(not(windows), allow(dead_code))]
const MOD_RCTRL: u8 = 1 << 1;
#[cfg_attr(not(windows), allow(dead_code))]
const MOD_LALT: u8 = 1 << 2;
#[cfg_attr(not(windows), allow(dead_code))]
const MOD_RALT: u8 = 1 << 3;

#[cfg_attr(not(windows), allow(dead_code))]
const VK_CANCEL_CODE: u32 = 0x03; // Ctrl+Pause (Break) 在 Windows WH_KEYBOARD_LL 中触发的 VK
#[cfg_attr(not(windows), allow(dead_code))]
const VK_CONTROL_CODE: u32 = 0x11;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_MENU_CODE: u32 = 0x12;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_PAUSE_CODE: u32 = 0x13;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_DELETE_CODE: u32 = 0x2E;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_F10_CODE: u32 = 0x79;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_F11_CODE: u32 = 0x7A;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_SCROLL_CODE: u32 = 0x91;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_LCONTROL_CODE: u32 = 0xA2;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_RCONTROL_CODE: u32 = 0xA3;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_LMENU_CODE: u32 = 0xA4;
#[cfg_attr(not(windows), allow(dead_code))]
const VK_RMENU_CODE: u32 = 0xA5;

/// 纯无锁 256-bit VK 状态位图（跨平台单元测试友好）
#[cfg_attr(not(windows), allow(dead_code))]
struct AtomicVkBitset([AtomicU64; 4]);

#[cfg_attr(not(windows), allow(dead_code))]
impl AtomicVkBitset {
    const fn new() -> Self {
        Self([
            AtomicU64::new(0),
            AtomicU64::new(0),
            AtomicU64::new(0),
            AtomicU64::new(0),
        ])
    }

    fn set_and_get_prev(&self, vk: u32) -> bool {
        if vk >= 256 {
            return false;
        }
        let idx = (vk >> 6) as usize;
        let bit = 1u64 << (vk & 63);
        (self.0[idx].fetch_or(bit, Ordering::Relaxed) & bit) != 0
    }

    fn clear_and_get_prev(&self, vk: u32) -> bool {
        if vk >= 256 {
            return false;
        }
        let idx = (vk >> 6) as usize;
        let bit = 1u64 << (vk & 63);
        (self.0[idx].fetch_and(!bit, Ordering::Relaxed) & bit) != 0
    }

    fn clear_all(&self) {
        for word in &self.0 {
            word.store(0, Ordering::Relaxed);
        }
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookDecision {
    PassThrough,
    SwallowOnly,
    ForwardToRemote { pressed: bool },
    LocalAction(HookLocalAction),
}

/// 纯逻辑低级键盘钩子状态机（无锁原子实现，便于全平台无头 CI 单元测试）
#[cfg_attr(not(windows), allow(dead_code))]
struct HookKeyTracker {
    mod_mask: AtomicU8,
    /// 记录确实被本钩子吞掉 `KEYDOWN` 的 VK，确保 `KEYUP` 严格成对拦截、绝不导致本机卡键
    intercepted_down: AtomicVkBitset,
    /// 记录由本地逃生热键消费的 VK，松开时仅吞掉不向远端发多余 `KeyUp`
    local_consumed: AtomicVkBitset,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl HookKeyTracker {
    const fn new() -> Self {
        Self {
            mod_mask: AtomicU8::new(0),
            intercepted_down: AtomicVkBitset::new(),
            local_consumed: AtomicVkBitset::new(),
        }
    }

    fn reset(&self) {
        self.mod_mask.store(0, Ordering::Relaxed);
        self.intercepted_down.clear_all();
        self.local_consumed.clear_all();
    }

    fn update_modifier(&self, vk: u32, pressed: bool) -> u8 {
        let bit = match vk {
            VK_LCONTROL_CODE | VK_CONTROL_CODE => MOD_LCTRL,
            VK_RCONTROL_CODE => MOD_RCTRL,
            VK_LMENU_CODE | VK_MENU_CODE => MOD_LALT,
            VK_RMENU_CODE => MOD_RALT,
            _ => return self.mod_mask.load(Ordering::Relaxed),
        };
        if pressed {
            self.mod_mask.fetch_or(bit, Ordering::Relaxed) | bit
        } else {
            self.mod_mask.fetch_and(!bit, Ordering::Relaxed) & !bit
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn decide_event(
        &self,
        vk: u32,
        pressed: bool,
        is_active: bool,
        can_pan: bool,
        os_ctrl_down: bool,
        os_alt_down: bool,
        has_mapping: bool,
    ) -> HookDecision {
        if !is_active {
            self.reset();
            return HookDecision::PassThrough;
        }

        let mask = self.update_modifier(vk, pressed);
        let ctrl_down = (mask & (MOD_LCTRL | MOD_RCTRL)) != 0 || os_ctrl_down;
        let alt_down = (mask & (MOD_LALT | MOD_RALT)) != 0 || os_alt_down;

        if !pressed {
            let was_local = self.local_consumed.clear_and_get_prev(vk);
            let was_intercepted = self.intercepted_down.clear_and_get_prev(vk);
            if was_local {
                return HookDecision::SwallowOnly;
            }
            if !was_intercepted {
                // 该键在钩子激活前按下（本机已收到 KEYDOWN），必须放行 KEYUP 给本机防止本机卡键
                return HookDecision::PassThrough;
            }
            return if has_mapping {
                HookDecision::ForwardToRemote { pressed: false }
            } else {
                HookDecision::SwallowOnly
            };
        }

        // 绝不拦截系统 Ctrl+Alt+Del
        if ctrl_down && alt_down && vk == VK_DELETE_CODE {
            return HookDecision::PassThrough;
        }

        // 本地逃生热键（Ctrl+Alt+F11 / F10 / Pause[含 VK_CANCEL]）及可平移时的 ScrollLock
        let local_action = if ctrl_down && alt_down {
            match vk {
                VK_F11_CODE => Some(HookLocalAction::ToggleFullscreen),
                VK_F10_CODE => Some(HookLocalAction::CycleScaleMode),
                VK_PAUSE_CODE | VK_CANCEL_CODE => Some(HookLocalAction::ToggleHotkeyCapture),
                _ => None,
            }
        } else if can_pan && vk == VK_SCROLL_CODE {
            Some(HookLocalAction::TogglePanMode)
        } else {
            None
        };

        if let Some(action) = local_action {
            let was_down = self.intercepted_down.set_and_get_prev(vk);
            let _ = self.local_consumed.set_and_get_prev(vk);
            return if !was_down {
                HookDecision::LocalAction(action)
            } else {
                // 过滤长按 Auto-Repeat，防止全屏/透传状态来回闪烁
                HookDecision::SwallowOnly
            };
        }

        if !has_mapping {
            // 音量/亮度/媒体键保留给本机系统处理
            return HookDecision::PassThrough;
        }

        let _ = self.intercepted_down.set_and_get_prev(vk);
        HookDecision::ForwardToRemote { pressed: true }
    }
}

#[cfg(windows)]
mod imp {
    use super::{HookDecision, HookKeyTracker, HookLocalAction};
    use crate::keyboard::win_vk_to_logical;
    use my_remote_proto::InputEvent;
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
    use std::sync::{mpsc, Arc, OnceLock, RwLock};
    use std::thread::JoinHandle;
    use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::{
        GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_MENU};
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW, PeekMessageW,
        PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
        KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED, MSG, PM_NOREMOVE, WH_KEYBOARD_LL,
        WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_USER,
    };

    struct HookDispatch {
        send_input: Arc<dyn Fn(InputEvent) + Send + Sync>,
        on_local_action: Arc<dyn Fn(HookLocalAction) + Send + Sync>,
    }

    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static CAN_PAN: AtomicBool = AtomicBool::new(false);
    static TARGET_HWND: AtomicIsize = AtomicIsize::new(0);
    static CALLBACK_COUNT: AtomicU64 = AtomicU64::new(0);
    static TRACKER: HookKeyTracker = HookKeyTracker::new();
    static DISPATCH: OnceLock<RwLock<Option<Arc<HookDispatch>>>> = OnceLock::new();

    fn dispatch_slot() -> &'static RwLock<Option<Arc<HookDispatch>>> {
        DISPATCH.get_or_init(|| RwLock::new(None))
    }

    unsafe extern "system" fn ll_keyboard_proc(
        n_code: i32,
        w_param: WPARAM,
        l_param: LPARAM,
    ) -> LRESULT {
        if n_code < 0 {
            return CallNextHookEx(None, n_code, w_param, l_param);
        }
        CALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);

        let kb = *(l_param.0 as *const KBDLLHOOKSTRUCT);

        // 忽略 SendInput 等注入事件，防止本机回环测试死循环
        if (kb.flags.0 & LLKHF_INJECTED.0) != 0 {
            return CallNextHookEx(None, n_code, w_param, l_param);
        }

        let pressed = match w_param.0 as u32 {
            WM_KEYDOWN | WM_SYSKEYDOWN => true,
            WM_KEYUP | WM_SYSKEYUP => false,
            _ => return CallNextHookEx(None, n_code, w_param, l_param),
        };

        let target = TARGET_HWND.load(Ordering::Acquire);
        let fg = GetForegroundWindow().0 as isize;
        let is_active = ACTIVE.load(Ordering::Acquire) && target != 0 && fg == target;
        let can_pan = CAN_PAN.load(Ordering::Acquire);

        let extended = (kb.flags.0 & LLKHF_EXTENDED.0) != 0;
        let mapped = win_vk_to_logical(kb.vkCode, kb.scanCode, extended);

        // 联合检测本机 GetAsyncKeyState，兼容切入窗口前已按住 Ctrl/Alt 的场景
        let os_ctrl_down = (GetAsyncKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0;
        let os_alt_down = (GetAsyncKeyState(i32::from(VK_MENU.0)) as u16 & 0x8000) != 0;

        let decision = TRACKER.decide_event(
            kb.vkCode,
            pressed,
            is_active,
            can_pan,
            os_ctrl_down,
            os_alt_down,
            mapped.is_some(),
        );

        match decision {
            HookDecision::PassThrough => CallNextHookEx(None, n_code, w_param, l_param),
            HookDecision::SwallowOnly => LRESULT(1),
            HookDecision::LocalAction(action) => {
                if let Some(dispatch) = dispatch_slot()
                    .try_read()
                    .ok()
                    .and_then(|guard| guard.as_ref().cloned())
                {
                    (dispatch.send_input)(InputEvent::ReleaseAll);
                    (dispatch.on_local_action)(action);
                }
                LRESULT(1)
            }
            HookDecision::ForwardToRemote { pressed } => {
                let Some(logical) = mapped else {
                    return CallNextHookEx(None, n_code, w_param, l_param);
                };
                let dispatch = dispatch_slot()
                    .try_read()
                    .ok()
                    .and_then(|guard| guard.as_ref().cloned());
                let Some(dispatch) = dispatch else {
                    return CallNextHookEx(None, n_code, w_param, l_param);
                };
                (dispatch.send_input)(InputEvent::Key {
                    key: logical,
                    pressed,
                });
                LRESULT(1)
            }
        }
    }

    pub struct WinKeyboardHook {
        thread_id: u32,
        join: Option<JoinHandle<()>>,
    }

    impl WinKeyboardHook {
        pub fn start(
            target_hwnd: isize,
            send_input: Arc<dyn Fn(InputEvent) + Send + Sync>,
            on_local_action: Arc<dyn Fn(HookLocalAction) + Send + Sync>,
        ) -> Option<Self> {
            TARGET_HWND.store(target_hwnd, Ordering::Release);
            ACTIVE.store(false, Ordering::Release);
            CAN_PAN.store(false, Ordering::Release);
            CALLBACK_COUNT.store(0, Ordering::Relaxed);
            TRACKER.reset();
            if let Ok(mut guard) = dispatch_slot().write() {
                *guard = Some(Arc::new(HookDispatch {
                    send_input,
                    on_local_action,
                }));
            }

            let (tx, rx) = mpsc::sync_channel::<Result<u32, String>>(1);
            let join = std::thread::Builder::new()
                .name("my-remote-kbd-hook".to_string())
                .spawn(move || unsafe {
                    // 提高低级钩子消息泵线程优先级，避免渲染/解码瞬时高负载导致超过 Windows LowLevelHooksTimeout 被静默卸载
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                    let tid = GetCurrentThreadId();
                    let mut msg = MSG::default();
                    // 强制先创建线程消息队列，防止极端快速 Drop 时 PostThreadMessageW(WM_QUIT) 失败导致 join 死锁
                    let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);

                    let hmod = GetModuleHandleW(None).ok().map(|m| HINSTANCE(m.0));
                    let hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hmod, 0)
                        .or_else(|_| SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0))
                    {
                        Ok(h) => h,
                        Err(e) => {
                            let _ = tx.send(Err(format!("{e}")));
                            return;
                        }
                    };
                    let _ = tx.send(Ok(tid));

                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let _ = UnhookWindowsHookEx(hook);
                })
                .ok()?;

            match rx.recv() {
                Ok(Ok(thread_id)) => Some(Self {
                    thread_id,
                    join: Some(join),
                }),
                Ok(Err(e)) => {
                    tracing::warn!("安装 Windows 低级键盘钩子失败，将回退至普通窗口按键转发: {e}");
                    let _ = join.join();
                    None
                }
                Err(_) => {
                    let _ = join.join();
                    None
                }
            }
        }

        pub fn set_target_hwnd(&self, target_hwnd: isize) {
            let prev = TARGET_HWND.swap(target_hwnd, Ordering::AcqRel);
            if prev != target_hwnd {
                if target_hwnd == 0 {
                    ACTIVE.store(false, Ordering::Release);
                    CAN_PAN.store(false, Ordering::Release);
                }
                TRACKER.reset();
            }
        }

        pub fn set_active(&self, active: bool) {
            let prev = ACTIVE.swap(active, Ordering::AcqRel);
            if prev && !active {
                TRACKER.reset();
            }
        }

        pub fn set_can_pan(&self, can_pan: bool) {
            CAN_PAN.store(can_pan, Ordering::Release);
        }

        pub fn callback_count(&self) -> u64 {
            CALLBACK_COUNT.load(Ordering::Relaxed)
        }
    }

    impl Drop for WinKeyboardHook {
        fn drop(&mut self) {
            ACTIVE.store(false, Ordering::Release);
            CAN_PAN.store(false, Ordering::Release);
            TRACKER.reset();
            TARGET_HWND.store(0, Ordering::Release);
            if let Ok(mut guard) = dispatch_slot().write() {
                *guard = None;
            }
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            if let Some(j) = self.join.take() {
                let _ = j.join();
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::HookLocalAction;
    use my_remote_proto::InputEvent;
    use std::sync::Arc;

    pub struct WinKeyboardHook;

    impl WinKeyboardHook {
        pub fn start(
            _target_hwnd: isize,
            _send_input: Arc<dyn Fn(InputEvent) + Send + Sync>,
            _on_local_action: Arc<dyn Fn(HookLocalAction) + Send + Sync>,
        ) -> Option<Self> {
            None
        }

        pub fn set_target_hwnd(&self, _target_hwnd: isize) {}

        pub fn set_active(&self, _active: bool) {}

        pub fn set_can_pan(&self, _can_pan: bool) {}

        pub fn callback_count(&self) -> u64 {
            0
        }
    }
}

pub use imp::WinKeyboardHook;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_shift_arrow_chord_is_forwarded_with_paired_releases() {
        for (win, shift, arrow) in [(0x5b, 0xa0, 0x25), (0x5c, 0xa1, 0x27)] {
            let tracker = HookKeyTracker::new();
            for vk in [win, shift, arrow] {
                assert_eq!(
                    tracker.decide_event(vk, true, true, false, false, false, true),
                    HookDecision::ForwardToRemote { pressed: true },
                );
            }
            for vk in [arrow, shift, win] {
                assert_eq!(
                    tracker.decide_event(vk, false, true, false, false, false, true),
                    HookDecision::ForwardToRemote { pressed: false },
                );
            }
            assert_eq!(
                tracker.decide_event(arrow, true, false, false, false, false, true),
                HookDecision::PassThrough,
            );
        }
    }

    #[test]
    fn keyup_for_preexisting_local_modifier_passes_through_without_sticking() {
        let tracker = HookKeyTracker::new();
        // 模拟用户在切入窗口前就按住了 LWin (0x5B)，切入后钩子激活，随后松开 LWin
        assert_eq!(
            tracker.decide_event(0x5B, false, true, false, false, false, true),
            HookDecision::PassThrough
        );
        // 切入后在钩子激活期间按下的 LWin，按下和松开都应成对转发并拦截
        assert_eq!(
            tracker.decide_event(0x5B, true, true, false, false, false, true),
            HookDecision::ForwardToRemote { pressed: true }
        );
        assert_eq!(
            tracker.decide_event(0x5B, false, true, false, false, false, true),
            HookDecision::ForwardToRemote { pressed: false }
        );
    }

    #[test]
    fn ctrl_alt_pause_handles_vk_cancel_and_suppresses_auto_repeat() {
        let tracker = HookKeyTracker::new();
        // 按下 Ctrl 与 Alt
        assert_eq!(
            tracker.decide_event(VK_LCONTROL_CODE, true, true, false, false, false, true),
            HookDecision::ForwardToRemote { pressed: true }
        );
        assert_eq!(
            tracker.decide_event(VK_LMENU_CODE, true, true, false, false, false, true),
            HookDecision::ForwardToRemote { pressed: true }
        );
        // Windows 物理键盘 Ctrl+Alt+Pause 实际发送 VK_CANCEL (0x03)
        assert_eq!(
            tracker.decide_event(VK_CANCEL_CODE, true, true, false, false, false, true),
            HookDecision::LocalAction(HookLocalAction::ToggleHotkeyCapture)
        );
        // 长按自动连发必须被吞掉且不二次触发
        assert_eq!(
            tracker.decide_event(VK_CANCEL_CODE, true, true, false, false, false, true),
            HookDecision::SwallowOnly
        );
        // 即使先松开 Ctrl，再松开 Pause/Cancel，其 KeyUp 仍仅吞掉、不向远端发多余 KeyUp
        assert_eq!(
            tracker.decide_event(VK_LCONTROL_CODE, false, true, false, false, false, true),
            HookDecision::ForwardToRemote { pressed: false }
        );
        assert_eq!(
            tracker.decide_event(VK_CANCEL_CODE, false, true, false, false, false, true),
            HookDecision::SwallowOnly
        );
    }

    #[test]
    fn ctrl_alt_held_before_focus_still_triggers_f11_and_never_blocks_cad() {
        let tracker = HookKeyTracker::new();
        // 切入前已按住 Ctrl+Alt（os_ctrl_down / os_alt_down = true），切入后按 F11
        assert_eq!(
            tracker.decide_event(VK_F11_CODE, true, true, false, true, true, true),
            HookDecision::LocalAction(HookLocalAction::ToggleFullscreen)
        );
        // Auto-repeat 忽略
        assert_eq!(
            tracker.decide_event(VK_F11_CODE, true, true, false, true, true, true),
            HookDecision::SwallowOnly
        );
        // F11 松开仅吞掉；Ctrl/Alt 松开放行回本机防卡键
        assert_eq!(
            tracker.decide_event(VK_F11_CODE, false, true, false, true, true, true),
            HookDecision::SwallowOnly
        );
        assert_eq!(
            tracker.decide_event(VK_LCONTROL_CODE, false, true, false, false, true, true),
            HookDecision::PassThrough
        );
        // Ctrl+Alt+Del 永不拦截
        assert_eq!(
            tracker.decide_event(VK_DELETE_CODE, true, true, false, true, true, true),
            HookDecision::PassThrough
        );
    }

    #[test]
    fn scroll_lock_only_toggles_pan_when_can_pan_and_unmapped_media_keys_pass_through() {
        let tracker = HookKeyTracker::new();
        // 不能平移时，ScrollLock 正常转发远端
        assert_eq!(
            tracker.decide_event(VK_SCROLL_CODE, true, true, false, false, false, true),
            HookDecision::ForwardToRemote { pressed: true }
        );
        assert_eq!(
            tracker.decide_event(VK_SCROLL_CODE, false, true, false, false, false, true),
            HookDecision::ForwardToRemote { pressed: false }
        );
        // 可平移时，ScrollLock 触发本地平移且去连发
        assert_eq!(
            tracker.decide_event(VK_SCROLL_CODE, true, true, true, false, false, true),
            HookDecision::LocalAction(HookLocalAction::TogglePanMode)
        );
        assert_eq!(
            tracker.decide_event(VK_SCROLL_CODE, true, true, true, false, false, true),
            HookDecision::SwallowOnly
        );
        assert_eq!(
            tracker.decide_event(VK_SCROLL_CODE, false, true, true, false, false, true),
            HookDecision::SwallowOnly
        );
        // 未映射媒体/音量键放行给本机
        assert_eq!(
            tracker.decide_event(0xAF, true, true, false, false, false, false),
            HookDecision::PassThrough
        );
        assert_eq!(
            tracker.decide_event(0xAF, false, true, false, false, false, false),
            HookDecision::PassThrough
        );
    }

    #[test]
    fn alt_tab_and_ctrl_t_are_forwarded_with_paired_releases() {
        let tracker = HookKeyTracker::new();
        // Alt+Tab（含重复按下 Tab 切窗）必须全部成对拦截并转发远端
        assert_eq!(
            tracker.decide_event(VK_LMENU_CODE, true, true, false, false, false, true),
            HookDecision::ForwardToRemote { pressed: true }
        );
        assert_eq!(
            tracker.decide_event(0x09, true, true, false, false, true, true),
            HookDecision::ForwardToRemote { pressed: true }
        );
        assert_eq!(
            tracker.decide_event(0x09, false, true, false, false, true, true),
            HookDecision::ForwardToRemote { pressed: false }
        );
        assert_eq!(
            tracker.decide_event(VK_LMENU_CODE, false, true, false, false, false, true),
            HookDecision::ForwardToRemote { pressed: false }
        );

        // Ctrl+T 必须成对拦截并转发远端
        assert_eq!(
            tracker.decide_event(VK_LCONTROL_CODE, true, true, false, false, false, true),
            HookDecision::ForwardToRemote { pressed: true }
        );
        assert_eq!(
            tracker.decide_event(0x54, true, true, false, true, false, true),
            HookDecision::ForwardToRemote { pressed: true }
        );
        assert_eq!(
            tracker.decide_event(0x54, false, true, false, true, false, true),
            HookDecision::ForwardToRemote { pressed: false }
        );
        assert_eq!(
            tracker.decide_event(VK_LCONTROL_CODE, false, true, false, false, false, true),
            HookDecision::ForwardToRemote { pressed: false }
        );

        // 通用 VK_CONTROL / VK_MENU 也能正确追踪修饰键并触发本地逃生热键 Ctrl+Alt+F11
        assert_eq!(
            tracker.decide_event(VK_CONTROL_CODE, true, true, false, false, false, true),
            HookDecision::ForwardToRemote { pressed: true }
        );
        assert_eq!(
            tracker.decide_event(VK_MENU_CODE, true, true, false, false, false, true),
            HookDecision::ForwardToRemote { pressed: true }
        );
        assert_eq!(
            tracker.decide_event(VK_F11_CODE, true, true, false, false, false, true),
            HookDecision::LocalAction(HookLocalAction::ToggleFullscreen)
        );
    }

    #[cfg(windows)]
    #[test]
    fn win_keyboard_hook_starts_updates_and_drops_cleanly() {
        use std::sync::Arc;
        let hook = WinKeyboardHook::start(0, Arc::new(|_| {}), Arc::new(|_| {}))
            .expect("Windows WH_KEYBOARD_LL hook should install cleanly");
        hook.set_target_hwnd(0);
        hook.set_can_pan(false);
        hook.set_active(false);
        let _ = hook.callback_count();
        drop(hook);
    }
}
