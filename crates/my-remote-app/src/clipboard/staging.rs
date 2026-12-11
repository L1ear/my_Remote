//! 剪贴板文件暂存目录生命周期、本地文件清单扫描与路径穿越防线。

use anyhow::{anyhow, ensure, Context, Result};
pub use my_remote_common::path_guard::{sanitize_relative_path, validate_single_filename};
use my_remote_proto::{
    ClipboardFileEntry, MAX_CLIPBOARD_FILES_TOTAL_BYTES, MAX_CLIPBOARD_FILE_ENTRIES,
};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// 过期剪贴板临时缓存清扫阈值（2 小时）
const STALE_STAGING_TTL: Duration = Duration::from_secs(2 * 3600);

/// 单个会话内滚动保留的已完成文件传输目录数量
const MAX_RETAINED_COMPLETED_TRANSFERS: usize = 3;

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

pub(super) fn format_files_label(top_names: &[String]) -> String {
    match top_names.len() {
        0 => "文件".to_string(),
        1 => top_names[0].clone(),
        n => format!("{} 等 {n} 项", top_names[0]),
    }
}

pub(super) fn is_staged_by_lucidesk(paths: &[PathBuf], staging_root: &Path) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
