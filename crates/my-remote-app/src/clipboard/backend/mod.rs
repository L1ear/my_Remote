//! 跨平台系统剪贴板后端抽象（Windows 原生 Win32 + 事件监听 / macOS NSPasteboard / Linux arboard）。

#[cfg(windows)]
mod windows;

#[cfg(not(windows))]
mod unix_arboard;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(all(not(windows), not(target_os = "macos")))]
mod linux;

use super::ClipSignal;
use anyhow::Result;
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

pub(super) enum LocalClipboardItem {
    Empty,
    /// 系统剪贴板正被其他进程独占（如 Explorer/微信正在写入），需保留重试而不丢失本次变更
    Occupied,
    Files(Vec<PathBuf>),
    Image {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    Text(String),
}

#[derive(Debug, Default)]
pub(super) struct SignalBatch {
    pub latest_remote_item: Option<ClipSignal>,
    pub poked: bool,
    pub refresh_baseline: bool,
    pub should_stop: bool,
    pub disconnected: bool,
    pub os_clipboard_event: bool,
}

impl SignalBatch {
    pub(super) fn absorb(&mut self, sig: ClipSignal) {
        match sig {
            s @ (ClipSignal::RemoteText(_)
            | ClipSignal::RemoteImage { .. }
            | ClipSignal::RemoteFiles { .. }) => self.latest_remote_item = Some(s),
            ClipSignal::Poke => self.poked = true,
            ClipSignal::RefreshBaseline => self.refresh_baseline = true,
            ClipSignal::Stop => self.should_stop = true,
        }
    }

    pub(super) fn drain_nonblocking(&mut self, signal_rx: &std_mpsc::Receiver<ClipSignal>) -> bool {
        let mut got_any = false;
        loop {
            match signal_rx.try_recv() {
                Ok(sig) => {
                    got_any = true;
                    self.absorb(sig);
                }
                Err(std_mpsc::TryRecvError::Empty) => break,
                Err(std_mpsc::TryRecvError::Disconnected) => {
                    self.disconnected = true;
                    break;
                }
            }
        }
        got_any
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct OsPollDecision {
    pub should_read: bool,
    pub os_changed: bool,
}

#[cfg(windows)]
#[derive(Clone)]
pub(super) struct WakeNotifier(windows::WinWakeNotifier);

#[cfg(not(windows))]
#[derive(Clone, Default)]
pub(super) struct WakeNotifier;

impl WakeNotifier {
    pub(super) fn new() -> Self {
        #[cfg(windows)]
        {
            Self(windows::WinWakeNotifier::new())
        }
        #[cfg(not(windows))]
        {
            Self
        }
    }

    pub(super) fn wake(&self) {
        #[cfg(windows)]
        self.0.wake();
    }
}

pub(super) trait ClipboardBackend: Send {
    fn poll_interval(&self) -> Duration;

    fn wait_for_signal(
        &mut self,
        signal_rx: &std_mpsc::Receiver<ClipSignal>,
        timeout: Duration,
    ) -> SignalBatch;

    fn check_os_change(&mut self, poked_or_retry: bool, os_event: bool) -> OsPollDecision;

    fn sync_os_change_baseline(&mut self);

    fn read_with_retry(&mut self) -> LocalClipboardItem;

    fn write_text_with_retry(&mut self, text: &str) -> bool;

    fn write_image_with_retry(&mut self, width: u32, height: u32, rgba: &[u8]) -> bool;

    fn readback_image_sha256(&mut self) -> Option<[u8; 32]>;

    fn write_files_with_retry(&mut self, paths: &[PathBuf]) -> bool;
}

pub(super) fn create_platform_backend(
    role: &'static str,
    wake: WakeNotifier,
) -> Result<Box<dyn ClipboardBackend>> {
    #[cfg(windows)]
    {
        Ok(Box::new(windows::WindowsClipboardBackend::new(
            role, wake.0,
        )?))
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (role, wake);
        Ok(Box::new(macos::MacosClipboardBackend::new()?))
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = (role, wake);
        Ok(Box::new(linux::LinuxClipboardBackend::new()?))
    }
}

/// 一次性将文本写入本机剪贴板
pub(super) fn copy_text_once(text: &str) -> bool {
    #[cfg(windows)]
    {
        windows::write_windows_text_with_retry(text)
    }
    #[cfg(not(windows))]
    {
        unix_arboard::copy_text_once_arboard(text)
    }
}

/// 在 Windows `LocalSystem` 被控工作进程中临时模拟当前交互会话用户身份执行闭包，其他平台直接执行。
pub(super) fn with_interactive_user_impersonation<R>(f: impl FnOnce() -> R) -> R {
    #[cfg(windows)]
    {
        let _imp = windows::InteractiveUserImpersonationGuard::acquire();
        f()
    }
    #[cfg(not(windows))]
    {
        f()
    }
}
