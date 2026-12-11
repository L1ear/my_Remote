//! 跨平台被控端「隐私屏保 (Privacy Screen Curtain)」与「断开后自动锁屏 (Auto-Lock on Disconnect)」子系统。
//!
//! 架构分层：
//! - `controller`：零 `#[cfg]` 的平台无关会话隐私状态机与生命周期编排（支持 Mock 全链路单测）；
//! - `windows`：Windows `WDA_EXCLUDEFROMCAPTURE` 防录制遮罩 + `WH_KEYBOARD_LL`/`WH_MOUSE_LL` 防误触 + `LockWorkStation`；
//! - `macos`：macOS 顶层黑幕 + `ScreenCaptureKit` 窗口过滤 + `CGEventTap` + `SACLockScreenImmediate`；
//! - `linux`：Linux 平台降级适配。

pub mod controller;
pub mod macos;
pub mod windows;

#[cfg(not(any(windows, target_os = "macos")))]
pub mod linux;

use anyhow::Result;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub use controller::SessionPrivacyController;

static APP_EXITING: AtomicBool = AtomicBool::new(false);

/// 通知隐私子系统图形主循环正在退出（用于 macOS 避免在退出期向已停止的 `_dispatch_main_q` 同步阻塞等待）。
pub fn mark_app_exiting() {
    APP_EXITING.store(true, Ordering::Release);
}

#[cfg(target_os = "macos")]
pub(crate) fn is_app_exiting() -> bool {
    APP_EXITING.load(Ordering::Acquire)
}

#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CurtainCoverage {
    Covering,
    Suspended { notice: String },
}

pub(crate) trait PrivacyCurtainHandle: Send {
    fn coverage(&self) -> CurtainCoverage;
    fn prepare_for_system_lock(&self);
    fn refresh_now(&self) {}
    fn shutdown(self: Box<Self>);
}

pub(crate) trait PrivacyBackend: Send {
    fn supports_privacy_curtain(&self) -> bool;
    fn supports_auto_lock(&self) -> bool;
    fn curtain_unsupported_reason(&self) -> &'static str;
    fn auto_lock_unsupported_reason(&self) -> &'static str;
    fn start_curtain(
        &self,
        local_abort: Arc<AtomicBool>,
    ) -> Result<(Box<dyn PrivacyCurtainHandle>, String)>;
    fn lock_and_confirm(&self) -> Result<bool>;
}

pub(crate) fn default_platform_backend() -> Box<dyn PrivacyBackend> {
    #[cfg(windows)]
    {
        Box::new(windows::WindowsPrivacyBackend)
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacosPrivacyBackend)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Box::new(linux::LinuxPrivacyBackend)
    }
}
