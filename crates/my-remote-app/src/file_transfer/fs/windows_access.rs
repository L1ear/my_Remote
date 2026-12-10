use anyhow::{ensure, Result};
use my_remote_common::win_impersonate::{ImpersonationGuard, WinSessionImpersonator};
use std::path::{Component, Path, PathBuf, Prefix};
use windows::core::PCWSTR;
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
use windows::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE};

#[derive(Debug)]
pub(super) struct SessionUser {
    inner: WinSessionImpersonator,
    pub(super) home: PathBuf,
}

impl SessionUser {
    pub(super) fn for_host() -> Result<Option<Self>> {
        let Some(inner) = WinSessionImpersonator::for_current_host_session()? else {
            return Ok(None);
        };
        let home = inner.home().clone();
        Ok(Some(Self { inner, home }))
    }

    pub(super) fn enter(&self) -> Result<Impersonation> {
        let _guard = self.inner.enter()?;
        Ok(Impersonation { _guard })
    }

    pub(super) fn tracks_logon(&self) -> bool {
        self.inner.tracks_logon()
    }

    pub(super) fn verify_logon(&self) -> Result<()> {
        self.inner.verify_logon()
    }
}

pub(super) struct Impersonation {
    _guard: ImpersonationGuard,
}

pub(super) fn roots() -> Vec<String> {
    let drives = unsafe { GetLogicalDrives() };
    (b'A'..=b'Z')
        .filter(|&letter| drives & (1 << (letter - b'A')) != 0 && is_local_drive(letter))
        .map(|letter| format!("{}:\\", char::from(letter)))
        .collect()
}

pub(super) fn ensure_local_drive(path: &Path) -> Result<()> {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        anyhow::bail!("需要本机磁盘的绝对路径");
    };
    ensure!(
        matches!(prefix.kind(), Prefix::Disk(letter) if is_local_drive(letter)),
        "文件传输只访问本机磁盘盘符"
    );
    Ok(())
}

fn is_local_drive(letter: u8) -> bool {
    let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    matches!(
        unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) },
        DRIVE_FIXED | DRIVE_REMOVABLE
    )
}
