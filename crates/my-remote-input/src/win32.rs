use crate::{keymap::CoderKeymapTranslator, InputInjector};
use anyhow::{bail, ensure, Result};
use my_remote_proto::{DisplayInputArea, InputEvent, KeymapProfile, LogicalKey, MouseButton};
use std::ffi::c_void;
use std::time::{Duration, Instant};
use windows::core::{s, w};
use windows::Win32::Foundation::{FreeLibrary, HANDLE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*};

const DESKTOP_INTERACTIVE_ACCESS: u32 = 0x01FF;
/// 远控注入输入专属签名（`"LUCI"`），供被控端隐私屏保低级钩子精确放行远程输入并拦截本地物理误触
pub const LUCIDESK_INJECTED_EXTRA_INFO: usize = 0x4C55_4349;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputDesktopSync {
    Matched,
    Switched,
    ThreadBusy,
}

fn sync_input_thread_desktop_detailed() -> Option<InputDesktopSync> {
    unsafe {
        let input_desk = OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(DESKTOP_INTERACTIVE_ACCESS),
        )
        .ok()?;
        let input_name = desktop_name(input_desk).unwrap_or_default();
        let cur_name = GetThreadDesktop(GetCurrentThreadId())
            .ok()
            .and_then(desktop_name)
            .unwrap_or_default();
        let result = if input_name.is_empty() || input_name.eq_ignore_ascii_case(&cur_name) {
            InputDesktopSync::Matched
        } else {
            match SetThreadDesktop(input_desk) {
                Ok(()) => InputDesktopSync::Switched,
                Err(e) => {
                    tracing::warn!(
                        "输入线程 SetThreadDesktop('{}' -> '{}') 失败 ({e:?})，需重建纯净输入线程",
                        if cur_name.is_empty() { "?" } else { &cur_name },
                        input_name
                    );
                    InputDesktopSync::ThreadBusy
                }
            }
        };
        let _ = CloseDesktop(input_desk);
        Some(result)
    }
}

/// 将当前输入线程动态切入活动输入桌面（支持 `Default` ↔ `Winlogon` 锁屏/UAC 穿透）
pub fn sync_input_thread_desktop() -> bool {
    matches!(
        sync_input_thread_desktop_detailed(),
        Some(InputDesktopSync::Switched)
    )
}

/// 唤醒可能已息屏/休眠的 Windows 显示器（连入锁屏或 DPMS 息屏主机时立即亮屏）：
/// 桌面切换与微位移脉冲在独立一次性 OS 线程中执行，绝不污染调用方（如 Tokio 阻塞池）的线程桌面绑定！
pub fn wake_display() {
    unsafe {
        let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
    }
    if let Ok(handle) = std::thread::Builder::new()
        .name("lucidesk-win-wake".to_string())
        .spawn(|| {
            let _ = sync_input_thread_desktop_detailed();
            // 发送净位移为 0 的 ±1px 相对微位移，可靠重置 Windows 空闲息屏计时器（0 位移部分显卡驱动会忽略）
            let _ = mouse(MOUSEEVENTF_MOVE, 1, 0, 0);
            let _ = mouse(MOUSEEVENTF_MOVE, -1, 0, 0);
        })
    {
        let _ = handle.join();
    }
}

/// RAII 保持远控期间显示器不自动息屏，断开连接自动恢复系统默认电源策略
pub struct DisplayAwakeGuard;

impl DisplayAwakeGuard {
    pub fn acquire() -> Self {
        unsafe {
            let _ = SetThreadExecutionState(
                ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED,
            );
        }
        Self
    }
}

impl Drop for DisplayAwakeGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

/// 触发 Windows 原生安全注意序列 (`Ctrl+Alt+Del`)，需运行在 `LocalSystem` 系统服务模式下
pub fn send_secure_attention_sequence() -> Result<()> {
    type SendSasFn = unsafe extern "system" fn(i32);
    unsafe {
        let module = LoadLibraryW(w!("sas.dll"))
            .map_err(|e| anyhow::anyhow!("无法加载 sas.dll（需 Windows Vista+ 环境）: {e}"))?;
        let proc = GetProcAddress(module, s!("SendSAS"));
        let res = match proc {
            Some(f) => {
                let send_sas: SendSasFn = std::mem::transmute(f);
                // FALSE (0) = 由 SYSTEM 服务进程调用，系统允许直接触发 SAS (Ctrl+Alt+Del)
                send_sas(0);
                Ok(())
            }
            None => Err(anyhow::anyhow!("sas.dll 中未找到 SendSAS 导出符号")),
        };
        let _ = FreeLibrary(module);
        res
    }
}

pub struct WindowsInjector {
    translator: CoderKeymapTranslator,
    size: (u32, u32),
    releases: Vec<InputEvent>,
    last_desktop_sync: Instant,
    desktop_tainted: bool,
}

impl WindowsInjector {
    pub fn new(profile: KeymapProfile, size: (u32, u32)) -> Self {
        let desktop_tainted =
            sync_input_thread_desktop_detailed() == Some(InputDesktopSync::ThreadBusy);
        Self {
            translator: CoderKeymapTranslator::new(profile),
            size,
            releases: Vec::new(),
            last_desktop_sync: Instant::now(),
            desktop_tainted,
        }
    }

    pub fn is_desktop_tainted(&self) -> bool {
        self.desktop_tainted
    }

    fn maybe_sync_desktop(&mut self) {
        if self.last_desktop_sync.elapsed() >= Duration::from_millis(80) {
            if sync_input_thread_desktop_detailed() == Some(InputDesktopSync::ThreadBusy) {
                self.desktop_tainted = true;
            }
            self.last_desktop_sync = Instant::now();
        }
    }

    fn release_all(&mut self) -> Result<()> {
        let mut error = None;
        for event in self.releases.clone().into_iter().rev() {
            match self.send(&event) {
                Ok(()) => self.releases.retain(|e| *e != event),
                Err(e) => error = Some(e),
            }
        }
        self.translator.set_profile(self.translator.profile());
        error.map_or(Ok(()), Err)
    }

    fn send(&self, event: &InputEvent) -> Result<()> {
        match *event {
            InputEvent::MouseMoveAbs { x, y } => {
                ensure!(
                    x >= 0 && y >= 0 && (x as u32) < self.size.0 && (y as u32) < self.size.1,
                    "鼠标超出采集屏幕"
                );
                move_pointer(x, y)
            }
            InputEvent::MouseMoveOnDisplay { .. } => anyhow::bail!("副屏坐标需要显示器边界"),
            InputEvent::MouseButton { button, pressed } => {
                let (down, up, data) = match button {
                    MouseButton::Left => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                    MouseButton::Right => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                    MouseButton::Middle => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                    MouseButton::Back => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
                    MouseButton::Forward => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
                };
                mouse(if pressed { down } else { up }, 0, 0, data)
            }
            InputEvent::MouseWheel { dx, dy } => {
                if dy != 0 {
                    mouse(MOUSEEVENTF_WHEEL, 0, 0, dy as u32)?;
                }
                if dx != 0 {
                    mouse(MOUSEEVENTF_HWHEEL, 0, 0, dx as u32)?;
                }
                Ok(())
            }
            InputEvent::Key { key, pressed } => {
                let mut ki = match (keyboard(key), key) {
                    (Ok(ki), _) => ki,
                    (Err(_), LogicalKey::Char(ch)) if !ch.is_ascii() && !ch.is_control() => {
                        return if pressed { send_unicode(ch) } else { Ok(()) };
                    }
                    (Err(error), _) => return Err(error),
                };
                if !pressed {
                    ki.dwFlags |= KEYEVENTF_KEYUP;
                }
                send(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 { ki },
                })
            }
            InputEvent::ReleaseAll => Ok(()),
        }
    }
}

impl InputInjector for WindowsInjector {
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
        self.maybe_sync_desktop();
        let (x, y) = area.map_pixel(x, y)?;
        move_pointer(x.floor() as i32, y.floor() as i32)
    }

    fn inject(&mut self, event: InputEvent) -> Result<()> {
        self.maybe_sync_desktop();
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

impl Drop for WindowsInjector {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

fn move_pointer(x: i32, y: i32) -> Result<()> {
    let (left, top, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    ensure!(width > 0 && height > 0, "无可用桌面");
    mouse(
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        absolute(x, left, width),
        absolute(y, top, height),
        0,
    )
}

// Aim at the pixel centre, including on virtual desktops with a negative origin.
fn absolute(pixel: i32, origin: i32, span: i32) -> i32 {
    (((i64::from(pixel) - i64::from(origin)) * 65536 + 32768) / i64::from(span)).clamp(0, 65535)
        as i32
}

fn send(input: INPUT) -> Result<()> {
    if unsafe { SendInput(&[input], size_of::<INPUT>() as i32) } == 1 {
        return Ok(());
    }
    // 若刚好遇上桌面切入 Winlogon (锁屏/UAC)，立即把当前输入线程切入活动输入桌面并重试一次！
    if sync_input_thread_desktop()
        && unsafe { SendInput(&[input], size_of::<INPUT>() as i32) } == 1
    {
        return Ok(());
    }
    bail!(
        "SendInput 失败（请检查目标窗口权限及桌面锁定状态）: {}",
        std::io::Error::last_os_error()
    );
}

fn mouse(flags: MOUSE_EVENT_FLAGS, dx: i32, dy: i32, data: u32) -> Result<()> {
    let mi = MOUSEINPUT {
        dwFlags: flags,
        dx,
        dy,
        mouseData: data,
        dwExtraInfo: LUCIDESK_INJECTED_EXTRA_INFO,
        ..Default::default()
    };
    send(INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi },
    })
}

fn send_unicode(ch: char) -> Result<()> {
    let mut utf16 = [0; 2];
    for &unit in ch.encode_utf16(&mut utf16).iter() {
        for flags in [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP] {
            let ki = KEYBDINPUT {
                wScan: unit,
                dwFlags: flags,
                dwExtraInfo: LUCIDESK_INJECTED_EXTRA_INFO,
                ..Default::default()
            };
            send(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 { ki },
            })?;
        }
    }
    Ok(())
}

fn keyboard(key: LogicalKey) -> Result<KEYBDINPUT> {
    use LogicalKey::*;
    let mut ki = KEYBDINPUT {
        dwExtraInfo: LUCIDESK_INJECTED_EXTRA_INFO,
        ..Default::default()
    };
    if let Raw(scan) = key {
        if scan == 0x0045 {
            ki.wVk = VK_PAUSE;
            return Ok(ki);
        }
        ensure!(
            scan > 0 && scan & 0xff != 0 && matches!(scan >> 8, 0 | 0xe0),
            "无效 Windows 扫描码"
        );
        ki.wScan = (scan & 0xff) as u16;
        ki.dwFlags = KEYEVENTF_SCANCODE;
        if scan >> 8 == 0xe0 {
            ki.dwFlags |= KEYEVENTF_EXTENDEDKEY;
        }
        return Ok(ki);
    }
    // Alt / Tab 在全键盘布局下均对应固定 PS/2 Set-1 硬件扫描码（0x38 / 0xE038 / 0x0F）；
    // 使用 KEYEVENTF_SCANCODE 注入可让 Windows 11 底层输入栈按物理键盘路径处理 Alt+Tab 任务切换器，避免纯 VK 路径误落菜单焦点。
    match key {
        AltLeft => {
            ki.wScan = 0x38;
            ki.dwFlags = KEYEVENTF_SCANCODE;
            return Ok(ki);
        }
        AltRight => {
            ki.wScan = 0x38;
            ki.dwFlags = KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY;
            return Ok(ki);
        }
        Tab => {
            ki.wScan = 0x0F;
            ki.dwFlags = KEYEVENTF_SCANCODE;
            return Ok(ki);
        }
        _ => {}
    }
    ki.wVk = match key {
        Char(ch) if ch.is_ascii_alphanumeric() => VIRTUAL_KEY(ch.to_ascii_uppercase() as u16),
        Char(ch) => {
            ensure!(ch as u32 <= u16::MAX as u32, "字符超出键盘布局");
            let code = unsafe { VkKeyScanW(ch as u16) };
            ensure!(code != -1, "当前键盘布局没有对应键位");
            VIRTUAL_KEY((code & 255) as u16)
        }
        Enter => VK_RETURN,
        Tab => VK_TAB,
        Escape => VK_ESCAPE,
        Backspace => VK_BACK,
        Delete => VK_DELETE,
        Space => VK_SPACE,
        ArrowUp => VK_UP,
        ArrowDown => VK_DOWN,
        ArrowLeft => VK_LEFT,
        ArrowRight => VK_RIGHT,
        Home => VK_HOME,
        End => VK_END,
        PageUp => VK_PRIOR,
        PageDown => VK_NEXT,
        ShiftLeft => VK_LSHIFT,
        ShiftRight => VK_RSHIFT,
        ControlLeft => VK_LCONTROL,
        ControlRight => VK_RCONTROL,
        AltLeft => VK_LMENU,
        AltRight => VK_RMENU,
        MetaLeft => VK_LWIN,
        MetaRight => VK_RWIN,
        Function(n @ 1..=24) => VIRTUAL_KEY(VK_F1.0 + u16::from(n) - 1),
        _ => bail!("不支持的键位"),
    };
    // 同时填充硬件扫描码（不置 KEYEVENTF_SCANCODE），兼顾依赖 wVk 的常规热键与读取 lParam 扫描码的应用
    let mapped_scan = unsafe { MapVirtualKeyW(u32::from(ki.wVk.0), MAPVK_VK_TO_VSC) };
    if mapped_scan != 0 {
        ki.wScan = (mapped_scan & 0xff) as u16;
    }
    if matches!(
        key,
        ControlRight
            | AltRight
            | MetaLeft
            | MetaRight
            | ArrowLeft
            | ArrowRight
            | ArrowUp
            | ArrowDown
            | Home
            | End
            | Delete
            | PageUp
            | PageDown
    ) {
        ki.dwFlags |= KEYEVENTF_EXTENDEDKEY;
    }
    Ok(ki)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn negative_origin_and_extended_keys() {
        for x in [0, 1, 100, 3839] {
            assert_eq!(absolute(x, -1920, 5760) * 5760 / 65536 - 1920, x);
        }
        let right = keyboard(LogicalKey::Raw(0xe01d)).unwrap();
        assert_eq!(right.wScan, 0x1d);
        assert!(right.dwFlags.contains(KEYEVENTF_EXTENDEDKEY));
    }

    #[test]
    fn alt_and_tab_use_hardware_scancode_for_windows_task_switcher() {
        let lalt = keyboard(LogicalKey::AltLeft).unwrap();
        assert_eq!(lalt.wVk.0, 0);
        assert_eq!(lalt.wScan, 0x38);
        assert_eq!(lalt.dwFlags, KEYEVENTF_SCANCODE);

        let ralt = keyboard(LogicalKey::AltRight).unwrap();
        assert_eq!(ralt.wVk.0, 0);
        assert_eq!(ralt.wScan, 0x38);
        assert_eq!(ralt.dwFlags, KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY);

        let tab = keyboard(LogicalKey::Tab).unwrap();
        assert_eq!(tab.wVk.0, 0);
        assert_eq!(tab.wScan, 0x0F);
        assert_eq!(tab.dwFlags, KEYEVENTF_SCANCODE);
    }
}
