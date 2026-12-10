//! 保留 ACL/权限的原子文件读写原语
//!
//! 解决历史痛点：
//! - 旧实现为保留 Windows NTFS DACL / Unix 属主权限，对已存在的 `config.json`、`service_status.json`、
//!   `worker_status.json` 直接原地截断覆写；若并发读取撞上写空瞬间，服务会读到空/半写 JSON，
//!   误判网络凭据为空并当场杀死正在运行中的远控会话！
//! - 新实现采用：
//!   1. 同目录唯一临时文件落盘 + `flush`（可选 `sync_all`）+ 原子替换：
//!      - Windows：若目标已存在使用 `ReplaceFileW` 原子交换并**保留目标文件原有 NTFS DACL**，
//!        目标不存在时使用 `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`；
//!      - Unix：复制原文件权限（必要时保留属主）后使用 POSIX 原子 `rename`；
//!   2. 当非管理员用户仅对目标文件本身具备修改权、但对父目录无建文件权（如 `%ProgramData%\my_Remote` 仅授 Users `RX`）时，
//!      降级至 **无预截断 + OS 排他文件锁 (`LockFileEx` / `flock`)** 的原地安全覆写；
//!   3. 读取侧配合共享文件锁 + 短暂交换窗口重试，彻底杜绝半写/空读。

use anyhow::{Context, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// 写入持久性级别
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteDurability {
    /// 仅刷新用户态缓冲到内核页缓存（适合 3s 心跳状态文件）
    Flush,
    /// 调用 `sync_all()` 强制落盘（适合含凭据的 `config.json`）
    Fsync,
}

/// 原子写入选项
#[derive(Debug, Clone, Copy)]
pub struct AtomicWriteOptions {
    /// Unix 新建文件时设置为 `0o600` 仅当前用户可读写
    pub private_mode: bool,
    pub durability: WriteDurability,
}

impl AtomicWriteOptions {
    pub const fn config_private() -> Self {
        Self {
            private_mode: true,
            durability: WriteDurability::Fsync,
        }
    }

    pub const fn status_public() -> Self {
        Self {
            private_mode: false,
            durability: WriteDurability::Flush,
        }
    }
}

fn effective_parent(path: &Path) -> Option<&Path> {
    path.parent().filter(|p| !p.as_os_str().is_empty())
}

fn unique_temp_path(target: &Path) -> PathBuf {
    let parent = effective_parent(target).unwrap_or_else(|| Path::new("."));
    let stem = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("file");
    let pid = std::process::id();
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{stem}.{pid}.{seq}.tmp"))
}

/// 原子写入文件并尽可能保留既有 ACL/权限；绝不在无锁状态下截断目标文件。
pub fn write_atomic_preserving_acl(
    path: &Path,
    data: &[u8],
    opts: AtomicWriteOptions,
) -> Result<()> {
    if let Some(parent) = effective_parent(path) {
        if !parent.exists() {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建父目录失败: {}", parent.display()))?;
        }
    }

    let tmp = unique_temp_path(path);
    match create_and_fill_temp(&tmp, data, opts) {
        Ok(()) => {
            #[cfg(unix)]
            preserve_unix_metadata_on_temp(path, &tmp, opts.private_mode);

            match atomic_replace_file(&tmp, path) {
                Ok(()) => Ok(()),
                Err(replace_err) => {
                    let _ = fs::remove_file(&tmp);
                    // 若目标已存在且因共享/目录权限导致 ReplaceFileW/rename 无法完成，
                    // 回退至排他锁保护的无预截断原地覆写（读侧持共享锁，绝不出现半写读）
                    if path.exists() {
                        write_locked_in_place(path, data, opts).with_context(|| {
                            format!(
                                "原子替换失败 ({replace_err:#}) 且加锁覆写失败: {}",
                                path.display()
                            )
                        })
                    } else {
                        Err(replace_err)
                            .with_context(|| format!("原子写入目标失败: {}", path.display()))
                    }
                }
            }
        }
        Err(tmp_err) => {
            let _ = fs::remove_file(&tmp);
            // 常见场景：Windows 非管理员 GUI 对 `%ProgramData%\my_Remote` 仅具备 `RX` 权限无法新建 `.tmp`，
            // 但对已存在的 `config.json` 具备 `M` 修改权；此时走排他锁保护的原地覆写！
            if path.exists() {
                write_locked_in_place(path, data, opts).with_context(|| {
                    format!(
                        "创建临时文件失败 ({tmp_err:#}) 且加锁覆写失败: {}",
                        path.display()
                    )
                })
            } else {
                Err(tmp_err).with_context(|| format!("创建临时文件失败: {}", tmp.display()))
            }
        }
    }
}

fn create_and_fill_temp(tmp: &Path, data: &[u8], opts: AtomicWriteOptions) -> Result<()> {
    let mut oo = OpenOptions::new();
    oo.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        oo.mode(if opts.private_mode { 0o600 } else { 0o644 });
    }
    let mut file = oo
        .open(tmp)
        .with_context(|| format!("打开临时文件失败: {}", tmp.display()))?;
    file.write_all(data)?;
    file.flush()?;
    if opts.durability == WriteDurability::Fsync {
        let _ = file.sync_all();
    }
    Ok(())
}

/// 读取文件为 UTF-8 字符串，配合共享文件锁与短暂原子替换重试窗口。
///
/// 返回 `Ok(None)` 仅表示文件明确不存在 (`ErrorKind::NotFound`)；
/// 任何其他 I/O 错误返回 `Err`，调用方绝不应静默回退为空默认配置！
pub fn read_to_string_atomic(path: &Path) -> Result<Option<String>> {
    let mut last_err: Option<std::io::Error> = None;
    #[cfg(windows)]
    let mut not_found_streak = 0u32;
    for attempt in 0..8u32 {
        match read_once_locked(path) {
            Ok(Some(text)) => return Ok(Some(text)),
            Ok(None) => {
                // Windows `ReplaceFileW` 兜底路径在交换瞬间可能出现微秒级 NotFound 窗口；
                // 若父目录存在，短暂复核一次确认文件确实不存在而非处于原子交换间隙。
                #[cfg(windows)]
                {
                    let parent_exists = effective_parent(path).is_none_or(Path::exists);
                    if parent_exists && not_found_streak < 2 {
                        not_found_streak += 1;
                        std::thread::sleep(Duration::from_millis(4));
                        continue;
                    }
                }
                return Ok(None);
            }
            Err(e) if is_transient_replace_io_error(&e) && attempt < 7 => {
                last_err = Some(e);
                std::thread::sleep(Duration::from_millis(4u64 << attempt.min(3)));
            }
            Err(e) => {
                return Err(e).with_context(|| format!("读取文件失败: {}", path.display()));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("读取文件超时")))
        .with_context(|| format!("多次重试后读取文件仍失败: {}", path.display()))
}

fn is_transient_replace_io_error(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::WouldBlock
    ) {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33), ERROR_ACCESS_DENIED (5)
        if matches!(err.raw_os_error(), Some(5 | 32 | 33)) {
            return true;
        }
    }
    false
}

#[cfg(windows)]
fn to_wide_z(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain(Some(0)).collect()
}

#[cfg(windows)]
fn copy_windows_dacl_to_temp(existing_target: &Path, tmp: &Path) -> bool {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        GetNamedSecurityInfoW, SetNamedSecurityInfoW, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{
        GetSecurityDescriptorControl, ACL, DACL_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED,
        UNPROTECTED_DACL_SECURITY_INFORMATION,
    };

    let target_w = to_wide_z(existing_target);
    let mut tmp_w = to_wide_z(tmp);
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    let rc = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(target_w.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut dacl),
            None,
            &mut sd,
        )
    };
    if rc.is_err() || sd.is_invalid() {
        return false;
    }

    let mut control = 0u16;
    let mut revision = 0u32;
    let protected = unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) }
        .is_ok()
        && (control & SE_DACL_PROTECTED.0) != 0;

    let mut flags = DACL_SECURITY_INFORMATION;
    if protected {
        flags |= PROTECTED_DACL_SECURITY_INFORMATION;
    } else {
        flags |= UNPROTECTED_DACL_SECURITY_INFORMATION;
    }

    let set_rc = unsafe {
        SetNamedSecurityInfoW(
            PWSTR(tmp_w.as_mut_ptr()),
            SE_FILE_OBJECT,
            flags,
            None,
            None,
            Some(dacl),
            None,
        )
    };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    set_rc.is_ok()
}

#[cfg(windows)]
fn atomic_replace_file(tmp: &Path, target: &Path) -> Result<()> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        MoveFileExW, ReplaceFileW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        REPLACEFILE_IGNORE_ACL_ERRORS, REPLACEFILE_IGNORE_MERGE_ERRORS,
    };

    let tmp_w = to_wide_z(tmp);
    let target_w = to_wide_z(target);

    // 优先策略：若目标已存在，先将目标文件的 NTFS DACL（含 /inheritance:r 保护位）复制到临时文件，
    // 再通过单步 NTFS 原子重命名 MoveFileExW(MOVEFILE_REPLACE_EXISTING) 替换，
    // 彻底避免 ReplaceFileW 内部“先移出旧文件再移入新文件”造成的微秒级 NotFound 竞态窗口！
    let use_single_step_move = if target.exists() {
        copy_windows_dacl_to_temp(target, tmp)
    } else {
        true
    };

    for attempt in 0..8u32 {
        let res = if use_single_step_move || !target.exists() {
            unsafe {
                MoveFileExW(
                    PCWSTR(tmp_w.as_ptr()),
                    PCWSTR(target_w.as_ptr()),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            }
        } else {
            unsafe {
                ReplaceFileW(
                    PCWSTR(target_w.as_ptr()),
                    PCWSTR(tmp_w.as_ptr()),
                    PCWSTR::null(),
                    REPLACEFILE_IGNORE_MERGE_ERRORS | REPLACEFILE_IGNORE_ACL_ERRORS,
                    None,
                    None,
                )
            }
        };

        match res {
            Ok(()) => return Ok(()),
            Err(e) => {
                let win32_code = (e.code().0 as u32) & 0xFFFF;
                if win32_code == 2 && !use_single_step_move {
                    let move_res = unsafe {
                        MoveFileExW(
                            PCWSTR(tmp_w.as_ptr()),
                            PCWSTR(target_w.as_ptr()),
                            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                        )
                    };
                    if move_res.is_ok() {
                        return Ok(());
                    }
                }
                if matches!(win32_code, 5 | 32 | 33 | 1175 | 1176) && attempt < 7 {
                    std::thread::sleep(Duration::from_millis(4u64 << attempt.min(3)));
                    continue;
                }
                return Err(e.into());
            }
        }
    }
    anyhow::bail!("Windows 原子替换重试耗尽")
}

#[cfg(windows)]
struct WinFileLock {
    file: File,
}

#[cfg(windows)]
impl WinFileLock {
    fn lock(file: File, exclusive: bool) -> std::io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::{
            LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCK_FILE_FLAGS,
        };
        use windows::Win32::System::IO::OVERLAPPED;

        let flags = if exclusive {
            LOCKFILE_EXCLUSIVE_LOCK
        } else {
            LOCK_FILE_FLAGS(0)
        };
        let mut overlapped = OVERLAPPED::default();
        unsafe {
            LockFileEx(
                HANDLE(file.as_raw_handle()),
                flags,
                Some(0),
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            )
            .map_err(|e| {
                let raw = e.code().0 as u32;
                let os_code = if (raw >> 16) == 0x8007 {
                    (raw & 0xFFFF) as i32
                } else {
                    e.code().0
                };
                std::io::Error::from_raw_os_error(os_code)
            })?;
        }
        Ok(Self { file })
    }
}

#[cfg(windows)]
impl Drop for WinFileLock {
    fn drop(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Storage::FileSystem::UnlockFileEx;
        use windows::Win32::System::IO::OVERLAPPED;

        let mut overlapped = OVERLAPPED::default();
        unsafe {
            let _ = UnlockFileEx(
                HANDLE(self.file.as_raw_handle()),
                Some(0),
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            );
        }
    }
}

#[cfg(windows)]
fn write_locked_in_place(path: &Path, data: &[u8], opts: AtomicWriteOptions) -> Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    // 省略 FILE_SHARE_DELETE：持排他锁原地写入期间阻止并发 MoveFileExW 静默卸载当前 inode，
    // 迫使并发原子替换重试并串行化，彻底消除两路径混合写入丢更新。
    const FILE_SHARE_RW: u32 = 0x0000_0001 | 0x0000_0002;

    // 关键：仅打开既有文件且严禁在拿到排他锁之前传 truncate(true)！先持锁再定位覆写并截断尾部。
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(false)
        .truncate(false)
        .share_mode(FILE_SHARE_RW)
        .open(path)?;
    let mut locked = WinFileLock::lock(file, true)?;
    locked.file.seek(SeekFrom::Start(0))?;
    locked.file.write_all(data)?;
    locked.file.set_len(data.len() as u64)?;
    locked.file.flush()?;
    if opts.durability == WriteDurability::Fsync {
        let _ = locked.file.sync_all();
    }
    Ok(())
}

#[cfg(windows)]
fn read_once_locked(path: &Path) -> std::io::Result<Option<String>> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_ALL: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;

    let file = match OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_ALL)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut locked = WinFileLock::lock(file, false)?;
    let mut text = String::new();
    locked.file.read_to_string(&mut text)?;
    Ok(Some(text))
}

#[cfg(unix)]
fn preserve_unix_metadata_on_temp(target: &Path, tmp: &Path, private_mode: bool) {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    if let Ok(meta) = fs::metadata(target) {
        let _ = fs::set_permissions(tmp, fs::Permissions::from_mode(meta.mode() & 0o7777));
        if unsafe { libc::geteuid() } == 0 {
            if let Ok(c_path) = CString::new(tmp.as_os_str().as_bytes()) {
                unsafe {
                    let _ = libc::chown(c_path.as_ptr(), meta.uid(), meta.gid());
                }
            }
        }
    } else if private_mode {
        let _ = fs::set_permissions(tmp, fs::Permissions::from_mode(0o600));
    }
}

#[cfg(unix)]
fn atomic_replace_file(tmp: &Path, target: &Path) -> Result<()> {
    fs::rename(tmp, target)?;
    Ok(())
}

#[cfg(unix)]
struct UnixFileLock {
    file: File,
}

#[cfg(unix)]
impl UnixFileLock {
    fn lock(file: File, exclusive: bool) -> std::io::Result<Self> {
        use std::os::unix::io::AsRawFd;
        let op = if exclusive {
            libc::LOCK_EX
        } else {
            libc::LOCK_SH
        };
        loop {
            let rc = unsafe { libc::flock(file.as_raw_fd(), op) };
            if rc == 0 {
                return Ok(Self { file });
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }
}

#[cfg(unix)]
impl Drop for UnixFileLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        unsafe {
            let _ = libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(unix)]
fn write_locked_in_place(path: &Path, data: &[u8], opts: AtomicWriteOptions) -> Result<()> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(false)
        .truncate(false)
        .open(path)?;
    let mut locked = UnixFileLock::lock(file, true)?;
    locked.file.seek(SeekFrom::Start(0))?;
    locked.file.write_all(data)?;
    locked.file.set_len(data.len() as u64)?;
    locked.file.flush()?;
    if opts.durability == WriteDurability::Fsync {
        let _ = locked.file.sync_all();
    }
    Ok(())
}

#[cfg(unix)]
fn read_once_locked(path: &Path) -> std::io::Result<Option<String>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut locked = UnixFileLock::lock(file, false)?;
    let mut text = String::new();
    locked.file.read_to_string(&mut text)?;
    Ok(Some(text))
}

#[cfg(not(any(windows, unix)))]
fn atomic_replace_file(tmp: &Path, target: &Path) -> Result<()> {
    fs::rename(tmp, target)?;
    Ok(())
}

#[cfg(not(any(windows, unix)))]
fn write_locked_in_place(path: &Path, data: &[u8], _opts: AtomicWriteOptions) -> Result<()> {
    fs::write(path, data)?;
    Ok(())
}

#[cfg(not(any(windows, unix)))]
fn read_once_locked(path: &Path) -> std::io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::Arc;

    #[test]
    fn missing_file_returns_ok_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does_not_exist.json");
        assert_eq!(read_to_string_atomic(&path).unwrap(), None);
    }

    #[test]
    fn atomic_write_and_read_roundtrip_leaves_no_tmp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        for i in 0..20 {
            let body = format!(r#"{{"seq":{i},"net":"prod-mesh","secret":"s3cr3t-{i}"}}"#);
            write_atomic_preserving_acl(&path, body.as_bytes(), AtomicWriteOptions::status_public())
                .unwrap();
            let read_back = read_to_string_atomic(&path).unwrap().unwrap();
            assert_eq!(read_back, body);
        }
        let leftover_tmps: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "leftover temp files found: {leftover_tmps:?}"
        );
    }

    #[test]
    fn concurrent_writers_and_readers_never_observe_empty_or_torn_payload() {
        let dir = tempfile::tempdir().unwrap();
        let path = Arc::new(dir.path().join("concurrent.json"));
        let initial = r#"{"writer":0,"iter":0,"pad":"initial-valid-payload"}"#;
        write_atomic_preserving_acl(&path, initial.as_bytes(), AtomicWriteOptions::status_public())
            .unwrap();

        let done = Arc::new(AtomicBool::new(false));
        let good_reads = Arc::new(AtomicUsize::new(0));
        let torn_reads = Arc::new(AtomicUsize::new(0));

        let mut writers = Vec::new();
        for w in 0..3usize {
            let p = path.clone();
            writers.push(std::thread::spawn(move || {
                for iter in 1..=60usize {
                    let pad = "X".repeat((iter * 17 + w * 31) % 512 + 16);
                    let body = format!(r#"{{"writer":{w},"iter":{iter},"pad":"{pad}"}}"#);
                    write_atomic_preserving_acl(
                        &p,
                        body.as_bytes(),
                        AtomicWriteOptions::status_public(),
                    )
                    .expect("concurrent atomic write failed");
                }
            }));
        }

        let mut readers = Vec::new();
        for _ in 0..3usize {
            let p = path.clone();
            let done_r = done.clone();
            let good_r = good_reads.clone();
            let torn_r = torn_reads.clone();
            readers.push(std::thread::spawn(move || {
                while !done_r.load(Ordering::Acquire) {
                    match read_to_string_atomic(&p) {
                        Ok(Some(text)) => {
                            if text.starts_with(r#"{"writer":"#) && text.ends_with(r#""}"#) {
                                good_r.fetch_add(1, Ordering::Relaxed);
                            } else {
                                torn_r.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                        Ok(None) | Err(_) => {
                            torn_r.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }));
        }

        for h in writers {
            h.join().unwrap();
        }
        done.store(true, Ordering::Release);
        for h in readers {
            h.join().unwrap();
        }

        assert_eq!(
            torn_reads.load(Ordering::Relaxed),
            0,
            "observed torn/empty/failed read during concurrent atomic updates"
        );
        assert!(good_reads.load(Ordering::Relaxed) > 0);
    }

    #[test]
    fn bare_relative_filename_does_not_try_to_create_empty_parent_dir() {
        assert_eq!(effective_parent(Path::new("config.json")), None);
        assert_eq!(effective_parent(Path::new("")), None);
        assert_eq!(
            effective_parent(Path::new("sub/config.json")),
            Some(Path::new("sub"))
        );
        let tmp = unique_temp_path(Path::new("config.json"));
        assert_eq!(tmp.parent(), Some(Path::new(".")));
    }

    #[cfg(windows)]
    #[test]
    fn windows_restricted_parent_dir_falls_back_to_locked_in_place_without_torn_reads() {
        use std::process::Command;

        let dir = tempfile::tempdir().unwrap();
        let dir_path = dir.path().to_path_buf();
        let file_path = Arc::new(dir_path.join("config.json"));
        let initial = r#"{"seq":0,"payload":"initial-restricted-acl-payload"}"#;
        write_atomic_preserving_acl(
            &file_path,
            initial.as_bytes(),
            AtomicWriteOptions::config_private(),
        )
        .unwrap();

        // 显式为当前用户授予目标文件修改权，同时禁止在父目录新建文件（模拟 %ProgramData%\my_Remote Users:RX），
        // 并用 RAII 守卫确保无论测试成功与否都恢复目录权限以便 tempdir 清理。
        let whoami = Command::new("whoami")
            .output()
            .expect("whoami should work on Windows");
        assert!(whoami.status.success());
        let user = String::from_utf8_lossy(&whoami.stdout).trim().to_string();

        struct AclRestoreGuard {
            dir: PathBuf,
            user: String,
        }
        impl Drop for AclRestoreGuard {
            fn drop(&mut self) {
                let _ = Command::new("icacls")
                    .arg(&self.dir)
                    .arg("/remove:d")
                    .arg(&self.user)
                    .status();
            }
        }
        let _acl_guard = AclRestoreGuard {
            dir: dir_path.clone(),
            user: user.clone(),
        };

        // 给文件本身授予显式修改权，再在父目录拒绝新建文件 (WD)
        let grant = Command::new("icacls")
            .arg(&*file_path)
            .arg("/grant")
            .arg(format!("{user}:(M)"))
            .status()
            .unwrap();
        assert!(grant.success());
        let deny = Command::new("icacls")
            .arg(&dir_path)
            .arg("/deny")
            .arg(format!("{user}:(WD)"))
            .status()
            .unwrap();
        assert!(deny.success());

        // 确认父目录确实拒绝新建 .tmp（证明本次测试真正走入了 write_locked_in_place 回退分支！）
        assert!(
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir_path.join(".probe_should_fail.tmp"))
                .is_err(),
            "parent dir should reject temp file creation under explicit WD deny"
        );

        let done = Arc::new(AtomicBool::new(false));
        let good = Arc::new(AtomicUsize::new(0));
        let torn = Arc::new(AtomicUsize::new(0));

        let r_path = file_path.clone();
        let r_done = done.clone();
        let r_good = good.clone();
        let r_torn = torn.clone();
        let reader = std::thread::spawn(move || {
            while !r_done.load(Ordering::Acquire) {
                match read_to_string_atomic(&r_path) {
                    Ok(Some(text)) => {
                        if text.starts_with(r#"{"seq":"#) && text.ends_with(r#""}"#) {
                            r_good.fetch_add(1, Ordering::Relaxed);
                        } else {
                            r_torn.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Ok(None) | Err(_) => {
                        r_torn.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        });

        // 交替写入更长与更短的 JSON，验证无预截断 + LockFileEx 在只读父目录下零撕裂
        for seq in 1..=40usize {
            let pad_len = if seq % 2 == 0 { 16 } else { 512 };
            let pad = "Z".repeat(pad_len);
            let body = format!(r#"{{"seq":{seq},"payload":"{pad}"}}"#);
            write_atomic_preserving_acl(
                &file_path,
                body.as_bytes(),
                AtomicWriteOptions::status_public(),
            )
            .expect("locked in-place fallback must succeed in restricted parent dir");
        }
        done.store(true, Ordering::Release);
        reader.join().unwrap();

        assert_eq!(torn.load(Ordering::Relaxed), 0);
        assert!(good.load(Ordering::Relaxed) > 0);
        let final_body = read_to_string_atomic(&file_path).unwrap().unwrap();
        assert!(final_body.starts_with(r#"{"seq":40,"#));
    }
}
