use anyhow::{ensure, Context, Result};
use std::ffi::OsString;
use std::mem::{size_of, MaybeUninit};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path, PathBuf, Prefix};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{HANDLE, LUID};
use windows::Win32::Security::{
    GetTokenInformation, ImpersonateLoggedOnUser, IsWellKnownSid, RevertToSelf, TokenElevationType,
    TokenElevationTypeFull, TokenLinkedToken, TokenStatistics, TokenUser, WinLocalSystemSid,
    TOKEN_ELEVATION_TYPE, TOKEN_LINKED_TOKEN, TOKEN_QUERY, TOKEN_STATISTICS, TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, OpenProcessToken};
use windows::Win32::System::WindowsProgramming::{DRIVE_FIXED, DRIVE_REMOVABLE};
use windows::Win32::UI::Shell::GetUserProfileDirectoryW;

#[derive(Debug)]
pub(super) struct SessionUser {
    token: OwnedHandle,
    pub(super) home: PathBuf,
    logon: Option<(u32, LUID)>,
}

impl SessionUser {
    pub(super) fn for_host() -> Result<Option<Self>> {
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)? };
        let process = unsafe { OwnedHandle::from_raw_handle(token.0) };
        if is_system(&process)? {
            let mut session = 0;
            unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session)? };
            let token = session_token(session)?;
            ensure!(!is_system(&token)?, "无法使用系统账号访问文件");
            let logon = Some((session, authentication_id(&token)?));
            let token = filtered_token(&token)?.unwrap_or(token);
            Self::new(token, logon).map(Some)
        } else if let Some(filtered) = filtered_token(&process)? {
            Self::new(filtered, None).map(Some)
        } else {
            Ok(None)
        }
    }

    fn new(token: OwnedHandle, logon: Option<(u32, LUID)>) -> Result<Self> {
        let handle = HANDLE(token.as_raw_handle());
        let mut len = 0;
        let _ = unsafe { GetUserProfileDirectoryW(handle, None, &mut len) };
        ensure!(len > 1, "无法取得 Windows 用户目录");
        let mut profile = vec![0u16; len as usize];
        unsafe { GetUserProfileDirectoryW(handle, Some(PWSTR(profile.as_mut_ptr())), &mut len)? };
        let end = profile
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(profile.len());
        let home = PathBuf::from(OsString::from_wide(&profile[..end]));
        let user = Self { token, home, logon };
        let _identity = user.enter().context("无法启用桌面用户文件访问")?;
        Ok(user)
    }

    pub(super) fn enter(&self) -> Result<Impersonation> {
        self.verify_logon()?;
        unsafe { ImpersonateLoggedOnUser(HANDLE(self.token.as_raw_handle())) }
            .context("无法切换到 Windows 桌面用户权限")?;
        Ok(Impersonation)
    }

    pub(super) fn tracks_logon(&self) -> bool {
        self.logon.is_some()
    }

    pub(super) fn verify_logon(&self) -> Result<()> {
        if let Some((session, expected)) = self.logon {
            let current = session_token(session)?;
            ensure!(
                authentication_id(&current)? == expected,
                "被控端登录用户已变更"
            );
        }
        Ok(())
    }
}

pub(super) struct Impersonation;

impl Drop for Impersonation {
    fn drop(&mut self) {
        // A failed revert must never return an impersonating thread to the pool.
        if unsafe { RevertToSelf() }.is_err() {
            std::process::abort();
        }
    }
}

fn is_system(token: &OwnedHandle) -> Result<bool> {
    let handle = HANDLE(token.as_raw_handle());
    let mut len = 0;
    let _ = unsafe { GetTokenInformation(handle, TokenUser, None, 0, &mut len) };
    ensure!(
        len as usize >= size_of::<TOKEN_USER>(),
        "无法取得 Windows 账号身份"
    );
    let mut data = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
    unsafe {
        GetTokenInformation(
            handle,
            TokenUser,
            Some(data.as_mut_ptr().cast()),
            len,
            &mut len,
        )?;
        let user = &*data.as_ptr().cast::<TOKEN_USER>();
        Ok(IsWellKnownSid(user.User.Sid, WinLocalSystemSid).as_bool())
    }
}

fn session_token(session: u32) -> Result<OwnedHandle> {
    let mut token = HANDLE::default();
    unsafe { WTSQueryUserToken(session, &mut token) }
        .context("当前桌面会话没有可用于文件传输的登录用户")?;
    Ok(unsafe { OwnedHandle::from_raw_handle(token.0) })
}

fn authentication_id(token: &OwnedHandle) -> Result<LUID> {
    let mut stats = MaybeUninit::<TOKEN_STATISTICS>::uninit();
    let mut len = 0;
    unsafe {
        GetTokenInformation(
            HANDLE(token.as_raw_handle()),
            TokenStatistics,
            Some(stats.as_mut_ptr().cast()),
            size_of::<TOKEN_STATISTICS>() as u32,
            &mut len,
        )?;
        Ok(stats.assume_init().AuthenticationId)
    }
}

fn filtered_token(token: &OwnedHandle) -> Result<Option<OwnedHandle>> {
    let handle = HANDLE(token.as_raw_handle());
    let mut elevation = MaybeUninit::<TOKEN_ELEVATION_TYPE>::uninit();
    let mut len = 0;
    unsafe {
        GetTokenInformation(
            handle,
            TokenElevationType,
            Some(elevation.as_mut_ptr().cast()),
            size_of::<TOKEN_ELEVATION_TYPE>() as u32,
            &mut len,
        )?;
        if elevation.assume_init() != TokenElevationTypeFull {
            return Ok(None);
        }
        let mut linked = MaybeUninit::<TOKEN_LINKED_TOKEN>::uninit();
        GetTokenInformation(
            handle,
            TokenLinkedToken,
            Some(linked.as_mut_ptr().cast()),
            size_of::<TOKEN_LINKED_TOKEN>() as u32,
            &mut len,
        )?;
        Ok(Some(OwnedHandle::from_raw_handle(
            linked.assume_init().LinkedToken.0,
        )))
    }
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
