//! Windows 低级键盘钩子（`WH_KEYBOARD_LL`）：
//!
//! 解决远控窗口聚焦时本机全局热键（如 Snipaste `F1`/`F3`、PowerToys、系统 `Win+*`、`Alt+Tab`）
//! 在 `winit` 收到窗口消息前就把按键抢走的问题。
//!
//! 安全保障：
//! 1. 仅在远控连接中、非只读、非平移、开启热键透传、且前台窗口（含根属主）匹配 `target_hwnd` 时拦截；
//! 2. 通过 256-bit `intercepted` 按下位图精确配对：切入窗口前已按住的键（如 `Win+1` / `Alt+Tab` / `Ctrl+点击`）
//!    其 `KEYUP` 必放行给本机，彻底杜绝本机修饰键卡死；
//! 3. 精准忽略本程序自身 `LUCIDESK_INJECTED_EXTRA_INFO` 回环注入与 IME `VK_PACKET`，不再误伤改键工具/嵌套远控；
//! 4. 独立高优消息泵线程挂载真实 `HWND_MESSAGE` 隐藏消息窗，通过 `PostMessageW(WM_REHOOK)` 仅在切回焦点、
//!    切换全屏、恢复热键或检测到穿透时先摘后挂提升至 `WH_KEYBOARD_LL` 链首位，避免后台定时器高频重挂触发安全策略；
//! 5. 永不吞掉 `Ctrl+Alt+Del` 与音量/媒体键；保留 `Ctrl+Alt+F11`（全屏）、`Ctrl+Alt+F10`（缩放）、
//!    `Ctrl+Alt+Pause`（兼容 `VK_PAUSE` 与 `VK_CANCEL`，开关热键透传）及可平移时的 `ScrollLock` 作为本地动作，
//!    并严格屏蔽长按自动连发（Auto-Repeat）；
//! 6. 回调内零阻塞锁、微秒级返回，并持续记录回调/拦截/最近决策遥测供诊断日志排查。

use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookLocalAction {
    ToggleFullscreen,
    CycleScaleMode,
    ToggleHotkeyCapture,
    TogglePanMode,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HookTelemetry {
    pub callback_count: u64,
    pub intercepted_count: u64,
    pub rehook_count: u64,
    pub alive: bool,
    pub last_vk: u32,
    pub last_decision: u8,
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
#[cfg_attr(not(windows), allow(dead_code))]
const VK_PACKET_CODE: u32 = 0xE7;
#[cfg_attr(not(windows), allow(dead_code))]
const LUCIDESK_INJECTED_EXTRA_INFO: usize = 0x4C55_4349;

/// 仅跳过本程序自身 `SendInput` 回环注入（带 `LUCIDESK_INJECTED_EXTRA_INFO` 签名）及 IME Unicode 字符包 (`VK_PACKET`)；
/// 放行改键工具 / 键盘驱动 / 嵌套远控发出的 `LLKHF_INJECTED` 按键，确保它们也能被远控窗口正常拦截透传。
#[cfg_attr(not(windows), allow(dead_code))]
fn should_ignore_ll_event(vk_code: u32, extra_info: usize) -> bool {
    extra_info == LUCIDESK_INJECTED_EXTRA_INFO || vk_code == VK_PACKET_CODE
}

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

    fn is_empty(&self) -> bool {
        self.0.iter().all(|w| w.load(Ordering::Relaxed) == 0)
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

    fn has_any_held(&self) -> bool {
        !self.intercepted_down.is_empty() || !self.local_consumed.is_empty()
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
    use super::{
        should_ignore_ll_event, HookDecision, HookKeyTracker, HookLocalAction, HookTelemetry,
    };
    use crate::keyboard::win_vk_to_logical;
    use my_remote_proto::InputEvent;
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, AtomicU8, Ordering};
    use std::sync::{mpsc, Arc, Once, OnceLock, RwLock};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::{
        GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_MENU};
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetAncestor, GetForegroundWindow, GetMessageW, PeekMessageW, PostMessageW,
        PostThreadMessageW, RegisterClassW, SetWindowsHookExW, TranslateMessage,
        UnhookWindowsHookEx, GA_ROOTOWNER, HHOOK, HWND_MESSAGE, KBDLLHOOKSTRUCT, LLKHF_ALTDOWN,
        LLKHF_EXTENDED, MSG, PM_NOREMOVE, WH_KEYBOARD_LL, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP,
        WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_USER, WNDCLASSW,
    };

    const HOOK_WINDOW_CLASS: PCWSTR = w!("Lucidesk_KbdHookMsg_v1");
    const WM_REHOOK: u32 = WM_APP + 1;
    const WM_STOP_HOOK: u32 = WM_APP + 2;
    const REHOOK_DEBOUNCE_MS: u64 = 400;

    const DEC_PASS_THROUGH: u8 = 1;
    const DEC_SWALLOW_ONLY: u8 = 2;
    const DEC_FORWARD_REMOTE: u8 = 3;
    const DEC_LOCAL_ACTION: u8 = 4;
    const DEC_IGNORED: u8 = 5;

    struct HookDispatch {
        send_input: Arc<dyn Fn(InputEvent) + Send + Sync>,
        on_local_action: Arc<dyn Fn(HookLocalAction) + Send + Sync>,
    }

    static HOOK_GEN: AtomicU64 = AtomicU64::new(0);
    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static CAN_PAN: AtomicBool = AtomicBool::new(false);
    static HOOK_ALIVE: AtomicBool = AtomicBool::new(false);
    static TARGET_HWND: AtomicIsize = AtomicIsize::new(0);
    static CALLBACK_COUNT: AtomicU64 = AtomicU64::new(0);
    static INTERCEPTED_COUNT: AtomicU64 = AtomicU64::new(0);
    static REHOOK_COUNT: AtomicU64 = AtomicU64::new(0);
    static LAST_VK: AtomicU32 = AtomicU32::new(0);
    static LAST_DECISION: AtomicU8 = AtomicU8::new(0);
    static TRACKER: HookKeyTracker = HookKeyTracker::new();
    static DISPATCH: OnceLock<RwLock<Option<Arc<HookDispatch>>>> = OnceLock::new();

    fn dispatch_slot() -> &'static RwLock<Option<Arc<HookDispatch>>> {
        DISPATCH.get_or_init(|| RwLock::new(None))
    }

    unsafe extern "system" fn hook_msg_wnd_proc(
        hwnd: HWND,
        msg: u32,
        w_param: WPARAM,
        l_param: LPARAM,
    ) -> LRESULT {
        DefWindowProcW(hwnd, msg, w_param, l_param)
    }

    fn ensure_hook_msg_class_registered(hinst: HINSTANCE) {
        static REGISTER_ONCE: Once = Once::new();
        REGISTER_ONCE.call_once(|| unsafe {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(hook_msg_wnd_proc),
                hInstance: hinst,
                lpszClassName: HOOK_WINDOW_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        });
    }

    unsafe fn fg_matches_target(target: isize) -> bool {
        if target == 0 {
            return false;
        }
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return false;
        }
        if fg.0 as isize == target {
            return true;
        }
        let root_owner = GetAncestor(fg, GA_ROOTOWNER);
        !root_owner.0.is_null() && root_owner.0 as isize == target
    }

    unsafe fn install_ll_hook(hmod: Option<HINSTANCE>) -> Result<HHOOK, String> {
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hmod, 0)
            .or_else(|_| SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0))
            .map_err(|e| format!("{e}"))
    }

    unsafe fn rehook_in_place(hook: &mut HHOOK, hmod: Option<HINSTANCE>) -> bool {
        // 先干净摘除旧钩子再重挂，绝不同时在同一线程挂载两个相同回调的 WH_KEYBOARD_LL 句柄，
        // 避免 Windows 钩子链重复登记或引发安全软件异常拦截。
        if !hook.is_invalid() {
            let _ = UnhookWindowsHookEx(*hook);
            *hook = HHOOK::default();
        }
        match install_ll_hook(hmod) {
            Ok(new_hook) => {
                *hook = new_hook;
                HOOK_ALIVE.store(true, Ordering::Release);
                REHOOK_COUNT.fetch_add(1, Ordering::Relaxed);
                true
            }
            Err(e) => {
                HOOK_ALIVE.store(false, Ordering::Release);
                tracing::warn!("原位提升 Windows 低级键盘钩子优先级失败: {e}");
                false
            }
        }
    }

    unsafe extern "system" fn ll_keyboard_proc(
        n_code: i32,
        w_param: WPARAM,
        l_param: LPARAM,
    ) -> LRESULT {
        if n_code < 0 {
            return CallNextHookEx(None, n_code, w_param, l_param);
        }
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            CALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);

            let kb = *(l_param.0 as *const KBDLLHOOKSTRUCT);
            LAST_VK.store(kb.vkCode, Ordering::Relaxed);

            if should_ignore_ll_event(kb.vkCode, kb.dwExtraInfo) {
                LAST_DECISION.store(DEC_IGNORED, Ordering::Relaxed);
                return CallNextHookEx(None, n_code, w_param, l_param);
            }

            let pressed = match w_param.0 as u32 {
                WM_KEYDOWN | WM_SYSKEYDOWN => true,
                WM_KEYUP | WM_SYSKEYUP => false,
                _ => {
                    LAST_DECISION.store(DEC_IGNORED, Ordering::Relaxed);
                    return CallNextHookEx(None, n_code, w_param, l_param);
                }
            };

            let target = TARGET_HWND.load(Ordering::Acquire);
            let is_active = ACTIVE.load(Ordering::Acquire) && fg_matches_target(target);
            let can_pan = CAN_PAN.load(Ordering::Acquire);

            let extended = (kb.flags.0 & LLKHF_EXTENDED.0) != 0;
            let mapped = win_vk_to_logical(kb.vkCode, kb.scanCode, extended);

            // 联合检测本机 GetAsyncKeyState 与 LLKHF_ALTDOWN，兼容切入窗口前已按住 Ctrl/Alt 的场景
            let os_ctrl_down = (GetAsyncKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0;
            let os_alt_down = (GetAsyncKeyState(i32::from(VK_MENU.0)) as u16 & 0x8000) != 0
                || (kb.flags.0 & LLKHF_ALTDOWN.0) != 0;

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
                HookDecision::PassThrough => {
                    LAST_DECISION.store(DEC_PASS_THROUGH, Ordering::Relaxed);
                    CallNextHookEx(None, n_code, w_param, l_param)
                }
                HookDecision::SwallowOnly => {
                    LAST_DECISION.store(DEC_SWALLOW_ONLY, Ordering::Relaxed);
                    INTERCEPTED_COUNT.fetch_add(1, Ordering::Relaxed);
                    LRESULT(1)
                }
                HookDecision::LocalAction(action) => {
                    LAST_DECISION.store(DEC_LOCAL_ACTION, Ordering::Relaxed);
                    if let Some(dispatch) = dispatch_slot()
                        .try_read()
                        .ok()
                        .and_then(|guard| guard.as_ref().cloned())
                    {
                        (dispatch.send_input)(InputEvent::ReleaseAll);
                        (dispatch.on_local_action)(action);
                    }
                    INTERCEPTED_COUNT.fetch_add(1, Ordering::Relaxed);
                    LRESULT(1)
                }
                HookDecision::ForwardToRemote { pressed } => {
                    LAST_DECISION.store(DEC_FORWARD_REMOTE, Ordering::Relaxed);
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
                    INTERCEPTED_COUNT.fetch_add(1, Ordering::Relaxed);
                    LRESULT(1)
                }
            }
        }));
        result.unwrap_or_else(|_| CallNextHookEx(None, n_code, w_param, l_param))
    }

    pub struct WinKeyboardHook {
        gen: u64,
        thread_id: u32,
        msg_hwnd: isize,
        join: Option<JoinHandle<()>>,
    }

    impl WinKeyboardHook {
        pub fn start(
            target_hwnd: isize,
            send_input: Arc<dyn Fn(InputEvent) + Send + Sync>,
            on_local_action: Arc<dyn Fn(HookLocalAction) + Send + Sync>,
        ) -> Result<Self, String> {
            let gen = HOOK_GEN.fetch_add(1, Ordering::AcqRel) + 1;
            TARGET_HWND.store(target_hwnd, Ordering::Release);
            ACTIVE.store(false, Ordering::Release);
            CAN_PAN.store(false, Ordering::Release);
            HOOK_ALIVE.store(false, Ordering::Release);
            CALLBACK_COUNT.store(0, Ordering::Relaxed);
            INTERCEPTED_COUNT.store(0, Ordering::Relaxed);
            REHOOK_COUNT.store(0, Ordering::Relaxed);
            LAST_VK.store(0, Ordering::Relaxed);
            LAST_DECISION.store(0, Ordering::Relaxed);
            TRACKER.reset();
            if let Ok(mut guard) = dispatch_slot().write() {
                *guard = Some(Arc::new(HookDispatch {
                    send_input,
                    on_local_action,
                }));
            }

            let (tx, rx) = mpsc::sync_channel::<Result<(u32, isize, isize), String>>(1);
            let join = std::thread::Builder::new()
                .name("my-remote-kbd-hook".to_string())
                .spawn(move || unsafe {
                    // 提高低级钩子消息泵线程优先级，避免渲染/解码瞬时高负载导致超过 Windows LowLevelHooksTimeout 被静默卸载
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                    let tid = GetCurrentThreadId();
                    let hmod = GetModuleHandleW(None).ok().map(|m| HINSTANCE(m.0));

                    // 创建真实 HWND_MESSAGE 隐藏消息窗，让 Win32 线程拥有正规窗口消息队列与可靠的 PostMessageW 投递
                    let msg_hwnd = hmod.and_then(|hinst| {
                        ensure_hook_msg_class_registered(hinst);
                        CreateWindowExW(
                            WINDOW_EX_STYLE(0),
                            HOOK_WINDOW_CLASS,
                            w!(""),
                            WINDOW_STYLE(0),
                            0,
                            0,
                            0,
                            0,
                            Some(HWND_MESSAGE),
                            None,
                            Some(hinst),
                            None,
                        )
                        .ok()
                    });
                    let mut msg = MSG::default();
                    let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);

                    let mut hook = match install_ll_hook(hmod) {
                        Ok(h) => h,
                        Err(e) => {
                            if let Some(hwnd) = msg_hwnd {
                                let _ = DestroyWindow(hwnd);
                            }
                            let _ = tx.send(Err(e));
                            return;
                        }
                    };
                    HOOK_ALIVE.store(true, Ordering::Release);
                    let mut last_rehook = Instant::now();
                    let msg_hwnd_raw = msg_hwnd.map_or(0, |h| h.0 as isize);
                    let hook_raw = hook.0 as isize;
                    let _ = tx.send(Ok((tid, msg_hwnd_raw, hook_raw)));

                    let mut stopped_cleanly = false;
                    let exit_code = loop {
                        let ret = GetMessageW(&mut msg, None, 0, 0).0;
                        if ret <= 0 {
                            break ret;
                        }
                        if msg.message == WM_STOP_HOOK {
                            stopped_cleanly = true;
                            break 0;
                        }
                        if msg.message == WM_REHOOK {
                            let need_recover = hook.is_invalid();
                            if need_recover
                                || (!TRACKER.has_any_held()
                                    && last_rehook.elapsed()
                                        >= Duration::from_millis(REHOOK_DEBOUNCE_MS))
                            {
                                if rehook_in_place(&mut hook, hmod) {
                                    last_rehook = Instant::now();
                                }
                            }
                            continue;
                        }
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    };

                    if HOOK_GEN.load(Ordering::Acquire) == gen {
                        HOOK_ALIVE.store(false, Ordering::Release);
                    }
                    if !hook.is_invalid() {
                        let _ = UnhookWindowsHookEx(hook);
                    }
                    if let Some(hwnd) = msg_hwnd {
                        let _ = DestroyWindow(hwnd);
                    }
                    if !stopped_cleanly && exit_code < 0 {
                        tracing::warn!(
                            "Windows 低级键盘钩子消息泵异常退出 (tid={tid}, gen={gen}, ret={exit_code})"
                        );
                    }
                })
                .map_err(|e| format!("创建键盘钩子线程失败: {e}"))?;

            match rx.recv() {
                Ok(Ok((thread_id, msg_hwnd, hook_raw))) => {
                    tracing::info!(
                        "已安装 Windows 低级键盘钩子 (tid={thread_id}, gen={gen}, msg_hwnd=0x{:x}, hhook=0x{:x}, elevated={})",
                        msg_hwnd as usize,
                        hook_raw as usize,
                        crate::engine::is_process_elevated()
                    );
                    Ok(Self {
                        gen,
                        thread_id,
                        msg_hwnd,
                        join: Some(join),
                    })
                }
                Ok(Err(e)) => {
                    tracing::warn!("安装 Windows 低级键盘钩子失败，将回退至普通窗口按键转发: {e}");
                    let _ = join.join();
                    Err(e)
                }
                Err(_) => {
                    let _ = join.join();
                    Err("键盘钩子线程提前退出".to_string())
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

        /// 将本钩子原位提升至 Windows `WH_KEYBOARD_LL` 链首位（压制 PixPin / Snipaste 等后装钩子）
        pub fn promote_to_front(&self) {
            unsafe {
                if self.msg_hwnd != 0 {
                    let _ = PostMessageW(
                        Some(HWND(self.msg_hwnd as *mut core::ffi::c_void)),
                        WM_REHOOK,
                        WPARAM(0),
                        LPARAM(0),
                    );
                } else {
                    let _ = PostThreadMessageW(self.thread_id, WM_REHOOK, WPARAM(0), LPARAM(0));
                }
            }
        }

        pub fn is_alive(&self) -> bool {
            HOOK_GEN.load(Ordering::Acquire) == self.gen && HOOK_ALIVE.load(Ordering::Acquire)
        }

        pub fn callback_count(&self) -> u64 {
            CALLBACK_COUNT.load(Ordering::Relaxed)
        }

        pub fn telemetry(&self) -> HookTelemetry {
            HookTelemetry {
                callback_count: CALLBACK_COUNT.load(Ordering::Relaxed),
                intercepted_count: INTERCEPTED_COUNT.load(Ordering::Relaxed),
                rehook_count: REHOOK_COUNT.load(Ordering::Relaxed),
                alive: self.is_alive(),
                last_vk: LAST_VK.load(Ordering::Relaxed),
                last_decision: LAST_DECISION.load(Ordering::Relaxed),
            }
        }
    }

    impl Drop for WinKeyboardHook {
        fn drop(&mut self) {
            if HOOK_GEN.load(Ordering::Acquire) == self.gen {
                ACTIVE.store(false, Ordering::Release);
                CAN_PAN.store(false, Ordering::Release);
                HOOK_ALIVE.store(false, Ordering::Release);
                TRACKER.reset();
                TARGET_HWND.store(0, Ordering::Release);
                if let Ok(mut guard) = dispatch_slot().write() {
                    *guard = None;
                }
            }
            unsafe {
                if self.msg_hwnd != 0 {
                    let _ = PostMessageW(
                        Some(HWND(self.msg_hwnd as *mut core::ffi::c_void)),
                        WM_STOP_HOOK,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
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
    use super::{HookLocalAction, HookTelemetry};
    use my_remote_proto::InputEvent;
    use std::sync::Arc;

    pub struct WinKeyboardHook;

    impl WinKeyboardHook {
        pub fn start(
            _target_hwnd: isize,
            _send_input: Arc<dyn Fn(InputEvent) + Send + Sync>,
            _on_local_action: Arc<dyn Fn(HookLocalAction) + Send + Sync>,
        ) -> Result<Self, String> {
            Err("unsupported platform".to_string())
        }

        pub fn set_target_hwnd(&self, _target_hwnd: isize) {}

        pub fn set_active(&self, _active: bool) {}

        pub fn set_can_pan(&self, _can_pan: bool) {}

        pub fn promote_to_front(&self) {}

        pub fn is_alive(&self) -> bool {
            false
        }

        pub fn callback_count(&self) -> u64 {
            0
        }

        pub fn telemetry(&self) -> HookTelemetry {
            HookTelemetry::default()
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

    #[test]
    fn injected_filter_only_skips_own_loopback_and_vk_packet() {
        assert!(should_ignore_ll_event(0x41, LUCIDESK_INJECTED_EXTRA_INFO));
        assert!(should_ignore_ll_event(VK_PACKET_CODE, 0));
        // 第三方改键/宏/嵌套远控发出的常规 VK 按键（extra_info != LUCIDESK）必须放行进入钩子拦截逻辑
        assert!(!should_ignore_ll_event(0x54, 0));
        assert!(!should_ignore_ll_event(0x09, 0x1234));
        assert!(!should_ignore_ll_event(VK_LCONTROL_CODE, 0));
        #[cfg(windows)]
        assert_eq!(
            LUCIDESK_INJECTED_EXTRA_INFO,
            my_remote_input::win32::LUCIDESK_INJECTED_EXTRA_INFO
        );
    }

    #[test]
    fn tracker_reports_held_state_for_safe_periodic_rehook() {
        let tracker = HookKeyTracker::new();
        assert!(!tracker.has_any_held());
        assert_eq!(
            tracker.decide_event(VK_LCONTROL_CODE, true, true, false, false, false, true),
            HookDecision::ForwardToRemote { pressed: true }
        );
        assert!(tracker.has_any_held());
        assert_eq!(
            tracker.decide_event(VK_LCONTROL_CODE, false, true, false, false, false, true),
            HookDecision::ForwardToRemote { pressed: false }
        );
        assert!(!tracker.has_any_held());
    }

    #[cfg(windows)]
    #[test]
    fn win_keyboard_hook_starts_promotes_and_drops_cleanly() {
        use std::sync::Arc;
        let hook = WinKeyboardHook::start(0, Arc::new(|_| {}), Arc::new(|_| {}))
            .expect("Windows WH_KEYBOARD_LL hook should install cleanly");
        assert!(hook.is_alive());
        assert!(hook.telemetry().alive);
        hook.set_target_hwnd(0);
        hook.set_can_pan(false);
        hook.set_active(false);
        // 超过防抖间隔后触发先摘后挂原位重挂，验证 HWND_MESSAGE 通道投递 WM_REHOOK 生效且不阻塞
        std::thread::sleep(std::time::Duration::from_millis(430));
        hook.promote_to_front();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while hook.telemetry().rehook_count == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let t = hook.telemetry();
        assert!(
            t.rehook_count >= 1 && t.alive,
            "WM_REHOOK should cleanly re-install WH_KEYBOARD_LL via HWND_MESSAGE"
        );
        let _ = hook.callback_count();
        drop(hook);
    }
}
