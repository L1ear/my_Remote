//! Phase 3：三端键鼠注入、程序员快捷键映射与跨端剪贴板接口边界
//!
//! 后续通过 `vendor/rustdesk/libs/enigo` 与 `vendor/rustdesk/libs/clipboard` 接入原生实现。

pub mod keymap;
#[cfg(any(target_os = "linux", test))]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
pub mod win32;

use anyhow::Result;
use my_remote_proto::{DisplayInputArea, InputEvent, KeymapProfile};

/// 输入注入 Trait（与 UI/网络完全解耦，方便单独验证 Mac/Win/Linux 组合键映射）
pub trait InputInjector: Send {
    fn set_keymap_profile(&mut self, profile: KeymapProfile);
    fn set_display_size(&mut self, _size: (u32, u32)) {}
    fn inject(&mut self, event: InputEvent) -> Result<()>;

    fn move_on_display(&mut self, _area: DisplayInputArea, _x: i32, _y: i32) -> Result<()> {
        anyhow::bail!("当前平台不支持副屏键鼠控制")
    }
}

/// 调试/压测用空注入器（记录已翻译事件，不干扰宿主机光标）
pub struct DryRunInjector {
    translator: keymap::CoderKeymapTranslator,
    pub injected_count: u64,
}

impl DryRunInjector {
    pub fn new(profile: KeymapProfile) -> Self {
        Self {
            translator: keymap::CoderKeymapTranslator::new(profile),
            injected_count: 0,
        }
    }
}

impl InputInjector for DryRunInjector {
    fn set_keymap_profile(&mut self, profile: KeymapProfile) {
        self.translator.set_profile(profile);
    }

    fn inject(&mut self, event: InputEvent) -> Result<()> {
        let translated = self.translator.translate(event);
        self.injected_count += translated.len() as u64;
        Ok(())
    }
}
