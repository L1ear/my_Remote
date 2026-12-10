//! 桌面后台常驻支撑：单实例互斥体 + Windows 原生系统托盘（零额外第三方系统依赖）
//!
//! 特性：
//! - Windows 单实例互斥体：再次双击桌面快捷方式时自动唤醒隐藏在托盘里的已有主窗口，防止多开；
//! - 原生 Win32 系统托盘（`Shell_NotifyIconW`）：
//!   - 左键单击/双击托盘图标立刻唤起主窗口；
//!   - 右键弹出原生菜单（打开主界面 / 允许被控勾选切换 / 退出 my_Remote）；
//!   - 监听 `TaskbarCreated` 广播消息，Windows 资源管理器 (`explorer.exe`) 重启后自动重建托盘图标；
//! - macOS / Linux 下提供零开销安全占位（`is_available() == false`），不影响三端编译与关闭行为。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum TrayAction {
    ShowWindow,
    ToggleAllowIncoming,
    QuitApp,
}

#[cfg(windows)]
mod imp {
    use super::TrayAction;
    use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
    use std::sync::{mpsc, Arc, OnceLock, RwLock};
    use std::thread::JoinHandle;
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HANDLE, HINSTANCE,
        HWND, LPARAM, LRESULT, POINT, WPARAM,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::{CreateMutexW, GetCurrentThreadId};
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, ChangeWindowMessageFilterEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW,
        GetSystemMetrics, LoadIconW, LoadImageW, PostMessageW, PostThreadMessageW, RegisterClassW,
        RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, HICON,
        IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTSIZE, LR_SHARED, MF_CHECKED, MF_SEPARATOR,
        MF_STRING, MSG, MSGFLT_ALLOW, SM_CXSMICON, SM_CYSMICON, TPM_NONOTIFY, TPM_RETURNCMD,
        TPM_RIGHTBUTTON, WM_APP, WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_QUIT,
        WM_RBUTTONUP, WNDCLASSW, WS_OVERLAPPED,
    };

    const TRAY_CLASS_NAME: PCWSTR = w!("my_Remote_TrayHost_v1");
    const SINGLE_INSTANCE_MUTEX: PCWSTR = w!("Local\\my_Remote_GUI_SingleInstance_v1");

    const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
    const WM_WAKE_EXISTING: u32 = WM_APP + 2;

    const CMD_SHOW: usize = 1001;
    const CMD_TOGGLE_INCOMING: usize = 1002;
    const CMD_QUIT: usize = 1003;

    static ALLOW_INCOMING_STATE: AtomicBool = AtomicBool::new(true);
    static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
    static TRAY_HWND: AtomicIsize = AtomicIsize::new(0);
    static TRAY_ICON_RAW: AtomicIsize = AtomicIsize::new(0);
    static CALLBACK: OnceLock<RwLock<Option<Arc<dyn Fn(TrayAction) + Send + Sync>>>> =
        OnceLock::new();

    fn callback_slot() -> &'static RwLock<Option<Arc<dyn Fn(TrayAction) + Send + Sync>>> {
        CALLBACK.get_or_init(|| RwLock::new(None))
    }

    fn emit_action(act: TrayAction) {
        if let Ok(guard) = callback_slot().try_read() {
            if let Some(cb) = guard.as_ref() {
                (cb)(act);
            }
        }
    }

    /// 进程级 GUI 单实例互斥体句柄；Drop 时自动释放
    pub struct SingleInstanceGuard {
        handle: HANDLE,
    }

    // Win32 Mutex HANDLE 仅在主线程生命周期内持有并在 Drop 关闭
    unsafe impl Send for SingleInstanceGuard {}

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            if !self.handle.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
                self.handle = HANDLE::default();
            }
        }
    }

    unsafe fn wake_existing_tray() {
        if let Ok(existing_hwnd) = FindWindowW(TRAY_CLASS_NAME, PCWSTR::null()) {
            if !existing_hwnd.is_invalid() {
                let _ = PostMessageW(
                    Some(existing_hwnd),
                    WM_WAKE_EXISTING,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }

    /// 尝试获取 GUI 单实例锁；若已有实例运行（含管理员提权实例），自动唤醒其隐藏在托盘的主窗口并返回 `None`
    pub fn acquire_single_instance_or_wake() -> Option<SingleInstanceGuard> {
        unsafe {
            match CreateMutexW(None, false, SINGLE_INSTANCE_MUTEX) {
                Ok(handle) => {
                    if GetLastError() == ERROR_ALREADY_EXISTS {
                        let _ = CloseHandle(handle);
                        wake_existing_tray();
                        return None;
                    }
                    Some(SingleInstanceGuard { handle })
                }
                Err(_) if GetLastError() == ERROR_ACCESS_DENIED => {
                    // 管理员提权实例已创建同名互斥体，直接跨 UIPI 唤醒已有托盘窗口并退出
                    wake_existing_tray();
                    None
                }
                Err(_) => {
                    // 其他异常保守放行，避免阻塞用户启动
                    Some(SingleInstanceGuard {
                        handle: HANDLE::default(),
                    })
                }
            }
        }
    }

    fn build_notify_icon_data(hwnd: HWND, icon: HICON) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY_CALLBACK,
            hIcon: icon,
            ..Default::default()
        };
        let tip: Vec<u16> = "Lucidesk 澄屏 · 跨平台 4:4:4 P2P 远程桌面".encode_utf16().collect();
        let max_len = nid.szTip.len().saturating_sub(1);
        let copy_len = tip.len().min(max_len);
        nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);
        nid
    }

    unsafe fn add_tray_icon(hwnd: HWND, icon: HICON) {
        let nid = build_notify_icon_data(hwnd, icon);
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }

    unsafe fn remove_tray_icon(hwnd: HWND) {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            ..Default::default()
        };
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }

    unsafe fn show_context_menu(hwnd: HWND) {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let _ = AppendMenuW(menu, MF_STRING, CMD_SHOW, w!("打开 Lucidesk 澄屏"));
        let incoming_flags = if ALLOW_INCOMING_STATE.load(Ordering::Relaxed) {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        };
        let _ = AppendMenuW(menu, incoming_flags, CMD_TOGGLE_INCOMING, w!("允许被控"));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, w!("退出程序"));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);

        match chosen.0 as usize {
            CMD_SHOW => emit_action(TrayAction::ShowWindow),
            CMD_TOGGLE_INCOMING => emit_action(TrayAction::ToggleAllowIncoming),
            CMD_QUIT => emit_action(TrayAction::QuitApp),
            _ => {}
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let taskbar_msg = TASKBAR_CREATED_MSG.load(Ordering::Relaxed);
        if taskbar_msg != 0 && msg == taskbar_msg {
            let icon_ptr = TRAY_ICON_RAW.load(Ordering::Relaxed) as *mut std::ffi::c_void;
            add_tray_icon(hwnd, HICON(icon_ptr));
            return LRESULT(0);
        }

        match msg {
            WM_WAKE_EXISTING => {
                emit_action(TrayAction::ShowWindow);
                LRESULT(0)
            }
            WM_TRAY_CALLBACK => {
                let mouse_msg = (lparam.0 & 0xFFFF) as u32;
                match mouse_msg {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                        emit_action(TrayAction::ShowWindow);
                    }
                    WM_RBUTTONUP | WM_CONTEXTMENU => {
                        show_context_menu(hwnd);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub struct SystemTrayHandle {
        thread_id: u32,
        join: Option<JoinHandle<()>>,
    }

    impl SystemTrayHandle {
        pub fn start(
            initial_allow_incoming: bool,
            on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
        ) -> Option<Self> {
            ALLOW_INCOMING_STATE.store(initial_allow_incoming, Ordering::Relaxed);
            if let Ok(mut guard) = callback_slot().write() {
                *guard = Some(on_action);
            }

            let (tx, rx) = mpsc::sync_channel::<Result<u32, String>>(1);
            let join = std::thread::Builder::new()
                .name("my-remote-tray".to_string())
                .spawn(move || unsafe {
                    let tid = GetCurrentThreadId();
                    let hmod = GetModuleHandleW(None).ok();
                    let hinst = hmod.map(|m| HINSTANCE(m.0)).unwrap_or_default();

                    let taskbar_msg = RegisterWindowMessageW(w!("TaskbarCreated"));
                    TASKBAR_CREATED_MSG.store(taskbar_msg, Ordering::Relaxed);

                    let wc = WNDCLASSW {
                        lpfnWndProc: Some(tray_wnd_proc),
                        hInstance: hinst,
                        lpszClassName: TRAY_CLASS_NAME,
                        ..Default::default()
                    };
                    let _ = RegisterClassW(&wc);

                    let Ok(hwnd) = CreateWindowExW(
                        Default::default(),
                        TRAY_CLASS_NAME,
                        w!("my_Remote Tray"),
                        WS_OVERLAPPED,
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        Some(hinst),
                        None,
                    ) else {
                        let _ = tx.send(Err("CreateWindowExW 失败".to_string()));
                        return;
                    };

                    // 放行 UIPI 跨完整性单实例唤醒消息：确保普通权限双击快捷方式也能唤醒管理员提权后的托盘实例
                    let _ = ChangeWindowMessageFilterEx(hwnd, WM_WAKE_EXISTING, MSGFLT_ALLOW, None);
                    if taskbar_msg != 0 {
                        let _ = ChangeWindowMessageFilterEx(hwnd, taskbar_msg, MSGFLT_ALLOW, None);
                    }

                    // 优先按当前系统 DPI 小图标尺寸加载 build.rs 嵌入的 1 号多分辨率应用图标，清晰锐利
                    let sm_cx = GetSystemMetrics(SM_CXSMICON).max(16);
                    let sm_cy = GetSystemMetrics(SM_CYSMICON).max(16);
                    let icon = LoadImageW(
                        Some(hinst),
                        PCWSTR(1 as *const u16),
                        IMAGE_ICON,
                        sm_cx,
                        sm_cy,
                        LR_SHARED,
                    )
                    .or_else(|_| {
                        LoadImageW(
                            Some(hinst),
                            PCWSTR(1 as *const u16),
                            IMAGE_ICON,
                            0,
                            0,
                            LR_DEFAULTSIZE | LR_SHARED,
                        )
                    })
                    .map(|h| HICON(h.0))
                    .or_else(|_| LoadIconW(None, IDI_APPLICATION))
                    .unwrap_or_default();

                    TRAY_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
                    TRAY_ICON_RAW.store(icon.0 as isize, Ordering::Relaxed);
                    add_tray_icon(hwnd, icon);

                    let _ = tx.send(Ok(tid));

                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }

                    remove_tray_icon(hwnd);
                    let _ = DestroyWindow(hwnd);
                    TRAY_HWND.store(0, Ordering::Relaxed);
                })
                .ok()?;

            match rx.recv() {
                Ok(Ok(thread_id)) => Some(Self {
                    thread_id,
                    join: Some(join),
                }),
                Ok(Err(e)) => {
                    tracing::warn!("初始化 Windows 系统托盘失败: {e}");
                    let _ = join.join();
                    None
                }
                Err(_) => {
                    let _ = join.join();
                    None
                }
            }
        }

        pub fn set_allow_incoming(&self, enabled: bool) {
            ALLOW_INCOMING_STATE.store(enabled, Ordering::Relaxed);
        }
    }

    impl Drop for SystemTrayHandle {
        fn drop(&mut self) {
            if let Ok(mut guard) = callback_slot().write() {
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
    use super::TrayAction;
    use std::sync::Arc;

    pub struct SingleInstanceGuard;

    pub fn acquire_single_instance_or_wake() -> Option<SingleInstanceGuard> {
        Some(SingleInstanceGuard)
    }

    pub struct SystemTrayHandle;

    impl SystemTrayHandle {
        pub fn start(
            _initial_allow_incoming: bool,
            _on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
        ) -> Option<Self> {
            None
        }

        pub fn set_allow_incoming(&self, _enabled: bool) {}
    }
}

pub use imp::{acquire_single_instance_or_wake, SystemTrayHandle};
