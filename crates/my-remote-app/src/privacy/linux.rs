//! Linux 平台隐私屏保与自动锁屏降级后端

use super::{PrivacyBackend, PrivacyCurtainHandle};
use anyhow::{bail, Result};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub(crate) struct LinuxPrivacyBackend;

impl PrivacyBackend for LinuxPrivacyBackend {
    fn supports_privacy_curtain(&self) -> bool {
        false
    }

    fn supports_auto_lock(&self) -> bool {
        false
    }

    fn curtain_unsupported_reason(&self) -> &'static str {
        "当前仅 Windows 10 2004+ 与 macOS 12.3+ 被控端支持隐私屏保"
    }

    fn auto_lock_unsupported_reason(&self) -> &'static str {
        "当前仅 Windows 与 macOS 被控端支持断开自动锁屏"
    }

    fn start_curtain(
        &self,
        _local_abort: Arc<AtomicBool>,
    ) -> Result<(Box<dyn PrivacyCurtainHandle>, String)> {
        bail!("Linux 暂不支持隐私屏保")
    }

    fn lock_and_confirm(&self) -> Result<bool> {
        Ok(false)
    }
}
