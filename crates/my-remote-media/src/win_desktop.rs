//! Windows 安全桌面（`Default` ↔ `Winlogon` 锁屏/登录页/UAC）线程动态切换辅助模块
//!
//! 当程序作为 Windows `LocalSystem` 系统服务拉起的交互会话助手运行时，
//! 采集线程、键鼠注入线程与光标监听线程可通过 `sync_thread_to_input_desktop()`
//! 自动跟随当前活动输入桌面，从而无缝穿透锁屏界面与 UAC 管理员提权弹窗。

use std::ffi::c_void;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop, SetThreadDesktop,
    DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;

/// `DESKTOP_ALL_ACCESS` 常用交互权限位（含读写对象、切换、钩子与窗口访问）
const DESKTOP_INTERACTIVE_ACCESS: u32 = 0x01FF;
/// 最低只读权限兜底（用于非 SYSTEM 进程查询或只读回退）
const DESKTOP_READ_FALLBACK: u32 = 0x0001 | 0x0100; // DESKTOP_READOBJECTS | DESKTOP_SWITCHDESKTOP

#[derive(Debug, Clone)]
pub struct DesktopSyncResult {
    pub name: String,
    /// `true` 表示当前处于非 `Default` 桌面（例如 `Winlogon` 锁屏 / 登录页 / UAC / 屏保）
    pub is_secure: bool,
    /// 本次调用是否执行了线程桌面切换
    pub switched: bool,
    /// 当前调用线程所在桌面是否已与活动输入桌面一致（若 `SetThreadDesktop` 返回 `ERROR_BUSY` 则为 `false`）
    pub thread_matched: bool,
}

fn desktop_name(hdesk: HDESK) -> Option<String> {
    if hdesk.is_invalid() {
        return None;
    }
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            windows::Win32::Foundation::HANDLE(hdesk.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            (buf.len() * std::mem::size_of::<u16>()) as u32,
            Some(&mut needed),
        )
    };
    if ok.is_err() {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// 只读查询当前活动输入桌面名称（不调用 `SetThreadDesktop`，绝不修改调用线程桌面绑定）
pub fn query_input_desktop_name() -> Option<String> {
    unsafe {
        let input_desk = OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(DESKTOP_READ_FALLBACK),
        )
        .ok()?;
        let name = desktop_name(input_desk);
        let _ = CloseDesktop(input_desk);
        name
    }
}

/// 只读查询当前活动输入桌面是否为安全桌面（`Some(true)` = `Winlogon`/锁屏/UAC，`Some(false)` = 普通 `Default` 桌面，`None` = 无权限访问）
pub fn query_input_desktop_state() -> Option<bool> {
    let name = query_input_desktop_name()?;
    Some(!name.is_empty() && !name.eq_ignore_ascii_case("Default"))
}

/// 判断当前活动输入桌面是否明确处于安全桌面（`Winlogon` / 锁屏 / 登录页 / UAC）
pub fn is_input_desktop_secure() -> bool {
    query_input_desktop_state().unwrap_or(false)
}

/// 将当前调用线程切换到当前活动输入桌面（如 `Default`、`Winlogon`）。
///
/// - 若当前线程尚未拥有任何 HWND 窗口且进程具备足够权限（`SYSTEM` 服务助手），
///   当用户按 `Win+L` 锁屏或触发 UAC 时会自动把线程切进 `Winlogon` 安全桌面；
/// - 若 `SetThreadDesktop` 失败（例如线程曾绑定过 D3D/GDI/钩子返回 `ERROR_BUSY`），
///   `thread_matched` 会返回 `false`，调用方可据此重建干净的采集线程彻底脱离旧桌面；
/// - 若当前进程是普通用户态（无权打开 `Winlogon`），静默返回 `None`，绝不阻塞或崩溃。
pub fn sync_thread_to_input_desktop() -> Option<DesktopSyncResult> {
    unsafe {
        let input_desk = OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(DESKTOP_INTERACTIVE_ACCESS),
        )
        .or_else(|_| {
            OpenInputDesktop(
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_ACCESS_FLAGS(DESKTOP_READ_FALLBACK),
            )
        })
        .ok()?;

        let input_name = desktop_name(input_desk).unwrap_or_default();
        let cur_desk = GetThreadDesktop(GetCurrentThreadId()).ok();
        let cur_name = cur_desk.and_then(desktop_name).unwrap_or_default();

        let mut switched = false;
        let thread_matched = if input_name.is_empty() || input_name.eq_ignore_ascii_case(&cur_name)
        {
            true
        } else {
            match SetThreadDesktop(input_desk) {
                Ok(()) => {
                    switched = true;
                    tracing::info!(
                        "已自动切换线程桌面: '{}' -> '{}'",
                        if cur_name.is_empty() { "?" } else { &cur_name },
                        input_name
                    );
                    true
                }
                Err(e) => {
                    tracing::warn!(
                        "SetThreadDesktop('{}' -> '{}') 失败 ({e:?})，线程仍滞留在旧桌面（将触发干净采集线程重建）",
                        if cur_name.is_empty() { "?" } else { &cur_name },
                        input_name
                    );
                    false
                }
            }
        };

        let _ = CloseDesktop(input_desk);
        let is_secure = !input_name.is_empty() && !input_name.eq_ignore_ascii_case("Default");
        Some(DesktopSyncResult {
            name: input_name,
            is_secure,
            switched,
            thread_matched,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_thread_to_input_desktop_is_safe_and_non_panicking() {
        let res = sync_thread_to_input_desktop();
        println!("[Win Desktop Sync Verified] result={res:?}");
    }
}
