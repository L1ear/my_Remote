use anyhow::{ensure, Context, Result};
use my_remote_proto::file_transfer::{Directory, Entry, EntryKey, PAGE_SIZE};
use std::collections::BTreeMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::future::Future;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

#[cfg(windows)]
mod windows_access;

/// On Windows the service's desktop worker runs as SYSTEM, while filesystem
/// operations for a remote session must run with the desktop user's token.
#[derive(Debug, Clone, Default)]
pub(super) struct FileAccess {
    #[cfg(windows)]
    user: Option<std::sync::Arc<windows_access::SessionUser>>,
}

impl FileAccess {
    pub(super) fn for_host() -> Result<Self> {
        #[cfg(windows)]
        return Ok(Self {
            user: windows_access::SessionUser::for_host()?.map(std::sync::Arc::new),
        });
        #[cfg(not(windows))]
        {
            #[cfg(unix)]
            ensure!(unsafe { libc::geteuid() } != 0, "文件传输需要桌面用户权限");
            Ok(Self::default())
        }
    }

    pub(super) fn needs_thread_impersonation(&self) -> bool {
        #[cfg(windows)]
        {
            self.user.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    #[cfg(windows)]
    pub(super) async fn watch_logon(
        &self,
        stop: tokio_util::sync::CancellationToken,
        on_invalidated: impl FnOnce() + Send,
    ) {
        let Some(user) = self.user.as_ref().filter(|user| user.tracks_logon()) else {
            return;
        };
        // The Windows worker may remain on the same session ID across logons.
        // Check from an unimpersonated thread so an active transfer loses access too.
        while !stop.is_cancelled() {
            tokio::select! {
                _ = stop.cancelled() => break,
                _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {}
            }
            let user = user.clone();
            if !matches!(
                tokio::task::spawn_blocking(move || user.verify_logon()).await,
                Ok(Ok(()))
            ) {
                on_invalidated();
                stop.cancel();
                break;
            }
        }
    }

    pub(super) async fn run_blocking<T, F>(self, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Self) -> Result<T> + Send + 'static,
    {
        tokio::task::spawn_blocking(move || {
            #[cfg(windows)]
            let _identity = self.user.as_ref().map(|user| user.enter()).transpose()?;
            work(self)
        })
        .await?
    }

    pub(super) async fn run_session_op<T, F, Fut>(self, work: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Self, bool) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>>,
    {
        if self.needs_thread_impersonation() {
            let runtime = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                // All filesystem calls, including the staging file's Drop, stay
                // on this thread. Tokio fs workers would lose the thread token.
                #[cfg(windows)]
                let _identity = self.user.as_ref().map(|user| user.enter()).transpose()?;
                runtime.block_on(work(self, true))
            })
            .await?
        } else {
            work(self, false).await
        }
    }

    fn home(&self) -> Result<PathBuf> {
        #[cfg(windows)]
        if let Some(user) = &self.user {
            return Ok(user.home.clone());
        }
        let home = std::env::home_dir().context("无法取得用户目录")?;
        #[cfg(unix)]
        return fs::canonicalize(home).context("无法访问用户目录");
        #[cfg(not(unix))]
        Ok(home)
    }

    pub(super) fn list(&self, path: Option<&str>, after: Option<&EntryKey>) -> Result<Directory> {
        let path = match path {
            Some(path) => directory(path)?,
            None => checked_directory(&self.home()?)?,
        };
        let mut page = BTreeMap::new();
        for entry in fs::read_dir(&path)? {
            let Ok(entry) = entry else { continue };
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if filename(&name).is_err() {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if is_link(&meta) || !(meta.is_dir() || meta.is_file()) {
                continue;
            }
            let key = EntryKey {
                is_file: meta.is_file(),
                name,
            };
            if after.is_some_and(|last| key <= *last) {
                continue;
            }
            let modified_ms = meta
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .and_then(|age| u64::try_from(age.as_millis()).ok());
            page.insert(
                key.clone(),
                Entry {
                    key,
                    size: meta.len(),
                    modified_ms,
                },
            );
            if page.len() > PAGE_SIZE + 1 {
                page.pop_last();
            }
        }

        let next = if page.len() > PAGE_SIZE {
            page.pop_last();
            page.last_key_value().map(|(key, _)| key.clone())
        } else {
            None
        };
        Ok(Directory {
            path: path.to_str().context("目录路径无法表示为文字")?.to_owned(),
            parent: path.parent().and_then(Path::to_str).map(str::to_owned),
            roots: roots(),
            entries: page.into_values().collect(),
            next,
        })
    }
}

fn roots() -> Vec<String> {
    #[cfg(windows)]
    return windows_access::roots();
    #[cfg(not(windows))]
    vec!["/".into()]
}

fn filename(name: &str) -> Result<&str> {
    my_remote_common::path_guard::sanitize_relative_path(name)?;
    ensure!(
        !name.contains(['/', '<', '>', '"', '|', '?', '*']),
        "文件名包含不支持的字符: {name}"
    );
    ensure!(
        !name.starts_with(".lucidesk-transfer-"),
        "该名称用于文件传输暂存"
    );
    Ok(name)
}

fn directory(path: &str) -> Result<PathBuf> {
    ensure!(path.len() <= 4096, "文件路径过长");
    checked_directory(Path::new(path))
}

fn checked_directory(path: &Path) -> Result<PathBuf> {
    ensure!(path.is_absolute(), "需要本机磁盘的绝对路径");
    #[cfg(windows)]
    windows_access::ensure_local_drive(path)?;
    let mut current = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Prefix(_) | Component::RootDir => current.push(part.as_os_str()),
            Component::Normal(name) => {
                current.push(filename(name.to_str().context("目录路径无法表示为文字")?)?);
                let meta = fs::symlink_metadata(&current)
                    .with_context(|| format!("无法访问目录 {}", current.display()))?;
                ensure!(meta.is_dir() && !is_link(&meta), "目录或路径分段不可用");
            }
            _ => anyhow::bail!("路径包含无效分段"),
        }
    }
    Ok(current)
}

fn is_link(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

pub(super) fn create_directory(parent: &str, name: &str) -> Result<()> {
    let path = directory(parent)?.join(filename(name)?);
    fs::create_dir(path).context("无法创建目录")
}

pub(super) fn open_file(parent: &str, name: &str) -> Result<(File, u64)> {
    let path = directory(parent)?.join(filename(name)?);
    let meta = fs::symlink_metadata(&path).context("无法读取源文件")?;
    ensure!(meta.is_file() && !is_link(&meta), "只支持传输普通文件");

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .share_mode(FILE_SHARE_READ.0);
    }
    let file = opts.open(path).context("无法打开源文件")?;
    let meta = file.metadata()?;
    ensure!(meta.is_file() && !is_link(&meta), "只支持传输普通文件");
    Ok((file, meta.len()))
}

pub(super) struct IncomingFile {
    pub file: tempfile::NamedTempFile,
    destination: PathBuf,
}

impl IncomingFile {
    pub(super) fn create(parent: &str, name: &str) -> Result<Self> {
        let folder = directory(parent)?;
        let destination = folder.join(filename(name)?);
        match fs::symlink_metadata(&destination) {
            Ok(_) => anyhow::bail!("目标目录中已有同名项目"),
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("无法检查目标文件"),
        }
        let file = tempfile::Builder::new()
            .prefix(".lucidesk-transfer-")
            .tempfile_in(folder)
            .context("无法在目标目录创建临时文件")?;
        Ok(Self { file, destination })
    }

    pub(super) fn save(self) -> Result<()> {
        self.file.as_file().sync_all().context("无法保存文件")?;
        self.file
            .persist_noclobber(&self.destination)
            .map_err(|error| error.error)
            .context("无法保存目标文件，可能出现同名项目")?;
        Ok(())
    }
}
