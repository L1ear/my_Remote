//! Windows 低级键盘钩子（`WH_KEYBOARD_LL`）：
//!
//! 解决远控窗口聚焦时本机全局热键（如 Snipaste `F1`/`F3`、PowerToys、系统 `Win+*`、`Alt+Tab`）
//! 在 `winit` 收到窗口消息前就把按键抢走的问题。
//!
//! 安全保障：
//! 1. 仅在远控连接中、非只读、非平移、开启热键透传、且 `GetForegroundWindow() == target_hwnd` 时拦截；
//! 2. 忽略所有 `LLKHF_INJECTED` 注入事件，杜绝本机回环死循环或干扰第三方合成输入；
//! 3. 永不吞掉 `Ctrl+Alt+Del`；保留 `Ctrl+Alt+F11`（全屏）、`Ctrl+Alt+F10`（缩放）、`Ctrl+Alt+Pause`（开关热键透传）作为本地逃生组合键；
//! 4. 独立消息泵线程运行，回调内仅做原子读取与非阻塞 `try_send`，微秒级返回，不阻塞系统输入链。

use my_remote_proto::InputEvent;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookLocalAction {
    ToggleFullscreen,
    CycleScaleMode,
    ToggleHotkeyCapture,
}

#[cfg(windows)]
mod imp {
    use super::HookLocalAction;
    use crate::keyboard::win_vk_to_logical;
    use my_remote_proto::InputEvent;
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, Ordering};
    use std::sync::{mpsc, Arc, OnceLock, RwLock};
    use std::thread::JoinHandle;
    use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetForegroundWindow, GetMessageW, PostThreadMessageW,
        SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, KBDLLHOOKSTRUCT, LLKHF_EXTENDED,
        LLKHF_INJECTED, MSG, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN,
        WM_SYSKEYUP,
    };

    const MOD_LCTRL: u8 = 1 << 0;
    const MOD_RCTRL: u8 = 1 << 1;
    const MOD_LALT: u8 = 1 << 2;
    const MOD_RALT: u8 = 1 << 3;

    const VK_PAUSE_CODE: u32 = 0x13;
    const VK_DELETE_CODE: u32 = 0x2E;
    const VK_F10_CODE: u32 = 0x79;
    const VK_F11_CODE: u32 = 0x7A;
    const VK_LCONTROL_CODE: u32 = 0xA2;
    const VK_RCONTROL_CODE: u32 = 0xA3;
    const VK_LMENU_CODE: u32 = 0xA4;
    const VK_RMENU_CODE: u32 = 0xA5;

    struct HookDispatch {
        send_input: Arc<dyn Fn(InputEvent) + Send + Sync>,
        on_local_action: Arc<dyn Fn(HookLocalAction) + Send + Sync>,
    }

    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static TARGET_HWND: AtomicIsize = AtomicIsize::new(0);
    static MOD_MASK: AtomicU8 = AtomicU8::new(0);
    static DISPATCH: OnceLock<RwLock<Option<Arc<HookDispatch>>>> = OnceLock::new();

    fn dispatch_slot() -> &'static RwLock<Option<Arc<HookDispatch>>> {
        DISPATCH.get_or_init(|| RwLock::new(None))
    }

    fn update_modifier(vk: u32, pressed: bool) -> u8 {
        let bit = match vk {
            VK_LCONTROL_CODE => MOD_LCTRL,
            VK_RCONTROL_CODE => MOD_RCTRL,
            VK_LMENU_CODE => MOD_LALT,
            VK_RMENU_CODE => MOD_RALT,
            _ => return MOD_MASK.load(Ordering::Relaxed),
        };
        if pressed {
            MOD_MASK.fetch_or(bit, Ordering::Relaxed) | bit
        } else {
            MOD_MASK.fetch_and(!bit, Ordering::Relaxed) & !bit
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

        let target = TARGET_HWND.load(Ordering::Relaxed);
        let fg = GetForegroundWindow().0 as isize;
        let is_active = ACTIVE.load(Ordering::Relaxed) && target != 0 && fg == target;

        if !is_active {
            MOD_MASK.store(0, Ordering::Relaxed);
            return CallNextHookEx(None, n_code, w_param, l_param);
        }

        let mask = update_modifier(kb.vkCode, pressed);
        let ctrl_down = (mask & (MOD_LCTRL | MOD_RCTRL)) != 0;
        let alt_down = (mask & (MOD_LALT | MOD_RALT)) != 0;

        // 绝不拦截系统 Ctrl+Alt+Del
        if ctrl_down && alt_down && kb.vkCode == VK_DELETE_CODE {
            return CallNextHookEx(None, n_code, w_param, l_param);
        }

        let dispatch = dispatch_slot()
            .try_read()
            .ok()
            .and_then(|guard| guard.as_ref().cloned());
        let Some(dispatch) = dispatch else {
            return CallNextHookEx(None, n_code, w_param, l_param);
        };

        // 本地逃生热键：Ctrl+Alt+F11 切换全屏、Ctrl+Alt+F10 切换缩放、Ctrl+Alt+Pause 切换热键透传
        if ctrl_down && alt_down {
            let local_action = match kb.vkCode {
                VK_F11_CODE => Some(HookLocalAction::ToggleFullscreen),
                VK_F10_CODE => Some(HookLocalAction::CycleScaleMode),
                VK_PAUSE_CODE => Some(HookLocalAction::ToggleHotkeyCapture),
                _ => None,
            };
            if let Some(action) = local_action {
                if pressed {
                    (dispatch.send_input)(InputEvent::ReleaseAll);
                    (dispatch.on_local_action)(action);
                }
                return LRESULT(1);
            }
        }

        let extended = (kb.flags.0 & LLKHF_EXTENDED.0) != 0;
        let Some(logical) = win_vk_to_logical(kb.vkCode, kb.scanCode, extended) else {
            // 音量/亮度等未映射多媒体键保留给本机系统处理
            return CallNextHookEx(None, n_code, w_param, l_param);
        };

        (dispatch.send_input)(InputEvent::Key {
            key: logical,
            pressed,
        });
        LRESULT(1)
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
            if target_hwnd == 0 {
                return None;
            }
            TARGET_HWND.store(target_hwnd, Ordering::Relaxed);
            ACTIVE.store(false, Ordering::Relaxed);
            MOD_MASK.store(0, Ordering::Relaxed);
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
                    let tid = GetCurrentThreadId();
                    let hmod = GetModuleHandleW(None).ok().map(|m| HINSTANCE(m.0));
                    let hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hmod, 0)
                    {
                        Ok(h) => h,
                        Err(e) => {
                            let _ = tx.send(Err(format!("{e}")));
                            return;
                        }
                    };
                    let _ = tx.send(Ok(tid));

                    let mut msg = MSG::default();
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

        pub fn set_active(&self, active: bool) {
            let prev = ACTIVE.swap(active, Ordering::Relaxed);
            if prev && !active {
                MOD_MASK.store(0, Ordering::Relaxed);
            }
        }
    }

    impl Drop for WinKeyboardHook {
        fn drop(&mut self) {
            ACTIVE.store(false, Ordering::Relaxed);
            MOD_MASK.store(0, Ordering::Relaxed);
            TARGET_HWND.store(0, Ordering::Relaxed);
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

        pub fn set_active(&self, _active: bool) {}
    }
}

pub use imp::WinKeyboardHook;
