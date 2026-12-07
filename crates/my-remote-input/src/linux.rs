//! Linux X11 原生键鼠注入器（运行时 `dlopen("libX11.so.6")` + `dlopen("libXtst.so.6")`，
//! 零编译期 `libx11-dev` / `libxtst-dev` 头文件依赖，支持绝对坐标移动、多按键、精细滚轮与完整程序员快捷键映射）

use my_remote_proto::{LogicalKey, MouseButton};

/// 将协议 `MouseButton` 映射为 X11 标准按键编号
pub fn mouse_button_to_x11(button: MouseButton) -> u32 {
    match button {
        MouseButton::Left => 1,
        MouseButton::Middle => 2,
        MouseButton::Right => 3,
        MouseButton::Back => 8,
        MouseButton::Forward => 9,
    }
}

/// 将跨平台 `LogicalKey` 映射为 X11 KeySym（与 `keyboard.rs` 中的 PS/2 Set-1 Raw 编码表完全对齐）
pub fn logical_key_to_x11_keysym(key: LogicalKey) -> Option<u64> {
    match key {
        LogicalKey::Char(ch) => {
            if ch.is_ascii() && !ch.is_ascii_control() {
                // X11 Latin-1 KeySym 与 ASCII 可打印码位 1:1 对应；字母统一转小写以便按当前 Shift/CapsLock 状态生效
                let mapped = if ch.is_ascii_uppercase() {
                    ch.to_ascii_lowercase()
                } else {
                    ch
                };
                Some(u64::from(mapped as u32))
            } else if !ch.is_control() {
                // Unicode KeySym 规范：0x01000000 | Unicode 码点
                Some(0x0100_0000 | u64::from(ch as u32))
            } else {
                None
            }
        }
        LogicalKey::Enter => Some(0xFF0D),
        LogicalKey::Tab => Some(0xFF09),
        LogicalKey::Escape => Some(0xFF1B),
        LogicalKey::Backspace => Some(0xFF08),
        LogicalKey::Delete => Some(0xFFFF),
        LogicalKey::Space => Some(0x0020),
        LogicalKey::Home => Some(0xFF50),
        LogicalKey::ArrowLeft => Some(0xFF51),
        LogicalKey::ArrowUp => Some(0xFF52),
        LogicalKey::ArrowRight => Some(0xFF53),
        LogicalKey::ArrowDown => Some(0xFF54),
        LogicalKey::PageUp => Some(0xFF55),
        LogicalKey::PageDown => Some(0xFF56),
        LogicalKey::End => Some(0xFF57),
        LogicalKey::ShiftLeft => Some(0xFFE1),
        LogicalKey::ShiftRight => Some(0xFFE2),
        LogicalKey::ControlLeft => Some(0xFFE3),
        LogicalKey::ControlRight => Some(0xFFE4),
        LogicalKey::AltLeft => Some(0xFFE9),
        LogicalKey::AltRight => Some(0xFFEA),
        LogicalKey::MetaLeft => Some(0xFFEB),
        LogicalKey::MetaRight => Some(0xFFEC),
        LogicalKey::Function(n) if (1..=24).contains(&n) => Some(0xFFBE + u64::from(n - 1)),
        LogicalKey::Function(_) => None,
        LogicalKey::Raw(sc) => raw_ps2_scancode_to_x11_keysym(sc),
    }
}

fn raw_ps2_scancode_to_x11_keysym(sc: u32) -> Option<u64> {
    match sc {
        0x003A => Some(0xFFE5), // CapsLock
        0xE045 => Some(0xFF7F), // NumLock
        0x0046 => Some(0xFF14), // ScrollLock
        0xE037 => Some(0xFF61), // PrintScreen
        0x0045 => Some(0xFF13), // Pause
        0xE052 => Some(0xFF63), // Insert
        0xE05D => Some(0xFF67), // ContextMenu
        0x0056 => Some(0x003C), // IntlBackslash ('<')
        0x0052 => Some(0xFFB0), // KP_0
        0x004F => Some(0xFFB1), // KP_1
        0x0050 => Some(0xFFB2), // KP_2
        0x0051 => Some(0xFFB3), // KP_3
        0x004B => Some(0xFFB4), // KP_4
        0x004C => Some(0xFFB5), // KP_5
        0x004D => Some(0xFFB6), // KP_6
        0x0047 => Some(0xFFB7), // KP_7
        0x0048 => Some(0xFFB8), // KP_8
        0x0049 => Some(0xFFB9), // KP_9
        0x0053 => Some(0xFFAE), // KP_Decimal
        0x004E => Some(0xFFAB), // KP_Add
        0x004A => Some(0xFFAD), // KP_Subtract
        0x0037 => Some(0xFFAA), // KP_Multiply
        0xE035 => Some(0xFFAF), // KP_Divide
        0xE01C => Some(0xFF8D), // KP_Enter
        _ => None,
    }
}

/// 将 Windows 120 单位滚轮增量平滑折算为 X11 滚轮按键脉冲次数（兼容触控板细粒度滚动，不丢小数余量）
#[derive(Debug, Default)]
pub struct WheelAccumulator {
    rem_x: i32,
    rem_y: i32,
}

impl WheelAccumulator {
    /// 返回 `(x11_button, steps)` 列表：4=上滚、5=下滚、6=左滚、7=右滚
    pub fn push(&mut self, dx: i32, dy: i32) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        if dy != 0 {
            self.rem_y = self.rem_y.saturating_add(dy);
            let ticks = self.rem_y / 120;
            if ticks != 0 {
                self.rem_y -= ticks * 120;
                let btn = if ticks > 0 { 4 } else { 5 };
                out.push((btn, ticks.unsigned_abs().min(32)));
            }
        }
        if dx != 0 {
            self.rem_x = self.rem_x.saturating_add(dx);
            let ticks = self.rem_x / 120;
            if ticks != 0 {
                self.rem_x -= ticks * 120;
                let btn = if ticks < 0 { 6 } else { 7 };
                out.push((btn, ticks.unsigned_abs().min(32)));
            }
        }
        out
    }

    pub fn reset(&mut self) {
        self.rem_x = 0;
        self.rem_y = 0;
    }
}

#[cfg(target_os = "linux")]
mod x11_imp {
    use super::{logical_key_to_x11_keysym, mouse_button_to_x11, WheelAccumulator};
    use crate::{keymap::CoderKeymapTranslator, InputInjector};
    use anyhow::{anyhow, bail, ensure, Result};
    use libloading::Library;
    use my_remote_proto::{DisplayInputArea, InputEvent, KeymapProfile, LogicalKey};
    use std::ffi::{c_char, c_int, c_uint, c_ulong, c_void};

    type FnXOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut c_void;
    type FnXCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnXFlush = unsafe extern "C" fn(*mut c_void) -> c_int;
    type FnXKeysymToKeycode = unsafe extern "C" fn(*mut c_void, c_ulong) -> u8;
    type FnXTestQueryExtension =
        unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int, *mut c_int, *mut c_int) -> c_int;
    type FnXTestFakeMotionEvent =
        unsafe extern "C" fn(*mut c_void, c_int, c_int, c_int, c_ulong) -> c_int;
    type FnXTestFakeButtonEvent =
        unsafe extern "C" fn(*mut c_void, c_uint, c_int, c_ulong) -> c_int;
    type FnXTestFakeKeyEvent = unsafe extern "C" fn(*mut c_void, c_uint, c_int, c_ulong) -> c_int;

    const CURRENT_TIME: c_ulong = 0;

    pub struct LinuxX11Injector {
        _x11_lib: Library,
        _xtst_lib: Library,
        display: *mut c_void,
        fn_close: FnXCloseDisplay,
        fn_flush: FnXFlush,
        fn_keysym_to_keycode: FnXKeysymToKeycode,
        fn_fake_motion: FnXTestFakeMotionEvent,
        fn_fake_button: FnXTestFakeButtonEvent,
        fn_fake_key: FnXTestFakeKeyEvent,
        translator: CoderKeymapTranslator,
        size: (u32, u32),
        releases: Vec<InputEvent>,
        wheel: WheelAccumulator,
    }

    unsafe impl Send for LinuxX11Injector {}

    impl LinuxX11Injector {
        pub fn new(profile: KeymapProfile, size: (u32, u32)) -> Result<Self> {
            unsafe {
                let x11_lib = Library::new("libX11.so.6")
                    .map_err(|e| anyhow!("无法加载 libX11.so.6（当前桌面可能无 X11 会话）: {e}"))?;
                let xtst_lib = Library::new("libXtst.so.6").map_err(|e| {
                    anyhow!("无法加载 libXtst.so.6（请安装 libxtst6 以启用 Linux 远程键鼠控制）: {e}")
                })?;

                let fn_open: FnXOpenDisplay = *x11_lib.get::<FnXOpenDisplay>(b"XOpenDisplay\0")?;
                let fn_close: FnXCloseDisplay =
                    *x11_lib.get::<FnXCloseDisplay>(b"XCloseDisplay\0")?;
                let fn_flush: FnXFlush = *x11_lib.get::<FnXFlush>(b"XFlush\0")?;
                let fn_keysym_to_keycode: FnXKeysymToKeycode =
                    *x11_lib.get::<FnXKeysymToKeycode>(b"XKeysymToKeycode\0")?;

                let fn_query_ext: FnXTestQueryExtension =
                    *xtst_lib.get::<FnXTestQueryExtension>(b"XTestQueryExtension\0")?;
                let fn_fake_motion: FnXTestFakeMotionEvent =
                    *xtst_lib.get::<FnXTestFakeMotionEvent>(b"XTestFakeMotionEvent\0")?;
                let fn_fake_button: FnXTestFakeButtonEvent =
                    *xtst_lib.get::<FnXTestFakeButtonEvent>(b"XTestFakeButtonEvent\0")?;
                let fn_fake_key: FnXTestFakeKeyEvent =
                    *xtst_lib.get::<FnXTestFakeKeyEvent>(b"XTestFakeKeyEvent\0")?;

                let display = fn_open(std::ptr::null());
                if display.is_null() {
                    bail!("XOpenDisplay(NULL) 失败（请确认 DISPLAY / XAUTHORITY 指向活动 X11 会话）");
                }

                let (mut ev_base, mut err_base, mut major, mut minor) = (0, 0, 0, 0);
                if fn_query_ext(
                    display,
                    &mut ev_base,
                    &mut err_base,
                    &mut major,
                    &mut minor,
                ) == 0
                {
                    fn_close(display);
                    bail!("当前 X11 服务未启用 XTest 扩展，无法执行远程键鼠输入");
                }

                Ok(Self {
                    _x11_lib: x11_lib,
                    _xtst_lib: xtst_lib,
                    display,
                    fn_close,
                    fn_flush,
                    fn_keysym_to_keycode,
                    fn_fake_motion,
                    fn_fake_button,
                    fn_fake_key,
                    translator: CoderKeymapTranslator::new(profile),
                    size,
                    releases: Vec::new(),
                    wheel: WheelAccumulator::default(),
                })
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
            self.wheel.reset();
            self.translator.set_profile(self.translator.profile());
            error.map_or(Ok(()), Err)
        }

        fn resolve_keycode(&self, key: LogicalKey) -> Option<u32> {
            let keysym = logical_key_to_x11_keysym(key)?;
            let kc = unsafe { (self.fn_keysym_to_keycode)(self.display, keysym as c_ulong) };
            (kc != 0).then_some(u32::from(kc))
        }

        fn send(&mut self, event: &InputEvent) -> Result<()> {
            match *event {
                InputEvent::MouseMoveAbs { x, y } => {
                    ensure!(
                        x >= 0 && y >= 0 && (x as u32) < self.size.0 && (y as u32) < self.size.1,
                        "鼠标超出采集屏幕"
                    );
                    unsafe {
                        ensure!(
                            (self.fn_fake_motion)(self.display, -1, x, y, CURRENT_TIME) != 0,
                            "XTestFakeMotionEvent 失败"
                        );
                        (self.fn_flush)(self.display);
                    }
                    Ok(())
                }
                InputEvent::MouseMoveOnDisplay { .. } => bail!("副屏坐标需要显示器边界"),
                InputEvent::MouseButton { button, pressed } => {
                    let btn = mouse_button_to_x11(button);
                    unsafe {
                        ensure!(
                            (self.fn_fake_button)(
                                self.display,
                                btn,
                                i32::from(pressed),
                                CURRENT_TIME
                            ) != 0,
                            "XTestFakeButtonEvent 失败"
                        );
                        (self.fn_flush)(self.display);
                    }
                    Ok(())
                }
                InputEvent::MouseWheel { dx, dy } => {
                    let pulses = self.wheel.push(dx, dy);
                    if !pulses.is_empty() {
                        unsafe {
                            for (btn, count) in pulses {
                                for _ in 0..count {
                                    let _ = (self.fn_fake_button)(self.display, btn, 1, CURRENT_TIME);
                                    let _ = (self.fn_fake_button)(self.display, btn, 0, CURRENT_TIME);
                                }
                            }
                            (self.fn_flush)(self.display);
                        }
                    }
                    Ok(())
                }
                InputEvent::Key { key, pressed } => {
                    let Some(keycode) = self.resolve_keycode(key) else {
                        return Ok(());
                    };
                    unsafe {
                        ensure!(
                            (self.fn_fake_key)(
                                self.display,
                                keycode,
                                i32::from(pressed),
                                CURRENT_TIME
                            ) != 0,
                            "XTestFakeKeyEvent 失败"
                        );
                        (self.fn_flush)(self.display);
                    }
                    Ok(())
                }
                InputEvent::ReleaseAll => Ok(()),
            }
        }
    }

    impl InputInjector for LinuxX11Injector {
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
            let (gx, gy) = area.map_pixel(x, y)?;
            unsafe {
                ensure!(
                    (self.fn_fake_motion)(
                        self.display,
                        -1,
                        gx.floor() as c_int,
                        gy.floor() as c_int,
                        CURRENT_TIME
                    ) != 0,
                    "XTestFakeMotionEvent 失败"
                );
                (self.fn_flush)(self.display);
            }
            Ok(())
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

    impl Drop for LinuxX11Injector {
        fn drop(&mut self) {
            let _ = self.release_all();
            if !self.display.is_null() {
                unsafe {
                    (self.fn_close)(self.display);
                }
                self.display = std::ptr::null_mut();
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use x11_imp::LinuxX11Injector;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x11_keysym_mapping_covers_letters_modifiers_functions_and_numpad() {
        assert_eq!(logical_key_to_x11_keysym(LogicalKey::Char('a')), Some(0x61));
        assert_eq!(logical_key_to_x11_keysym(LogicalKey::Char('A')), Some(0x61));
        assert_eq!(logical_key_to_x11_keysym(LogicalKey::Char('/')), Some(0x2F));
        assert_eq!(logical_key_to_x11_keysym(LogicalKey::Enter), Some(0xFF0D));
        assert_eq!(logical_key_to_x11_keysym(LogicalKey::ControlLeft), Some(0xFFE3));
        assert_eq!(logical_key_to_x11_keysym(LogicalKey::MetaLeft), Some(0xFFEB));
        assert_eq!(logical_key_to_x11_keysym(LogicalKey::Function(1)), Some(0xFFBE));
        assert_eq!(logical_key_to_x11_keysym(LogicalKey::Function(12)), Some(0xFFC9));
        assert_eq!(logical_key_to_x11_keysym(LogicalKey::Raw(0x003A)), Some(0xFFE5)); // CapsLock
        assert_eq!(logical_key_to_x11_keysym(LogicalKey::Raw(0xE052)), Some(0xFF63)); // Insert
        assert_eq!(logical_key_to_x11_keysym(LogicalKey::Raw(0xE01C)), Some(0xFF8D)); // KP_Enter
    }

    #[test]
    fn x11_mouse_and_wheel_accumulator_preserve_fractional_detents() {
        assert_eq!(mouse_button_to_x11(MouseButton::Left), 1);
        assert_eq!(mouse_button_to_x11(MouseButton::Middle), 2);
        assert_eq!(mouse_button_to_x11(MouseButton::Right), 3);
        assert_eq!(mouse_button_to_x11(MouseButton::Back), 8);
        assert_eq!(mouse_button_to_x11(MouseButton::Forward), 9);

        let mut acc = WheelAccumulator::default();
        // 两次 60 单位平滑滚动累加满 120 才触发 1 次向上滚动 (button 4)
        assert!(acc.push(0, 60).is_empty());
        assert_eq!(acc.push(0, 60), vec![(4, 1)]);
        // 向下滚动 240 -> 2 次 button 5；向右滚动 120 -> 1 次 button 7
        assert_eq!(acc.push(120, -240), vec![(5, 2), (7, 1)]);
    }
}
