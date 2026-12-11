//! Linux 剪贴板后端（基于 `arboard` X11 / Wayland 剪贴板读写）。

use super::unix_arboard::{wait_signal_blocking, ArboardClipboard};
use super::{ClipboardBackend, LocalClipboardItem, OsPollDecision, SignalBatch};
use crate::clipboard::ClipSignal;
use anyhow::Result;
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

pub(super) struct LinuxClipboardBackend {
    inner: ArboardClipboard,
}

impl LinuxClipboardBackend {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            inner: ArboardClipboard::new()?,
        })
    }
}

impl ClipboardBackend for LinuxClipboardBackend {
    fn poll_interval(&self) -> Duration {
        Duration::from_millis(250)
    }

    fn wait_for_signal(
        &mut self,
        signal_rx: &std_mpsc::Receiver<ClipSignal>,
        timeout: Duration,
    ) -> SignalBatch {
        wait_signal_blocking(signal_rx, timeout)
    }

    fn check_os_change(&mut self, _poked_or_retry: bool, _os_event: bool) -> OsPollDecision {
        OsPollDecision {
            should_read: true,
            os_changed: false,
        }
    }

    fn sync_os_change_baseline(&mut self) {}

    fn read_with_retry(&mut self) -> LocalClipboardItem {
        self.inner.read_with_retry()
    }

    fn write_text_with_retry(&mut self, text: &str) -> bool {
        self.inner.write_text_with_retry(text)
    }

    fn write_image_with_retry(&mut self, width: u32, height: u32, rgba: &[u8]) -> bool {
        self.inner.write_image_with_retry(width, height, rgba)
    }

    fn readback_image_sha256(&mut self) -> Option<[u8; 32]> {
        self.inner.readback_image_sha256()
    }

    fn write_files_with_retry(&mut self, paths: &[PathBuf]) -> bool {
        self.inner.write_files_with_retry(paths)
    }
}
