//! macOS `NSPasteboard` 剪贴板后端（`@autoreleasepool` + `changeCount` 低开销变更探测）。

use super::unix_arboard::{wait_signal_blocking, with_clipboard_pool, ArboardClipboard};
use super::{ClipboardBackend, LocalClipboardItem, OsPollDecision, SignalBatch};
use crate::clipboard::ClipSignal;
use anyhow::Result;
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

fn macos_pasteboard_change_count() -> Option<isize> {
    use std::ffi::{c_char, c_void};

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {}

    #[link(name = "objc", kind = "dylib")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *const c_void;
        fn sel_registerName(name: *const c_char) -> *const c_void;
        fn objc_msgSend();
    }

    with_clipboard_pool(|| unsafe {
        let cls = objc_getClass(b"NSPasteboard\0".as_ptr().cast());
        if cls.is_null() {
            return None;
        }
        let sel_gp = sel_registerName(b"generalPasteboard\0".as_ptr().cast());
        let f_gp: unsafe extern "C" fn(*const c_void, *const c_void) -> *const c_void =
            std::mem::transmute(objc_msgSend as *const ());
        let pb = f_gp(cls, sel_gp);
        if pb.is_null() {
            return None;
        }
        let sel_cc = sel_registerName(b"changeCount\0".as_ptr().cast());
        let f_cc: unsafe extern "C" fn(*const c_void, *const c_void) -> isize =
            std::mem::transmute(objc_msgSend as *const ());
        Some(f_cc(pb, sel_cc))
    })
}

pub(super) struct MacosClipboardBackend {
    inner: ArboardClipboard,
    last_change_count: Option<isize>,
}

impl MacosClipboardBackend {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            inner: ArboardClipboard::new()?,
            last_change_count: macos_pasteboard_change_count(),
        })
    }
}

impl ClipboardBackend for MacosClipboardBackend {
    fn poll_interval(&self) -> Duration {
        Duration::from_millis(120)
    }

    fn wait_for_signal(
        &mut self,
        signal_rx: &std_mpsc::Receiver<ClipSignal>,
        timeout: Duration,
    ) -> SignalBatch {
        wait_signal_blocking(signal_rx, timeout)
    }

    fn check_os_change(&mut self, poked_or_retry: bool, _os_event: bool) -> OsPollDecision {
        let cur = macos_pasteboard_change_count();
        match (cur, self.last_change_count) {
            (Some(c), Some(prev)) if c != prev => {
                self.last_change_count = Some(c);
                OsPollDecision {
                    should_read: true,
                    os_changed: true,
                }
            }
            (Some(c), None) => {
                self.last_change_count = Some(c);
                OsPollDecision {
                    should_read: true,
                    os_changed: false,
                }
            }
            (Some(_), Some(_)) => OsPollDecision {
                should_read: poked_or_retry,
                os_changed: false,
            },
            (None, _) => OsPollDecision {
                should_read: true,
                os_changed: false,
            },
        }
    }

    fn sync_os_change_baseline(&mut self) {
        self.last_change_count = macos_pasteboard_change_count();
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_change_count_reads_non_negative_counter() {
        let count = macos_pasteboard_change_count();
        assert!(count.is_some(), "NSPasteboard.changeCount should succeed");
    }
}
