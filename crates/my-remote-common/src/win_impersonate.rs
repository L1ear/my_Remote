//! Windows 唯一安全交互会话用户令牌模拟原语 (`WinSessionImpersonator`)
//!
//! 统一收口并加固原分散在 `file_transfer/fs/windows_access.rs`、`clipboard.rs` 与 `win_privacy.rs` 的令牌模拟逻辑：
//! 1. **严格同 Session 绑定**：使用 `ProcessIdToSessionId(GetCurrentProcessId())`，绝不盲取 `WTSGetActiveConsoleSessionId()` 造成跨会话提权/串号；
//! 2. **拒绝模拟 SYSTEM 令牌**：校验目标令牌非 `WinLocalSystemSid`；
//! 3. **管理员令牌自动降权**：若目标令牌为 UAC `TokenElevationTypeFull`，自动提取其标准用户 `TokenLinkedToken` 避免误以管理员权限执行文件/剪贴板操作；
//! 4. **登录身份校验**：记录 `(session_id, AuthenticationId LUID)`，切换前实时核对防止切换账户后沿用陈旧令牌；
//! 5. **`RevertToSelf` 失败强保护**：`ImpersonationGuard::drop` 中若 `RevertToSelf` 失败立即 `std::process::abort()`，绝不把仍处于模拟态的线程归还线程池！

use anyhow::{ensure, Context, Result};
use std::ffi::OsString;
use std::marker::PhantomData;
use std::mem::{size_of, MaybeUninit};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::PWSTR;
use windows::Win32::Foundation::{ERROR_NO_TOKEN, ERROR_PRIVILEGE_NOT_HELD, HANDLE, LUID};
use windows::Win32::Security::{
    GetTokenInformation, ImpersonateLoggedOnUser, IsWellKnownSid, RevertToSelf, TokenElevationType,
    TokenElevationTypeFull, TokenLinkedToken, TokenStatistics, TokenUser, WinLocalSystemSid,
    TOKEN_ELEVATION_TYPE, TOKEN_LINKED_TOKEN, TOKEN_QUERY, TOKEN_STATISTICS, TOKEN_USER,
};
use windows::Win32::System::RemoteDesktop::{ProcessIdToSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, OpenProcessToken};
use windows::Win32::UI::Shell::GetUserProfileDirectoryW;

/// 缓存普通无 `SE_TCB_NAME` 进程结果，避免剪贴板高频探测反复触发必然失败的 `WTSQueryUserToken`
static NO_TCB_PRIVILEGE: AtomicBool = AtomicBool::new(false);

/// 当前进程所属交互会话的用户安全上下文（可重复安全地 `enter()` 模拟该桌面用户）
#[derive(Debug)]
pub struct WinSessionImpersonator {
    token: OwnedHandle,
    home: PathBuf,
    logon: Option<(u32, LUID)>,
}

impl WinSessionImpersonator {
    /// 为当前进程构建严格的文件传输/受控访问模拟上下文：
    /// - 若进程以 `LocalSystem` 运行：查询同 Session 登录用户令牌、拒绝 SYSTEM、降权管理员令牌并追踪登录 LUID；
    /// - 若进程以提权管理员运行：自动降权到标准用户 `TokenLinkedToken`；
    /// - 若进程已是普通标准用户：返回 `Ok(None)`（无需模拟）。
    pub fn for_current_host_session() -> Result<Option<Self>> {
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)? };
        let process = unsafe { OwnedHandle::from_raw_handle(token.0) };
        if is_system(&process)? {
            let session = current_process_session_id()?;
            let token = session_token(session)?;
            ensure!(!is_system(&token)?, "无法使用系统账号访问桌面用户资源");
            let logon = Some((session, authentication_id(&token)?));
            let token = filtered_token(&token)?.unwrap_or(token);
            Self::from_token(token, logon).map(Some)
        } else if let Some(filtered) = filtered_token(&process)? {
            Self::from_token(filtered, None).map(Some)
        } else {
            Ok(None)
        }
    }

    /// 轻量一次性进入当前同 Session 交互用户模拟态（专供 `SYSTEM` 服务助手的剪贴板/锁屏等短操作使用）：
    /// - 非 `SYSTEM` 进程或缺少 `SE_TCB_NAME` / 锁屏无用户令牌时静默返回 `None`（绝不报错或跨会话）；
    /// - `SYSTEM` 进程下严格绑定本进程 Session、自动降权管理员令牌并由 `ImpersonationGuard` 保障 `RevertToSelf` 失败中止。
    pub fn try_enter_same_session_user() -> Option<ImpersonationGuard> {
        if NO_TCB_PRIVILEGE.load(Ordering::Relaxed) {
            return None;
        }
        let mut proc_tok_raw = HANDLE::default();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut proc_tok_raw) }.is_err()
        {
            return None;
        }
        let proc_tok = unsafe { OwnedHandle::from_raw_handle(proc_tok_raw.0) };
        if !is_system(&proc_tok).unwrap_or(false) {
            // 普通用户进程无需调用 WTSQueryUserToken（也无 SE_TCB_NAME）
            NO_TCB_PRIVILEGE.store(true, Ordering::Relaxed);
            return None;
        }
        let session = current_process_session_id().ok()?;
        let mut raw_user = HANDLE::default();
        match unsafe { WTSQueryUserToken(session, &mut raw_user) } {
            Ok(()) => {
                let user_tok = unsafe { OwnedHandle::from_raw_handle(raw_user.0) };
                if is_system(&user_tok).unwrap_or(true) {
                    return None;
                }
                let effective = filtered_token(&user_tok).ok().flatten().unwrap_or(user_tok);
                match unsafe { ImpersonateLoggedOnUser(HANDLE(effective.as_raw_handle())) } {
                    Ok(()) => Some(ImpersonationGuard {
                        _token: Some(effective),
                        _not_send_sync: PhantomData,
                    }),
                    Err(e) => {
                        tracing::debug!(
                            "ImpersonateLoggedOnUser(session={session}) 失败，降级使用当前令牌: {e}"
                        );
                        None
                    }
                }
            }
            Err(e) => {
                if e.code() == ERROR_PRIVILEGE_NOT_HELD.to_hresult() {
                    NO_TCB_PRIVILEGE.store(true, Ordering::Relaxed);
                } else if e.code() != ERROR_NO_TOKEN.to_hresult() {
                    tracing::debug!(
                        "WTSQueryUserToken(session={session}) 未获取到登录用户令牌: {e}"
                    );
                }
                None
            }
        }
    }

    fn from_token(token: OwnedHandle, logon: Option<(u32, LUID)>) -> Result<Self> {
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
        let _identity = user.enter().context("无法启用桌面用户安全上下文")?;
        Ok(user)
    }

    pub fn home(&self) -> &PathBuf {
        &self.home
    }

    pub fn tracks_logon(&self) -> bool {
        self.logon.is_some()
    }

    pub fn verify_logon(&self) -> Result<()> {
        if let Some((session, expected)) = self.logon {
            let current = session_token(session)?;
            ensure!(
                authentication_id(&current)? == expected,
                "被控端登录用户已变更"
            );
        }
        Ok(())
    }

    pub fn enter(&self) -> Result<ImpersonationGuard> {
        self.verify_logon()?;
        unsafe { ImpersonateLoggedOnUser(HANDLE(self.token.as_raw_handle())) }
            .context("无法切换到 Windows 桌面用户权限")?;
        Ok(ImpersonationGuard {
            _token: None,
            _not_send_sync: PhantomData,
        })
    }
}

/// RAII 模拟守卫：离开作用域强制调用 `RevertToSelf()`，若恢复失败立即 `abort()` 防止污染线程池。
/// 显式约束为 `!Send + !Sync`（线程本地安全上下文严禁跨 `.await` 或跨线程传递）。
pub struct ImpersonationGuard {
    _token: Option<OwnedHandle>,
    _not_send_sync: PhantomData<*mut ()>,
}

impl Drop for ImpersonationGuard {
    fn drop(&mut self) {
        // A failed revert must never return an impersonating thread to the pool.
        if unsafe { RevertToSelf() }.is_err() {
            std::process::abort();
        }
    }
}

pub fn current_process_session_id() -> Result<u32> {
    let mut session = 0u32;
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session)? };
    Ok(session)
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
        .context("当前桌面会话没有可用的登录用户令牌")?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_session_id_and_impersonation_probe_are_safe() {
        assert!(current_process_session_id().is_ok());
        // 在普通桌面测试进程中应优雅返回 None 或安全进入并立刻退出模拟态
        let guard = WinSessionImpersonator::try_enter_same_session_user();
        drop(guard);
    }
}
