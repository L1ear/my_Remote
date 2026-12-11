//! Windows `LocalSystem` 无人值守系统服务 (`MyRemoteService`) 与交互会话 `SYSTEM` 被控助手。
//!
//! Phase 2 核心加固：
//! 1. 对齐三层关闭超时预算：`ManagedWorker::stop_and_close_async` 移入 `spawn_blocking` 等待 4,500ms
//!    （覆盖会话 1,800ms 优雅清理 + 缓冲），彻底消灭 2,000ms 过早 `TerminateProcess` 拦腰截断；
//! 2. SCM 生命周期精准上报：待 Tokio 运行时与初始心跳就绪后再上报 `SERVICE_RUNNING`；
//!    `SERVICE_STOP_PENDING` 期间递增 `dwCheckPoint` 避免 SCM 误判卡死；
//! 3. 所有 `icacls` 权限收紧命令均检查退出码并记录详细告警；
//! 4. `run_service_host_worker` 改用 `WorkerStatusWriter` 彻底消灭 `worker_status.json` RMW 竞态。

use super::status_ipc::{write_service_status, WorkerStatusWriter};
use super::supervisor::MeshSupervisor;
use super::{now_unix_secs, WindowsServiceState};
use crate::config::{derive_mesh_auth_token, local_hostname, AppConfig, ServiceLiveStatus};
use crate::host_session::{physical_pixels, run_host_server, HostAuthPolicy};
use anyhow::{anyhow, Context, Result};
use std::ffi::c_void;
use std::net::SocketAddr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST,
    ERROR_SERVICE_EXISTS, HANDLE, NO_ERROR, WAIT_OBJECT_0,
};
use windows::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, SecurityImpersonation, SetTokenInformation,
    TokenPrimary, TokenSessionId, TokenUIAccess, TokenUser, TOKEN_ALL_ACCESS, TOKEN_QUERY,
    TOKEN_USER,
};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Services::*;
use windows::Win32::System::Threading::{
    CreateEventW, CreateProcessAsUserW, GetCurrentProcess, OpenEventW, OpenProcessToken, SetEvent,
    TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW, EVENT_ALL_ACCESS,
    PROCESS_INFORMATION, STARTUPINFOW,
};

const SERVICE_NAME: &str = "MyRemoteService";
const SERVICE_DISPLAY_NAME: &str = "my_Remote 远程桌面系统服务";
const SERVICE_DESCRIPTION: &str =
    "my_Remote 跨平台 4:4:4 P2P 远程桌面守护服务（LocalSystem 权限，支持 Windows 锁屏解锁、UAC 管理员弹窗控制与开机无人值守直连）";

/// 给予 Session-N 被控助手完成优雅收尾（停止采集 -> 卸载 VDD -> 恢复物理屏 -> 锁屏）的充足等待预算。
const WORKER_GRACEFUL_STOP_TIMEOUT_MS: u32 = 4_500;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn ensure_cwd_is_exe_dir() {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let _ = std::env::set_current_dir(dir);
        }
    }
}

/// 只读查询服务状态（普通非管理员进程也可调用，用于 GUI 实时展示）
pub fn query_service_state() -> WindowsServiceState {
    unsafe {
        let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else {
            return WindowsServiceState::NotInstalled;
        };
        let name_w = to_wide(SERVICE_NAME);
        let svc = match OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_QUERY_STATUS) {
            Ok(h) => h,
            Err(_) => {
                let _ = CloseServiceHandle(scm);
                return WindowsServiceState::NotInstalled;
            }
        };
        let mut status = SERVICE_STATUS::default();
        let state = if QueryServiceStatus(svc, &mut status).is_ok() {
            match status.dwCurrentState {
                SERVICE_RUNNING => WindowsServiceState::Running,
                SERVICE_START_PENDING | SERVICE_CONTINUE_PENDING => WindowsServiceState::Starting,
                SERVICE_STOP_PENDING | SERVICE_PAUSE_PENDING => WindowsServiceState::Stopping,
                _ => WindowsServiceState::Stopped,
            }
        } else {
            WindowsServiceState::Stopped
        };
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        state
    }
}

pub(crate) fn is_valid_windows_sid(s: &str) -> bool {
    let mut parts = s.split('-');
    if parts.next() != Some("S") {
        return false;
    }
    let rest: Vec<&str> = parts.collect();
    rest.len() >= 3
        && rest
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
}

fn current_user_sid_string() -> Option<String> {
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).ok()?;
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed < std::mem::size_of::<TOKEN_USER>() as u32 {
            let _ = CloseHandle(token);
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            needed,
            &mut needed,
        )
        .is_ok();
        let _ = CloseHandle(token);
        if !ok {
            return None;
        }
        let tu = &*(buf.as_ptr().cast::<TOKEN_USER>());
        let sid_ptr = tu.User.Sid.0.cast::<u8>();
        if sid_ptr.is_null() {
            return None;
        }
        let rev = *sid_ptr;
        let sub_count = *sid_ptr.add(1) as usize;
        if sub_count > 15 {
            return None;
        }
        let mut auth = 0u64;
        for i in 0..6 {
            auth = (auth << 8) | u64::from(*sid_ptr.add(2 + i));
        }
        let mut out = format!("S-{rev}-{auth}");
        for i in 0..sub_count {
            let off = 8 + i * 4;
            let sub = u32::from_le_bytes([
                *sid_ptr.add(off),
                *sid_ptr.add(off + 1),
                *sid_ptr.add(off + 2),
                *sid_ptr.add(off + 3),
            ]);
            out.push('-');
            out.push_str(&sub.to_string());
        }
        is_valid_windows_sid(&out).then_some(out)
    }
}

fn run_icacls(args: &[String]) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;
    let out = std::process::Command::new("icacls")
        .creation_flags(CREATE_NO_WINDOW_FLAG)
        .args(args)
        .output()
        .context("调用 icacls 失败")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        anyhow::bail!(
            "icacls 退出码 {:?}: {} {}",
            out.status.code(),
            stderr.trim(),
            stdout.trim()
        );
    }
    Ok(())
}

fn harden_service_data_permissions(owner_sid: Option<&str>) {
    let dir = AppConfig::service_data_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!("创建服务数据目录失败 ({}): {e}", dir.display());
    }
    let dir_s = dir.to_string_lossy().to_string();
    if let Err(e) = run_icacls(&[
        dir_s,
        "/inheritance:r".to_string(),
        "/grant:r".to_string(),
        "*S-1-5-18:(OI)(CI)F".to_string(),
        "/grant:r".to_string(),
        "*S-1-5-32-544:(OI)(CI)F".to_string(),
        "/grant:r".to_string(),
        "*S-1-5-32-545:RX".to_string(),
        "/C".to_string(),
        "/Q".to_string(),
    ]) {
        tracing::warn!("收紧服务数据目录 ACL 失败: {e:#}");
    }

    let cfg_path = AppConfig::service_config_path();
    if cfg_path.exists() {
        let mut args = vec![
            cfg_path.to_string_lossy().to_string(),
            "/inheritance:r".to_string(),
            "/grant:r".to_string(),
            "*S-1-5-18:F".to_string(),
            "/grant:r".to_string(),
            "*S-1-5-32-544:F".to_string(),
        ];
        if let Some(sid) = owner_sid.filter(|s| is_valid_windows_sid(s) && *s != "S-1-5-18") {
            args.push("/grant:r".to_string());
            args.push(format!("*{sid}:M"));
        }
        args.push("/C".to_string());
        args.push("/Q".to_string());
        if let Err(e) = run_icacls(&args) {
            tracing::warn!("收紧服务 config.json ACL 失败: {e:#}");
        }
    }

    for status_path in [
        AppConfig::service_status_path(),
        AppConfig::service_worker_status_path(),
    ] {
        if !status_path.exists() {
            let _ = std::fs::write(&status_path, "{}");
        }
        if let Err(e) = run_icacls(&[
            status_path.to_string_lossy().to_string(),
            "/inheritance:r".to_string(),
            "/grant:r".to_string(),
            "*S-1-5-18:F".to_string(),
            "/grant:r".to_string(),
            "*S-1-5-32-544:F".to_string(),
            "/grant:r".to_string(),
            "*S-1-5-32-545:R".to_string(),
            "/C".to_string(),
            "/Q".to_string(),
        ]) {
            tracing::warn!("收紧状态文件 ACL 失败 ({}): {e:#}", status_path.display());
        }
    }
}

fn run_elevated_win_helper(params: &str) -> Result<()> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
    let exe = std::env::current_exe().context("无法获取当前程序路径")?;
    let verb = to_wide("runas");
    let exe_w: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let params_w = to_wide(params);
    let dir_w: Option<Vec<u16>> = exe
        .parent()
        .map(|p| p.as_os_str().encode_wide().chain(Some(0)).collect());
    let rc = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(exe_w.as_ptr()),
            PCWSTR(params_w.as_ptr()),
            dir_w
                .as_ref()
                .map(|v| PCWSTR(v.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            SW_HIDE,
        )
    };
    anyhow::ensure!(
        (rc.0 as isize) > 32,
        "管理员授权已取消或失败 (code={})",
        rc.0 as isize
    );
    Ok(())
}

pub fn install_and_start_service(cfg: &AppConfig) -> Result<()> {
    install_and_start_service_for_owner(cfg, None, None)
}

pub fn install_and_start_service_for_owner(
    cfg: &AppConfig,
    owner_sid: Option<&str>,
    _from_config_path: Option<&std::path::Path>,
) -> Result<()> {
    if !crate::engine::is_process_elevated() {
        let user_dir = AppConfig::config_path()
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let _ = std::fs::create_dir_all(&user_dir);
        let tmp_cfg = user_dir.join(format!("install_cfg_{}.json", std::process::id()));
        cfg.save_to(&tmp_cfg)?;
        let mut params = format!("install-service --from-config \"{}\"", tmp_cfg.display());
        if let Some(sid) = current_user_sid_string() {
            params.push_str(&format!(" --owner-sid {sid}"));
        }
        run_elevated_win_helper(&params)?;
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut active = false;
        while Instant::now() < deadline {
            if query_service_state().is_active() {
                active = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        let _ = std::fs::remove_file(&tmp_cfg);
        if !active {
            anyhow::bail!(
                "系统服务安装或启动超时，请查看日志: {}",
                AppConfig::service_log_path().display()
            );
        }
        return Ok(());
    }

    let effective_owner_sid = owner_sid
        .map(str::to_string)
        .or_else(current_user_sid_string);
    harden_service_data_permissions(effective_owner_sid.as_deref());
    let svc_cfg_path = AppConfig::service_config_path();
    let existing = AppConfig::load_from(&svc_cfg_path);
    let should_write =
        !svc_cfg_path.exists() || cfg.has_network_credentials() || !existing.has_network_credentials();
    if should_write {
        cfg.save_to(&svc_cfg_path)
            .with_context(|| format!("写入机器级服务配置失败: {}", svc_cfg_path.display()))?;
        harden_service_data_permissions(effective_owner_sid.as_deref());
    }

    let exe = std::env::current_exe().context("无法获取当前程序路径")?;
    let bin_cmd = format!("\"{}\" service-daemon", exe.display());
    let name_w = to_wide(SERVICE_NAME);
    let disp_w = to_wide(SERVICE_DISPLAY_NAME);
    let bin_w = to_wide(&bin_cmd);
    let mut desc_w = to_wide(SERVICE_DESCRIPTION);

    unsafe {
        let scm = OpenSCManagerW(
            PCWSTR::null(),
            PCWSTR::null(),
            SC_MANAGER_CREATE_SERVICE | SC_MANAGER_CONNECT,
        )
        .map_err(|e| {
            anyhow!("打开 Windows 服务管理器失败（请先以管理员身份运行 my_Remote）: {e}")
        })?;

        let svc = match CreateServiceW(
            scm,
            PCWSTR(name_w.as_ptr()),
            PCWSTR(disp_w.as_ptr()),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(bin_w.as_ptr()),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        ) {
            Ok(h) => h,
            Err(e) if GetLastError() == ERROR_SERVICE_EXISTS => {
                let h = OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_ALL_ACCESS)
                    .with_context(|| format!("打开已存在服务失败: {e}"))?;
                let mut st = SERVICE_STATUS::default();
                if QueryServiceStatus(h, &mut st).is_ok() && st.dwCurrentState != SERVICE_STOPPED {
                    let _ = ControlService(h, SERVICE_CONTROL_STOP, &mut st);
                    let stop_deadline = Instant::now() + Duration::from_secs(10);
                    while Instant::now() < stop_deadline {
                        if QueryServiceStatus(h, &mut st).is_ok()
                            && st.dwCurrentState == SERVICE_STOPPED
                        {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
                ChangeServiceConfigW(
                    h,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    PCWSTR(bin_w.as_ptr()),
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR(disp_w.as_ptr()),
                )
                .context("更新已存在系统服务配置失败")?;
                h
            }
            Err(e) => {
                let _ = CloseServiceHandle(scm);
                return Err(anyhow!("创建 Windows 系统服务失败: {e}"));
            }
        };

        let desc = SERVICE_DESCRIPTIONW {
            lpDescription: PWSTR(desc_w.as_mut_ptr()),
        };
        let _ = ChangeServiceConfig2W(
            svc,
            SERVICE_CONFIG_DESCRIPTION,
            Some((&desc as *const SERVICE_DESCRIPTIONW).cast()),
        );

        let mut actions = [
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 3_000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 5_000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 10_000,
            },
        ];
        let fail_cfg = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 60,
            lpRebootMsg: PWSTR::null(),
            lpCommand: PWSTR::null(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        let _ = ChangeServiceConfig2W(
            svc,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            Some((&fail_cfg as *const SERVICE_FAILURE_ACTIONSW).cast()),
        );

        if let Err(e) = StartServiceW(svc, None) {
            if GetLastError() != ERROR_SERVICE_ALREADY_RUNNING {
                let _ = CloseServiceHandle(svc);
                let _ = CloseServiceHandle(scm);
                return Err(anyhow!("启动 Windows 系统服务失败: {e}"));
            }
        }

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut running = false;
        while Instant::now() < deadline {
            let mut st = SERVICE_STATUS::default();
            if QueryServiceStatus(svc, &mut st).is_ok() {
                if st.dwCurrentState == SERVICE_RUNNING {
                    running = true;
                    break;
                }
                if st.dwCurrentState == SERVICE_STOPPED {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }

        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);

        if !running {
            anyhow::bail!(
                "系统服务已注册但未在预期时间内启动，请查看日志: {}",
                AppConfig::service_log_path().display()
            );
        }
        tracing::info!("Windows 系统服务 {} 已安装并启动 ({})", SERVICE_NAME, bin_cmd);
        Ok(())
    }
}

pub fn uninstall_service() -> Result<()> {
    if !crate::engine::is_process_elevated() {
        run_elevated_win_helper("uninstall-service")?;
        let deadline = Instant::now() + Duration::from_secs(12);
        while Instant::now() < deadline {
            if !query_service_state().is_installed() {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        anyhow::bail!("等待 Windows 系统服务卸载超时");
    }
    let name_w = to_wide(SERVICE_NAME);
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT).map_err(|e| {
            anyhow!("打开 Windows 服务管理器失败（请先以管理员身份运行 my_Remote）: {e}")
        })?;

        let svc = match OpenServiceW(scm, PCWSTR(name_w.as_ptr()), SERVICE_ALL_ACCESS) {
            Ok(h) => h,
            Err(_) if GetLastError() == ERROR_SERVICE_DOES_NOT_EXIST => {
                let _ = CloseServiceHandle(scm);
                let _ = std::fs::remove_file(AppConfig::service_status_path());
                let _ = std::fs::remove_file(AppConfig::service_worker_status_path());
                return Ok(());
            }
            Err(e) => {
                let _ = CloseServiceHandle(scm);
                return Err(anyhow!("打开 Windows 系统服务失败: {e}"));
            }
        };

        let mut st = SERVICE_STATUS::default();
        if QueryServiceStatus(svc, &mut st).is_ok() && st.dwCurrentState != SERVICE_STOPPED {
            let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut st);
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if QueryServiceStatus(svc, &mut st).is_ok()
                    && st.dwCurrentState == SERVICE_STOPPED
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        }

        let del_res = DeleteService(svc);
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        del_res.context("删除 Windows 系统服务失败")?;
    }

    let _ = std::fs::remove_file(AppConfig::service_status_path());
    let _ = std::fs::remove_file(AppConfig::service_worker_status_path());
    let _ = std::fs::remove_file(AppConfig::service_update_ipc_path());
    let _ = std::fs::remove_file(AppConfig::service_config_path());
    tracing::info!("Windows 系统服务 {} 已停止并卸载", SERVICE_NAME);
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────
// Session 0 SCM 守护服务主体 (`my-remote-app.exe service-daemon`)
// ────────────────────────────────────────────────────────────────────────

struct ServiceSignals {
    stop_flag: AtomicBool,
    session_changed: AtomicBool,
    status_handle: std::sync::Mutex<isize>,
    checkpoint: AtomicU32,
}

static SERVICE_SIGNALS: OnceLock<ServiceSignals> = OnceLock::new();

fn signals() -> &'static ServiceSignals {
    SERVICE_SIGNALS.get_or_init(|| ServiceSignals {
        stop_flag: AtomicBool::new(false),
        session_changed: AtomicBool::new(false),
        status_handle: std::sync::Mutex::new(0),
        checkpoint: AtomicU32::new(0),
    })
}

fn report_scm_status(state: SERVICE_STATUS_CURRENT_STATE, wait_hint_ms: u32, exit_code: u32) {
    let raw_h = *signals()
        .status_handle
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if raw_h == 0 {
        return;
    }
    let handle = SERVICE_STATUS_HANDLE(raw_h as *mut c_void);
    let controls = if state == SERVICE_RUNNING {
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
    } else {
        0
    };
    let is_pending = state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING;
    let check_point = if is_pending {
        signals().checkpoint.fetch_add(1, Ordering::Relaxed) + 1
    } else {
        signals().checkpoint.store(0, Ordering::Relaxed);
        0
    };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: controls,
        dwWin32ExitCode: exit_code,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: check_point,
        dwWaitHint: wait_hint_ms,
    };
    unsafe {
        let _ = SetServiceStatus(handle, &status);
    }
}

unsafe extern "system" fn service_ctrl_handler(
    dwcontrol: u32,
    _dweventtype: u32,
    _lpeventdata: *mut c_void,
    _lpcontext: *mut c_void,
) -> u32 {
    match dwcontrol {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            signals().stop_flag.store(true, Ordering::SeqCst);
            report_scm_status(SERVICE_STOP_PENDING, 8_000, 0);
            NO_ERROR.0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            signals().session_changed.store(true, Ordering::SeqCst);
            NO_ERROR.0
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        _ => NO_ERROR.0,
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    ensure_cwd_is_exe_dir();
    let name_w = to_wide(SERVICE_NAME);
    let Ok(handle) =
        RegisterServiceCtrlHandlerExW(PCWSTR(name_w.as_ptr()), Some(service_ctrl_handler), None)
    else {
        return;
    };
    *signals()
        .status_handle
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = handle.0 as isize;
    report_scm_status(SERVICE_START_PENDING, 8_000, 0);

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build();
    match rt {
        Ok(rt) => {
            if let Err(e) = rt.block_on(service_supervisor_loop()) {
                tracing::error!("系统服务主循环异常退出: {e:#}");
            }
        }
        Err(e) => {
            tracing::error!("系统服务 Tokio 运行时初始化失败: {e:#}");
        }
    }

    report_scm_status(SERVICE_STOPPED, 0, 0);
}

pub fn run_service_daemon() -> Result<()> {
    ensure_cwd_is_exe_dir();
    let mut name_w = to_wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name_w.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR::null(),
            lpServiceProc: None,
        },
    ];
    unsafe {
        StartServiceCtrlDispatcherW(table.as_ptr())
            .context("StartServiceCtrlDispatcherW 失败（service-daemon 必须由 Windows SCM 启动）")?;
    }
    Ok(())
}

struct ManagedWorker {
    session_id: u32,
    bind_addr: SocketAddr,
    auth_fingerprint: String,
    process_raw: usize,
    stop_event_raw: usize,
}

impl ManagedWorker {
    fn is_alive(&self) -> bool {
        let process = HANDLE(self.process_raw as *mut c_void);
        unsafe { WaitForSingleObject(process, 0) != WAIT_OBJECT_0 }
    }

    /// 异步优雅停止被控助手（在 `spawn_blocking` 中等待最多 4,500ms，不阻塞 Tokio 工作线程）。
    async fn stop_and_close_async(self, report_stop_pending: bool) {
        let proc_raw = self.process_raw;
        let ev_raw = self.stop_event_raw;
        let _ = tokio::task::spawn_blocking(move || unsafe {
            let process = HANDLE(proc_raw as *mut c_void);
            let stop_event = HANDLE(ev_raw as *mut c_void);
            if !stop_event.is_invalid() {
                let _ = SetEvent(stop_event);
            }
            let deadline =
                Instant::now() + Duration::from_millis(u64::from(WORKER_GRACEFUL_STOP_TIMEOUT_MS));
            let mut exited = false;
            while Instant::now() < deadline {
                if WaitForSingleObject(process, 500) == WAIT_OBJECT_0 {
                    exited = true;
                    break;
                }
                if report_stop_pending {
                    report_scm_status(SERVICE_STOP_PENDING, 8_000, 0);
                }
            }
            if !exited {
                tracing::warn!(
                    "被控助手未在 {}ms 内完成优雅退出，执行 TerminateProcess 兜底",
                    WORKER_GRACEFUL_STOP_TIMEOUT_MS
                );
                let _ = TerminateProcess(process, 0);
                let _ = WaitForSingleObject(process, 1_000);
            }
            if !stop_event.is_invalid() {
                let _ = CloseHandle(stop_event);
            }
            if !process.is_invalid() {
                let _ = CloseHandle(process);
            }
        })
        .await;
    }
}

fn spawn_session_worker(
    session_id: u32,
    bind_addr: SocketAddr,
    auth_fingerprint: String,
) -> Result<ManagedWorker> {
    let exe = std::env::current_exe().context("无法获取服务可执行文件路径")?;
    let exe_dir = exe.parent().ok_or_else(|| anyhow!("无效的程序目录"))?;
    let cfg_path = AppConfig::service_config_path();

    let nonce: u64 = rand::random();
    let stop_event_name = format!("Global\\MyRemoteWorkerStop_{session_id}_{nonce:016x}");
    let stop_ev_w = to_wide(&stop_event_name);

    let cmd = format!(
        "\"{}\" service-host-worker --bind {} --config \"{}\" --stop-event \"{}\"",
        exe.display(),
        bind_addr,
        cfg_path.display(),
        stop_event_name
    );
    let mut cmd_w: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
    let mut desktop_w = to_wide("winsta0\\default");
    let dir_w: Vec<u16> = exe_dir.as_os_str().encode_wide().chain(Some(0)).collect();

    unsafe {
        let stop_event_handle = CreateEventW(None, true, false, PCWSTR(stop_ev_w.as_ptr()))
            .context("创建 Worker 优雅停止事件失败")?;

        let mut self_token = HANDLE::default();
        if let Err(e) = OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut self_token) {
            let _ = CloseHandle(stop_event_handle);
            return Err(anyhow!("OpenProcessToken 失败: {e}"));
        }

        let mut dup_token = HANDLE::default();
        let dup_res = DuplicateTokenEx(
            self_token,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut dup_token,
        );
        let _ = CloseHandle(self_token);
        if let Err(e) = dup_res {
            let _ = CloseHandle(stop_event_handle);
            return Err(anyhow!("DuplicateTokenEx 失败: {e}"));
        }

        if let Err(e) = SetTokenInformation(
            dup_token,
            TokenSessionId,
            (&session_id as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        ) {
            let _ = CloseHandle(dup_token);
            let _ = CloseHandle(stop_event_handle);
            return Err(anyhow!(
                "SetTokenInformation(TokenSessionId={session_id}) 失败: {e}"
            ));
        }

        let ui_access_val: u32 = 1;
        let ui_access_ok = match SetTokenInformation(
            dup_token,
            TokenUIAccess,
            (&ui_access_val as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        ) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(
                    "SetTokenInformation(TokenUIAccess=1) 失败，远端 Alt+Tab 切窗可能受 UIPI 限制: {e}"
                );
                false
            }
        };

        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop_w.as_mut_ptr()),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        let create_res = CreateProcessAsUserW(
            Some(dup_token),
            PCWSTR::null(),
            Some(PWSTR(cmd_w.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            PCWSTR(dir_w.as_ptr()),
            &si,
            &mut pi,
        );
        let _ = CloseHandle(dup_token);
        if let Err(e) = create_res {
            let _ = CloseHandle(stop_event_handle);
            return Err(anyhow!(
                "CreateProcessAsUserW (Session {session_id}) 失败: {e}"
            ));
        }
        if !pi.hThread.is_invalid() {
            let _ = CloseHandle(pi.hThread);
        }
        tracing::info!(
            "已在交互控制台 Session {} 拉起 SYSTEM 被控助手 (PID={}, bind={}, ui_access={})",
            session_id,
            pi.dwProcessId,
            bind_addr,
            ui_access_ok
        );
        Ok(ManagedWorker {
            session_id,
            bind_addr,
            auth_fingerprint,
            process_raw: pi.hProcess.0 as usize,
            stop_event_raw: stop_event_handle.0 as usize,
        })
    }
}

fn auth_key(cfg: &AppConfig) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}",
        cfg.network_name.trim(),
        cfg.network_secret.trim(),
        cfg.require_access_password,
        cfg.access_password.trim(),
        cfg.desktop_port,
        cfg.allow_file_transfer
    )
}

async fn service_supervisor_loop() -> Result<()> {
    tracing::info!("my_Remote Session-0 LocalSystem 守护服务已启动");

    let mut mesh_sup = MeshSupervisor::new();
    let mut update_ipc = match super::update_ipc::DaemonUpdateIpcServer::start().await {
        Ok(srv) => Some(srv),
        Err(e) => {
            tracing::warn!("启动 Windows 免密更新 IPC 通道失败（不影响常规服务运行）: {e:#}");
            None
        }
    };
    let mut worker: Option<ManagedWorker> = None;
    let mut worker_error: Option<String> = None;
    let mut last_valid_cfg: Option<AppConfig> = None;
    let mut last_worker_attempt = Instant::now() - Duration::from_secs(10);

    // 写入首拍初始心跳并正式向 SCM 上报 SERVICE_RUNNING
    {
        let init_cfg =
            AppConfig::load_or_keep(&AppConfig::service_config_path(), &mut last_valid_cfg);
        write_service_status(&ServiceLiveStatus {
            updated_unix_secs: now_unix_secs(),
            virtual_ipv4: None,
            nat_type: String::new(),
            my_hostname: local_hostname(),
            lazy_p2p: !init_cfg.always_on_mesh,
            allow_incoming: init_cfg.allow_incoming,
            require_access_password: init_cfg.require_access_password,
            host_addr: None,
            active_console_session: None,
            peers: Vec::new(),
            last_error: None,
        });
    }
    report_scm_status(SERVICE_RUNNING, 0, 0);

    while !signals().stop_flag.load(Ordering::Relaxed) {
        let cfg = AppConfig::load_or_keep(&AppConfig::service_config_path(), &mut last_valid_cfg);

        // 1. 维护内嵌 EasyTier 组网（后台异步测速，不阻塞本循环心跳）
        let mesh_snap = mesh_sup.reconcile(&cfg).await;
        if mesh_snap.mesh_restarted {
            if let Some(w) = worker.take() {
                w.stop_and_close_async(false).await;
            }
        }

        // 2. 监督交互控制台会话内的 SYSTEM 被控助手进程
        let active_sid = unsafe { WTSGetActiveConsoleSessionId() };
        let valid_sid = if active_sid != 0xFFFF_FFFF {
            Some(active_sid)
        } else {
            None
        };
        let _ = signals().session_changed.swap(false, Ordering::Relaxed);

        let want_bind: Option<SocketAddr> = if cfg.allow_incoming && cfg.has_network_credentials() {
            mesh_snap
                .virtual_ipv4
                .as_deref()
                .and_then(|ip| ip.parse().ok())
                .map(|ip| SocketAddr::new(ip, cfg.desktop_port))
        } else {
            None
        };
        let want_auth = auth_key(&cfg);

        if let Some(w) = &worker {
            let dead = !w.is_alive();
            let mismatch = Some(w.session_id) != valid_sid
                || Some(w.bind_addr) != want_bind
                || w.auth_fingerprint != want_auth;
            if dead || mismatch {
                tracing::info!(
                    "重启交互会话被控助手 (dead={}, old_sid={}, new_sid={:?}, bind={:?})",
                    dead,
                    w.session_id,
                    valid_sid,
                    want_bind
                );
                if let Some(old) = worker.take() {
                    old.stop_and_close_async(false).await;
                }
            }
        }

        if worker.is_none() {
            if let (Some(sid), Some(bind)) = (valid_sid, want_bind) {
                if last_worker_attempt.elapsed() >= Duration::from_secs(1) {
                    last_worker_attempt = Instant::now();
                    match spawn_session_worker(sid, bind, want_auth) {
                        Ok(w) => {
                            worker = Some(w);
                            worker_error = None;
                        }
                        Err(e) => {
                            let msg = format!("{e:#}");
                            tracing::warn!("拉起交互会话被控助手失败: {msg}");
                            worker_error = Some(msg);
                        }
                    }
                }
            }
        }

        // 3. 定期原子写入实时状态供普通桌面 GUI 无缝读取
        let combined_err = worker_error.clone().or(mesh_snap.mesh_error);
        write_service_status(&ServiceLiveStatus {
            updated_unix_secs: now_unix_secs(),
            virtual_ipv4: mesh_snap.virtual_ipv4,
            nat_type: mesh_snap.nat_type,
            my_hostname: mesh_snap.my_hostname,
            lazy_p2p: !cfg.always_on_mesh,
            allow_incoming: cfg.allow_incoming,
            require_access_password: cfg.require_access_password,
            host_addr: worker.as_ref().map(|w| w.bind_addr.to_string()),
            active_console_session: valid_sid,
            peers: mesh_snap.peers,
            last_error: combined_err,
        });

        for _ in 0..5 {
            if signals().stop_flag.load(Ordering::Relaxed)
                || signals().session_changed.load(Ordering::Relaxed)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }

    tracing::info!("收到停止指令，正在优雅关闭系统服务与交互助手...");
    report_scm_status(SERVICE_STOP_PENDING, 8_000, 0);
    if let Some(mut ipc) = update_ipc.take() {
        ipc.shutdown();
    }
    if let Some(w) = worker.take() {
        w.stop_and_close_async(true).await;
    }
    report_scm_status(SERVICE_STOP_PENDING, 4_000, 0);
    mesh_sup.shutdown().await;
    let _ = std::fs::remove_file(AppConfig::service_status_path());
    let _ = std::fs::remove_file(AppConfig::service_worker_status_path());
    Ok(())
}

// ────────────────────────────────────────────────────────────────────────
// 交互控制台会话 SYSTEM 助手 (`my-remote-app.exe service-host-worker`)
// ────────────────────────────────────────────────────────────────────────

fn current_process_ui_access() -> Option<bool> {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return None;
        }
        let mut val: u32 = 0;
        let mut ret_len: u32 = 0;
        let ok = GetTokenInformation(
            token,
            TokenUIAccess,
            Some((&mut val as *mut u32).cast()),
            std::mem::size_of::<u32>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok.then_some(val != 0)
    }
}

pub fn run_service_host_worker(
    bind: SocketAddr,
    config_path: PathBuf,
    stop_event: Option<String>,
) -> Result<()> {
    ensure_cwd_is_exe_dir();
    let _ = physical_pixels();
    tracing::info!(
        "SYSTEM 被控助手启动 (pid={}, bind={}, actual_ui_access={:?})",
        std::process::id(),
        bind,
        current_process_ui_access()
    );

    let cfg = AppConfig::load_from(&config_path);
    AppConfig::set_active_host_config_path(config_path.clone());
    anyhow::ensure!(
        cfg.has_network_credentials(),
        "服务配置文件缺少网络名称或密钥: {}",
        config_path.display()
    );

    let network_token = derive_mesh_auth_token(&cfg.network_name, &cfg.network_secret, "");
    let password_token =
        if cfg.require_access_password && !cfg.access_password.trim().is_empty() {
            Some(derive_mesh_auth_token(
                &cfg.network_name,
                &cfg.network_secret,
                &cfg.access_password,
            ))
        } else {
            None
        };
    let policy = HostAuthPolicy::MeshTrusted {
        network_token,
        password_token,
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    if let Some(ev_name) = stop_event {
        let tx_stop = shutdown_tx.clone();
        std::thread::spawn(move || {
            let w = to_wide(&ev_name);
            let h = unsafe { OpenEventW(EVENT_ALL_ACCESS, false, PCWSTR(w.as_ptr())).ok() };
            if let Some(h) = h {
                unsafe {
                    let _ = WaitForSingleObject(h, u32::MAX);
                    let _ = CloseHandle(h);
                }
                let _ = tx_stop.send(true);
            }
        });
    }

    let status_writer = Arc::new(WorkerStatusWriter::new_default(bind.to_string()));
    let writer_for_event = status_writer.clone();
    let on_event: Arc<dyn Fn(crate::host_session::HostStatusEvent) + Send + Sync> =
        Arc::new(move |ev| {
            writer_for_event.apply_host_event(ev);
        });

    rt.block_on(async move {
        let writer_for_hb = status_writer.clone();
        let mut hb_rx = shutdown_rx.clone();
        let hb_task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(3));
            loop {
                tokio::select! {
                    _ = hb_rx.changed() => break,
                    _ = tick.tick() => {
                        writer_for_hb.heartbeat();
                    }
                }
            }
        });

        let res = run_host_server(bind, policy, shutdown_rx, Some(on_event)).await;
        let _ = shutdown_tx.send(true);
        hb_task.abort();
        if let Err(e) = &res {
            status_writer.record_error(format!("{e:#}"));
        }
        res
    })
}

pub fn stop_service_for_update() -> Result<bool> {
    let name_w = to_wide(SERVICE_NAME);
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
            .map_err(|e| anyhow!("打开 Windows 服务管理器失败: {e}"))?;
        let svc = match OpenServiceW(
            scm,
            PCWSTR(name_w.as_ptr()),
            SERVICE_STOP | SERVICE_QUERY_STATUS,
        ) {
            Ok(h) => h,
            Err(_) if GetLastError() == ERROR_SERVICE_DOES_NOT_EXIST => {
                let _ = CloseServiceHandle(scm);
                return Ok(false);
            }
            Err(e) => {
                let _ = CloseServiceHandle(scm);
                return Err(anyhow!("打开 Windows 系统服务失败: {e}"));
            }
        };

        let mut st = SERVICE_STATUS::default();
        let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut st);
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if QueryServiceStatus(svc, &mut st).is_ok() && st.dwCurrentState == SERVICE_STOPPED {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let stopped = st.dwCurrentState == SERVICE_STOPPED;
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        if !stopped {
            anyhow::bail!("等待 MyRemoteService 停止超时");
        }
        Ok(true)
    }
}

pub fn start_service_at_exe_and_verify(
    exe_path: &std::path::Path,
    health_wait: Duration,
) -> Result<()> {
    let name_w = to_wide(SERVICE_NAME);
    let disp_w = to_wide(SERVICE_DISPLAY_NAME);
    let bin_cmd = format!("\"{}\" service-daemon", exe_path.display());
    let bin_w = to_wide(&bin_cmd);

    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
            .map_err(|e| anyhow!("打开 Windows 服务管理器失败: {e}"))?;
        let svc = OpenServiceW(
            scm,
            PCWSTR(name_w.as_ptr()),
            SERVICE_CHANGE_CONFIG | SERVICE_START | SERVICE_QUERY_STATUS,
        )
        .map_err(|e| {
            let _ = CloseServiceHandle(scm);
            anyhow!("打开 MyRemoteService 失败: {e}")
        })?;

        ChangeServiceConfigW(
            svc,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(bin_w.as_ptr()),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR(disp_w.as_ptr()),
        )
        .context("更新系统服务可执行文件路径失败")?;

        if let Err(e) = StartServiceW(svc, None) {
            if GetLastError() != ERROR_SERVICE_ALREADY_RUNNING {
                let _ = CloseServiceHandle(svc);
                let _ = CloseServiceHandle(scm);
                return Err(anyhow!("启动更新后的 MyRemoteService 失败: {e}"));
            }
        }

        let start_deadline = Instant::now() + Duration::from_secs(10);
        let mut running = false;
        while Instant::now() < start_deadline {
            let mut st = SERVICE_STATUS::default();
            if QueryServiceStatus(svc, &mut st).is_ok() {
                if st.dwCurrentState == SERVICE_RUNNING {
                    running = true;
                    break;
                }
                if st.dwCurrentState == SERVICE_STOPPED {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }

        if running && !health_wait.is_zero() {
            let health_deadline = Instant::now() + health_wait;
            while Instant::now() < health_deadline {
                std::thread::sleep(Duration::from_millis(350));
                let mut st = SERVICE_STATUS::default();
                if QueryServiceStatus(svc, &mut st).is_ok()
                    && st.dwCurrentState != SERVICE_RUNNING
                {
                    running = false;
                    break;
                }
            }
        }

        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);

        if !running {
            anyhow::bail!("新版本 MyRemoteService 启动后未能保持稳定运行");
        }
        Ok(())
    }
}

/// 由 Windows LocalSystem 守护服务拉起脱离当前进程组与控制台的独立 `apply-update` 进程，
/// 确保 `stop_service_for_update()` 优雅停止主服务时，更新助手持续存活完成替换与重启。
pub(crate) fn spawn_detached_updater(exe_path: &std::path::Path, args: &[String]) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;

    let mut cmd = std::process::Command::new(exe_path);
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW_FLAG)
        .args(args);
    if let Some(parent) = exe_path.parent() {
        cmd.current_dir(parent);
    }
    cmd.spawn()
        .context("由 Windows 系统服务拉起独立免密更新进程失败")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_service_state_query_succeeds() {
        let state = query_service_state();
        println!("[Win SCM Query Verified] MyRemoteService state = {:?}", state);
        assert_ne!(state, WindowsServiceState::Unsupported);
    }

    #[test]
    fn current_user_sid_formats_and_validates_strictly() {
        let sid = current_user_sid_string().expect("current process should have a user SID");
        assert!(is_valid_windows_sid(&sid), "unexpected SID format: {sid}");
        assert!(!is_valid_windows_sid("S-1-5-21;whoami"));
        assert!(!is_valid_windows_sid("BUILTIN\\Users"));
        assert!(!is_valid_windows_sid(""));
    }
}
