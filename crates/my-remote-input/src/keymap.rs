//! 跨系统程序员快捷键智能映射器（解决 Mac ↔ Win/Linux 互控写代码最痛的 Cmd/Ctrl 冲突）
//!
//! 例如在 `MacToWinLinuxCoder` 模式下：
//! - Mac 按 `Cmd + C / V / X / Z / A / S / F / W / T / P` -> 自动转为 Win/Linux 的 `Ctrl + ...`
//! - Mac 按 `Ctrl + C / D / Z`（终端中断/挂起） -> **原样透传 `Ctrl + C`**，绝不打架！
//! - 严格追踪按键按下/抬起状态表，杜绝修饰键“卡死”。

use my_remote_proto::{InputEvent, KeymapProfile, LogicalKey};
use std::collections::HashSet;

pub struct CoderKeymapTranslator {
    profile: KeymapProfile,
    meta_down: bool,
    ctrl_down: bool,
    synthesized_ctrl_for_meta: bool,
    meta_used_with_other_key: bool,
    active_mapped_keys: HashSet<LogicalKey>,
}

impl CoderKeymapTranslator {
    pub fn new(profile: KeymapProfile) -> Self {
        Self {
            profile,
            meta_down: false,
            ctrl_down: false,
            synthesized_ctrl_for_meta: false,
            meta_used_with_other_key: false,
            active_mapped_keys: HashSet::new(),
        }
    }

    pub fn set_profile(&mut self, profile: KeymapProfile) {
        self.profile = profile;
        self.meta_down = false;
        self.ctrl_down = false;
        self.synthesized_ctrl_for_meta = false;
        self.meta_used_with_other_key = false;
        self.active_mapped_keys.clear();
    }

    pub fn profile(&self) -> KeymapProfile {
        self.profile
    }

    /// 将来自控制端的输入事件翻译为被控端应执行的一组原生事件
    pub fn translate(&mut self, event: InputEvent) -> Vec<InputEvent> {
        let InputEvent::Key { key, pressed } = event else {
            return vec![event];
        };

        match self.profile {
            KeymapProfile::Native => vec![InputEvent::Key { key, pressed }],
            KeymapProfile::MacToWinLinuxCoder => self.translate_mac_to_win_linux(key, pressed),
            KeymapProfile::WinLinuxToMacCoder => self.translate_win_linux_to_mac(key, pressed),
        }
    }

    fn is_editor_shortcut_key(key: LogicalKey) -> bool {
        matches!(
            key,
            LogicalKey::Char(
                'a' | 'A'
                    | 'b'
                    | 'B'
                    | 'c'
                    | 'C'
                    | 'd'
                    | 'D'
                    | 'e'
                    | 'E'
                    | 'f'
                    | 'F'
                    | 'g'
                    | 'G'
                    | 'h'
                    | 'H'
                    | 'i'
                    | 'I'
                    | 'j'
                    | 'J'
                    | 'k'
                    | 'K'
                    | 'l'
                    | 'L'
                    | 'n'
                    | 'N'
                    | 'o'
                    | 'O'
                    | 'p'
                    | 'P'
                    | 'r'
                    | 'R'
                    | 's'
                    | 'S'
                    | 't'
                    | 'T'
                    | 'u'
                    | 'U'
                    | 'v'
                    | 'V'
                    | 'w'
                    | 'W'
                    | 'x'
                    | 'X'
                    | 'y'
                    | 'Y'
                    | 'z'
                    | 'Z'
                    | '1'..='9'
                    | '/'
                    | '['
                    | ']'
            ) | LogicalKey::Enter
        )
    }

    fn translate_mac_to_win_linux(&mut self, key: LogicalKey, pressed: bool) -> Vec<InputEvent> {
        let mut out = Vec::new();

        match key {
            LogicalKey::MetaLeft | LogicalKey::MetaRight => {
                if pressed {
                    if !self.meta_down {
                        self.meta_used_with_other_key = false;
                    }
                    self.meta_down = true;
                } else {
                    self.meta_down = false;
                    if self.synthesized_ctrl_for_meta {
                        // 抬起之前代为按下的 Ctrl，防止卡键
                        self.synthesized_ctrl_for_meta = false;
                        if !self.ctrl_down {
                            out.push(InputEvent::Key {
                                key: LogicalKey::ControlLeft,
                                pressed: false,
                            });
                        }
                        self.active_mapped_keys.clear();
                    } else if !self.meta_used_with_other_key {
                        // 仅在按下 Cmd 期间未搭配任何其他键时，才透传一次 Win 轻点（避免 Cmd+其他键误弹开始菜单）
                        out.push(InputEvent::Key { key, pressed: true });
                        out.push(InputEvent::Key { key, pressed: false });
                    }
                    self.meta_used_with_other_key = false;
                }
                return out;
            }
            LogicalKey::ControlLeft | LogicalKey::ControlRight => {
                if self.meta_down && pressed {
                    self.meta_used_with_other_key = true;
                }
                self.ctrl_down = pressed;
                out.push(InputEvent::Key { key, pressed });
                return out;
            }
            _ => {}
        }

        if self.meta_down && pressed {
            self.meta_used_with_other_key = true;
        }

        if self.meta_down && !self.ctrl_down && Self::is_editor_shortcut_key(key) {
            if pressed {
                if !self.synthesized_ctrl_for_meta {
                    self.synthesized_ctrl_for_meta = true;
                    out.push(InputEvent::Key {
                        key: LogicalKey::ControlLeft,
                        pressed: true,
                    });
                }
                self.active_mapped_keys.insert(key);
                out.push(InputEvent::Key { key, pressed: true });
            } else {
                self.active_mapped_keys.remove(&key);
                out.push(InputEvent::Key { key, pressed: false });
            }
            return out;
        }

        // 其余按键（含原生 Ctrl+C 终端中断）完全原样透传
        out.push(InputEvent::Key { key, pressed });
        out
    }

    fn translate_win_linux_to_mac(&mut self, key: LogicalKey, pressed: bool) -> Vec<InputEvent> {
        let mut out = Vec::new();
        match key {
            LogicalKey::ControlLeft | LogicalKey::ControlRight => {
                self.ctrl_down = pressed;
                out.push(InputEvent::Key {
                    key: LogicalKey::MetaLeft,
                    pressed,
                });
            }
            LogicalKey::MetaLeft | LogicalKey::MetaRight => {
                self.meta_down = pressed;
                out.push(InputEvent::Key {
                    key: LogicalKey::ControlLeft,
                    pressed,
                });
            }
            _ => {
                out.push(InputEvent::Key { key, pressed });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_cmd_c_maps_to_ctrl_c_while_real_ctrl_c_passes_through() {
        let mut tr = CoderKeymapTranslator::new(KeymapProfile::MacToWinLinuxCoder);

        // 1. Mac 按 Cmd+C -> 自动转为 Ctrl+C，且松开时释放 Ctrl
        assert!(tr.translate(InputEvent::Key { key: LogicalKey::MetaLeft, pressed: true }).is_empty());
        let evs = tr.translate(InputEvent::Key { key: LogicalKey::Char('c'), pressed: true });
        assert_eq!(
            evs,
            vec![
                InputEvent::Key { key: LogicalKey::ControlLeft, pressed: true },
                InputEvent::Key { key: LogicalKey::Char('c'), pressed: true },
            ]
        );
        let rel_c = tr.translate(InputEvent::Key { key: LogicalKey::Char('c'), pressed: false });
        assert_eq!(rel_c, vec![InputEvent::Key { key: LogicalKey::Char('c'), pressed: false }]);
        let rel_meta = tr.translate(InputEvent::Key { key: LogicalKey::MetaLeft, pressed: false });
        assert_eq!(rel_meta, vec![InputEvent::Key { key: LogicalKey::ControlLeft, pressed: false }]);

        // 2. Mac 在终端里直接按 Ctrl+C -> 原样透传，绝不干扰
        let c_down = tr.translate(InputEvent::Key { key: LogicalKey::ControlLeft, pressed: true });
        assert_eq!(c_down, vec![InputEvent::Key { key: LogicalKey::ControlLeft, pressed: true }]);
        let char_c = tr.translate(InputEvent::Key { key: LogicalKey::Char('c'), pressed: true });
        assert_eq!(char_c, vec![InputEvent::Key { key: LogicalKey::Char('c'), pressed: true }]);
    }

    #[test]
    fn mac_cmd_with_non_editor_key_does_not_pop_start_menu_while_plain_tap_does() {
        let mut tr = CoderKeymapTranslator::new(KeymapProfile::MacToWinLinuxCoder);

        // 1. Cmd + ArrowLeft（非白名单组合）松开 Cmd 时绝不能误弹 Windows 开始菜单
        assert!(tr
            .translate(InputEvent::Key {
                key: LogicalKey::MetaLeft,
                pressed: true,
            })
            .is_empty());
        assert_eq!(
            tr.translate(InputEvent::Key {
                key: LogicalKey::ArrowLeft,
                pressed: true,
            }),
            vec![InputEvent::Key {
                key: LogicalKey::ArrowLeft,
                pressed: true,
            }]
        );
        assert_eq!(
            tr.translate(InputEvent::Key {
                key: LogicalKey::ArrowLeft,
                pressed: false,
            }),
            vec![InputEvent::Key {
                key: LogicalKey::ArrowLeft,
                pressed: false,
            }]
        );
        assert!(tr
            .translate(InputEvent::Key {
                key: LogicalKey::MetaLeft,
                pressed: false,
            })
            .is_empty());

        // 2. 单纯轻点 Cmd -> 正常透传一次 Win 轻点
        assert!(tr
            .translate(InputEvent::Key {
                key: LogicalKey::MetaLeft,
                pressed: true,
            })
            .is_empty());
        assert_eq!(
            tr.translate(InputEvent::Key {
                key: LogicalKey::MetaLeft,
                pressed: false,
            }),
            vec![
                InputEvent::Key {
                    key: LogicalKey::MetaLeft,
                    pressed: true,
                },
                InputEvent::Key {
                    key: LogicalKey::MetaLeft,
                    pressed: false,
                },
            ]
        );

        // 3. Cmd+D (VS Code 多光标) 正常映射为 Ctrl+D
        assert!(tr
            .translate(InputEvent::Key {
                key: LogicalKey::MetaLeft,
                pressed: true,
            })
            .is_empty());
        assert_eq!(
            tr.translate(InputEvent::Key {
                key: LogicalKey::Char('d'),
                pressed: true,
            }),
            vec![
                InputEvent::Key {
                    key: LogicalKey::ControlLeft,
                    pressed: true,
                },
                InputEvent::Key {
                    key: LogicalKey::Char('d'),
                    pressed: true,
                },
            ]
        );
    }
}
