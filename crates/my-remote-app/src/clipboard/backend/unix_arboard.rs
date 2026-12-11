//! macOS / Linux 共用的 `arboard` 读写适配层。

use super::{LocalClipboardItem, SignalBatch};
use crate::clipboard::sync_engine::canonical_rgba_sha256;
use crate::clipboard::ClipSignal;
use anyhow::{anyhow, Result};
use arboard::ImageData;
use my_remote_proto::MAX_CLIPBOARD_IMAGE_RAW_BYTES;
use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

#[cfg(target_os = "macos")]
pub(super) fn with_clipboard_pool<R>(f: impl FnOnce() -> R) -> R {
    use std::ffi::c_void;

    #[link(name = "objc", kind = "dylib")]
    extern "C" {
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    struct PoolGuard(*mut c_void);
    impl Drop for PoolGuard {
        fn drop(&mut self) {
            unsafe { objc_autoreleasePoolPop(self.0) };
        }
    }

    let _guard = PoolGuard(unsafe { objc_autoreleasePoolPush() });
    f()
}

#[cfg(not(target_os = "macos"))]
#[inline]
pub(super) fn with_clipboard_pool<R>(f: impl FnOnce() -> R) -> R {
    f()
}

pub(super) fn copy_text_once_arboard(text: &str) -> bool {
    with_clipboard_pool(|| {
        arboard::Clipboard::new()
            .and_then(|mut cb| cb.set_text(text.to_string()))
            .is_ok()
    })
}

pub(super) fn wait_signal_blocking(
    signal_rx: &std_mpsc::Receiver<ClipSignal>,
    timeout: Duration,
) -> SignalBatch {
    let mut batch = SignalBatch::default();
    match signal_rx.recv_timeout(timeout) {
        Ok(first) => {
            batch.absorb(first);
            batch.drain_nonblocking(signal_rx);
        }
        Err(std_mpsc::RecvTimeoutError::Timeout) => {}
        Err(std_mpsc::RecvTimeoutError::Disconnected) => {
            batch.disconnected = true;
        }
    }
    batch
}

pub(super) struct ArboardClipboard {
    cb: arboard::Clipboard,
}

impl ArboardClipboard {
    pub(super) fn new() -> Result<Self> {
        let cb = arboard::Clipboard::new().map_err(|e| anyhow!("{e}"))?;
        Ok(Self { cb })
    }

    pub(super) fn read_with_retry(&mut self) -> LocalClipboardItem {
        with_clipboard_pool(|| {
            for attempt in 0..3 {
                let mut saw_occupied = false;

                match self.cb.get().file_list() {
                    Ok(files) if !files.is_empty() => return LocalClipboardItem::Files(files),
                    Err(arboard::Error::ClipboardOccupied) => {
                        saw_occupied = true;
                    }
                    _ => {}
                }

                if !saw_occupied {
                    match self.cb.get_image() {
                        Ok(img)
                            if img.width > 0
                                && img.height > 0
                                && (img.bytes.len() as u64) <= MAX_CLIPBOARD_IMAGE_RAW_BYTES
                                && img.bytes.len()
                                    == img.width.saturating_mul(img.height).saturating_mul(4) =>
                        {
                            return LocalClipboardItem::Image {
                                width: img.width as u32,
                                height: img.height as u32,
                                rgba: img.bytes.into_owned(),
                            };
                        }
                        Ok(_) => {}
                        Err(arboard::Error::ClipboardOccupied) => {
                            saw_occupied = true;
                        }
                        Err(arboard::Error::ContentNotAvailable) => {}
                        Err(e) => {
                            tracing::warn!("读取本机图片剪贴板失败: {e}");
                        }
                    }
                }

                if !saw_occupied {
                    match self.cb.get_text() {
                        Ok(text) if !text.is_empty() => return LocalClipboardItem::Text(text),
                        Err(arboard::Error::ClipboardOccupied) => {
                            saw_occupied = true;
                        }
                        _ => return LocalClipboardItem::Empty,
                    }
                }

                if saw_occupied {
                    if attempt < 2 {
                        std::thread::sleep(Duration::from_millis(12));
                        continue;
                    }
                    return LocalClipboardItem::Occupied;
                }
            }
            LocalClipboardItem::Empty
        })
    }

    pub(super) fn write_text_with_retry(&mut self, text: &str) -> bool {
        with_clipboard_pool(|| {
            for attempt in 0..3 {
                match self.cb.set_text(text.to_string()) {
                    Ok(()) => return true,
                    Err(arboard::Error::ClipboardOccupied) if attempt < 2 => {
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    Err(e) => {
                        tracing::warn!("写入本机文本剪贴板失败: {e}");
                        return false;
                    }
                }
            }
            false
        })
    }

    pub(super) fn write_image_with_retry(&mut self, width: u32, height: u32, rgba: &[u8]) -> bool {
        with_clipboard_pool(|| {
            for attempt in 0..3 {
                let img = ImageData {
                    width: width as usize,
                    height: height as usize,
                    bytes: Cow::Borrowed(rgba),
                };
                match self.cb.set_image(img) {
                    Ok(()) => return true,
                    Err(arboard::Error::ClipboardOccupied) if attempt < 2 => {
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    Err(e) => {
                        tracing::warn!("写入本机图片剪贴板失败: {e}");
                        return false;
                    }
                }
            }
            false
        })
    }

    pub(super) fn readback_image_sha256(&mut self) -> Option<[u8; 32]> {
        with_clipboard_pool(|| {
            self.cb.get_image().ok().map(|readback| {
                canonical_rgba_sha256(
                    readback.width as u32,
                    readback.height as u32,
                    &readback.bytes,
                )
            })
        })
    }

    pub(super) fn write_files_with_retry(&mut self, paths: &[PathBuf]) -> bool {
        with_clipboard_pool(|| {
            for attempt in 0..3 {
                match self.cb.set().file_list(paths) {
                    Ok(()) => return true,
                    Err(arboard::Error::ClipboardOccupied) if attempt < 2 => {
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    Err(e) => {
                        tracing::warn!("写入本机文件剪贴板失败: {e}");
                        return false;
                    }
                }
            }
            false
        })
    }
}
