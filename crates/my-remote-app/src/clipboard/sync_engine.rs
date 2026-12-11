//! 剪贴板防回环与去重状态机（文本 / 无损图片 / 本地文件指纹），完全平台无关。

use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// 单次同步的文本剪贴板上限（512 KiB，防止超大文本阻塞控制流）
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 512 * 1024;

/// 同一批本地文件在 OS 剪贴板序列号再次变化时允许重发的最小防抖间隔（避免 Explorer 单次复制触发双 seq 变更导致重复传大文件）
pub(super) const LOCAL_FILE_RESYNC_DEBOUNCE: Duration = Duration::from_millis(1500);

/// 同一张本地图片在 OS 剪贴板序列号再次变化时允许重发的最小防抖间隔（避免微信/截图工具单次复制触发双 seq 变更导致重复传大图）
pub(super) const LOCAL_IMAGE_RESYNC_DEBOUNCE: Duration = Duration::from_millis(1500);

/// 仅用于去重比较的换行符规范化（`\r\n` / `\r` -> `\n`）
fn normalize_for_dedup(text: &str) -> Cow<'_, str> {
    if !text.as_bytes().contains(&b'\r') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

/// 计算 RGBA8 图像的规范化 SHA-256（将 `alpha == 0` 像素的 RGB 统一视为 0，消除系统剪贴板预乘转换引起的无视觉差异回弹）
pub fn canonical_rgba_sha256(width: u32, height: u32, rgba: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(width.to_le_bytes());
    hasher.update(height.to_le_bytes());
    let mut norm_chunk = [0u8; 4096];
    for chunk in rgba.chunks(4096) {
        let len = chunk.len() & !3;
        norm_chunk[..len].copy_from_slice(&chunk[..len]);
        for px in norm_chunk[..len].chunks_exact_mut(4) {
            if px[3] == 0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
            }
        }
        hasher.update(&norm_chunk[..len]);
    }
    hasher.finalize().into()
}

/// 计算本机文件列表的轻量变更指纹（路径 + 元数据长度 + 修改时间），用于去重
pub(super) fn local_file_list_fingerprint(paths: &[PathBuf]) -> Option<[u8; 32]> {
    if paths.is_empty() {
        return None;
    }
    super::backend::with_interactive_user_impersonation(|| {
        let mut sorted: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
        sorted.sort();
        let mut hasher = Sha256::new();
        for p in sorted {
            hasher.update(p.to_string_lossy().as_bytes());
            hasher.update([0u8]);
            if let Ok(meta) = fs::symlink_metadata(p) {
                hasher.update(meta.len().to_le_bytes());
                hasher.update([u8::from(meta.is_dir())]);
                if let Ok(mtime) = meta.modified() {
                    if let Ok(dur) = mtime.duration_since(SystemTime::UNIX_EPOCH) {
                        hasher.update(dur.as_nanos().to_le_bytes());
                    }
                }
            }
        }
        Some(hasher.finalize().into())
    })
}

/// 纯逻辑文本防回环状态机
#[derive(Debug, Default)]
pub(super) struct ClipboardSyncTracker {
    last_synced_norm: Option<String>,
    /// 仅作为连接/切回控制时的静默基线（尚未实际推送给对端）；
    /// 若本机 OS 剪贴板序列号随后递增，允许用户显式再次复制同一段文本并触发发送。
    baseline_only: bool,
}

impl ClipboardSyncTracker {
    pub(super) fn is_valid(text: &str) -> bool {
        !text.is_empty() && text.len() <= MAX_CLIPBOARD_TEXT_BYTES
    }

    pub(super) fn should_accept_remote(&self, text: &str) -> bool {
        if !Self::is_valid(text) {
            return false;
        }
        let norm = normalize_for_dedup(text);
        self.last_synced_norm.as_deref() != Some(norm.as_ref())
    }

    #[cfg(test)]
    fn should_accept_local(&self, text: &str) -> bool {
        self.should_accept_local_with_change(text, false)
    }

    pub(super) fn should_accept_local_with_change(&self, text: &str, os_changed: bool) -> bool {
        if !Self::is_valid(text) {
            return false;
        }
        if os_changed && self.baseline_only {
            return true;
        }
        let norm = normalize_for_dedup(text);
        self.last_synced_norm.as_deref() != Some(norm.as_ref())
    }

    pub(super) fn commit(&mut self, text: &str) {
        if Self::is_valid(text) {
            self.last_synced_norm = Some(normalize_for_dedup(text).into_owned());
            self.baseline_only = false;
        }
    }

    pub(super) fn seed_baseline(&mut self, text: &str) {
        if Self::is_valid(text) {
            self.last_synced_norm = Some(normalize_for_dedup(text).into_owned());
            self.baseline_only = true;
        }
    }

    pub(super) fn clear(&mut self) {
        self.last_synced_norm = None;
        self.baseline_only = false;
    }
}

/// 图片与文件的防回环与重复制状态机
#[derive(Default)]
pub(super) struct BulkSyncTracker {
    baseline_image: Option<[u8; 32]>,
    last_synced_image: Option<(Vec<[u8; 32]>, Instant)>,
    baseline_files_fp: Option<[u8; 32]>,
    last_sent_files: Option<([u8; 32], Instant)>,
}

impl BulkSyncTracker {
    pub(super) fn seed_baseline_image(&mut self, hash: [u8; 32]) {
        self.baseline_image = Some(hash);
        self.last_synced_image = None;
    }

    fn matches_last_synced_image(&self, hash: &[u8; 32]) -> bool {
        self.last_synced_image
            .as_ref()
            .is_some_and(|(hashes, _)| hashes.iter().any(|h| h == hash))
    }

    pub(super) fn should_accept_remote_image(&self, hash: &[u8; 32]) -> bool {
        !self.matches_last_synced_image(hash)
    }

    pub(super) fn should_send_local_image(
        &self,
        hash: &[u8; 32],
        os_changed: bool,
        now: Instant,
    ) -> bool {
        if let Some((hashes, synced_at)) = &self.last_synced_image {
            if hashes.iter().any(|h| h == hash) {
                return os_changed && now.duration_since(*synced_at) >= LOCAL_IMAGE_RESYNC_DEBOUNCE;
            }
        }
        if self.baseline_image.as_ref() == Some(hash) {
            return os_changed;
        }
        true
    }

    pub(super) fn commit_local_image(&mut self, hash: [u8; 32], now: Instant) {
        self.baseline_image = None;
        self.last_synced_image = Some((vec![hash], now));
    }

    pub(super) fn commit_remote_image(
        &mut self,
        hash: [u8; 32],
        readback_hash: Option<[u8; 32]>,
        now: Instant,
    ) {
        self.baseline_image = None;
        let mut hashes = vec![hash];
        if let Some(rb) = readback_hash {
            if rb != hash {
                hashes.push(rb);
            }
        }
        self.last_synced_image = Some((hashes, now));
    }

    pub(super) fn clear_image(&mut self) {
        self.baseline_image = None;
        self.last_synced_image = None;
    }

    pub(super) fn seed_baseline_files(&mut self, fp: [u8; 32]) {
        self.baseline_files_fp = Some(fp);
        self.last_sent_files = None;
    }

    pub(super) fn should_send_local_files(
        &self,
        fp: &[u8; 32],
        os_changed: bool,
        now: Instant,
    ) -> bool {
        if let Some((last_fp, sent_at)) = self.last_sent_files {
            if &last_fp == fp {
                return os_changed && now.duration_since(sent_at) >= LOCAL_FILE_RESYNC_DEBOUNCE;
            }
        }
        if self.baseline_files_fp.as_ref() == Some(fp) {
            return os_changed;
        }
        true
    }

    pub(super) fn commit_local_files(&mut self, fp: [u8; 32], now: Instant) {
        self.baseline_files_fp = None;
        self.last_sent_files = Some((fp, now));
    }

    pub(super) fn clear_local_files(&mut self) {
        self.baseline_files_fp = None;
        self.last_sent_files = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracker_prevents_echo_loop_and_enforces_limit() {
        let mut tracker = ClipboardSyncTracker::default();
        assert!(tracker.should_accept_local("hello remote"));
        tracker.commit("hello remote");
        assert!(!tracker.should_accept_local("hello remote"));
        assert!(!tracker.should_accept_remote("hello remote"));
        assert!(tracker.should_accept_remote("from remote"));
        tracker.commit("from remote");
        assert!(!tracker.should_accept_local("from remote"));
        assert!(!tracker.should_accept_local(""));
        assert!(!tracker.should_accept_remote(&"a".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1)));
    }

    #[test]
    fn tracker_does_not_commit_before_io_succeeds() {
        let mut tracker = ClipboardSyncTracker::default();
        tracker.seed_baseline("old local");
        assert!(tracker.should_accept_remote("remote new"));
        assert!(tracker.should_accept_remote("remote new"));
        assert!(!tracker.should_accept_local("old local"));
    }

    #[test]
    fn tracker_normalizes_crlf_to_prevent_cross_os_bounce() {
        let mut tracker = ClipboardSyncTracker::default();
        assert!(tracker.should_accept_remote("line1\nline2\nline3"));
        tracker.commit("line1\nline2\nline3");
        assert!(!tracker.should_accept_local("line1\r\nline2\r\nline3"));
        assert!(tracker.should_accept_local("line1\r\nline2\r\nline4"));
    }

    #[test]
    fn seed_baseline_suppresses_initial_push() {
        let mut tracker = ClipboardSyncTracker::default();
        tracker.seed_baseline("existing host text");
        assert!(!tracker.should_accept_local("existing host text"));
        assert!(!tracker.should_accept_local_with_change("existing host text", false));
        assert!(tracker.should_accept_local_with_change("existing host text", true));
        tracker.commit("existing host text");
        assert!(!tracker.should_accept_local_with_change("existing host text", true));
        assert!(tracker.should_accept_local("newly copied on host"));
    }

    #[test]
    fn bulk_tracker_baseline_and_explicit_recopy_debounce() {
        let mut tracker = BulkSyncTracker::default();
        let fp = [0x42u8; 32];
        let t0 = Instant::now();

        tracker.seed_baseline_files(fp);
        assert!(!tracker.should_send_local_files(&fp, false, t0));
        assert!(tracker.should_send_local_files(&fp, true, t0));

        tracker.commit_local_files(fp, t0);
        assert!(!tracker.should_send_local_files(&fp, false, t0 + Duration::from_millis(500)));
        assert!(!tracker.should_send_local_files(&fp, true, t0 + Duration::from_millis(500)));
        assert!(tracker.should_send_local_files(
            &fp,
            true,
            t0 + LOCAL_FILE_RESYNC_DEBOUNCE + Duration::from_millis(10)
        ));
    }

    #[test]
    fn bulk_tracker_image_baseline_recopy_and_echo_prevention() {
        let mut tracker = BulkSyncTracker::default();
        let sha_a = [0xAAu8; 32];
        let sha_a_readback = [0xABu8; 32];
        let sha_b = [0xBBu8; 32];
        let t0 = Instant::now();

        tracker.seed_baseline_image(sha_a);
        assert!(!tracker.should_send_local_image(&sha_a, false, t0));
        assert!(tracker.should_send_local_image(&sha_a, true, t0));
        assert!(tracker.should_accept_remote_image(&sha_a));

        tracker.commit_local_image(sha_a, t0);
        assert!(!tracker.should_send_local_image(&sha_a, false, t0 + Duration::from_secs(10)));
        assert!(!tracker.should_send_local_image(&sha_a, true, t0 + Duration::from_millis(500)));
        assert!(tracker.should_send_local_image(
            &sha_a,
            true,
            t0 + LOCAL_IMAGE_RESYNC_DEBOUNCE + Duration::from_millis(10)
        ));
        assert!(tracker.should_send_local_image(&sha_b, false, t0 + Duration::from_millis(100)));

        tracker.commit_remote_image(sha_a, Some(sha_a_readback), t0);
        assert!(!tracker.should_accept_remote_image(&sha_a));
        assert!(!tracker.should_send_local_image(&sha_a, false, t0 + Duration::from_secs(10)));
        assert!(!tracker.should_send_local_image(
            &sha_a_readback,
            false,
            t0 + Duration::from_secs(10)
        ));
        assert!(!tracker.should_send_local_image(
            &sha_a_readback,
            true,
            t0 + Duration::from_millis(200)
        ));

        tracker.clear_image();
        assert!(tracker.should_send_local_image(&sha_a, false, t0));
        assert!(tracker.should_accept_remote_image(&sha_a));
    }

    #[test]
    fn canonical_rgba_hash_ignores_rgb_noise_under_zero_alpha() {
        let img_a = [10, 20, 30, 255, 99, 88, 77, 0];
        let img_b = [10, 20, 30, 255, 0, 0, 0, 0];
        let img_c = [10, 20, 31, 255, 0, 0, 0, 0];
        assert_eq!(
            canonical_rgba_sha256(2, 1, &img_a),
            canonical_rgba_sha256(2, 1, &img_b)
        );
        assert_ne!(
            canonical_rgba_sha256(2, 1, &img_a),
            canonical_rgba_sha256(2, 1, &img_c)
        );
    }
}
