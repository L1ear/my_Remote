//! 跨平台双向全能剪贴板同步（文本 + 无损图片 + 多文件/文件夹分块流式传输 + 临时缓存自动清理）
//!
//! 通道分工：
//! - **文本 (`<= 512 KiB`)**：经 `ControlMsg::ClipboardText`（Stream 0）毫秒级即时直达；
//! - **无损图片 (`RGBA8 + Zstd`) 与多文件/文件夹 (`<= 2 GiB`)**：经独立低优先级双向数据流
//!   **QUIC Stream 3 (`prio = -10`)** 按 `256 KiB` 分块异步传输，零队头阻塞，绝不影响键鼠输入与 60fps 视频帧；
//!
//! 安全与防回环设计：
//! 1. **优先级判定**：`file_list` (`CF_HDROP` / `NSPasteboardTypeFileURL` / `text/uri-list`) -> `image` -> `text`，
//!    杜绝 macOS Finder 复制文件附带文件图标或 Linux 文件管理器附带路径文本导致的误判；
//! 2. **零回环保证**：
//!    - 文本：换行符规范化 + I/O 成功后两阶段提交；
//!    - 图片：全透明像素 (`alpha == 0`) RGB 归零规范化 SHA-256 + 写入系统剪贴板后回读哈希双保险吸收；
//!    - 文件：所有位于本机 `lucidesk_clip` 临时接收目录内的路径一律识别为远端落盘产物，永不反向回推；
//! 3. **路径穿越免疫**：严格校验远端相对路径分段，拒绝 `..`、绝对路径、盘符 `:`、备用数据流与特殊设备名；
//! 4. **抢占取消与缓存自洁**：传输中途用户再次复制新内容时立即下发 `Abort` 中止旧流并清理半成品目录；
//!    启动自动清扫过期残留目录，会话内滚动保留最近 3 次传输缓存，退出自动回收历史目录。

use anyhow::{anyhow, ensure, Context, Result};
#[cfg(not(windows))]
use arboard::ImageData;
use my_remote_proto::{
    read_framed_msg_limited_opt, write_framed_msg, ClipboardFileEntry, ClipboardStreamMsg,
    ControlMsg, CLIPBOARD_CHUNK_BYTES, CLIPBOARD_STREAM_MAX_FRAME_BYTES,
    MAX_CLIPBOARD_FILES_TOTAL_BYTES, MAX_CLIPBOARD_FILE_ENTRIES, MAX_CLIPBOARD_IMAGE_RAW_BYTES,
};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc as std_mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc as tokio_mpsc;
use tokio::sync::mpsc::error::TrySendError;

/// 单次同步的文本剪贴板上限（512 KiB，防止超大文本阻塞控制流）
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 512 * 1024;

/// 控制流单帧读取上限（1 MiB，兼容 512 KiB UTF-8 剪贴板文本与光标/显示器状态消息）
pub const CONTROL_MSG_MAX_BYTES: usize = 1024 * 1024;

/// 连接首帧允许自动推送的剪贴板图片上限（32 MiB 原始 RGBA，约 4K 截图）
const INITIAL_PUSH_MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// 过期剪贴板临时缓存清扫阈值（2 小时）
const STALE_STAGING_TTL: Duration = Duration::from_secs(2 * 3600);

/// 单个会话内滚动保留的已完成文件传输目录数量
const MAX_RETAINED_COMPLETED_TRANSFERS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferDirection {
    Upload,
    Download,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferKind {
    Image,
    Files,
}

/// 供远控窗口悬浮 HUD 展示的轻量剪贴板流式传输进度快照
#[derive(Debug, Clone)]
pub struct ClipboardTransferProgress {
    pub transfer_id: u64,
    pub direction: TransferDirection,
    pub kind: TransferKind,
    pub label: String,
    pub transferred_bytes: u64,
    pub total_bytes: u64,
    pub completed: bool,
    pub error: Option<String>,
}

pub type ClipboardProgressCallback =
    Arc<dyn Fn(Option<ClipboardTransferProgress>) + Send + Sync + 'static>;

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

/// 计算本机文件列表的轻量变更指纹（路径 + 元数据长度 + 修改时间），用于轮询去重
fn local_file_list_fingerprint(paths: &[PathBuf]) -> Option<[u8; 32]> {
    if paths.is_empty() {
        return None;
    }
    #[cfg(windows)]
    let _imp = win_clip::InteractiveUserImpersonationGuard::acquire();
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
}

/// 校验并转换网络收到的相对路径分段，彻底阻断目录穿越（`..`）、绝对路径、盘符、ADS 与保留设备名
pub fn sanitize_relative_path(rel_path: &str) -> Result<PathBuf> {
    ensure!(
        !rel_path.is_empty() && rel_path.len() <= 1024,
        "非法相对路径长度"
    );
    ensure!(
        !rel_path.starts_with('/')
            && !rel_path.starts_with('\\')
            && !rel_path.contains('\0')
            && !rel_path.contains('\\')
            && !rel_path.contains(':'),
        "拒绝包含越界字符的相对路径: {rel_path}"
    );

    let mut clean = PathBuf::new();
    let mut depth = 0usize;
    for seg in rel_path.split('/') {
        validate_single_filename(seg)?;
        clean.push(seg);
        depth += 1;
        ensure!(depth <= 32, "目录嵌套层级过深");
    }
    ensure!(depth > 0, "空相对路径");
    Ok(clean)
}

fn validate_single_filename(name: &str) -> Result<()> {
    let trimmed_dots_spaces = name.trim_end_matches(['.', ' ']);
    ensure!(
        !name.is_empty()
            && !trimmed_dots_spaces.is_empty()
            && name == trimmed_dots_spaces
            && name != "."
            && name != ".."
            && name.len() <= 255
            && !name.contains('/')
            && !name.contains('\\')
            && !name.contains(':')
            && !name.contains('\0')
            && !name.chars().any(char::is_control),
        "非法文件名分段: {name}"
    );

    // 拦截 Windows 保留设备名（如 CON, NUL, COM1, LPT1 等，无论是否带扩展名）
    let stem_upper = trimmed_dots_spaces
        .split('.')
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    let reserved = matches!(
        stem_upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    ensure!(!reserved, "拒绝系统保留设备文件名: {name}");
    Ok(())
}

/// 解析本机剪贴板接收缓存根目录：
/// - 普通用户进程使用 `<temp_dir>/lucidesk_clip`；
/// - Windows `LocalSystem` 被控工作进程（`temp_dir` 位于 `C:\Windows\...`）自动改用
///   `C:\Users\Public\Downloads\.lucidesk_clip`（隐藏目录），确保普通桌面用户按 `Ctrl+V` 时拥有完整读取权限。
pub fn resolve_staging_root_dir() -> PathBuf {
    let sys_tmp = std::env::temp_dir();
    #[cfg(windows)]
    {
        let lower = sys_tmp.to_string_lossy().to_ascii_lowercase();
        if lower.contains("\\windows\\") {
            if let Some(pub_dir) = std::env::var_os("PUBLIC") {
                let pub_downloads = PathBuf::from(pub_dir).join("Downloads");
                if pub_downloads.is_dir() {
                    let dir = pub_downloads.join(".lucidesk_clip");
                    if fs::create_dir_all(&dir).is_ok() {
                        hide_windows_dir(&dir);
                        return dir;
                    }
                }
            }
        }
    }
    let dir = sys_tmp.join("lucidesk_clip");
    let _ = fs::create_dir_all(&dir);
    dir
}

#[cfg(windows)]
fn hide_windows_dir(path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn SetFileAttributesW(lp_file_name: *const u16, dw_file_attributes: u32) -> i32;
    }
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let _ = SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_HIDDEN);
    }
}

/// 清理超过 `STALE_STAGING_TTL` 的历史遗留缓存目录
pub fn cleanup_stale_staging_dirs(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let is_stale = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| now.duration_since(t).ok())
            .map(|age| age >= STALE_STAGING_TTL)
            .unwrap_or(false);
        if is_stale {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

/// 会话级剪贴板文件接收缓存管理器（滚动清理历史批次 + Drop 自动清理半成品与旧批次）
pub struct StagingManager {
    session_dir: PathBuf,
    active_incomplete: Option<PathBuf>,
    completed_dirs: VecDeque<(PathBuf, u64)>,
}

impl StagingManager {
    pub fn new(base_root: &Path, role: &str) -> Self {
        cleanup_stale_staging_dirs(base_root);
        let session_dir = base_root.join(format!(
            "s_{}_{}_{:08x}",
            std::process::id(),
            role,
            rand::random::<u32>()
        ));
        let _ = fs::create_dir_all(&session_dir);
        Self {
            session_dir,
            active_incomplete: None,
            completed_dirs: VecDeque::new(),
        }
    }

    pub fn begin_transfer(&mut self, transfer_id: u64) -> Result<PathBuf> {
        self.abort_incomplete();
        let dir = self.session_dir.join(format!("t_{transfer_id}"));
        if dir.exists() {
            let _ = fs::remove_dir_all(&dir);
        }
        fs::create_dir_all(&dir)
            .with_context(|| format!("创建剪贴板缓存目录 {} 失败", dir.display()))?;
        self.active_incomplete = Some(dir.clone());
        Ok(dir)
    }

    pub fn abort_incomplete(&mut self) {
        if let Some(dir) = self.active_incomplete.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }

    pub fn mark_completed(&mut self, dir: PathBuf, bytes: u64) {
        if self.active_incomplete.as_deref() == Some(dir.as_path()) {
            self.active_incomplete = None;
        }
        self.completed_dirs.push_back((dir, bytes));
        while self.completed_dirs.len() > MAX_RETAINED_COMPLETED_TRANSFERS {
            if let Some((old_dir, _)) = self.completed_dirs.pop_front() {
                let _ = fs::remove_dir_all(old_dir);
            }
        }
    }

    #[cfg(test)]
    pub fn cleanup_all(&mut self) {
        self.abort_incomplete();
        self.completed_dirs.clear();
        let _ = fs::remove_dir_all(&self.session_dir);
    }
}

impl Drop for StagingManager {
    fn drop(&mut self) {
        self.abort_incomplete();
        // 仅保留最后一次 <= 256 MiB 的完成批次（方便用户刚断开远控后立即在桌面按 Ctrl+V 粘贴），其余立即删除
        while self.completed_dirs.len() > 1 {
            if let Some((old, _)) = self.completed_dirs.pop_front() {
                let _ = fs::remove_dir_all(old);
            }
        }
        if let Some((last_dir, bytes)) = self.completed_dirs.front() {
            if *bytes > 256 * 1024 * 1024 {
                let _ = fs::remove_dir_all(last_dir);
                self.completed_dirs.clear();
            }
        }
        if self.completed_dirs.is_empty() {
            let _ = fs::remove_dir_all(&self.session_dir);
        }
    }
}

/// 待发送的本地文件扫描清单
#[derive(Debug)]
pub struct OutboundFilePlan {
    pub total_bytes: u64,
    pub top_names: Vec<String>,
    pub entries: Vec<ClipboardFileEntry>,
    /// 与 `entries` 一一对应的本地源路径（目录项为 `None`）
    pub source_files: Vec<Option<PathBuf>>,
}

/// 扫描并校验本地复制的文件/文件夹列表（跳过符号链接防环，支持嵌套文件夹与重名顶层文件消歧）
pub fn build_outbound_file_plan(roots: &[PathBuf]) -> Result<OutboundFilePlan> {
    ensure!(!roots.is_empty(), "文件列表为空");
    let mut top_names = Vec::with_capacity(roots.len());
    let mut used_top_lower = HashSet::new();
    let mut entries = Vec::new();
    let mut source_files = Vec::new();
    let mut total_bytes = 0u64;

    for root in roots {
        let meta = fs::symlink_metadata(root)
            .with_context(|| format!("无法读取剪贴板文件元数据: {}", root.display()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let raw_name = root
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .ok_or_else(|| anyhow!("无效顶层路径: {}", root.display()))?;
        validate_single_filename(&raw_name)?;
        let unique_top = disambiguate_top_name(&raw_name, &mut used_top_lower);

        if meta.is_file() {
            let sz = meta.len();
            total_bytes = total_bytes
                .checked_add(sz)
                .ok_or_else(|| anyhow!("文件总大小溢出"))?;
            ensure!(
                total_bytes <= MAX_CLIPBOARD_FILES_TOTAL_BYTES,
                "复制的文件总大小超过 2 GiB 上限"
            );
            ensure!(
                entries.len() < MAX_CLIPBOARD_FILE_ENTRIES,
                "复制的文件数量超过 {} 项上限",
                MAX_CLIPBOARD_FILE_ENTRIES
            );
            top_names.push(unique_top.clone());
            entries.push(ClipboardFileEntry {
                rel_path: unique_top,
                is_dir: false,
                size: sz,
            });
            source_files.push(Some(root.clone()));
        } else if meta.is_dir() {
            top_names.push(unique_top.clone());
            let before_count = entries.len();
            let mut stack = vec![(root.clone(), unique_top.clone(), 1usize)];
            while let Some((dir_path, rel_prefix, depth)) = stack.pop() {
                ensure!(depth <= 32, "复制的文件夹层级超过 32 层上限");
                let mut child_items: Vec<_> = fs::read_dir(&dir_path)
                    .with_context(|| format!("无法遍历目录: {}", dir_path.display()))?
                    .flatten()
                    .collect();
                child_items.sort_by_key(|e| e.file_name());

                if child_items.is_empty() {
                    ensure!(
                        entries.len() < MAX_CLIPBOARD_FILE_ENTRIES,
                        "复制的文件条目超过上限"
                    );
                    entries.push(ClipboardFileEntry {
                        rel_path: rel_prefix,
                        is_dir: true,
                        size: 0,
                    });
                    source_files.push(None);
                    continue;
                }

                for child in child_items {
                    let Ok(cmeta) = child.metadata() else { continue };
                    let Ok(smeta) = fs::symlink_metadata(child.path()) else {
                        continue;
                    };
                    if smeta.file_type().is_symlink() {
                        continue;
                    }
                    let cname = child.file_name().to_string_lossy().into_owned();
                    if validate_single_filename(&cname).is_err() {
                        continue;
                    }
                    let child_rel = format!("{rel_prefix}/{cname}");
                    if cmeta.is_dir() {
                        stack.push((child.path(), child_rel, depth + 1));
                    } else if cmeta.is_file() {
                        let sz = cmeta.len();
                        total_bytes = total_bytes
                            .checked_add(sz)
                            .ok_or_else(|| anyhow!("文件总大小溢出"))?;
                        ensure!(
                            total_bytes <= MAX_CLIPBOARD_FILES_TOTAL_BYTES,
                            "复制的文件总大小超过 2 GiB 上限"
                        );
                        ensure!(
                            entries.len() < MAX_CLIPBOARD_FILE_ENTRIES,
                            "复制的文件数量超过 {} 项上限",
                            MAX_CLIPBOARD_FILE_ENTRIES
                        );
                        entries.push(ClipboardFileEntry {
                            rel_path: child_rel,
                            is_dir: false,
                            size: sz,
                        });
                        source_files.push(Some(child.path()));
                    }
                }
            }
            if entries.len() == before_count {
                entries.push(ClipboardFileEntry {
                    rel_path: unique_top,
                    is_dir: true,
                    size: 0,
                });
                source_files.push(None);
            }
        }
    }

    ensure!(!entries.is_empty(), "没有可传输的有效文件或目录");
    Ok(OutboundFilePlan {
        total_bytes,
        top_names,
        entries,
        source_files,
    })
}

fn disambiguate_top_name(raw: &str, used_lower: &mut HashSet<String>) -> String {
    let key = raw.to_lowercase();
    if used_lower.insert(key) {
        return raw.to_string();
    }
    let (stem, ext) = match raw.rfind('.') {
        Some(idx) if idx > 0 => (&raw[..idx], &raw[idx..]),
        _ => (raw, ""),
    };
    for i in 2..10_000 {
        let cand = format!("{stem} ({i}){ext}");
        if used_lower.insert(cand.to_lowercase()) {
            return cand;
        }
    }
    raw.to_string()
}

fn format_files_label(top_names: &[String]) -> String {
    match top_names.len() {
        0 => "文件".to_string(),
        1 => top_names[0].clone(),
        n => format!("{} 等 {n} 项", top_names[0]),
    }
}

/// 同一批本地文件在 OS 剪贴板序列号再次变化时允许重发的最小防抖间隔（避免 Explorer 单次复制触发双 seq 变更导致重复传大文件）
const LOCAL_FILE_RESYNC_DEBOUNCE: Duration = Duration::from_millis(1500);

/// 同一张本地图片在 OS 剪贴板序列号再次变化时允许重发的最小防抖间隔（避免微信/截图工具单次复制触发双 seq 变更导致重复传大图）
const LOCAL_IMAGE_RESYNC_DEBOUNCE: Duration = Duration::from_millis(1500);

/// 纯逻辑文本防回环状态机（保留全部跨平台无头单测覆盖）
#[derive(Debug, Default)]
struct ClipboardSyncTracker {
    last_synced_norm: Option<String>,
    /// 仅作为连接/切回控制时的静默基线（尚未实际推送给对端）；
    /// 若本机 OS 剪贴板序列号随后递增，允许用户显式再次复制同一段文本并触发发送。
    baseline_only: bool,
}

impl ClipboardSyncTracker {
    fn is_valid(text: &str) -> bool {
        !text.is_empty() && text.len() <= MAX_CLIPBOARD_TEXT_BYTES
    }

    fn should_accept_remote(&self, text: &str) -> bool {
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

    fn should_accept_local_with_change(&self, text: &str, os_changed: bool) -> bool {
        if !Self::is_valid(text) {
            return false;
        }
        if os_changed && self.baseline_only {
            return true;
        }
        let norm = normalize_for_dedup(text);
        self.last_synced_norm.as_deref() != Some(norm.as_ref())
    }

    fn commit(&mut self, text: &str) {
        if Self::is_valid(text) {
            self.last_synced_norm = Some(normalize_for_dedup(text).into_owned());
            self.baseline_only = false;
        }
    }

    fn seed_baseline(&mut self, text: &str) {
        if Self::is_valid(text) {
            self.last_synced_norm = Some(normalize_for_dedup(text).into_owned());
            self.baseline_only = true;
        }
    }

    fn clear(&mut self) {
        self.last_synced_norm = None;
        self.baseline_only = false;
    }
}

/// 图片与文件的防回环与重复制状态机
#[derive(Default)]
struct BulkSyncTracker {
    /// 连接前或只读态下本机已存在的图片静默基线（不主动推送；但若 OS 序列号随后变化，允许用户显式重复制）
    baseline_image: Option<[u8; 32]>,
    /// 最近一次已同步图片的规范化哈希集合（含写入系统剪贴板后回读的哈希，兼容 macOS TIFF / Windows DIB 转换）与时间点；
    /// 当本机或远端切换为文本/文件/空剪贴板时立即清空，确保“复制图 A -> 复制文本/文件 -> 再复制图 A”始终正常同步。
    last_synced_image: Option<(Vec<[u8; 32]>, Instant)>,
    baseline_files_fp: Option<[u8; 32]>,
    last_sent_files: Option<([u8; 32], Instant)>,
}

impl BulkSyncTracker {
    fn seed_baseline_image(&mut self, hash: [u8; 32]) {
        self.baseline_image = Some(hash);
        self.last_synced_image = None;
    }

    fn matches_last_synced_image(&self, hash: &[u8; 32]) -> bool {
        self.last_synced_image
            .as_ref()
            .is_some_and(|(hashes, _)| hashes.iter().any(|h| h == hash))
    }

    fn should_accept_remote_image(&self, hash: &[u8; 32]) -> bool {
        !self.matches_last_synced_image(hash)
    }

    fn should_send_local_image(&self, hash: &[u8; 32], os_changed: bool, now: Instant) -> bool {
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

    fn commit_local_image(&mut self, hash: [u8; 32], now: Instant) {
        self.baseline_image = None;
        self.last_synced_image = Some((vec![hash], now));
    }

    fn commit_remote_image(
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

    fn clear_image(&mut self) {
        self.baseline_image = None;
        self.last_synced_image = None;
    }

    fn seed_baseline_files(&mut self, fp: [u8; 32]) {
        self.baseline_files_fp = Some(fp);
        self.last_sent_files = None;
    }

    fn should_send_local_files(&self, fp: &[u8; 32], os_changed: bool, now: Instant) -> bool {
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

    fn commit_local_files(&mut self, fp: [u8; 32], now: Instant) {
        self.baseline_files_fp = None;
        self.last_sent_files = Some((fp, now));
    }

    fn clear_local_files(&mut self) {
        self.baseline_files_fp = None;
        self.last_sent_files = None;
    }
}

/// 纯 Rust 解码 Windows `CF_DIB` / `CF_DIBV5` 内存块为紧凑 RGBA8（`width × height × 4`）。
///
/// 彻底绕开 `arboard 3.7.0` + `image 0.25.10` 在 32-bit `BITMAPV5HEADER` (`BI_RGB` + `bV5AlphaMask = 0xff000000`)
/// 上原地改写 `BI_BITFIELDS` 导致多跳 12 字节掩码偏移并报 `ConversionFailure` 的上游 Bug：
/// - 严格遵循微软 DIB 规范：仅 `biSize == 40` (`BITMAPINFOHEADER`) + `BI_BITFIELDS`/`BI_ALPHABITFIELDS`
///   在头后紧跟 12/16 字节位掩码；`biSize >= 52` (`BITMAPV2`..`BITMAPV5`) 的位掩码内嵌于头内 `[40..56]`，像素紧随头+调色板之后；
/// - 支持 32bpp / 24bpp / 16bpp / 8bpp、`BI_RGB` / `BI_BITFIELDS` / `BI_ALPHABITFIELDS`、自底向上 (`biHeight > 0`)
///   与自顶向下 (`biHeight < 0`)；
/// - 智能处理 32bpp Alpha：保留真实透明通道（微信/Chrome/Edge/PixPin/Snipaste），同时在全图 Alpha 均为 0
///   （传统 GDI BGRX 截屏）时自动补全不透明 Alpha=255。
#[cfg(any(windows, test))]
pub(crate) fn decode_windows_dib_to_rgba(dib: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;
    const BI_ALPHABITFIELDS: u32 = 6;

    #[inline]
    fn read_u16_le(buf: &[u8], off: usize) -> u16 {
        u16::from_le_bytes([buf[off], buf[off + 1]])
    }
    #[inline]
    fn read_u32_le(buf: &[u8], off: usize) -> u32 {
        u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
    }
    #[inline]
    fn read_i32_le(buf: &[u8], off: usize) -> i32 {
        i32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
    }
    #[inline]
    fn extract_masked_u8(pixel: u32, mask: u32) -> u8 {
        if mask == 0 {
            return 0;
        }
        let shift = mask.trailing_zeros();
        let shifted = (pixel & mask) >> shift;
        let max_val = mask >> shift;
        if max_val == 0 {
            return 0;
        }
        if max_val == 0xFF {
            return shifted as u8;
        }
        ((shifted as u64 * 255 + (max_val as u64 / 2)) / (max_val as u64)) as u8
    }

    ensure!(dib.len() >= 40, "DIB 数据长度不足 ({} < 40)", dib.len());
    let header_size = read_u32_le(dib, 0) as usize;
    ensure!(
        header_size >= 40 && header_size <= dib.len(),
        "非法 DIB 头长度: {header_size} (总长 {})",
        dib.len()
    );
    let raw_width = read_i32_le(dib, 4);
    let raw_height = read_i32_le(dib, 8);
    ensure!(
        raw_width > 0 && raw_height != 0 && raw_height != i32::MIN,
        "非法 DIB 图像尺寸: {raw_width}×{raw_height}"
    );
    let width = raw_width as u32;
    let top_down = raw_height < 0;
    let height = raw_height.unsigned_abs();
    let out_bytes = (width as u64)
        .checked_mul(height as u64)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| anyhow!("DIB 图像尺寸溢出: {width}×{height}"))?;
    ensure!(
        out_bytes <= MAX_CLIPBOARD_IMAGE_RAW_BYTES,
        "DIB 图像超出大小上限 ({width}×{height}, {} MiB)",
        out_bytes / (1024 * 1024)
    );

    let bit_count = read_u16_le(dib, 14);
    let compression = read_u32_le(dib, 16);
    let clr_used = read_u32_le(dib, 32) as usize;
    ensure!(
        matches!(compression, BI_RGB | BI_BITFIELDS | BI_ALPHABITFIELDS),
        "暂不支持压缩 DIB 格式 (compression={compression}, bpp={bit_count})"
    );

    let (extra_mask_bytes, mut r_mask, mut g_mask, mut b_mask, mut a_mask) = if header_size == 40 {
        match compression {
            BI_BITFIELDS if matches!(bit_count, 16 | 32) => {
                ensure!(
                    dib.len() >= 52,
                    "BITMAPINFOHEADER BI_BITFIELDS 缺少 12 字节位掩码"
                );
                (
                    12usize,
                    read_u32_le(dib, 40),
                    read_u32_le(dib, 44),
                    read_u32_le(dib, 48),
                    0u32,
                )
            }
            BI_ALPHABITFIELDS if matches!(bit_count, 16 | 32) => {
                ensure!(
                    dib.len() >= 56,
                    "BITMAPINFOHEADER BI_ALPHABITFIELDS 缺少 16 字节位掩码"
                );
                (
                    16usize,
                    read_u32_le(dib, 40),
                    read_u32_le(dib, 44),
                    read_u32_le(dib, 48),
                    read_u32_le(dib, 52),
                )
            }
            _ => (0usize, 0u32, 0u32, 0u32, 0u32),
        }
    } else if header_size >= 52 {
        let rm = read_u32_le(dib, 40);
        let gm = read_u32_le(dib, 44);
        let bm = read_u32_le(dib, 48);
        let am = if header_size >= 56 {
            read_u32_le(dib, 52)
        } else {
            0
        };
        (0usize, rm, gm, bm, am)
    } else {
        (0usize, 0u32, 0u32, 0u32, 0u32)
    };

    let palette_entries = if bit_count <= 8 {
        if clr_used == 0 {
            1usize << bit_count
        } else {
            clr_used
        }
    } else {
        clr_used
    };
    let palette_offset = header_size
        .checked_add(extra_mask_bytes)
        .ok_or_else(|| anyhow!("DIB 调色板偏移溢出"))?;
    let palette_bytes = palette_entries
        .checked_mul(4)
        .ok_or_else(|| anyhow!("DIB 调色板长度溢出"))?;
    let pixel_offset = palette_offset
        .checked_add(palette_bytes)
        .ok_or_else(|| anyhow!("DIB 像素偏移溢出"))?;

    let bits_per_row = (width as usize)
        .checked_mul(bit_count as usize)
        .ok_or_else(|| anyhow!("DIB 行宽溢出"))?;
    let row_stride = bits_per_row
        .checked_add(31)
        .ok_or_else(|| anyhow!("DIB 行步长溢出"))?
        / 32
        * 4;
    let pixel_bytes = row_stride
        .checked_mul(height as usize)
        .ok_or_else(|| anyhow!("DIB 像素总长度溢出"))?;
    let pixel_end = pixel_offset
        .checked_add(pixel_bytes)
        .ok_or_else(|| anyhow!("DIB 像素结束偏移溢出"))?;
    ensure!(
        pixel_end <= dib.len(),
        "DIB 像素区越界 (offset={pixel_offset}, need={pixel_bytes}, total={}, hdr={header_size}, comp={compression}, bpp={bit_count})",
        dib.len()
    );

    let pixels = &dib[pixel_offset..pixel_end];
    let mut rgba = vec![0u8; out_bytes as usize];
    let w_usize = width as usize;
    let h_usize = height as usize;

    match bit_count {
        32 => {
            if compression == BI_RGB {
                // BI_RGB 32bpp 固定为 BGRA 字节序；若为 V3/V4/V5 头且明确 bV5AlphaMask == 0，则直接按不透明处理
                let read_alpha = if header_size >= 56 { a_mask != 0 } else { true };
                let mut any_alpha_nonzero = false;
                let mut any_rgb_nonzero = false;
                for src_y in 0..h_usize {
                    let dst_y = if top_down { src_y } else { h_usize - 1 - src_y };
                    let src_row = &pixels[src_y * row_stride..src_y * row_stride + w_usize * 4];
                    let dst_row = &mut rgba[dst_y * w_usize * 4..(dst_y + 1) * w_usize * 4];
                    for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                        let r = s[2];
                        let g = s[1];
                        let b = s[0];
                        let a = if read_alpha { s[3] } else { 255 };
                        if a != 0 {
                            any_alpha_nonzero = true;
                        }
                        if (r | g | b) != 0 {
                            any_rgb_nonzero = true;
                        }
                        d[0] = r;
                        d[1] = g;
                        d[2] = b;
                        d[3] = a;
                    }
                }
                if read_alpha
                    && !any_alpha_nonzero
                    && (header_size < 56 || any_rgb_nonzero)
                {
                    for px in rgba.chunks_exact_mut(4) {
                        px[3] = 255;
                    }
                }
            } else {
                if r_mask == 0 && g_mask == 0 && b_mask == 0 {
                    r_mask = 0x00FF_0000;
                    g_mask = 0x0000_FF00;
                    b_mask = 0x0000_00FF;
                }
                let standard_bgra =
                    r_mask == 0x00FF_0000 && g_mask == 0x0000_FF00 && b_mask == 0x0000_00FF;
                let standard_alpha = a_mask == 0xFF00_0000;
                let has_alpha = a_mask != 0;
                let mut any_alpha_nonzero = false;
                let mut any_rgb_nonzero = false;

                for src_y in 0..h_usize {
                    let dst_y = if top_down { src_y } else { h_usize - 1 - src_y };
                    let src_row = &pixels[src_y * row_stride..src_y * row_stride + w_usize * 4];
                    let dst_row = &mut rgba[dst_y * w_usize * 4..(dst_y + 1) * w_usize * 4];
                    if standard_bgra && (a_mask == 0 || standard_alpha) {
                        for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                            let r = s[2];
                            let g = s[1];
                            let b = s[0];
                            let a = if has_alpha { s[3] } else { 255 };
                            if a != 0 {
                                any_alpha_nonzero = true;
                            }
                            if (r | g | b) != 0 {
                                any_rgb_nonzero = true;
                            }
                            d[0] = r;
                            d[1] = g;
                            d[2] = b;
                            d[3] = a;
                        }
                    } else {
                        for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                            let px = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                            let r = extract_masked_u8(px, r_mask);
                            let g = extract_masked_u8(px, g_mask);
                            let b = extract_masked_u8(px, b_mask);
                            let a = if has_alpha {
                                extract_masked_u8(px, a_mask)
                            } else {
                                255
                            };
                            if a != 0 {
                                any_alpha_nonzero = true;
                            }
                            if (r | g | b) != 0 {
                                any_rgb_nonzero = true;
                            }
                            d[0] = r;
                            d[1] = g;
                            d[2] = b;
                            d[3] = a;
                        }
                    }
                }
                if has_alpha && !any_alpha_nonzero && any_rgb_nonzero {
                    for px in rgba.chunks_exact_mut(4) {
                        px[3] = 255;
                    }
                }
            }
        }
        24 => {
            ensure!(compression == BI_RGB, "24bpp DIB 仅支持 BI_RGB");
            for src_y in 0..h_usize {
                let dst_y = if top_down { src_y } else { h_usize - 1 - src_y };
                let src_row = &pixels[src_y * row_stride..src_y * row_stride + w_usize * 3];
                let dst_row = &mut rgba[dst_y * w_usize * 4..(dst_y + 1) * w_usize * 4];
                for (s, d) in src_row.chunks_exact(3).zip(dst_row.chunks_exact_mut(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
        }
        16 => {
            if compression == BI_RGB || (r_mask == 0 && g_mask == 0 && b_mask == 0) {
                r_mask = 0x7C00;
                g_mask = 0x03E0;
                b_mask = 0x001F;
                a_mask = 0;
            }
            let has_alpha = a_mask != 0;
            let mut any_alpha_nonzero = false;
            let mut any_rgb_nonzero = false;
            for src_y in 0..h_usize {
                let dst_y = if top_down { src_y } else { h_usize - 1 - src_y };
                let src_row = &pixels[src_y * row_stride..src_y * row_stride + w_usize * 2];
                let dst_row = &mut rgba[dst_y * w_usize * 4..(dst_y + 1) * w_usize * 4];
                for (s, d) in src_row.chunks_exact(2).zip(dst_row.chunks_exact_mut(4)) {
                    let px = u16::from_le_bytes([s[0], s[1]]) as u32;
                    let r = extract_masked_u8(px, r_mask);
                    let g = extract_masked_u8(px, g_mask);
                    let b = extract_masked_u8(px, b_mask);
                    let a = if has_alpha {
                        extract_masked_u8(px, a_mask)
                    } else {
                        255
                    };
                    if a != 0 {
                        any_alpha_nonzero = true;
                    }
                    if (r | g | b) != 0 {
                        any_rgb_nonzero = true;
                    }
                    d[0] = r;
                    d[1] = g;
                    d[2] = b;
                    d[3] = a;
                }
            }
            if has_alpha && !any_alpha_nonzero && any_rgb_nonzero {
                for px in rgba.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }
        }
        8 => {
            ensure!(compression == BI_RGB, "8bpp DIB 仅支持 BI_RGB");
            let palette = &dib[palette_offset..palette_offset + palette_bytes];
            for src_y in 0..h_usize {
                let dst_y = if top_down { src_y } else { h_usize - 1 - src_y };
                let src_row = &pixels[src_y * row_stride..src_y * row_stride + w_usize];
                let dst_row = &mut rgba[dst_y * w_usize * 4..(dst_y + 1) * w_usize * 4];
                for (&idx, d) in src_row.iter().zip(dst_row.chunks_exact_mut(4)) {
                    let off = (idx as usize) * 4;
                    if off + 3 < palette.len() {
                        d[0] = palette[off + 2];
                        d[1] = palette[off + 1];
                        d[2] = palette[off];
                        d[3] = 255;
                    } else {
                        d[0] = 0;
                        d[1] = 0;
                        d[2] = 0;
                        d[3] = 255;
                    }
                }
            }
        }
        other => {
            return Err(anyhow!("暂不支持直接解码 {other}bpp DIB，需回退 GDI"));
        }
    }

    Ok((width, height, rgba))
}

/// 构造标准 124 字节 `BITMAPV5HEADER` (`BI_BITFIELDS` 32bpp 自底向上 BGRA) 内存块，用于写入 Windows `CF_DIBV5`
#[cfg(any(windows, test))]
pub(crate) fn build_windows_dibv5_bytes(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| anyhow!("构建 DIBV5 尺寸溢出"))?;
    ensure!(
        width > 0 && height > 0 && rgba.len() == expected,
        "构建 DIBV5 参数非法: {width}×{height}, len={}",
        rgba.len()
    );
    let mut out = vec![0u8; 124 + expected];
    out[0..4].copy_from_slice(&124u32.to_le_bytes()); // bV5Size
    out[4..8].copy_from_slice(&(width as i32).to_le_bytes()); // bV5Width
    out[8..12].copy_from_slice(&(height as i32).to_le_bytes()); // bV5Height (bottom-up)
    out[12..14].copy_from_slice(&1u16.to_le_bytes()); // bV5Planes
    out[14..16].copy_from_slice(&32u16.to_le_bytes()); // bV5BitCount
    out[16..20].copy_from_slice(&3u32.to_le_bytes()); // bV5Compression = BI_BITFIELDS
    out[20..24].copy_from_slice(&(expected as u32).to_le_bytes()); // bV5SizeImage
    out[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // bV5RedMask
    out[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // bV5GreenMask
    out[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // bV5BlueMask
    out[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // bV5AlphaMask
    out[56..60].copy_from_slice(&0x7352_4742u32.to_le_bytes()); // bV5CSType = LCS_sRGB
    out[108..112].copy_from_slice(&4u32.to_le_bytes()); // bV5Intent = LCS_GM_IMAGES

    let row_bytes = (width as usize) * 4;
    let h = height as usize;
    for y in 0..h {
        let src_row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        let dst_off = 124 + (h - 1 - y) * row_bytes;
        let dst_row = &mut out[dst_off..dst_off + row_bytes];
        for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            d[0] = s[2]; // B
            d[1] = s[1]; // G
            d[2] = s[0]; // R
            d[3] = s[3]; // A
        }
    }
    Ok(out)
}

#[cfg(windows)]
mod win_clip {
    use super::*;
    use std::ffi::OsString;
    use std::io::Cursor;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::sync::OnceLock;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, GlobalFree, ERROR_NO_TOKEN, ERROR_PRIVILEGE_NOT_HELD, HANDLE,
        HGLOBAL,
    };
    use windows::Win32::Graphics::Gdi::{
        GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DIB_RGB_COLORS, HBITMAP, HGDIOBJ,
    };
    use windows::Win32::Security::{ImpersonateLoggedOnUser, RevertToSelf};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, GetOpenClipboardWindow,
        IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{
        GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
    };
    use windows::Win32::System::Ole::{CF_BITMAP, CF_DIB, CF_DIBV5, CF_HDROP, CF_UNICODETEXT};
    use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    /// 普通用户进程无 `SE_TCB_NAME` 权限时记录一次，避免后续轮询重复触发 `WTSQueryUserToken` 系统调用
    static NO_TCB_PRIVILEGE: AtomicBool = AtomicBool::new(false);

    /// RAII 交互用户令牌模拟守卫：
    /// 当被控端 `service-host-worker` 以 `NT AUTHORITY\SYSTEM` 身份运行时，临时模拟当前控制台登录用户，
    /// 使 Explorer `OleSetClipboard` 延迟渲染 (`WM_RENDERFORMAT`)、用户映射盘与云盘路径均对剪贴板读取和文件打开可见；
    /// 离开作用域时立即 `RevertToSelf` + `CloseHandle`；在普通用户进程或锁屏无用户令牌时优雅降级不报错。
    pub(super) struct InteractiveUserImpersonationGuard {
        token: Option<HANDLE>,
        impersonating: bool,
    }

    impl InteractiveUserImpersonationGuard {
        pub(super) fn acquire() -> Self {
            if NO_TCB_PRIVILEGE.load(Ordering::Relaxed) {
                return Self {
                    token: None,
                    impersonating: false,
                };
            }
            unsafe {
                let session_id = WTSGetActiveConsoleSessionId();
                if session_id == 0xFFFF_FFFF {
                    return Self {
                        token: None,
                        impersonating: false,
                    };
                }
                let mut token = HANDLE::default();
                match WTSQueryUserToken(session_id, &mut token) {
                    Ok(()) => match ImpersonateLoggedOnUser(token) {
                        Ok(()) => Self {
                            token: Some(token),
                            impersonating: true,
                        },
                        Err(e) => {
                            let _ = CloseHandle(token);
                            tracing::debug!(
                                "ImpersonateLoggedOnUser(session={session_id}) 失败，降级使用当前令牌: {e}"
                            );
                            Self {
                                token: None,
                                impersonating: false,
                            }
                        }
                    },
                    Err(e) => {
                        if e.code() == ERROR_PRIVILEGE_NOT_HELD.to_hresult() {
                            NO_TCB_PRIVILEGE.store(true, Ordering::Relaxed);
                        } else if e.code() != ERROR_NO_TOKEN.to_hresult() {
                            tracing::debug!(
                                "WTSQueryUserToken(session={session_id}) 未获取到登录用户令牌: {e}"
                            );
                        }
                        Self {
                            token: None,
                            impersonating: false,
                        }
                    }
                }
            }
        }

        pub(super) fn is_active(&self) -> bool {
            self.impersonating
        }
    }

    impl Drop for InteractiveUserImpersonationGuard {
        fn drop(&mut self) {
            unsafe {
                if self.impersonating {
                    let _ = RevertToSelf();
                }
                if let Some(tok) = self.token.take() {
                    if !tok.is_invalid() {
                        let _ = CloseHandle(tok);
                    }
                }
            }
        }
    }

    struct ClipboardLock;

    impl ClipboardLock {
        fn open() -> std::result::Result<Self, windows::core::Error> {
            unsafe { OpenClipboard(None)? };
            Ok(Self)
        }
    }

    impl Drop for ClipboardLock {
        fn drop(&mut self) {
            let _ = unsafe { CloseClipboard() };
        }
    }

    pub(super) struct WinClipErrorThrottle {
        last_msg: String,
        last_logged_at: Option<Instant>,
    }

    impl WinClipErrorThrottle {
        pub(super) fn new() -> Self {
            Self {
                last_msg: String::new(),
                last_logged_at: None,
            }
        }

        pub(super) fn warn(&mut self, msg: String) {
            let should_log = self.last_msg != msg
                || self
                    .last_logged_at
                    .map_or(true, |t| t.elapsed() >= Duration::from_secs(5));
            if should_log {
                tracing::warn!("{msg}");
                self.last_msg = msg;
                self.last_logged_at = Some(Instant::now());
            }
        }
    }

    fn register_format_cached(slot: &'static OnceLock<u32>, name: &str) -> u32 {
        *slot.get_or_init(|| {
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) }
        })
    }

    fn png_clipboard_format() -> u32 {
        static FMT: OnceLock<u32> = OnceLock::new();
        register_format_cached(&FMT, "PNG")
    }

    fn preferred_drop_effect_format() -> u32 {
        static FMT: OnceLock<u32> = OnceLock::new();
        register_format_cached(&FMT, "Preferred DropEffect")
    }

    fn copy_hglobal_bytes(handle: HANDLE) -> Result<Vec<u8>> {
        let hglobal = HGLOBAL(handle.0);
        unsafe {
            let size = GlobalSize(hglobal);
            ensure!(size > 0, "GlobalSize 返回 0 (err={:?})", GetLastError());
            let ptr = GlobalLock(hglobal);
            ensure!(!ptr.is_null(), "GlobalLock 返回空指针 (err={:?})", GetLastError());
            let bytes = std::slice::from_raw_parts(ptr.cast::<u8>(), size).to_vec();
            let _ = GlobalUnlock(hglobal);
            Ok(bytes)
        }
    }

    fn alloc_hglobal_bytes(bytes: &[u8]) -> Result<HGLOBAL> {
        unsafe {
            let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes.len())
                .context("GlobalAlloc 失败")?;
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                let err = GetLastError();
                let _ = GlobalFree(Some(hmem));
                return Err(anyhow!("GlobalLock 失败 ({err:?})"));
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            let _ = GlobalUnlock(hmem);
            Ok(hmem)
        }
    }

    fn decode_png_to_rgba(png_bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
        use image::ImageDecoder;
        let decoder = image::codecs::png::PngDecoder::new(Cursor::new(png_bytes))
            .context("解析剪贴板 PNG 头失败")?;
        let (w, h) = decoder.dimensions();
        let raw_bytes = (w as u64)
            .checked_mul(h as u64)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| anyhow!("PNG 尺寸溢出: {w}×{h}"))?;
        ensure!(
            w > 0 && h > 0 && raw_bytes <= MAX_CLIPBOARD_IMAGE_RAW_BYTES,
            "PNG 图像尺寸非法或超限 ({w}×{h})"
        );
        let dyn_img = image::DynamicImage::from_decoder(decoder).context("解码剪贴板 PNG 失败")?;
        let rgba = dyn_img.into_rgba8().into_raw();
        Ok((w, h, rgba))
    }

    fn encode_rgba_to_png_fast(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
        use image::codecs::png::{CompressionType, FilterType, PngEncoder};
        use image::ImageEncoder;
        let mut out = Vec::new();
        let encoder =
            PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Sub);
        encoder
            .write_image(rgba, width, height, image::ExtendedColorType::Rgba8)
            .context("编码剪贴板 PNG 失败")?;
        Ok(out)
    }

    fn read_cf_hdrop_files(handle: HANDLE) -> Result<Vec<PathBuf>> {
        let hdrop = HDROP(handle.0);
        unsafe {
            let count = DragQueryFileW(hdrop, 0xFFFF_FFFF, None);
            ensure!(
                count > 0,
                "DragQueryFileW 返回 0 个文件 (err={:?})",
                GetLastError()
            );
            let mut files = Vec::with_capacity(count as usize);
            for i in 0..count {
                let len = DragQueryFileW(hdrop, i, None);
                if len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; len as usize + 1];
                let written = DragQueryFileW(hdrop, i, Some(&mut buf));
                if written > 0 {
                    let s = OsString::from_wide(&buf[..written as usize]);
                    files.push(PathBuf::from(s));
                }
            }
            ensure!(!files.is_empty(), "DragQueryFileW 未提取到有效路径");
            Ok(files)
        }
    }

    fn read_cf_bitmap_to_rgba(handle: HANDLE) -> Result<(u32, u32, Vec<u8>)> {
        let hbmp = HBITMAP(handle.0);
        unsafe {
            let mut bmp = BITMAP::default();
            let got = GetObjectW(
                HGDIOBJ(hbmp.0),
                std::mem::size_of::<BITMAP>() as i32,
                Some((&mut bmp as *mut BITMAP).cast()),
            );
            ensure!(got != 0, "GetObjectW(CF_BITMAP) 失败 ({:?})", GetLastError());
            ensure!(
                bmp.bmWidth > 0 && bmp.bmHeight > 0,
                "CF_BITMAP 尺寸非法 ({}×{})",
                bmp.bmWidth,
                bmp.bmHeight
            );
            let width = bmp.bmWidth as u32;
            let height = bmp.bmHeight as u32;
            let raw_bytes = (width as u64)
                .checked_mul(height as u64)
                .and_then(|px| px.checked_mul(4))
                .ok_or_else(|| anyhow!("CF_BITMAP 尺寸溢出"))?;
            ensure!(
                raw_bytes <= MAX_CLIPBOARD_IMAGE_RAW_BYTES,
                "CF_BITMAP 超出上限 ({width}×{height})"
            );

            let hdc = GetDC(None);
            ensure!(!hdc.is_invalid(), "GetDC(NULL) 失败 ({:?})", GetLastError());
            struct ScreenDcGuard(windows::Win32::Graphics::Gdi::HDC);
            impl Drop for ScreenDcGuard {
                fn drop(&mut self) {
                    let _ = unsafe { ReleaseDC(None, self.0) };
                }
            }
            let _dc_guard = ScreenDcGuard(hdc);

            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32), // Top-down BGRA
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut buf = vec![0u8; raw_bytes as usize];
            let lines = GetDIBits(
                hdc,
                hbmp,
                0,
                height,
                Some(buf.as_mut_ptr().cast()),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            ensure!(lines != 0, "GetDIBits(CF_BITMAP) 失败 ({:?})", GetLastError());

            let mut any_alpha_nonzero = false;
            for px in buf.chunks_exact_mut(4) {
                px.swap(0, 2); // BGRA -> RGBA
                if px[3] != 0 {
                    any_alpha_nonzero = true;
                }
            }
            if !any_alpha_nonzero {
                for px in buf.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }
            Ok((width, height, buf))
        }
    }

    fn read_cf_unicodetext(handle: HANDLE) -> Result<String> {
        let bytes = copy_hglobal_bytes(handle)?;
        let u16_count = bytes.len() / 2;
        let mut units = Vec::with_capacity(u16_count);
        for ch in bytes.chunks_exact(2) {
            let v = u16::from_le_bytes([ch[0], ch[1]]);
            if v == 0 {
                break;
            }
            units.push(v);
        }
        Ok(String::from_utf16_lossy(&units))
    }

    /// 原生读取已加锁的 Windows 剪贴板图片（顺序：PNG -> CF_DIBV5 -> CF_DIB -> CF_BITMAP）
    fn read_locked_windows_image() -> Option<Result<(u32, u32, Vec<u8>)>> {
        let png_fmt = png_clipboard_format();
        let png_avail =
            png_fmt != 0 && unsafe { IsClipboardFormatAvailable(png_fmt).is_ok() };
        let dibv5_avail = unsafe { IsClipboardFormatAvailable(CF_DIBV5.0 as u32).is_ok() };
        let dib_avail = unsafe { IsClipboardFormatAvailable(CF_DIB.0 as u32).is_ok() };
        let bmp_avail = unsafe { IsClipboardFormatAvailable(CF_BITMAP.0 as u32).is_ok() };

        if !png_avail && !dibv5_avail && !dib_avail && !bmp_avail {
            return None;
        }

        let mut errs: Vec<String> = Vec::new();
        if png_avail {
            match unsafe { GetClipboardData(png_fmt) }
                .context("GetClipboardData(PNG) 失败")
                .and_then(copy_hglobal_bytes)
                .and_then(|b| decode_png_to_rgba(&b))
            {
                Ok(img) => return Some(Ok(img)),
                Err(e) => errs.push(format!("PNG: {e:#}")),
            }
        }
        if dibv5_avail {
            match unsafe { GetClipboardData(CF_DIBV5.0 as u32) }
                .context("GetClipboardData(CF_DIBV5) 失败")
                .and_then(copy_hglobal_bytes)
                .and_then(|b| decode_windows_dib_to_rgba(&b))
            {
                Ok(img) => return Some(Ok(img)),
                Err(e) => errs.push(format!("CF_DIBV5: {e:#}")),
            }
        }
        if dib_avail {
            match unsafe { GetClipboardData(CF_DIB.0 as u32) }
                .context("GetClipboardData(CF_DIB) 失败")
                .and_then(copy_hglobal_bytes)
                .and_then(|b| decode_windows_dib_to_rgba(&b))
            {
                Ok(img) => return Some(Ok(img)),
                Err(e) => errs.push(format!("CF_DIB: {e:#}")),
            }
        }
        if bmp_avail {
            match unsafe { GetClipboardData(CF_BITMAP.0 as u32) }
                .context("GetClipboardData(CF_BITMAP) 失败")
                .and_then(read_cf_bitmap_to_rgba)
            {
                Ok(img) => return Some(Ok(img)),
                Err(e) => errs.push(format!("CF_BITMAP: {e:#}")),
            }
        }
        Some(Err(anyhow!(
            "[png={png_avail}, dibv5={dibv5_avail}, dib={dib_avail}, bmp={bmp_avail}] {}",
            errs.join(" | ")
        )))
    }

    pub(super) fn read_local_clipboard_windows(
        role: &str,
        throttle: &mut WinClipErrorThrottle,
    ) -> LocalClipboardItem {
        let imp = InteractiveUserImpersonationGuard::acquire();

        let mut last_open_err: Option<windows::core::Error> = None;
        let mut lock = None;
        for attempt in 0..3 {
            match ClipboardLock::open() {
                Ok(l) => {
                    lock = Some(l);
                    break;
                }
                Err(e) => {
                    last_open_err = Some(e);
                    if attempt < 2 {
                        std::thread::sleep(Duration::from_millis(12));
                    }
                }
            }
        }
        let Some(_lock) = lock else {
            let owner = unsafe { GetOpenClipboardWindow() }
                .ok()
                .filter(|h| !h.0.is_null());
            if owner.is_none() {
                if let Some(err) = last_open_err {
                    throttle.warn(format!(
                        "读取 Windows 剪贴板 OpenClipboard 失败 ({role}, impersonating={}, owner=null): {err}",
                        imp.is_active()
                    ));
                }
            }
            return LocalClipboardItem::Occupied;
        };

        // 1. 最高优先级：文件列表 CF_HDROP
        if unsafe { IsClipboardFormatAvailable(CF_HDROP.0 as u32).is_ok() } {
            match unsafe { GetClipboardData(CF_HDROP.0 as u32) }
                .map_err(|e| anyhow!("GetClipboardData(CF_HDROP) 失败: {e}"))
                .and_then(read_cf_hdrop_files)
            {
                Ok(files) => return LocalClipboardItem::Files(files),
                Err(e) => {
                    throttle.warn(format!(
                        "读取 Windows 文件剪贴板失败 ({role}, impersonating={}): {e:#}",
                        imp.is_active()
                    ));
                    return LocalClipboardItem::Empty;
                }
            }
        }

        // 2. 次高优先级：图片（PNG -> CF_DIBV5 -> CF_DIB -> CF_BITMAP）
        if let Some(img_res) = read_locked_windows_image() {
            match img_res {
                Ok((width, height, rgba)) => {
                    return LocalClipboardItem::Image {
                        width,
                        height,
                        rgba,
                    };
                }
                Err(e) => {
                    throttle.warn(format!(
                        "读取 Windows 图片剪贴板失败 ({role}, impersonating={}): {e:#}",
                        imp.is_active()
                    ));
                    return LocalClipboardItem::Empty;
                }
            }
        }

        // 3. 普通 UTF-16 文本 CF_UNICODETEXT
        if unsafe { IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_ok() } {
            match unsafe { GetClipboardData(CF_UNICODETEXT.0 as u32) }
                .map_err(|e| anyhow!("GetClipboardData(CF_UNICODETEXT) 失败: {e}"))
                .and_then(read_cf_unicodetext)
            {
                Ok(text) if !text.is_empty() => return LocalClipboardItem::Text(text),
                Ok(_) => {}
                Err(e) => {
                    throttle.warn(format!(
                        "读取 Windows 文本剪贴板失败 ({role}, impersonating={}): {e:#}",
                        imp.is_active()
                    ));
                }
            }
        }

        LocalClipboardItem::Empty
    }

    pub(super) fn readback_windows_image_sha256() -> Option<[u8; 32]> {
        let _imp = InteractiveUserImpersonationGuard::acquire();
        let _lock = ClipboardLock::open().ok()?;
        let Ok((w, h, rgba)) = read_locked_windows_image()? else {
            return None;
        };
        Some(canonical_rgba_sha256(w, h, &rgba))
    }

    pub(super) fn write_windows_text_with_retry(text: &str) -> bool {
        let imp = InteractiveUserImpersonationGuard::acquire();
        let wide_bytes: Vec<u8> = text
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect();
        let mut last_err = String::new();
        for attempt in 0..5 {
            match ClipboardLock::open() {
                Ok(_lock) => {
                    let hmem = match alloc_hglobal_bytes(&wide_bytes) {
                        Ok(h) => h,
                        Err(e) => {
                            last_err = format!("{e:#}");
                            break;
                        }
                    };
                    let res = unsafe {
                        EmptyClipboard()
                            .context("EmptyClipboard 失败")
                            .and_then(|()| {
                                SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hmem.0)))
                                    .context("SetClipboardData(CF_UNICODETEXT) 失败")
                            })
                    };
                    match res {
                        Ok(_) => return true,
                        Err(e) => {
                            let _ = unsafe { GlobalFree(Some(hmem)) };
                            last_err = format!("{e:#}");
                        }
                    }
                }
                Err(e) => {
                    last_err = format!("OpenClipboard 失败: {e}");
                }
            }
            if attempt < 4 {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        tracing::warn!(
            "写入本机文本剪贴板失败 (impersonating={}): {last_err}",
            imp.is_active()
        );
        false
    }

    pub(super) fn write_windows_image_with_retry(width: u32, height: u32, rgba: &[u8]) -> bool {
        let imp = InteractiveUserImpersonationGuard::acquire();
        let dibv5_bytes = match build_windows_dibv5_bytes(width, height, rgba) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("构造本机剪贴板 DIBV5 数据失败: {e:#}");
                return false;
            }
        };
        let png_bytes = encode_rgba_to_png_fast(width, height, rgba).ok();
        let png_fmt = png_clipboard_format();

        let mut last_err = String::new();
        for attempt in 0..5 {
            match ClipboardLock::open() {
                Ok(_lock) => {
                    let h_dib = match alloc_hglobal_bytes(&dibv5_bytes) {
                        Ok(h) => h,
                        Err(e) => {
                            last_err = format!("{e:#}");
                            break;
                        }
                    };
                    let res = unsafe {
                        EmptyClipboard()
                            .context("EmptyClipboard 失败")
                            .and_then(|()| {
                                SetClipboardData(CF_DIBV5.0 as u32, Some(HANDLE(h_dib.0)))
                                    .context("SetClipboardData(CF_DIBV5) 失败")
                            })
                    };
                    match res {
                        Ok(_) => {
                            // 同一次剪贴板事务中附加 PNG 格式，兼顾微信/Chrome/Office 等应用的无损 Alpha 粘贴体验
                            if png_fmt != 0 {
                                if let Some(ref png) = png_bytes {
                                    if let Ok(h_png) = alloc_hglobal_bytes(png) {
                                        if unsafe {
                                            SetClipboardData(png_fmt, Some(HANDLE(h_png.0)))
                                        }
                                        .is_err()
                                        {
                                            let _ = unsafe { GlobalFree(Some(h_png)) };
                                        }
                                    }
                                }
                            }
                            return true;
                        }
                        Err(e) => {
                            let _ = unsafe { GlobalFree(Some(h_dib)) };
                            last_err = format!("{e:#}");
                        }
                    }
                }
                Err(e) => {
                    last_err = format!("OpenClipboard 失败: {e}");
                }
            }
            if attempt < 4 {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        let owner = unsafe { GetOpenClipboardWindow() }
            .ok()
            .map(|h| h.0);
        tracing::warn!(
            "写入本机图片剪贴板失败 ({width}×{height}, impersonating={}, owner_hwnd={owner:?}): {last_err}",
            imp.is_active()
        );
        false
    }

    pub(super) fn write_windows_files_with_retry(paths: &[PathBuf]) -> bool {
        if paths.is_empty() {
            return false;
        }
        let imp = InteractiveUserImpersonationGuard::acquire();

        // 构造 DROPFILES (20 bytes) + UTF-16 双 NUL 终止文件路径列表
        let mut drop_buf = Vec::with_capacity(20 + paths.len() * 64);
        drop_buf.extend_from_slice(&20u32.to_le_bytes()); // pFiles
        drop_buf.extend_from_slice(&0i32.to_le_bytes()); // pt.x
        drop_buf.extend_from_slice(&0i32.to_le_bytes()); // pt.y
        drop_buf.extend_from_slice(&0i32.to_le_bytes()); // fNC = FALSE
        drop_buf.extend_from_slice(&1i32.to_le_bytes()); // fWide = TRUE
        for p in paths {
            for u in p.as_os_str().encode_wide() {
                drop_buf.extend_from_slice(&u.to_le_bytes());
            }
            drop_buf.extend_from_slice(&0u16.to_le_bytes());
        }
        drop_buf.extend_from_slice(&0u16.to_le_bytes()); // 终止空串

        const DROPEFFECT_COPY: u32 = 1;
        let effect_bytes = DROPEFFECT_COPY.to_le_bytes();
        let effect_fmt = preferred_drop_effect_format();

        let mut last_err = String::new();
        for attempt in 0..5 {
            match ClipboardLock::open() {
                Ok(_lock) => {
                    let h_drop = match alloc_hglobal_bytes(&drop_buf) {
                        Ok(h) => h,
                        Err(e) => {
                            last_err = format!("{e:#}");
                            break;
                        }
                    };
                    let res = unsafe {
                        EmptyClipboard()
                            .context("EmptyClipboard 失败")
                            .and_then(|()| {
                                SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(h_drop.0)))
                                    .context("SetClipboardData(CF_HDROP) 失败")
                            })
                    };
                    match res {
                        Ok(_) => {
                            if effect_fmt != 0 {
                                if let Ok(h_eff) = alloc_hglobal_bytes(&effect_bytes) {
                                    if unsafe {
                                        SetClipboardData(effect_fmt, Some(HANDLE(h_eff.0)))
                                    }
                                    .is_err()
                                    {
                                        let _ = unsafe { GlobalFree(Some(h_eff)) };
                                    }
                                }
                            }
                            return true;
                        }
                        Err(e) => {
                            let _ = unsafe { GlobalFree(Some(h_drop)) };
                            last_err = format!("{e:#}");
                        }
                    }
                }
                Err(e) => {
                    last_err = format!("OpenClipboard 失败: {e}");
                }
            }
            if attempt < 4 {
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        let owner = unsafe { GetOpenClipboardWindow() }
            .ok()
            .map(|h| h.0);
        tracing::warn!(
            "写入本机文件剪贴板失败 ({} 项, impersonating={}, owner_hwnd={owner:?}): {last_err}",
            paths.len(),
            imp.is_active()
        );
        false
    }
}

#[cfg(windows)]
fn clipboard_seq_num() -> u32 {
    unsafe { windows::Win32::System::DataExchange::GetClipboardSequenceNumber() }
}

#[cfg(target_os = "macos")]
fn with_clipboard_pool<R>(f: impl FnOnce() -> R) -> R {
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

#[cfg(all(not(windows), not(target_os = "macos")))]
#[inline]
fn with_clipboard_pool<R>(f: impl FnOnce() -> R) -> R {
    f()
}

#[cfg(target_os = "macos")]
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

/// 立即在刚打开的 QUIC Stream 3 上发送一帧无副作用的激活消息（`Abort { transfer_id: 0 }`），
/// 促使 QUIC 立刻发出首个 `STREAM` 帧以唤醒对端 `accept_bi()`。
///
/// 背景：QUIC（`quinn`）中 `open_bi()` 仅在本地分配流 ID，直到真正写入字节后才会向对端通告该流。
/// 若主控端打开流后不先写入任何字节（例如刚连上时本机剪贴板为文本/空/旧文件），被控端会永久阻塞在
/// `accept_bi().await`，导致被控端复制文件或图片永远无法下发至主控端。
/// 由于真实 `transfer_id` 从 1 起递增，对端（包括历史版本）收到 `Abort { transfer_id: 0 }`
/// 时会静默忽略，完全向前/向后兼容。
pub async fn activate_bulk_stream<W>(writer: &mut W) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    write_framed_msg(writer, &ClipboardStreamMsg::Abort { transfer_id: 0 }).await
}

enum ClipSignal {
    RemoteText(String),
    RemoteImage {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        sha256: [u8; 32],
    },
    RemoteFiles {
        top_paths: Vec<PathBuf>,
    },
    Poke,
    RefreshBaseline,
    Stop,
}

enum OutboundBulkJob {
    Image {
        epoch: u64,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        sha256: [u8; 32],
    },
    Files {
        epoch: u64,
        roots: Vec<PathBuf>,
    },
}

/// 活动会话的双向全能剪贴板同步句柄；Drop 时立即唤醒后台线程并优雅回收资源
pub struct ClipboardSyncHandle {
    role: &'static str,
    staging_root: PathBuf,
    outbound_enabled: Arc<AtomicBool>,
    outbound_epoch: Arc<AtomicU64>,
    signal_tx: Mutex<Option<std_mpsc::Sender<ClipSignal>>>,
    bulk_rx: Mutex<Option<tokio_mpsc::Receiver<OutboundBulkJob>>>,
    progress_cb: Option<ClipboardProgressCallback>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl ClipboardSyncHandle {
    pub fn start(
        ctrl_out: tokio_mpsc::Sender<ControlMsg>,
        push_initial: bool,
        outbound_enabled: bool,
        role: &'static str,
    ) -> Self {
        Self::start_with_progress(ctrl_out, push_initial, outbound_enabled, role, None)
    }

    pub fn start_with_progress(
        ctrl_out: tokio_mpsc::Sender<ControlMsg>,
        push_initial: bool,
        outbound_enabled: bool,
        role: &'static str,
        progress_cb: Option<ClipboardProgressCallback>,
    ) -> Self {
        let staging_root = resolve_staging_root_dir();
        let outbound_flag = Arc::new(AtomicBool::new(outbound_enabled));
        let outbound_epoch = Arc::new(AtomicU64::new(0));
        let (signal_tx, signal_rx) = std_mpsc::channel::<ClipSignal>();
        let (bulk_tx, bulk_rx) = tokio_mpsc::channel::<OutboundBulkJob>(4);

        let outbound_bg = outbound_flag.clone();
        let epoch_bg = outbound_epoch.clone();
        let staging_bg = staging_root.clone();
        let join = std::thread::Builder::new()
            .name(format!("my-remote-clip-{role}"))
            .spawn(move || {
                run_clipboard_loop(
                    ctrl_out,
                    bulk_tx,
                    signal_rx,
                    outbound_bg,
                    epoch_bg,
                    staging_bg,
                    push_initial && outbound_enabled,
                    role,
                );
            })
            .ok();

        Self {
            role,
            staging_root,
            outbound_enabled: outbound_flag,
            outbound_epoch,
            signal_tx: Mutex::new(Some(signal_tx)),
            bulk_rx: Mutex::new(Some(bulk_rx)),
            progress_cb,
            join: Mutex::new(join),
        }
    }

    /// 收到对端 `ControlMsg::ClipboardText` 时写入本机系统剪贴板
    pub fn apply_remote_text(&self, text: String) {
        if ClipboardSyncTracker::is_valid(&text) {
            if let Ok(guard) = self.signal_tx.lock() {
                if let Some(tx) = guard.as_ref() {
                    let _ = tx.send(ClipSignal::RemoteText(text));
                }
            }
        }
    }

    fn apply_remote_image(&self, width: u32, height: u32, rgba: Vec<u8>, sha256: [u8; 32]) {
        if let Ok(guard) = self.signal_tx.lock() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.send(ClipSignal::RemoteImage {
                    width,
                    height,
                    rgba,
                    sha256,
                });
            }
        }
    }

    fn apply_remote_files(&self, top_paths: Vec<PathBuf>) {
        if !top_paths.is_empty() {
            if let Ok(guard) = self.signal_tx.lock() {
                if let Some(tx) = guard.as_ref() {
                    let _ = tx.send(ClipSignal::RemoteFiles { top_paths });
                }
            }
        }
    }

    /// 立即触发一次本机剪贴板变更探测（如远控窗口重新聚焦时）
    pub fn trigger_immediate_sync(&self) {
        if self.outbound_enabled.load(Ordering::Relaxed) {
            if let Ok(guard) = self.signal_tx.lock() {
                if let Some(tx) = guard.as_ref() {
                    let _ = tx.send(ClipSignal::Poke);
                }
            }
        }
    }

    /// 动态切换出站剪贴板推送开关（如 HUD 切换只读/控制模式）
    pub fn set_outbound_enabled(&self, enabled: bool) {
        let prev = self.outbound_enabled.swap(enabled, Ordering::AcqRel);
        if prev && !enabled {
            // 切入只读模式时立即中止正在上传的大文件/图片流
            self.outbound_epoch.fetch_add(1, Ordering::AcqRel);
        } else if !prev && enabled {
            if let Ok(guard) = self.signal_tx.lock() {
                if let Some(tx) = guard.as_ref() {
                    let _ = tx.send(ClipSignal::RefreshBaseline);
                }
            }
        }
    }

    fn emit_progress(&self, progress: Option<ClipboardTransferProgress>) {
        if let Some(cb) = &self.progress_cb {
            cb(progress);
        }
    }

    /// 驱动 QUIC Stream 3（或任意双向异步流）上的图片与多文件分块并发收发
    pub async fn drive_bulk_io<W, R>(self: Arc<Self>, writer: W, reader: R) -> Result<()>
    where
        W: AsyncWrite + Unpin + Send + 'static,
        R: AsyncRead + Unpin + Send + 'static,
    {
        let role = self.role;
        let bulk_rx = self.bulk_rx.lock().ok().and_then(|mut g| g.take());
        let send_self = self.clone();
        let recv_self = self.clone();

        let send_fut = async move {
            if let Some(rx) = bulk_rx {
                run_bulk_sender(send_self, writer, rx).await
            } else {
                Ok(())
            }
        };
        let recv_fut = run_bulk_receiver(recv_self, reader);

        tokio::select! {
            res = send_fut => {
                match &res {
                    Ok(()) => tracing::info!("剪贴板 Stream 3 发送协程正常结束 ({role})"),
                    Err(e) => tracing::warn!("剪贴板 Stream 3 发送协程异常退出 ({role}): {e:#}"),
                }
                res
            }
            res = recv_fut => {
                match &res {
                    Ok(()) => tracing::info!("剪贴板 Stream 3 接收协程正常结束 ({role})"),
                    Err(e) => tracing::warn!("剪贴板 Stream 3 接收协程异常退出 ({role}): {e:#}"),
                }
                res
            }
        }
    }
}

impl Drop for ClipboardSyncHandle {
    fn drop(&mut self) {
        self.outbound_epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut g) = self.signal_tx.lock() {
            if let Some(tx) = g.take() {
                let _ = tx.send(ClipSignal::Stop);
            }
        }
        if let Ok(mut g) = self.join.lock() {
            if let Some(j) = g.take() {
                let _ = j.join();
            }
        }
    }
}

// ───────────────────── Stream 3 异步分块发送与接收管线 ─────────────────────

async fn run_bulk_sender<W>(
    handle: Arc<ClipboardSyncHandle>,
    mut writer: W,
    mut rx: tokio_mpsc::Receiver<OutboundBulkJob>,
) -> Result<()>
where
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut next_transfer_id = 1u64;

    while let Some(mut job) = rx.recv().await {
        // 若队列中有更新的剪贴板任务，直接跳到最新一条
        while let Ok(newer) = rx.try_recv() {
            job = newer;
        }
        if !handle.outbound_enabled.load(Ordering::Relaxed) {
            continue;
        }

        let transfer_id = next_transfer_id;
        next_transfer_id += 1;

        match job {
            OutboundBulkJob::Image {
                epoch,
                width,
                height,
                rgba,
                sha256,
            } => {
                if handle.outbound_epoch.load(Ordering::Acquire) != epoch {
                    continue;
                }
                let raw_rgba_len = rgba.len() as u64;
                let label = format!("{width}×{height}");
                let compressed = match tokio::task::spawn_blocking(move || {
                    zstd::bulk::compress(&rgba, 1)
                })
                .await
                {
                    Ok(Ok(c)) => c,
                    Ok(Err(e)) => {
                        tracing::warn!("压缩剪贴板图片失败: {e}");
                        continue;
                    }
                    Err(_) => continue,
                };

                if handle.outbound_epoch.load(Ordering::Acquire) != epoch {
                    continue;
                }

                let total_wire = compressed.len() as u64;
                tracing::info!(
                    "开始发送剪贴板图片 ({}, id={transfer_id}): {label}, raw={} KiB, zstd={} KiB",
                    handle.role,
                    raw_rgba_len / 1024,
                    total_wire / 1024
                );
                handle.emit_progress(Some(ClipboardTransferProgress {
                    transfer_id,
                    direction: TransferDirection::Upload,
                    kind: TransferKind::Image,
                    label: label.clone(),
                    transferred_bytes: 0,
                    total_bytes: total_wire.max(1),
                    completed: false,
                    error: None,
                }));

                write_framed_msg(
                    &mut writer,
                    &ClipboardStreamMsg::ImageStart {
                        transfer_id,
                        width,
                        height,
                        raw_rgba_len,
                        compressed_len: total_wire,
                        content_sha256: sha256,
                    },
                )
                .await?;

                let mut sent = 0u64;
                let mut aborted = false;
                let mut last_ui_tick = Instant::now();
                for ch in compressed.chunks(CLIPBOARD_CHUNK_BYTES) {
                    if handle.outbound_epoch.load(Ordering::Acquire) != epoch
                        || !handle.outbound_enabled.load(Ordering::Relaxed)
                    {
                        write_framed_msg(&mut writer, &ClipboardStreamMsg::Abort { transfer_id })
                            .await?;
                        aborted = true;
                        break;
                    }
                    write_framed_msg(
                        &mut writer,
                        &ClipboardStreamMsg::ImageChunk {
                            transfer_id,
                            data: ch.to_vec(),
                        },
                    )
                    .await?;
                    sent += ch.len() as u64;
                    if last_ui_tick.elapsed() >= Duration::from_millis(50) {
                        last_ui_tick = Instant::now();
                        handle.emit_progress(Some(ClipboardTransferProgress {
                            transfer_id,
                            direction: TransferDirection::Upload,
                            kind: TransferKind::Image,
                            label: label.clone(),
                            transferred_bytes: sent,
                            total_bytes: total_wire.max(1),
                            completed: false,
                            error: None,
                        }));
                    }
                }

                if aborted {
                    handle.emit_progress(None);
                    continue;
                }

                write_framed_msg(&mut writer, &ClipboardStreamMsg::ImageFinish { transfer_id })
                    .await?;
                tracing::info!(
                    "剪贴板图片发送完成 ({}, id={transfer_id}): {label}",
                    handle.role
                );
                handle.emit_progress(Some(ClipboardTransferProgress {
                    transfer_id,
                    direction: TransferDirection::Upload,
                    kind: TransferKind::Image,
                    label,
                    transferred_bytes: total_wire.max(1),
                    total_bytes: total_wire.max(1),
                    completed: true,
                    error: None,
                }));
            }
            OutboundBulkJob::Files { epoch, roots } => {
                if handle.outbound_epoch.load(Ordering::Acquire) != epoch {
                    continue;
                }
                let plan = match tokio::task::spawn_blocking(move || {
                    #[cfg(windows)]
                    let _imp = win_clip::InteractiveUserImpersonationGuard::acquire();
                    build_outbound_file_plan(&roots)
                })
                .await
                {
                    Ok(Ok(p)) => p,
                    Ok(Err(e)) => {
                        let msg = format!("{e}");
                        tracing::warn!("准备剪贴板文件传输失败: {msg}");
                        handle.emit_progress(Some(ClipboardTransferProgress {
                            transfer_id,
                            direction: TransferDirection::Upload,
                            kind: TransferKind::Files,
                            label: "文件剪贴板".to_string(),
                            transferred_bytes: 0,
                            total_bytes: 1,
                            completed: false,
                            error: Some(msg),
                        }));
                        continue;
                    }
                    Err(_) => continue,
                };

                if handle.outbound_epoch.load(Ordering::Acquire) != epoch {
                    continue;
                }

                let label = format_files_label(&plan.top_names);
                let total_bytes = plan.total_bytes.max(1);
                tracing::info!(
                    "开始发送剪贴板文件 ({}, id={transfer_id}): {label} ({} 项, {} bytes)",
                    handle.role,
                    plan.entries.len(),
                    plan.total_bytes
                );
                handle.emit_progress(Some(ClipboardTransferProgress {
                    transfer_id,
                    direction: TransferDirection::Upload,
                    kind: TransferKind::Files,
                    label: label.clone(),
                    transferred_bytes: 0,
                    total_bytes,
                    completed: false,
                    error: None,
                }));

                write_framed_msg(
                    &mut writer,
                    &ClipboardStreamMsg::FilesStart {
                        transfer_id,
                        total_bytes: plan.total_bytes,
                        top_names: plan.top_names.clone(),
                        entries: plan.entries.clone(),
                    },
                )
                .await?;

                let mut sent_total = 0u64;
                let mut aborted = false;
                let mut last_ui_tick = Instant::now();

                for (idx, (entry, src_opt)) in
                    plan.entries.iter().zip(plan.source_files.iter()).enumerate()
                {
                    if entry.is_dir {
                        continue;
                    }
                    let Some(src_path) = src_opt.clone() else {
                        continue;
                    };
                    let entry_index = idx as u32;

                    // 使用有界通道在 blocking 线程分块读取文件，绝不将大文件一次性装入内存
                    let (chunk_tx, mut chunk_rx) =
                        tokio_mpsc::channel::<Result<FileReadPiece>>(4);
                    let epoch_ref = handle.outbound_epoch.clone();
                    let out_flag = handle.outbound_enabled.clone();
                    let expected_size = entry.size;
                    let reader_job = tokio::task::spawn_blocking(move || {
                        #[cfg(windows)]
                        let _imp = win_clip::InteractiveUserImpersonationGuard::acquire();
                        let mut f = File::open(&src_path).with_context(|| {
                            format!("打开文件 {} 失败", src_path.display())
                        })?;
                        let mut buf = vec![0u8; CLIPBOARD_CHUNK_BYTES];
                        let mut hasher = Sha256::new();
                        let mut read_sum = 0u64;
                        loop {
                            if epoch_ref.load(Ordering::Acquire) != epoch
                                || !out_flag.load(Ordering::Relaxed)
                            {
                                return Ok(true); // cancelled
                            }
                            let n = f.read(&mut buf)?;
                            if n == 0 {
                                break;
                            }
                            read_sum += n as u64;
                            ensure!(
                                read_sum <= expected_size,
                                "文件在复制传输期间被修改变长"
                            );
                            hasher.update(&buf[..n]);
                            if chunk_tx
                                .blocking_send(Ok(FileReadPiece::Chunk(buf[..n].to_vec())))
                                .is_err()
                            {
                                return Ok(true);
                            }
                        }
                        ensure!(
                            read_sum == expected_size,
                            "文件在复制传输期间被截断 ({read_sum} != {expected_size})"
                        );
                        let digest: [u8; 32] = hasher.finalize().into();
                        let _ = chunk_tx.blocking_send(Ok(FileReadPiece::End(digest)));
                        Ok::<bool, anyhow::Error>(false)
                    });

                    while let Some(piece_res) = chunk_rx.recv().await {
                        if handle.outbound_epoch.load(Ordering::Acquire) != epoch
                            || !handle.outbound_enabled.load(Ordering::Relaxed)
                        {
                            aborted = true;
                            break;
                        }
                        match piece_res {
                            Ok(FileReadPiece::Chunk(data)) => {
                                let dlen = data.len() as u64;
                                write_framed_msg(
                                    &mut writer,
                                    &ClipboardStreamMsg::FileChunk {
                                        transfer_id,
                                        entry_index,
                                        data,
                                    },
                                )
                                .await?;
                                sent_total += dlen;
                                if last_ui_tick.elapsed() >= Duration::from_millis(50) {
                                    last_ui_tick = Instant::now();
                                    handle.emit_progress(Some(ClipboardTransferProgress {
                                        transfer_id,
                                        direction: TransferDirection::Upload,
                                        kind: TransferKind::Files,
                                        label: label.clone(),
                                        transferred_bytes: sent_total.min(total_bytes),
                                        total_bytes,
                                        completed: false,
                                        error: None,
                                    }));
                                }
                            }
                            Ok(FileReadPiece::End(sha256)) => {
                                write_framed_msg(
                                    &mut writer,
                                    &ClipboardStreamMsg::FileEntryEnd {
                                        transfer_id,
                                        entry_index,
                                        sha256,
                                    },
                                )
                                .await?;
                            }
                            Err(e) => {
                                tracing::warn!("读取剪贴板文件失败，中止本次传输: {e:#}");
                                aborted = true;
                                break;
                            }
                        }
                    }

                    match reader_job.await {
                        Ok(Ok(cancelled)) if cancelled => aborted = true,
                        Ok(Err(e)) => {
                            tracing::warn!("剪贴板文件读取异常: {e:#}");
                            aborted = true;
                        }
                        Err(_) => aborted = true,
                        _ => {}
                    }

                    if aborted {
                        write_framed_msg(&mut writer, &ClipboardStreamMsg::Abort { transfer_id })
                            .await?;
                        break;
                    }
                }

                if aborted {
                    handle.emit_progress(None);
                    continue;
                }

                write_framed_msg(&mut writer, &ClipboardStreamMsg::FilesFinish { transfer_id })
                    .await?;
                tracing::info!(
                    "剪贴板文件发送完成 ({}, id={transfer_id}): {label} ({} bytes)",
                    handle.role,
                    plan.total_bytes
                );
                handle.emit_progress(Some(ClipboardTransferProgress {
                    transfer_id,
                    direction: TransferDirection::Upload,
                    kind: TransferKind::Files,
                    label,
                    transferred_bytes: total_bytes,
                    total_bytes,
                    completed: true,
                    error: None,
                }));
            }
        }
    }
    Ok(())
}

enum FileReadPiece {
    Chunk(Vec<u8>),
    End([u8; 32]),
}

struct InboundImageState {
    transfer_id: u64,
    width: u32,
    height: u32,
    raw_rgba_len: usize,
    compressed_len: usize,
    content_sha256: [u8; 32],
    compressed_buf: Vec<u8>,
    label: String,
    last_ui_tick: Instant,
}

struct InboundFilesState {
    transfer_id: u64,
    staging_dir: PathBuf,
    total_bytes: u64,
    received_bytes: u64,
    top_names: Vec<String>,
    entries: Vec<ClipboardFileEntry>,
    resolved_paths: Vec<PathBuf>,
    completed_flags: Vec<bool>,
    open_file: Option<(u32, File, Sha256, u64)>,
    label: String,
    last_ui_tick: Instant,
}

enum InboundState {
    None,
    Image(InboundImageState),
    Files(InboundFilesState),
}

async fn run_bulk_receiver<R>(handle: Arc<ClipboardSyncHandle>, mut reader: R) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let mut staging = StagingManager::new(&handle.staging_root, handle.role);
    let mut state = InboundState::None;

    loop {
        let msg = match read_framed_msg_limited_opt::<_, ClipboardStreamMsg>(
            &mut reader,
            CLIPBOARD_STREAM_MAX_FRAME_BYTES,
        )
        .await
        {
            Ok(Some(m)) => m,
            Ok(None) => {
                staging.abort_incomplete();
                break;
            }
            Err(e) => {
                staging.abort_incomplete();
                handle.emit_progress(None);
                return Err(e.context("读取 Stream 3 剪贴板消息失败"));
            }
        };

        match msg {
            ClipboardStreamMsg::ImageStart {
                transfer_id,
                width,
                height,
                raw_rgba_len,
                compressed_len,
                content_sha256,
            } => {
                staging.abort_incomplete();
                state = InboundState::None;

                let expected_raw = (width as u64)
                    .checked_mul(height as u64)
                    .and_then(|px| px.checked_mul(4))
                    .unwrap_or(0);
                if width == 0
                    || height == 0
                    || expected_raw != raw_rgba_len
                    || raw_rgba_len > MAX_CLIPBOARD_IMAGE_RAW_BYTES
                    || compressed_len > MAX_CLIPBOARD_IMAGE_RAW_BYTES + 1024 * 1024
                {
                    tracing::warn!(
                        "拒绝非法剪贴板图片头: {width}x{height} raw={raw_rgba_len} comp={compressed_len}"
                    );
                    continue;
                }

                let label = format!("{width}×{height}");
                handle.emit_progress(Some(ClipboardTransferProgress {
                    transfer_id,
                    direction: TransferDirection::Download,
                    kind: TransferKind::Image,
                    label: label.clone(),
                    transferred_bytes: 0,
                    total_bytes: compressed_len.max(1),
                    completed: false,
                    error: None,
                }));

                state = InboundState::Image(InboundImageState {
                    transfer_id,
                    width,
                    height,
                    raw_rgba_len: raw_rgba_len as usize,
                    compressed_len: compressed_len as usize,
                    content_sha256,
                    compressed_buf: Vec::with_capacity((compressed_len as usize).min(16 * 1024 * 1024)),
                    label,
                    last_ui_tick: Instant::now(),
                });
            }
            ClipboardStreamMsg::ImageChunk { transfer_id, data } => {
                let InboundState::Image(st) = &mut state else {
                    continue;
                };
                if st.transfer_id != transfer_id {
                    continue;
                }
                if st.compressed_buf.len().saturating_add(data.len()) > st.compressed_len {
                    tracing::warn!("剪贴板图片压缩分片超出声明长度，丢弃本次传输");
                    state = InboundState::None;
                    handle.emit_progress(None);
                    continue;
                }
                st.compressed_buf.extend_from_slice(&data);
                if st.last_ui_tick.elapsed() >= Duration::from_millis(50) {
                    st.last_ui_tick = Instant::now();
                    handle.emit_progress(Some(ClipboardTransferProgress {
                        transfer_id,
                        direction: TransferDirection::Download,
                        kind: TransferKind::Image,
                        label: st.label.clone(),
                        transferred_bytes: st.compressed_buf.len() as u64,
                        total_bytes: (st.compressed_len as u64).max(1),
                        completed: false,
                        error: None,
                    }));
                }
            }
            ClipboardStreamMsg::ImageFinish { transfer_id } => {
                let prev = std::mem::replace(&mut state, InboundState::None);
                let InboundState::Image(st) = prev else {
                    continue;
                };
                if st.transfer_id != transfer_id || st.compressed_buf.len() != st.compressed_len {
                    handle.emit_progress(None);
                    continue;
                }
                let raw_len = st.raw_rgba_len;
                let width = st.width;
                let height = st.height;
                let expected_sha = st.content_sha256;
                let compressed_buf = st.compressed_buf;

                let decoded = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                    let rgba = zstd::bulk::decompress(&compressed_buf, raw_len)
                        .context("解压剪贴板图片失败")?;
                    ensure!(rgba.len() == raw_len, "剪贴板图片解压尺寸不匹配");
                    let actual = canonical_rgba_sha256(width, height, &rgba);
                    ensure!(actual == expected_sha, "剪贴板图片 SHA-256 校验不通过");
                    Ok(rgba)
                })
                .await;

                match decoded {
                    Ok(Ok(rgba)) => {
                        tracing::info!(
                            "已接收远端剪贴板图片 ({}, id={transfer_id}): {width}×{height}, zstd={} KiB",
                            handle.role,
                            st.compressed_len / 1024
                        );
                        handle.apply_remote_image(width, height, rgba, expected_sha);
                        handle.emit_progress(Some(ClipboardTransferProgress {
                            transfer_id,
                            direction: TransferDirection::Download,
                            kind: TransferKind::Image,
                            label: st.label,
                            transferred_bytes: (st.compressed_len as u64).max(1),
                            total_bytes: (st.compressed_len as u64).max(1),
                            completed: true,
                            error: None,
                        }));
                    }
                    Ok(Err(e)) => {
                        tracing::warn!("校验远端剪贴板图片失败: {e:#}");
                        handle.emit_progress(None);
                    }
                    Err(_) => handle.emit_progress(None),
                }
            }
            ClipboardStreamMsg::FilesStart {
                transfer_id,
                total_bytes,
                top_names,
                entries,
            } => {
                staging.abort_incomplete();
                state = InboundState::None;

                if entries.is_empty()
                    || entries.len() > MAX_CLIPBOARD_FILE_ENTRIES
                    || top_names.is_empty()
                    || top_names.len() > MAX_CLIPBOARD_FILE_ENTRIES
                    || total_bytes > MAX_CLIPBOARD_FILES_TOTAL_BYTES
                {
                    tracing::warn!("拒绝超限或空的文件剪贴板清单");
                    continue;
                }

                let mut valid = true;
                for tn in &top_names {
                    if validate_single_filename(tn).is_err() {
                        valid = false;
                        break;
                    }
                }
                if !valid {
                    tracing::warn!("拒绝包含非法顶层名称的文件剪贴板清单");
                    continue;
                }

                let staging_dir = match staging.begin_transfer(transfer_id) {
                    Ok(d) => d,
                    Err(e) => {
                        tracing::warn!("{e:#}");
                        continue;
                    }
                };

                let mut resolved_paths = Vec::with_capacity(entries.len());
                let mut completed_flags = Vec::with_capacity(entries.len());
                let mut sum_bytes = 0u64;
                for ent in &entries {
                    let Ok(clean_rel) = sanitize_relative_path(&ent.rel_path) else {
                        valid = false;
                        break;
                    };
                    let full_path = staging_dir.join(&clean_rel);
                    if ent.is_dir {
                        if fs::create_dir_all(&full_path).is_err() {
                            valid = false;
                            break;
                        }
                        completed_flags.push(true);
                    } else {
                        if let Some(parent) = full_path.parent() {
                            if fs::create_dir_all(parent).is_err() {
                                valid = false;
                                break;
                            }
                        }
                        sum_bytes = sum_bytes.saturating_add(ent.size);
                        completed_flags.push(false);
                    }
                    resolved_paths.push(full_path);
                }

                if !valid || sum_bytes != total_bytes {
                    tracing::warn!("文件剪贴板清单路径或总字节数校验失败，已清退缓存目录");
                    staging.abort_incomplete();
                    continue;
                }

                let label = format_files_label(&top_names);
                handle.emit_progress(Some(ClipboardTransferProgress {
                    transfer_id,
                    direction: TransferDirection::Download,
                    kind: TransferKind::Files,
                    label: label.clone(),
                    transferred_bytes: 0,
                    total_bytes: total_bytes.max(1),
                    completed: false,
                    error: None,
                }));

                state = InboundState::Files(InboundFilesState {
                    transfer_id,
                    staging_dir,
                    total_bytes,
                    received_bytes: 0,
                    top_names,
                    entries,
                    resolved_paths,
                    completed_flags,
                    open_file: None,
                    label,
                    last_ui_tick: Instant::now(),
                });
            }
            ClipboardStreamMsg::FileChunk {
                transfer_id,
                entry_index,
                data,
            } => {
                let InboundState::Files(st) = &mut state else {
                    continue;
                };
                if st.transfer_id != transfer_id {
                    continue;
                }
                let idx = entry_index as usize;
                if idx >= st.entries.len() || st.entries[idx].is_dir || st.completed_flags[idx] {
                    state = InboundState::None;
                    staging.abort_incomplete();
                    handle.emit_progress(None);
                    continue;
                }

                let need_open = st
                    .open_file
                    .as_ref()
                    .map(|(open_idx, _, _, _)| *open_idx != entry_index)
                    .unwrap_or(true);
                if need_open {
                    if st.open_file.is_some() {
                        // 上一个文件尚未收到 FileEntryEnd 就跳到了新文件 -> 非法乱序流
                        state = InboundState::None;
                        staging.abort_incomplete();
                        handle.emit_progress(None);
                        continue;
                    }
                    match File::create(&st.resolved_paths[idx]) {
                        Ok(f) => {
                            st.open_file = Some((entry_index, f, Sha256::new(), 0));
                        }
                        Err(e) => {
                            tracing::warn!("创建接收缓存文件失败: {e}");
                            state = InboundState::None;
                            staging.abort_incomplete();
                            handle.emit_progress(None);
                            continue;
                        }
                    }
                }

                let (_, file, hasher, written) = st.open_file.as_mut().unwrap();
                let next_written = written.saturating_add(data.len() as u64);
                if next_written > st.entries[idx].size || file.write_all(&data).is_err() {
                    state = InboundState::None;
                    staging.abort_incomplete();
                    handle.emit_progress(None);
                    continue;
                }
                hasher.update(&data);
                *written = next_written;
                st.received_bytes = st.received_bytes.saturating_add(data.len() as u64);

                if st.last_ui_tick.elapsed() >= Duration::from_millis(50) {
                    st.last_ui_tick = Instant::now();
                    let denom = st.total_bytes.max(1);
                    handle.emit_progress(Some(ClipboardTransferProgress {
                        transfer_id,
                        direction: TransferDirection::Download,
                        kind: TransferKind::Files,
                        label: st.label.clone(),
                        transferred_bytes: st.received_bytes.min(denom),
                        total_bytes: denom,
                        completed: false,
                        error: None,
                    }));
                }
            }
            ClipboardStreamMsg::FileEntryEnd {
                transfer_id,
                entry_index,
                sha256,
            } => {
                let InboundState::Files(st) = &mut state else {
                    continue;
                };
                if st.transfer_id != transfer_id {
                    continue;
                }
                let idx = entry_index as usize;
                if idx >= st.entries.len() || st.entries[idx].is_dir {
                    state = InboundState::None;
                    staging.abort_incomplete();
                    handle.emit_progress(None);
                    continue;
                }

                let finalized = match st.open_file.take() {
                    Some((open_idx, mut f, hasher, written)) if open_idx == entry_index => {
                        let _ = f.flush();
                        let actual: [u8; 32] = hasher.finalize().into();
                        written == st.entries[idx].size && actual == sha256
                    }
                    None if st.entries[idx].size == 0 => {
                        // 0 字节空文件尚未触发 FileChunk，在此直接创建并校验空哈希
                        match File::create(&st.resolved_paths[idx]) {
                            Ok(_) => {
                                let empty_sha: [u8; 32] = Sha256::digest([]).into();
                                empty_sha == sha256
                            }
                            Err(_) => false,
                        }
                    }
                    _ => false,
                };

                if !finalized {
                    tracing::warn!("剪贴板文件 #{entry_index} 大小或 SHA-256 校验失败，已清理缓存");
                    state = InboundState::None;
                    staging.abort_incomplete();
                    handle.emit_progress(None);
                    continue;
                }
                st.completed_flags[idx] = true;
            }
            ClipboardStreamMsg::FilesFinish { transfer_id } => {
                let prev = std::mem::replace(&mut state, InboundState::None);
                let InboundState::Files(st) = prev else {
                    continue;
                };
                if st.transfer_id != transfer_id
                    || st.open_file.is_some()
                    || !st.completed_flags.iter().all(|&ok| ok)
                {
                    staging.abort_incomplete();
                    handle.emit_progress(None);
                    continue;
                }

                let mut top_paths = Vec::with_capacity(st.top_names.len());
                for name in &st.top_names {
                    let p = st.staging_dir.join(name);
                    if p.exists() {
                        top_paths.push(p);
                    }
                }

                if top_paths.is_empty() {
                    staging.abort_incomplete();
                    handle.emit_progress(None);
                    continue;
                }

                staging.mark_completed(st.staging_dir, st.total_bytes);
                tracing::info!(
                    "已接收远端剪贴板文件 ({}, id={transfer_id}): {} ({} 项, {} bytes)",
                    handle.role,
                    st.label,
                    top_paths.len(),
                    st.total_bytes
                );
                handle.apply_remote_files(top_paths);
                let denom = st.total_bytes.max(1);
                handle.emit_progress(Some(ClipboardTransferProgress {
                    transfer_id,
                    direction: TransferDirection::Download,
                    kind: TransferKind::Files,
                    label: st.label,
                    transferred_bytes: denom,
                    total_bytes: denom,
                    completed: true,
                    error: None,
                }));
            }
            ClipboardStreamMsg::Abort { transfer_id } => {
                let matches_cur = match &state {
                    InboundState::Image(st) => st.transfer_id == transfer_id,
                    InboundState::Files(st) => st.transfer_id == transfer_id,
                    InboundState::None => false,
                };
                if matches_cur {
                    state = InboundState::None;
                    staging.abort_incomplete();
                    handle.emit_progress(None);
                }
            }
        }
    }
    Ok(())
}

// ───────────────────── 本机系统剪贴板读写与轮询线程 ─────────────────────

enum LocalClipboardItem {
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

#[cfg(windows)]
struct LocalClipboardBackend {
    role: &'static str,
    err_throttle: win_clip::WinClipErrorThrottle,
}

#[cfg(windows)]
impl LocalClipboardBackend {
    fn new(role: &'static str) -> Result<Self> {
        Ok(Self {
            role,
            err_throttle: win_clip::WinClipErrorThrottle::new(),
        })
    }

    fn read_with_retry(&mut self) -> LocalClipboardItem {
        win_clip::read_local_clipboard_windows(self.role, &mut self.err_throttle)
    }

    fn write_text_with_retry(&mut self, text: &str) -> bool {
        win_clip::write_windows_text_with_retry(text)
    }

    fn write_image_with_retry(&mut self, width: u32, height: u32, rgba: &[u8]) -> bool {
        win_clip::write_windows_image_with_retry(width, height, rgba)
    }

    fn readback_image_sha256(&mut self) -> Option<[u8; 32]> {
        win_clip::readback_windows_image_sha256()
    }

    fn write_files_with_retry(&mut self, paths: &[PathBuf]) -> bool {
        win_clip::write_windows_files_with_retry(paths)
    }
}

#[cfg(not(windows))]
struct LocalClipboardBackend {
    cb: arboard::Clipboard,
}

#[cfg(not(windows))]
impl LocalClipboardBackend {
    fn new(_role: &'static str) -> Result<Self> {
        let cb = arboard::Clipboard::new().map_err(|e| anyhow!("{e}"))?;
        Ok(Self { cb })
    }

    fn read_with_retry(&mut self) -> LocalClipboardItem {
        for attempt in 0..3 {
            let mut saw_occupied = false;

            // 1. 最高优先级探测文件列表（NSPasteboardTypeFileURL / text/uri-list）
            match self.cb.get().file_list() {
                Ok(files) if !files.is_empty() => return LocalClipboardItem::Files(files),
                Err(arboard::Error::ClipboardOccupied) => {
                    saw_occupied = true;
                }
                _ => {}
            }

            // 2. 次高优先级探测位图图像（PNG / TIFF）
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

            // 3. 普通 UTF-8 文本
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
    }

    fn write_text_with_retry(&mut self, text: &str) -> bool {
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

    fn write_image_with_retry(&mut self, width: u32, height: u32, rgba: &[u8]) -> bool {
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

    fn readback_image_sha256(&mut self) -> Option<[u8; 32]> {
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

    fn write_files_with_retry(&mut self, paths: &[PathBuf]) -> bool {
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

fn is_staged_by_lucidesk(paths: &[PathBuf], staging_root: &Path) -> bool {
    let root_canon = fs::canonicalize(staging_root).ok();
    paths.iter().any(|p| {
        if p.starts_with(staging_root) {
            return true;
        }
        if let (Some(rc), Ok(pc)) = (&root_canon, fs::canonicalize(p)) {
            if pc.starts_with(rc) {
                return true;
            }
        }
        // 兜底匹配目录特征名，兼容 macOS `/var` <-> `/private/var` 软链路径形式
        p.components()
            .any(|c| matches!(c.as_os_str().to_str(), Some("lucidesk_clip" | ".lucidesk_clip")))
    })
}

#[allow(clippy::too_many_arguments)]
fn run_clipboard_loop(
    ctrl_out: tokio_mpsc::Sender<ControlMsg>,
    bulk_tx: tokio_mpsc::Sender<OutboundBulkJob>,
    signal_rx: std_mpsc::Receiver<ClipSignal>,
    outbound_enabled: Arc<AtomicBool>,
    outbound_epoch: Arc<AtomicU64>,
    staging_root: PathBuf,
    push_initial: bool,
    role: &'static str,
) {
    let mut cb = match LocalClipboardBackend::new(role) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("剪贴板同步未启用 ({role}): 无法初始化系统剪贴板: {e:#}");
            return;
        }
    };

    let mut text_tracker = ClipboardSyncTracker::default();
    let mut bulk_tracker = BulkSyncTracker::default();
    let mut pending_local_retry = false;
    let mut pending_os_change = false;
    let mut occupied_retry_budget: u8 = 0;
    let mut bulk_closed_warned = false;
    #[cfg(windows)]
    let mut last_seq = clipboard_seq_num();
    #[cfg(windows)]
    let mut zero_seq_warned = false;
    #[cfg(windows)]
    let mut last_zero_seq_read = Instant::now();
    #[cfg(target_os = "macos")]
    let mut last_change_count = macos_pasteboard_change_count();

    // 初始化当前系统剪贴板基线：
    // - 文本与常规截图在 push_initial=true 时自动同步；
    // - 连接前已存在于本机剪贴板的旧文件/未推送图片仅记录基线，绝不在刚建连时静默上传历史大文件，
    //   但用户连上后再次 Ctrl+C 时可借 os_changed 立即放行！
    match cb.read_with_retry() {
        LocalClipboardItem::Text(initial) => {
            if push_initial && outbound_enabled.load(Ordering::Relaxed) {
                if text_tracker.should_accept_local_with_change(&initial, false) {
                    match ctrl_out.try_send(ControlMsg::ClipboardText(initial.clone())) {
                        Ok(()) => text_tracker.commit(&initial),
                        Err(TrySendError::Full(_)) => pending_local_retry = true,
                        Err(TrySendError::Closed(_)) => return,
                    }
                }
            } else {
                text_tracker.seed_baseline(&initial);
            }
        }
        LocalClipboardItem::Image {
            width,
            height,
            rgba,
        } => {
            let sha = canonical_rgba_sha256(width, height, &rgba);
            if push_initial
                && outbound_enabled.load(Ordering::Relaxed)
                && rgba.len() <= INITIAL_PUSH_MAX_IMAGE_BYTES
            {
                let ep = outbound_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                let now = Instant::now();
                let raw_kib = rgba.len() / 1024;
                match bulk_tx.try_send(OutboundBulkJob::Image {
                    epoch: ep,
                    width,
                    height,
                    rgba,
                    sha256: sha,
                }) {
                    Ok(()) => {
                        tracing::info!(
                            "建连同步本机剪贴板图片 ({role})，已提交流式发送: {width}×{height} ({raw_kib} KiB RGBA)"
                        );
                        bulk_tracker.commit_local_image(sha, now);
                    }
                    Err(TrySendError::Full(_)) => {
                        pending_local_retry = true;
                    }
                    Err(TrySendError::Closed(_)) => {
                        if !bulk_closed_warned {
                            bulk_closed_warned = true;
                            tracing::warn!(
                                "剪贴板 Stream 3 发送通道已关闭 ({role})，初始剪贴板图片无法推送"
                            );
                        }
                        bulk_tracker.seed_baseline_image(sha);
                    }
                }
            } else {
                bulk_tracker.seed_baseline_image(sha);
            }
        }
        LocalClipboardItem::Files(files) => {
            if !is_staged_by_lucidesk(&files, &staging_root) {
                if let Some(fp) = local_file_list_fingerprint(&files) {
                    bulk_tracker.seed_baseline_files(fp);
                }
            }
        }
        LocalClipboardItem::Empty | LocalClipboardItem::Occupied => {}
    }

    let poll_interval = Duration::from_millis(if cfg!(any(windows, target_os = "macos")) {
        120
    } else {
        250
    });
    let mut last_poll = Instant::now();

    while !ctrl_out.is_closed() {
        let wait = poll_interval.saturating_sub(last_poll.elapsed());
        let mut latest_remote_item: Option<ClipSignal> = None;
        let mut poked = false;
        let mut refresh_baseline = false;
        let mut should_stop = false;

        match signal_rx.recv_timeout(wait) {
            Ok(first) => {
                match first {
                    sig @ (ClipSignal::RemoteText(_)
                    | ClipSignal::RemoteImage { .. }
                    | ClipSignal::RemoteFiles { .. }) => latest_remote_item = Some(sig),
                    ClipSignal::Poke => poked = true,
                    ClipSignal::RefreshBaseline => refresh_baseline = true,
                    ClipSignal::Stop => should_stop = true,
                }
                while let Ok(sig) = signal_rx.try_recv() {
                    match sig {
                        s @ (ClipSignal::RemoteText(_)
                        | ClipSignal::RemoteImage { .. }
                        | ClipSignal::RemoteFiles { .. }) => latest_remote_item = Some(s),
                        ClipSignal::Poke => poked = true,
                        ClipSignal::RefreshBaseline => refresh_baseline = true,
                        ClipSignal::Stop => should_stop = true,
                    }
                }
            }
            Err(std_mpsc::RecvTimeoutError::Timeout) => {}
            Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if should_stop {
            break;
        }

        // 1. 优先应用对端下发的最新剪贴板内容（文本 / 无损图片 / 已落盘文件列表）
        if let Some(remote_sig) = latest_remote_item {
            match remote_sig {
                ClipSignal::RemoteText(remote_text) => {
                    if text_tracker.should_accept_remote(&remote_text)
                        && cb.write_text_with_retry(&remote_text)
                    {
                        text_tracker.commit(&remote_text);
                        bulk_tracker.clear_local_files();
                        bulk_tracker.clear_image();
                        pending_local_retry = false;
                        pending_os_change = false;
                        occupied_retry_budget = 0;
                        #[cfg(windows)]
                        {
                            last_seq = clipboard_seq_num();
                        }
                        #[cfg(target_os = "macos")]
                        {
                            last_change_count = macos_pasteboard_change_count();
                        }
                    }
                }
                ClipSignal::RemoteImage {
                    width,
                    height,
                    rgba,
                    sha256,
                } => {
                    if bulk_tracker.should_accept_remote_image(&sha256)
                        && cb.write_image_with_retry(width, height, &rgba)
                    {
                        tracing::info!(
                            "已将对端图片剪贴板写入本机 ({role}): {width}×{height}"
                        );
                        // 回读一次系统转换后的图像哈希（兼容 macOS TIFF / Windows DIB 微调），彻底杜绝回环重发
                        let rb_sha = cb.readback_image_sha256();
                        bulk_tracker.commit_remote_image(sha256, rb_sha, Instant::now());
                        text_tracker.clear();
                        bulk_tracker.clear_local_files();
                        pending_local_retry = false;
                        pending_os_change = false;
                        occupied_retry_budget = 0;
                        #[cfg(windows)]
                        {
                            last_seq = clipboard_seq_num();
                        }
                        #[cfg(target_os = "macos")]
                        {
                            last_change_count = macos_pasteboard_change_count();
                        }
                    }
                }
                ClipSignal::RemoteFiles { top_paths } => {
                    if cb.write_files_with_retry(&top_paths) {
                        tracing::info!(
                            "已将对端文件剪贴板写入本机 ({role}): {} 项",
                            top_paths.len()
                        );
                        text_tracker.clear();
                        bulk_tracker.clear_local_files();
                        bulk_tracker.clear_image();
                        pending_local_retry = false;
                        pending_os_change = false;
                        occupied_retry_budget = 0;
                        #[cfg(windows)]
                        {
                            last_seq = clipboard_seq_num();
                        }
                        #[cfg(target_os = "macos")]
                        {
                            last_change_count = macos_pasteboard_change_count();
                        }
                    }
                }
                _ => {}
            }
        }

        // 2. 从只读切回控制时吸收本机当前剪贴板基线
        if refresh_baseline {
            match cb.read_with_retry() {
                LocalClipboardItem::Text(t) => {
                    text_tracker.seed_baseline(&t);
                    bulk_tracker.clear_local_files();
                    bulk_tracker.clear_image();
                }
                LocalClipboardItem::Image {
                    width,
                    height,
                    rgba,
                } => {
                    bulk_tracker.seed_baseline_image(canonical_rgba_sha256(width, height, &rgba));
                    text_tracker.clear();
                    bulk_tracker.clear_local_files();
                }
                LocalClipboardItem::Files(files) => {
                    if !is_staged_by_lucidesk(&files, &staging_root) {
                        if let Some(fp) = local_file_list_fingerprint(&files) {
                            bulk_tracker.seed_baseline_files(fp);
                            text_tracker.clear();
                            bulk_tracker.clear_image();
                        }
                    }
                }
                LocalClipboardItem::Empty => {
                    text_tracker.clear();
                    bulk_tracker.clear_local_files();
                    bulk_tracker.clear_image();
                }
                LocalClipboardItem::Occupied => {}
            }
            pending_local_retry = false;
            pending_os_change = false;
            occupied_retry_budget = 0;
            #[cfg(windows)]
            {
                last_seq = clipboard_seq_num();
            }
            #[cfg(target_os = "macos")]
            {
                last_change_count = macos_pasteboard_change_count();
            }
        }

        // 3. 探测本机剪贴板变更并分发至 Stream 0（文本）或 Stream 3（图片/多文件）
        if poked || pending_local_retry || last_poll.elapsed() >= poll_interval {
            last_poll = Instant::now();

            #[cfg(windows)]
            let (should_read, os_changed_now) = {
                let seq = clipboard_seq_num();
                if seq == 0 {
                    if !zero_seq_warned {
                        zero_seq_warned = true;
                        tracing::warn!(
                            "GetClipboardSequenceNumber 返回 0 ({role})，当前窗口站可能缺少 WINSTA_ACCESSCLIPBOARD 权限，降级为低频轮询"
                        );
                    }
                    if poked
                        || pending_local_retry
                        || last_zero_seq_read.elapsed() >= Duration::from_secs(1)
                    {
                        last_zero_seq_read = Instant::now();
                        (true, false)
                    } else {
                        (false, false)
                    }
                } else if seq != last_seq {
                    last_seq = seq;
                    (true, true)
                } else {
                    (poked || pending_local_retry, false)
                }
            };
            #[cfg(target_os = "macos")]
            let (should_read, os_changed_now) = {
                let cur = macos_pasteboard_change_count();
                match (cur, last_change_count) {
                    (Some(c), Some(prev)) if c != prev => {
                        last_change_count = Some(c);
                        (true, true)
                    }
                    (Some(c), None) => {
                        last_change_count = Some(c);
                        (true, false)
                    }
                    (Some(_), Some(_)) => (poked || pending_local_retry, false),
                    (None, _) => (true, false),
                }
            };
            #[cfg(not(any(windows, target_os = "macos")))]
            let (should_read, os_changed_now) = (true, false);

            if os_changed_now {
                pending_os_change = true;
                occupied_retry_budget = 15;
            }

            if should_read {
                let allow_out = outbound_enabled.load(Ordering::Relaxed);
                let os_changed = pending_os_change;
                let now = Instant::now();
                match cb.read_with_retry() {
                    LocalClipboardItem::Occupied => {
                        if occupied_retry_budget > 0 {
                            occupied_retry_budget -= 1;
                            pending_local_retry = true;
                        } else {
                            pending_local_retry = false;
                            pending_os_change = false;
                        }
                    }
                    LocalClipboardItem::Files(files) => {
                        occupied_retry_budget = 0;
                        if is_staged_by_lucidesk(&files, &staging_root) {
                            pending_local_retry = false;
                            pending_os_change = false;
                        } else if let Some(fp) = local_file_list_fingerprint(&files) {
                            if !allow_out {
                                bulk_tracker.seed_baseline_files(fp);
                                bulk_tracker.clear_image();
                                text_tracker.clear();
                                pending_local_retry = false;
                                pending_os_change = false;
                            } else if bulk_tracker.should_send_local_files(&fp, os_changed, now) {
                                let ep = outbound_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                                let count = files.len();
                                match bulk_tx.try_send(OutboundBulkJob::Files {
                                    epoch: ep,
                                    roots: files,
                                }) {
                                    Ok(()) => {
                                        tracing::info!(
                                            "检测到本机复制文件 ({role})，已提交流式发送: {count} 项"
                                        );
                                        bulk_tracker.commit_local_files(fp, now);
                                        bulk_tracker.clear_image();
                                        text_tracker.clear();
                                        pending_local_retry = false;
                                        pending_os_change = false;
                                    }
                                    Err(TrySendError::Full(_)) => {
                                        pending_local_retry = true;
                                    }
                                    Err(TrySendError::Closed(_)) => {
                                        if !bulk_closed_warned {
                                            bulk_closed_warned = true;
                                            tracing::warn!(
                                                "剪贴板 Stream 3 发送通道已关闭 ({role})，无法推送本机复制的 {count} 个文件（请检查 Stream 3 退出日志）"
                                            );
                                        }
                                        bulk_tracker.seed_baseline_files(fp);
                                        pending_local_retry = false;
                                        pending_os_change = false;
                                    }
                                }
                            } else {
                                pending_local_retry = false;
                                pending_os_change = false;
                            }
                        } else {
                            pending_local_retry = false;
                            pending_os_change = false;
                        }
                    }
                    LocalClipboardItem::Image {
                        width,
                        height,
                        rgba,
                    } => {
                        occupied_retry_budget = 0;
                        let sha = canonical_rgba_sha256(width, height, &rgba);
                        if !allow_out {
                            bulk_tracker.seed_baseline_image(sha);
                            bulk_tracker.clear_local_files();
                            text_tracker.clear();
                            pending_local_retry = false;
                            pending_os_change = false;
                        } else if bulk_tracker.should_send_local_image(&sha, os_changed, now) {
                            let ep = outbound_epoch.fetch_add(1, Ordering::AcqRel) + 1;
                            let raw_kib = rgba.len() / 1024;
                            match bulk_tx.try_send(OutboundBulkJob::Image {
                                epoch: ep,
                                width,
                                height,
                                rgba,
                                sha256: sha,
                            }) {
                                Ok(()) => {
                                    tracing::info!(
                                        "检测到本机复制图片 ({role})，已提交流式发送: {width}×{height} ({raw_kib} KiB RGBA)"
                                    );
                                    bulk_tracker.commit_local_image(sha, now);
                                    text_tracker.clear();
                                    bulk_tracker.clear_local_files();
                                    pending_local_retry = false;
                                    pending_os_change = false;
                                }
                                Err(TrySendError::Full(_)) => {
                                    pending_local_retry = true;
                                }
                                Err(TrySendError::Closed(_)) => {
                                    if !bulk_closed_warned {
                                        bulk_closed_warned = true;
                                        tracing::warn!(
                                            "剪贴板 Stream 3 发送通道已关闭 ({role})，无法推送本机复制的图片 {width}×{height}（请检查 Stream 3 退出日志）"
                                        );
                                    }
                                    bulk_tracker.seed_baseline_image(sha);
                                    pending_local_retry = false;
                                    pending_os_change = false;
                                }
                            }
                        } else {
                            pending_local_retry = false;
                            pending_os_change = false;
                        }
                    }
                    LocalClipboardItem::Text(local_text) => {
                        occupied_retry_budget = 0;
                        if !allow_out {
                            text_tracker.seed_baseline(&local_text);
                            bulk_tracker.clear_local_files();
                            bulk_tracker.clear_image();
                            pending_local_retry = false;
                            pending_os_change = false;
                        } else if text_tracker
                            .should_accept_local_with_change(&local_text, os_changed)
                        {
                            // 用户新复制了文本，同时打断任何尚未传完的旧大文件流
                            outbound_epoch.fetch_add(1, Ordering::AcqRel);
                            match ctrl_out.try_send(ControlMsg::ClipboardText(local_text.clone())) {
                                Ok(()) => {
                                    text_tracker.commit(&local_text);
                                    bulk_tracker.clear_local_files();
                                    bulk_tracker.clear_image();
                                    pending_local_retry = false;
                                    pending_os_change = false;
                                }
                                Err(TrySendError::Full(_)) => {
                                    pending_local_retry = true;
                                }
                                Err(TrySendError::Closed(_)) => break,
                            }
                        } else {
                            pending_local_retry = false;
                            pending_os_change = false;
                        }
                    }
                    LocalClipboardItem::Empty => {
                        occupied_retry_budget = 0;
                        text_tracker.clear();
                        bulk_tracker.clear_local_files();
                        bulk_tracker.clear_image();
                        pending_local_retry = false;
                        pending_os_change = false;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use my_remote_proto::read_framed_msg_limited;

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
        // 若用户在连上后显式再次 Ctrl+C 复制同一段文本（OS 序列号递增），应允许推送
        assert!(tracker.should_accept_local_with_change("existing host text", true));
        tracker.commit("existing host text");
        assert!(!tracker.should_accept_local_with_change("existing host text", true));
        assert!(tracker.should_accept_local("newly copied on host"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_change_count_reads_non_negative_counter() {
        let count = macos_pasteboard_change_count();
        assert!(count.is_some(), "NSPasteboard.changeCount should succeed");
    }

    #[test]
    fn bulk_tracker_baseline_and_explicit_recopy_debounce() {
        let mut tracker = BulkSyncTracker::default();
        let fp = [0x42u8; 32];
        let t0 = Instant::now();

        // 连接前已留在剪贴板的旧文件仅作为静默基线，轮询时不自动上传
        tracker.seed_baseline_files(fp);
        assert!(!tracker.should_send_local_files(&fp, false, t0));
        // 但用户连上后显式再次 Ctrl+C 该文件（OS 序列号变化）时必须立即放行
        assert!(tracker.should_send_local_files(&fp, true, t0));

        tracker.commit_local_files(fp, t0);
        // 防抖窗口内避免 Explorer 双 seq 变更触发重复上传大文件
        assert!(!tracker.should_send_local_files(&fp, false, t0 + Duration::from_millis(500)));
        assert!(!tracker.should_send_local_files(&fp, true, t0 + Duration::from_millis(500)));
        // 超过防抖间隔后再次显式复制同一文件时允许重新同步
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

        // 1. 连接前剪贴板已有图片仅作为静默基线：不主动推送，但用户显式再复制 (os_changed=true) 立即放行
        tracker.seed_baseline_image(sha_a);
        assert!(!tracker.should_send_local_image(&sha_a, false, t0));
        assert!(tracker.should_send_local_image(&sha_a, true, t0));
        // 若对端推送同一图片，基线不拦截接收
        assert!(tracker.should_accept_remote_image(&sha_a));

        // 2. 本机推送后：未变化不重发；防抖窗口内即使 os_changed 也不重发；超过防抖窗口显式重复制放行
        tracker.commit_local_image(sha_a, t0);
        assert!(!tracker.should_send_local_image(&sha_a, false, t0 + Duration::from_secs(10)));
        assert!(!tracker.should_send_local_image(&sha_a, true, t0 + Duration::from_millis(500)));
        assert!(tracker.should_send_local_image(
            &sha_a,
            true,
            t0 + LOCAL_IMAGE_RESYNC_DEBOUNCE + Duration::from_millis(10)
        ));
        // 换新图片立即发送
        assert!(tracker.should_send_local_image(&sha_b, false, t0 + Duration::from_millis(100)));

        // 3. 接收远端图片并记录系统回读哈希：原哈希与回读哈希均严防回环，绝不反向推回对端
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

        // 4. 切换为文本/文件/空剪贴板后清空图片基线：再复制同一张图 A，收发两端均可正常同步
        tracker.clear_image();
        assert!(tracker.should_send_local_image(&sha_a, false, t0));
        assert!(tracker.should_accept_remote_image(&sha_a));
    }

    #[test]
    fn windows_dib_decoder_handles_32bpp_dibv5_bi_rgb_bitfields_24bpp_and_orientations() {
        // 1. 复现 arboard 3.7.0 + image 0.25.10 线上硬 Bug：
        //    124 字节 BITMAPV5HEADER + 32bpp + BI_RGB (0) + bV5AlphaMask = 0xFF000000（微信/Chrome/Edge/PixPin/Snipaste 格式）
        //    像素紧跟 124 字节头，无额外 12 字节掩码偏移；测试 bottom-up (biHeight > 0) 且保留真实半透明 Alpha
        let mut dibv5_bi_rgb = vec![0u8; 124 + 2 * 2 * 4];
        dibv5_bi_rgb[0..4].copy_from_slice(&124u32.to_le_bytes());
        dibv5_bi_rgb[4..8].copy_from_slice(&2i32.to_le_bytes());
        dibv5_bi_rgb[8..12].copy_from_slice(&2i32.to_le_bytes()); // bottom-up
        dibv5_bi_rgb[12..14].copy_from_slice(&1u16.to_le_bytes());
        dibv5_bi_rgb[14..16].copy_from_slice(&32u16.to_le_bytes());
        dibv5_bi_rgb[16..20].copy_from_slice(&0u32.to_le_bytes()); // BI_RGB
        dibv5_bi_rgb[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // bV5AlphaMask
        // bottom row (y=1): (0,1)=BGRA(30,20,10,128), (1,1)=BGRA(60,50,40,255)
        // top row    (y=0): (0,0)=BGRA(90,80,70,255), (1,0)=BGRA(120,110,100,0)
        dibv5_bi_rgb[124..140].copy_from_slice(&[
            30, 20, 10, 128, 60, 50, 40, 255, 90, 80, 70, 255, 120, 110, 100, 0,
        ]);
        let (w, h, rgba) = decode_windows_dib_to_rgba(&dibv5_bi_rgb).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(
            rgba,
            vec![
                70, 80, 90, 255, 100, 110, 120, 0, // top row (y=0)
                10, 20, 30, 128, 40, 50, 60, 255, // bottom row (y=1)
            ]
        );

        // 2. 同为 32bpp BITMAPV5HEADER + BI_RGB + bV5AlphaMask=0xFF000000，但全图 Alpha 均为 0 (GDI BGRX 截屏)
        //    且 top-down (biHeight = -2)：应自动修复全图不透明 Alpha=255
        let mut dibv5_bgrx_topdown = dibv5_bi_rgb.clone();
        dibv5_bgrx_topdown[8..12].copy_from_slice(&(-2i32).to_le_bytes());
        dibv5_bgrx_topdown[124..140].copy_from_slice(&[
            3, 2, 1, 0, 6, 5, 4, 0, 9, 8, 7, 0, 12, 11, 10, 0,
        ]);
        let (w, h, rgba) = decode_windows_dib_to_rgba(&dibv5_bgrx_topdown).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(
            rgba,
            vec![1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
        );

        // 3. build_windows_dibv5_bytes (BITMAPV5HEADER + BI_BITFIELDS 32bpp) 编解码无损往返
        let orig = vec![
            255, 0, 128, 255, 10, 20, 30, 64, 40, 50, 60, 200, 70, 80, 90, 0,
        ];
        let built = build_windows_dibv5_bytes(2, 2, &orig).unwrap();
        assert_eq!(built.len(), 124 + 16);
        let (bw, bh, decoded) = decode_windows_dib_to_rgba(&built).unwrap();
        assert_eq!((bw, bh), (2, 2));
        assert_eq!(decoded, orig);

        // 4. 经典 40 字节 BITMAPINFOHEADER + 32bpp BI_BITFIELDS（头后附带 12 字节 RGB 掩码，像素位于偏移 52）
        let mut dib40_bf = vec![0u8; 40 + 12 + 2 * 4];
        dib40_bf[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib40_bf[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib40_bf[8..12].copy_from_slice(&(-1i32).to_le_bytes()); // top-down 2x1
        dib40_bf[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib40_bf[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib40_bf[16..20].copy_from_slice(&3u32.to_le_bytes()); // BI_BITFIELDS
        // 非标准掩码顺序：R=0x000000FF, G=0x0000FF00, B=0x00FF0000
        dib40_bf[40..44].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        dib40_bf[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        dib40_bf[48..52].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        dib40_bf[52..60].copy_from_slice(&[11, 22, 33, 0, 44, 55, 66, 0]);
        let (w40, h40, rgba40) = decode_windows_dib_to_rgba(&dib40_bf).unwrap();
        assert_eq!((w40, h40), (2, 1));
        assert_eq!(rgba40, vec![11, 22, 33, 255, 44, 55, 66, 255]);

        // 5. 24bpp BI_RGB + 4 字节行对齐填充（3×2 图像每行 9 字节补齐到 12 字节，bottom-up）
        let mut dib24 = vec![0u8; 40 + 12 * 2];
        dib24[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib24[4..8].copy_from_slice(&3i32.to_le_bytes());
        dib24[8..12].copy_from_slice(&2i32.to_le_bytes()); // bottom-up
        dib24[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib24[14..16].copy_from_slice(&24u16.to_le_bytes());
        dib24[16..20].copy_from_slice(&0u32.to_le_bytes()); // BI_RGB
        // bottom row (y=1): 3 BGR pixels + 3 padding bytes
        dib24[40..52].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 0xAA, 0xBB, 0xCC]);
        // top row (y=0): 3 BGR pixels + 3 padding bytes
        dib24[52..64].copy_from_slice(&[10, 20, 30, 40, 50, 60, 70, 80, 90, 0xDD, 0xEE, 0xFF]);
        let (w24, h24, rgba24) = decode_windows_dib_to_rgba(&dib24).unwrap();
        assert_eq!((w24, h24), (3, 2));
        assert_eq!(
            rgba24,
            vec![
                30, 20, 10, 255, 60, 50, 40, 255, 90, 80, 70, 255, // y=0
                3, 2, 1, 255, 6, 5, 4, 255, 9, 8, 7, 255, // y=1
            ]
        );
    }

    #[tokio::test]
    async fn stream3_receiver_reports_error_on_truncated_or_corrupt_stream_and_ok_on_clean_eof() {
        use tokio::io::AsyncWriteExt;

        let test_base = std::env::temp_dir().join(format!(
            "lucidesk_clip_err_{:08x}",
            rand::random::<u32>()
        ));
        fs::create_dir_all(&test_base).unwrap();

        let make_handle = || {
            Arc::new(ClipboardSyncHandle {
                role: "err-test",
                staging_root: test_base.clone(),
                outbound_enabled: Arc::new(AtomicBool::new(true)),
                outbound_epoch: Arc::new(AtomicU64::new(0)),
                signal_tx: Mutex::new(None),
                bulk_rx: Mutex::new(None),
                progress_cb: None,
                join: Mutex::new(None),
            })
        };

        // 1. 干净 EOF（发完合法激活帧后正常关闭流）必须返回 Ok(())
        {
            let (mut tx, rx) = tokio::io::duplex(1024);
            activate_bulk_stream(&mut tx).await.unwrap();
            drop(tx);
            let res = run_bulk_receiver(make_handle(), rx).await;
            assert!(res.is_ok(), "clean EOF must return Ok(()), got {res:?}");
        }

        // 2. 帧长度头截断（仅写入 2/4 字节后断开）必须返回 Err，绝不静默返回 Ok(())
        {
            let (mut tx, rx) = tokio::io::duplex(1024);
            tx.write_all(&[0x00, 0x00]).await.unwrap();
            drop(tx);
            let res = run_bulk_receiver(make_handle(), rx).await;
            assert!(res.is_err(), "truncated header must return Err");
        }

        // 3. 帧体损坏/非法反序列化负载必须返回 Err
        {
            let (mut tx, rx) = tokio::io::duplex(1024);
            tx.write_all(&4u32.to_be_bytes()).await.unwrap();
            tx.write_all(&[0xFF, 0xFF, 0xFF, 0xFF]).await.unwrap();
            drop(tx);
            let res = run_bulk_receiver(make_handle(), rx).await;
            assert!(res.is_err(), "corrupt payload must return Err");
        }

        let _ = fs::remove_dir_all(&test_base);
    }

    #[tokio::test]
    async fn quic_stream3_activation_unblocks_host_to_viewer_file_copy() {
        use my_remote_net::quic_transport::{QuicHostServer, QuicViewerClient};
        use tokio::time::timeout;

        let test_base = std::env::temp_dir().join(format!(
            "lucidesk_clip_quic_{:08x}",
            rand::random::<u32>()
        ));
        let src_dir = test_base.join("win_src");
        let recv_root = test_base.join("mac_staging");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&recv_root).unwrap();

        let src_file = src_dir.join("测试 报告.pdf");
        let payload: Vec<u8> = (0..300 * 1024).map(|i| ((i * 17 + 3) & 0xFF) as u8).collect();
        fs::write(&src_file, &payload).unwrap();

        let server = QuicHostServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = server.local_addr();
        let client = QuicViewerClient::new_pinned(server.certificate_fingerprint()).unwrap();

        let (host_bulk_tx, host_bulk_rx) = tokio_mpsc::channel::<OutboundBulkJob>(4);
        let host_handle = Arc::new(ClipboardSyncHandle {
            role: "host-test",
            staging_root: test_base.join("host_staging"),
            outbound_enabled: Arc::new(AtomicBool::new(true)),
            outbound_epoch: Arc::new(AtomicU64::new(1)),
            signal_tx: Mutex::new(None),
            bulk_rx: Mutex::new(Some(host_bulk_rx)),
            progress_cb: None,
            join: Mutex::new(None),
        });

        let (viewer_sig_tx, viewer_sig_rx) = std_mpsc::channel::<ClipSignal>();
        let (_viewer_bulk_tx, viewer_bulk_rx) = tokio_mpsc::channel::<OutboundBulkJob>(4);
        let viewer_handle = Arc::new(ClipboardSyncHandle {
            role: "viewer-test",
            staging_root: recv_root.clone(),
            outbound_enabled: Arc::new(AtomicBool::new(true)),
            outbound_epoch: Arc::new(AtomicU64::new(0)),
            signal_tx: Mutex::new(Some(viewer_sig_tx)),
            bulk_rx: Mutex::new(Some(viewer_bulk_rx)),
            progress_cb: None,
            join: Mutex::new(None),
        });

        let host_handle_bg = host_handle.clone();
        let host_task = tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            // Stream 0: 控制流握手
            let (_ctrl_tx, mut ctrl_rx) = conn.accept_bi().await.unwrap();
            let hello: u32 = read_framed_msg_limited(&mut ctrl_rx, 16).await.unwrap();
            assert_eq!(hello, 1);

            // Stream 3: 剪贴板流必须在 viewer 未复制大文件/图片的情况下依然立刻被 accept_bi() 唤醒
            let (clip_tx, clip_rx) = timeout(Duration::from_secs(3), conn.accept_bi())
                .await
                .expect("host accept_bi() must wake up immediately after viewer activate_bulk_stream")
                .unwrap();

            let clip_fut = host_handle_bg.drive_bulk_io(clip_tx, clip_rx);
            let extra_fut = async {
                let (mut s_tx, mut s_rx) = conn.accept_bi().await.unwrap();
                let selector: u32 = read_framed_msg_limited(&mut s_rx, 16).await.unwrap();
                assert_eq!(selector, 99);
                write_framed_msg(&mut s_tx, &99u32).await.unwrap();
            };

            let _ = tokio::join!(extra_fut, async {
                let _ = timeout(Duration::from_secs(5), clip_fut).await;
            });
        });

        let conn = client.connect(addr).await.unwrap();
        let (mut ctrl_tx, _ctrl_rx) = conn.open_bi().await.unwrap();
        write_framed_msg(&mut ctrl_tx, &1u32).await.unwrap();

        // 主控端（模拟 macOS）打开 Stream 3 并发送激活帧，随后本机不复制任何图片或文件
        let (mut clip_tx, clip_rx) = conn.open_bi().await.unwrap();
        activate_bulk_stream(&mut clip_tx).await.unwrap();
        let _ = clip_tx.set_priority(-10);
        let viewer_task = tokio::spawn(async move {
            let _ = viewer_handle.drive_bulk_io(clip_tx, clip_rx).await;
        });

        // 被控端（模拟 Windows）复制文件 -> 应立即经 Stream 3 送达主控端
        host_bulk_tx
            .send(OutboundBulkJob::Files {
                epoch: 1,
                roots: vec![src_file.clone()],
            })
            .await
            .unwrap();

        let received = tokio::task::spawn_blocking(move || {
            viewer_sig_rx.recv_timeout(Duration::from_secs(5)).unwrap()
        })
        .await
        .unwrap();

        match received {
            ClipSignal::RemoteFiles { top_paths } => {
                assert_eq!(top_paths.len(), 1);
                assert_eq!(
                    top_paths[0].file_name().and_then(|s| s.to_str()),
                    Some("测试 报告.pdf")
                );
                assert!(is_staged_by_lucidesk(&top_paths, &recv_root));
                assert_eq!(fs::read(&top_paths[0]).unwrap(), payload);
            }
            _ => panic!("expected RemoteFiles from host"),
        }

        // 同时验证后续打开的子通道（如副屏/文件传输）与 Stream 3 互不串流
        let (mut extra_tx, mut extra_rx) = conn.open_bi().await.unwrap();
        write_framed_msg(&mut extra_tx, &99u32).await.unwrap();
        let echoed: u32 = timeout(
            Duration::from_secs(3),
            read_framed_msg_limited(&mut extra_rx, 16),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(echoed, 99);

        drop(host_bulk_tx);
        viewer_task.abort();
        conn.close(0u32.into(), b"done");
        let _ = timeout(Duration::from_secs(3), host_task).await;
        let _ = fs::remove_dir_all(&test_base);
    }

    #[test]
    fn relative_path_sanitizer_blocks_traversal_and_reserved_names() {
        assert!(sanitize_relative_path("report.pdf").is_ok());
        assert!(sanitize_relative_path("docs/2026/spec_v2.md").is_ok());

        for bad in [
            "",
            "/etc/passwd",
            "\\Windows\\System32\\cmd.exe",
            "../secret.txt",
            "docs/../../secret.txt",
            "C:/autoexec.bat",
            "file.txt:ads",
            "sub\\back.txt",
            "CON.txt",
            "nul",
            "sub/LPT1.log",
            "trailing_dot.",
        ] {
            assert!(
                sanitize_relative_path(bad).is_err(),
                "expected `{bad}` to be rejected"
            );
        }
    }

    #[test]
    fn canonical_rgba_hash_ignores_rgb_noise_under_zero_alpha() {
        let img_a = [
            10, 20, 30, 255, // opaque pixel
            99, 88, 77, 0, // fully transparent with garbage RGB
        ];
        let img_b = [
            10, 20, 30, 255, // identical opaque pixel
            0, 0, 0, 0, // OS zeroed transparent RGB
        ];
        let img_c = [
            10, 20, 31, 255, // 1-bit visible change
            0, 0, 0, 0,
        ];
        assert_eq!(
            canonical_rgba_sha256(2, 1, &img_a),
            canonical_rgba_sha256(2, 1, &img_b)
        );
        assert_ne!(
            canonical_rgba_sha256(2, 1, &img_a),
            canonical_rgba_sha256(2, 1, &img_c)
        );
    }

    #[tokio::test]
    async fn stream3_chunked_image_and_directory_roundtrip_with_rolling_cleanup() {
        let test_base = std::env::temp_dir().join(format!(
            "lucidesk_clip_unit_{:08x}",
            rand::random::<u32>()
        ));
        let src_dir = test_base.join("src_tree");
        let recv_root = test_base.join("recv_staging");
        fs::create_dir_all(src_dir.join("nested/empty_dir")).unwrap();
        fs::create_dir_all(&recv_root).unwrap();

        // 创建一个跨多个 256KiB 分块的文件（600 KiB）+ 一个嵌套子文件 + 一个 0 字节文件
        let big_payload: Vec<u8> = (0..600 * 1024).map(|i| ((i * 31 + 7) & 0xFF) as u8).collect();
        fs::write(src_dir.join("bundle.bin"), &big_payload).unwrap();
        fs::write(src_dir.join("nested/readme.txt"), b"hello lucidesk stream3").unwrap();
        fs::write(src_dir.join("empty.dat"), b"").unwrap();

        let (ctrl_tx, _ctrl_rx) = tokio_mpsc::channel::<ControlMsg>(8);
        let (sig_tx, sig_rx) = std_mpsc::channel::<ClipSignal>();
        let (bulk_tx, bulk_rx) = tokio_mpsc::channel::<OutboundBulkJob>(4);
        let progress_events = Arc::new(Mutex::new(Vec::new()));
        let prog_clone = progress_events.clone();

        let sender_handle = Arc::new(ClipboardSyncHandle {
            role: "test-tx",
            staging_root: recv_root.clone(),
            outbound_enabled: Arc::new(AtomicBool::new(true)),
            outbound_epoch: Arc::new(AtomicU64::new(1)),
            signal_tx: Mutex::new(None),
            bulk_rx: Mutex::new(None),
            progress_cb: None,
            join: Mutex::new(None),
        });
        let receiver_handle = Arc::new(ClipboardSyncHandle {
            role: "test-rx",
            staging_root: recv_root.clone(),
            outbound_enabled: Arc::new(AtomicBool::new(true)),
            outbound_epoch: Arc::new(AtomicU64::new(1)),
            signal_tx: Mutex::new(Some(sig_tx)),
            bulk_rx: Mutex::new(None),
            progress_cb: Some(Arc::new(move |p| {
                if let Some(ev) = p {
                    prog_clone.lock().unwrap().push(ev);
                }
            })),
            join: Mutex::new(None),
        });
        let _keep_ctrl = ctrl_tx;

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (c_read, c_write) = tokio::io::split(client_io);
        let (s_read, s_write) = tokio::io::split(server_io);
        drop(c_read);
        drop(s_write);

        let tx_task = tokio::spawn(run_bulk_sender(sender_handle.clone(), c_write, bulk_rx));
        let rx_task = tokio::spawn(run_bulk_receiver(receiver_handle, s_read));

        // 1) 发送一张 64×32 无损 RGBA 图像
        let mut rgba = vec![0u8; 64 * 32 * 4];
        for (i, px) in rgba.chunks_exact_mut(4).enumerate() {
            px[0] = (i & 0xFF) as u8;
            px[1] = ((i >> 3) & 0xFF) as u8;
            px[2] = 180;
            px[3] = 255;
        }
        let img_sha = canonical_rgba_sha256(64, 32, &rgba);
        bulk_tx
            .send(OutboundBulkJob::Image {
                epoch: 1,
                width: 64,
                height: 32,
                rgba: rgba.clone(),
                sha256: img_sha,
            })
            .await
            .unwrap();

        // 验证接收端先收到并校验通过无损图像
        let first = tokio::task::spawn_blocking(move || {
            let item = sig_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            (item, sig_rx)
        })
        .await
        .unwrap();
        let (first_item, sig_rx) = first;
        match first_item {
            ClipSignal::RemoteImage {
                width,
                height,
                rgba: got_rgba,
                sha256,
            } => {
                assert_eq!((width, height), (64, 32));
                assert_eq!(got_rgba, rgba);
                assert_eq!(sha256, img_sha);
            }
            _ => panic!("expected RemoteImage first"),
        }

        // 2) 再发送整个包含 600KiB 大文件、子文件、0 字节文件与空目录的目录树
        sender_handle.outbound_epoch.store(2, Ordering::Release);
        bulk_tx
            .send(OutboundBulkJob::Files {
                epoch: 2,
                roots: vec![src_dir.clone()],
            })
            .await
            .unwrap();
        drop(bulk_tx);

        tx_task.await.unwrap().unwrap();
        rx_task.await.unwrap().unwrap();

        let second = sig_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        match second {
            ClipSignal::RemoteFiles { top_paths } => {
                assert_eq!(top_paths.len(), 1);
                let tree = &top_paths[0];
                assert!(is_staged_by_lucidesk(&top_paths, &recv_root));
                assert_eq!(fs::read(tree.join("bundle.bin")).unwrap(), big_payload);
                assert_eq!(
                    fs::read(tree.join("nested/readme.txt")).unwrap(),
                    b"hello lucidesk stream3"
                );
                assert_eq!(fs::read(tree.join("empty.dat")).unwrap(), b"");
                assert!(tree.join("nested/empty_dir").is_dir());
            }
            _ => panic!("expected RemoteFiles second"),
        }

        let events = progress_events.lock().unwrap();
        assert!(events.iter().any(|e| e.kind == TransferKind::Image && e.completed));
        assert!(events.iter().any(|e| e.kind == TransferKind::Files && e.completed));
        drop(events);

        // 验证 StagingManager 滚动清理只保留最近 MAX_RETAINED_COMPLETED_TRANSFERS 个目录
        let mut mgr = StagingManager::new(&recv_root, "roll");
        let mut created = Vec::new();
        for tid in 1..=5 {
            let d = mgr.begin_transfer(tid).unwrap();
            fs::write(d.join("a.txt"), b"x").unwrap();
            mgr.mark_completed(d.clone(), 1);
            created.push(d);
        }
        assert!(!created[0].exists());
        assert!(!created[1].exists());
        assert!(created[2].exists());
        assert!(created[3].exists());
        assert!(created[4].exists());
        mgr.cleanup_all();

        let _ = fs::remove_dir_all(&test_base);
    }

    /// 真机端到端剪贴板验证（会临时读写本机 Windows 系统剪贴板，默认 `#[ignore]` 避免并行单测互相干扰）
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn windows_live_clipboard_dibv5_and_hdrop_roundtrip() {
        use windows::Win32::Foundation::{GlobalFree, HANDLE};
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows::Win32::System::Memory::{
            GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE, GMEM_ZEROINIT,
        };
        use windows::Win32::System::Ole::CF_DIBV5;

        let mut throttle = win_clip::WinClipErrorThrottle::new();

        // 备份当前文本剪贴板（如有）以便测试结束恢复
        let prev_text = match win_clip::read_local_clipboard_windows("live-test", &mut throttle) {
            LocalClipboardItem::Text(t) => Some(t),
            _ => None,
        };

        // 1. 构造真实触发 arboard 3.7.0 + image 0.25.10 ConversionFailure 的 32bpp BITMAPV5HEADER
        //    (BI_RGB + bV5AlphaMask = 0xFF000000) 并直接写入真实 Windows 剪贴板
        let mut dibv5_bug_payload = vec![0u8; 124 + 2 * 2 * 4];
        dibv5_bug_payload[0..4].copy_from_slice(&124u32.to_le_bytes());
        dibv5_bug_payload[4..8].copy_from_slice(&2i32.to_le_bytes());
        dibv5_bug_payload[8..12].copy_from_slice(&2i32.to_le_bytes()); // bottom-up
        dibv5_bug_payload[12..14].copy_from_slice(&1u16.to_le_bytes());
        dibv5_bug_payload[14..16].copy_from_slice(&32u16.to_le_bytes());
        dibv5_bug_payload[16..20].copy_from_slice(&0u32.to_le_bytes()); // BI_RGB
        dibv5_bug_payload[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // bV5AlphaMask
        // bottom (y=1): BGRA(30,20,10,128), (60,50,40,255); top (y=0): BGRA(90,80,70,255), (120,110,100,200)
        dibv5_bug_payload[124..140].copy_from_slice(&[
            30, 20, 10, 128, 60, 50, 40, 255, 90, 80, 70, 255, 120, 110, 100, 200,
        ]);
        unsafe {
            OpenClipboard(None).expect("OpenClipboard failed");
            EmptyClipboard().expect("EmptyClipboard failed");
            let hmem = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, dibv5_bug_payload.len())
                .expect("GlobalAlloc failed");
            let ptr = GlobalLock(hmem);
            assert!(!ptr.is_null());
            std::ptr::copy_nonoverlapping(
                dibv5_bug_payload.as_ptr(),
                ptr.cast::<u8>(),
                dibv5_bug_payload.len(),
            );
            let _ = GlobalUnlock(hmem);
            if SetClipboardData(CF_DIBV5.0 as u32, Some(HANDLE(hmem.0))).is_err() {
                let _ = GlobalFree(Some(hmem));
                let _ = CloseClipboard();
                panic!("SetClipboardData(CF_DIBV5) failed");
            }
            let _ = CloseClipboard();
        }

        // 验证 arboard 3.7.0 在此真实格式下确实报错（对照验证）
        let arboard_res = arboard::Clipboard::new().and_then(|mut c| c.get_image());
        println!("[Live Verify] arboard 3.7.0 on 32bpp DIBV5 BI_RGB+AlphaMask: {arboard_res:?}");

        // 验证我们的原生 Windows 读取器像素级精确读出！
        match win_clip::read_local_clipboard_windows("live-test", &mut throttle) {
            LocalClipboardItem::Image {
                width,
                height,
                rgba,
            } => {
                assert_eq!((width, height), (2, 2));
                assert_eq!(
                    rgba,
                    vec![
                        70, 80, 90, 255, 100, 110, 120, 200, // top
                        10, 20, 30, 128, 40, 50, 60, 255, // bottom
                    ]
                );
                println!("[Live Verify] native CF_DIBV5 readback OK: 2x2 exact RGBA match");
            }
            _ => panic!("expected Image from native Windows CF_DIBV5 reader"),
        }

        // 2. 验证 write_windows_image_with_retry (CF_DIBV5 + PNG) + readback_windows_image_sha256
        let sample_rgba = vec![
            12, 34, 56, 255, 78, 90, 123, 180, 200, 150, 100, 255, 5, 10, 15, 0,
        ];
        assert!(win_clip::write_windows_image_with_retry(2, 2, &sample_rgba));
        let expected_sha = canonical_rgba_sha256(2, 2, &sample_rgba);
        assert_eq!(win_clip::readback_windows_image_sha256(), Some(expected_sha));
        println!("[Live Verify] native PNG+CF_DIBV5 write & SHA-256 readback OK");

        // 3. 验证本地真实文件写入 CF_HDROP + Preferred DropEffect -> 原生读回 -> build_outbound_file_plan
        let test_dir = std::env::temp_dir().join(format!(
            "lucidesk_live_clip_{:08x}",
            rand::random::<u32>()
        ));
        fs::create_dir_all(&test_dir).unwrap();
        let test_file = test_dir.join("真机测试文件.txt");
        fs::write(&test_file, b"lucidesk live hdrop clipboard verification").unwrap();
        assert!(win_clip::write_windows_files_with_retry(&[test_file.clone()]));
        match win_clip::read_local_clipboard_windows("live-test", &mut throttle) {
            LocalClipboardItem::Files(files) => {
                assert_eq!(files, vec![test_file.clone()]);
                let plan = build_outbound_file_plan(&files).expect("outbound file plan failed");
                assert_eq!(plan.entries.len(), 1);
                assert_eq!(plan.total_bytes, 42);
                println!("[Live Verify] native CF_HDROP + Preferred DropEffect roundtrip OK: {:?}", files);
            }
            _ => panic!("expected Files from native Windows CF_HDROP reader"),
        }
        let _ = fs::remove_dir_all(&test_dir);

        // 恢复原文本剪贴板
        if let Some(t) = prev_text {
            let _ = win_clip::write_windows_text_with_retry(&t);
        }
    }
}
