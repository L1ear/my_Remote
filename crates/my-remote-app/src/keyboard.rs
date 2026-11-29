//! 跨平台统一物理键 -> LogicalKey 映射（消除 Win/macOS/Linux 裸扫描码差异，确保 F1~F24 与程序员快捷键准确送达）

use my_remote_proto::LogicalKey;
use winit::keyboard::{KeyCode, PhysicalKey};

#[cfg(windows)]
use winit::platform::scancode::PhysicalKeyExtScancode;

/// 将 `winit` 的跨平台 `PhysicalKey` 转换为协议标准 `LogicalKey`：
/// - 字母、数字、常见符号、修饰键、方向/导航键与 `F1`~`F24` 均转为语义 `LogicalKey`（使跨系统 `CoderKeymapTranslator` 生效，且不受本机平台扫描码差异影响）；
/// - 其余功能/小键盘键统一映射为标准 Windows PS/2 Set-1 扫描码 (`LogicalKey::Raw`)。
pub fn physical_key_to_logical(physical: PhysicalKey) -> Option<LogicalKey> {
    use KeyCode as K;
    use LogicalKey as L;

    let code = match physical {
        PhysicalKey::Code(c) => c,
        PhysicalKey::Unidentified(_) => {
            #[cfg(windows)]
            {
                return physical.to_scancode().map(L::Raw);
            }
            #[cfg(not(windows))]
            {
                return None;
            }
        }
    };

    let mapped = match code {
        // 字母键（统一小写字符，由被控端按当前 Shift/CapsLock/布局与快捷键映射处理）
        K::KeyA => L::Char('a'),
        K::KeyB => L::Char('b'),
        K::KeyC => L::Char('c'),
        K::KeyD => L::Char('d'),
        K::KeyE => L::Char('e'),
        K::KeyF => L::Char('f'),
        K::KeyG => L::Char('g'),
        K::KeyH => L::Char('h'),
        K::KeyI => L::Char('i'),
        K::KeyJ => L::Char('j'),
        K::KeyK => L::Char('k'),
        K::KeyL => L::Char('l'),
        K::KeyM => L::Char('m'),
        K::KeyN => L::Char('n'),
        K::KeyO => L::Char('o'),
        K::KeyP => L::Char('p'),
        K::KeyQ => L::Char('q'),
        K::KeyR => L::Char('r'),
        K::KeyS => L::Char('s'),
        K::KeyT => L::Char('t'),
        K::KeyU => L::Char('u'),
        K::KeyV => L::Char('v'),
        K::KeyW => L::Char('w'),
        K::KeyX => L::Char('x'),
        K::KeyY => L::Char('y'),
        K::KeyZ => L::Char('z'),

        // 主键盘数字键
        K::Digit0 => L::Char('0'),
        K::Digit1 => L::Char('1'),
        K::Digit2 => L::Char('2'),
        K::Digit3 => L::Char('3'),
        K::Digit4 => L::Char('4'),
        K::Digit5 => L::Char('5'),
        K::Digit6 => L::Char('6'),
        K::Digit7 => L::Char('7'),
        K::Digit8 => L::Char('8'),
        K::Digit9 => L::Char('9'),

        // 常见标点键
        K::Minus => L::Char('-'),
        K::Equal => L::Char('='),
        K::BracketLeft => L::Char('['),
        K::BracketRight => L::Char(']'),
        K::Backslash => L::Char('\\'),
        K::Semicolon => L::Char(';'),
        K::Quote => L::Char('\''),
        K::Backquote => L::Char('`'),
        K::Comma => L::Char(','),
        K::Period => L::Char('.'),
        K::Slash => L::Char('/'),

        // 编辑与控制键
        K::Enter => L::Enter,
        K::Tab => L::Tab,
        K::Escape => L::Escape,
        K::Backspace => L::Backspace,
        K::Delete => L::Delete,
        K::Space => L::Space,

        // 方向与导航键
        K::ArrowUp => L::ArrowUp,
        K::ArrowDown => L::ArrowDown,
        K::ArrowLeft => L::ArrowLeft,
        K::ArrowRight => L::ArrowRight,
        K::Home => L::Home,
        K::End => L::End,
        K::PageUp => L::PageUp,
        K::PageDown => L::PageDown,

        // 修饰键
        K::ShiftLeft => L::ShiftLeft,
        K::ShiftRight => L::ShiftRight,
        K::ControlLeft => L::ControlLeft,
        K::ControlRight => L::ControlRight,
        K::AltLeft => L::AltLeft,
        K::AltRight => L::AltRight,
        K::SuperLeft => L::MetaLeft,
        K::SuperRight => L::MetaRight,

        // 功能键 F1..=F24
        K::F1 => L::Function(1),
        K::F2 => L::Function(2),
        K::F3 => L::Function(3),
        K::F4 => L::Function(4),
        K::F5 => L::Function(5),
        K::F6 => L::Function(6),
        K::F7 => L::Function(7),
        K::F8 => L::Function(8),
        K::F9 => L::Function(9),
        K::F10 => L::Function(10),
        K::F11 => L::Function(11),
        K::F12 => L::Function(12),
        K::F13 => L::Function(13),
        K::F14 => L::Function(14),
        K::F15 => L::Function(15),
        K::F16 => L::Function(16),
        K::F17 => L::Function(17),
        K::F18 => L::Function(18),
        K::F19 => L::Function(19),
        K::F20 => L::Function(20),
        K::F21 => L::Function(21),
        K::F22 => L::Function(22),
        K::F23 => L::Function(23),
        K::F24 => L::Function(24),

        // 其余键映射为标准 PS/2 Set-1 扫描码（跨平台统一，Windows SendInput 原生识别）
        K::CapsLock => L::Raw(0x003A),
        K::NumLock => L::Raw(0xE045),
        K::ScrollLock => L::Raw(0x0046),
        K::PrintScreen => L::Raw(0xE037),
        K::Pause => L::Raw(0x0045),
        K::Insert => L::Raw(0xE052),
        K::ContextMenu => L::Raw(0xE05D),
        K::IntlBackslash => L::Raw(0x0056),

        // 小键盘
        K::Numpad0 => L::Raw(0x0052),
        K::Numpad1 => L::Raw(0x004F),
        K::Numpad2 => L::Raw(0x0050),
        K::Numpad3 => L::Raw(0x0051),
        K::Numpad4 => L::Raw(0x004B),
        K::Numpad5 => L::Raw(0x004C),
        K::Numpad6 => L::Raw(0x004D),
        K::Numpad7 => L::Raw(0x0047),
        K::Numpad8 => L::Raw(0x0048),
        K::Numpad9 => L::Raw(0x0049),
        K::NumpadDecimal => L::Raw(0x0053),
        K::NumpadAdd => L::Raw(0x004E),
        K::NumpadSubtract => L::Raw(0x004A),
        K::NumpadMultiply => L::Raw(0x0037),
        K::NumpadDivide => L::Raw(0xE035),
        K::NumpadEnter => L::Raw(0xE01C),

        _ => {
            #[cfg(windows)]
            {
                return physical.to_scancode().map(L::Raw);
            }
            #[cfg(not(windows))]
            {
                return None;
            }
        }
    };

    Some(mapped)
}

/// 将 Windows `WH_KEYBOARD_LL` 回调的 `(vk_code, scan_code, extended)` 转换为协议 `LogicalKey`
#[cfg(windows)]
pub fn win_vk_to_logical(vk_code: u32, scan_code: u32, extended: bool) -> Option<LogicalKey> {
    use LogicalKey as L;

    let mapped = match vk_code {
        // A-Z
        0x41..=0x5A => L::Char(((vk_code as u8) + 32) as char),
        // 0-9
        0x30..=0x39 => L::Char(vk_code as u8 as char),
        // F1-F24
        0x70..=0x87 => L::Function((vk_code - 0x70 + 1) as u8),

        // 标点
        0xBD => L::Char('-'),
        0xBB => L::Char('='),
        0xDB => L::Char('['),
        0xDD => L::Char(']'),
        0xDC => L::Char('\\'),
        0xBA => L::Char(';'),
        0xDE => L::Char('\''),
        0xC0 => L::Char('`'),
        0xBC => L::Char(','),
        0xBE => L::Char('.'),
        0xBF => L::Char('/'),

        // 控制与导航
        0x0D => {
            if extended {
                L::Raw(0xE01C)
            } else {
                L::Enter
            }
        }
        0x09 => L::Tab,
        0x1B => L::Escape,
        0x08 => L::Backspace,
        0x2E => L::Delete,
        0x20 => L::Space,
        0x26 => L::ArrowUp,
        0x28 => L::ArrowDown,
        0x25 => L::ArrowLeft,
        0x27 => L::ArrowRight,
        0x24 => L::Home,
        0x23 => L::End,
        0x21 => L::PageUp,
        0x22 => L::PageDown,

        // 修饰键（WH_KEYBOARD_LL 会给出左右区分的 VK_L*/VK_R*；同时兜底通用 VK_*）
        0xA0 | 0x10 => L::ShiftLeft,
        0xA1 => L::ShiftRight,
        0xA2 | 0x11 => L::ControlLeft,
        0xA3 => L::ControlRight,
        0xA4 | 0x12 => L::AltLeft,
        0xA5 => L::AltRight,
        0x5B => L::MetaLeft,
        0x5C => L::MetaRight,

        // 特殊功能键
        0x14 => L::Raw(0x003A), // CapsLock
        0x90 => L::Raw(0xE045), // NumLock
        0x91 => L::Raw(0x0046), // ScrollLock
        0x2C => L::Raw(0xE037), // PrintScreen
        0x13 => L::Raw(0x0045), // Pause
        0x03 => L::Raw(0xE046), // Ctrl+Break (VK_CANCEL)
        0x2D => L::Raw(0xE052), // Insert
        0x5D => L::Raw(0xE05D), // ContextMenu
        0xE2 => L::Raw(0x0056), // ISO IntlBackslash (VK_OEM_102)

        // 小键盘（显式映射，避免依赖扫描码通配分支）
        0x60 => L::Raw(0x0052), // Numpad0
        0x61 => L::Raw(0x004F), // Numpad1
        0x62 => L::Raw(0x0050), // Numpad2
        0x63 => L::Raw(0x0051), // Numpad3
        0x64 => L::Raw(0x004B), // Numpad4
        0x65 | 0x0C => L::Raw(0x004C), // Numpad5 / VK_CLEAR
        0x66 => L::Raw(0x004D), // Numpad6
        0x67 => L::Raw(0x0047), // Numpad7
        0x68 => L::Raw(0x0048), // Numpad8
        0x69 => L::Raw(0x0049), // Numpad9
        0x6A => L::Raw(0x0037), // NumpadMultiply
        0x6B => L::Raw(0x004E), // NumpadAdd
        0x6D => L::Raw(0x004A), // NumpadSubtract
        0x6E => L::Raw(0x0053), // NumpadDecimal
        0x6F => L::Raw(0xE035), // NumpadDivide

        // 本机多媒体、音量、浏览器、电源休眠键：强制返回 None 保留给本机系统处理
        0x5F | 0xA6..=0xB7 => return None,

        _ => {
            let low = scan_code & 0xFF;
            if low == 0 {
                return None;
            }
            let code = if extended { 0xE000 | low } else { low };
            L::Raw(code)
        }
    };

    Some(mapped)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_function_keys_and_shortcuts_consistently() {
        assert_eq!(
            physical_key_to_logical(PhysicalKey::Code(KeyCode::F1)),
            Some(LogicalKey::Function(1))
        );
        assert_eq!(
            physical_key_to_logical(PhysicalKey::Code(KeyCode::F2)),
            Some(LogicalKey::Function(2))
        );
        assert_eq!(
            physical_key_to_logical(PhysicalKey::Code(KeyCode::F12)),
            Some(LogicalKey::Function(12))
        );
        assert_eq!(
            physical_key_to_logical(PhysicalKey::Code(KeyCode::KeyC)),
            Some(LogicalKey::Char('c'))
        );
        assert_eq!(
            physical_key_to_logical(PhysicalKey::Code(KeyCode::SuperLeft)),
            Some(LogicalKey::MetaLeft)
        );
        assert_eq!(
            physical_key_to_logical(PhysicalKey::Code(KeyCode::ControlLeft)),
            Some(LogicalKey::ControlLeft)
        );
    }

    #[cfg(windows)]
    #[test]
    fn maps_win_ll_hook_vk_codes_consistently() {
        assert_eq!(win_vk_to_logical(0x70, 0x3B, false), Some(LogicalKey::Function(1)));
        assert_eq!(win_vk_to_logical(0x71, 0x3C, false), Some(LogicalKey::Function(2)));
        assert_eq!(win_vk_to_logical(0x43, 0x2E, false), Some(LogicalKey::Char('c')));
        assert_eq!(win_vk_to_logical(0x5B, 0x5B, true), Some(LogicalKey::MetaLeft));
        assert_eq!(win_vk_to_logical(0x0D, 0x1C, false), Some(LogicalKey::Enter));
        assert_eq!(win_vk_to_logical(0x0D, 0x1C, true), Some(LogicalKey::Raw(0xE01C)));
        assert_eq!(win_vk_to_logical(0x60, 0x52, false), Some(LogicalKey::Raw(0x0052)));
        assert_eq!(win_vk_to_logical(0x6F, 0x35, true), Some(LogicalKey::Raw(0xE035)));
        // 音量/媒体/休眠键必须返回 None 留给本机处理（即使携带非零扫描码）
        assert_eq!(win_vk_to_logical(0xAD, 0x20, true), None); // VK_VOLUME_MUTE
        assert_eq!(win_vk_to_logical(0xAE, 0x2E, true), None); // VK_VOLUME_DOWN
        assert_eq!(win_vk_to_logical(0xAF, 0x30, true), None); // VK_VOLUME_UP
        assert_eq!(win_vk_to_logical(0xB3, 0x22, true), None); // VK_MEDIA_PLAY_PAUSE
        assert_eq!(win_vk_to_logical(0x5F, 0x5F, true), None); // VK_SLEEP
    }
}
