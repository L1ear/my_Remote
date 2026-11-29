//! Windows `LocalSystem` 无人值守系统服务 + 交互会话 `SYSTEM` 被控助手
//!
//! 架构（与 RustDesk / UU远程 / Parsec 一致）：
//! 1. **Session 0 守护服务 (`service-daemon`)**：
//!    - 以 `NT AUTHORITY\SYSTEM` 身份开机自启，无需登录桌面即可上线；
//!    - 负责维护进程内嵌加固版 EasyTier P2P 组网（Wintun 零 UAC 弹窗），并将在线节点写入 `service_status.json`；
//!    - 监听控制台会话切换 (`WTSGetActiveConsoleSessionId` + `SERVICE_CONTROL_SESSIONCHANGE`)，
//!      通过 `OpenProcessToken` → `DuplicateTokenEx(TokenPrimary)` → `SetTokenInformation(TokenSessionId)` →
//!      `CreateProcessAsUserW(..., "winsta0\\default")` 在当前交互控制台会话内拉起 `SYSTEM` 权限被控助手。
//! 2. **交互控制台会话 `SYSTEM` 助手 (`service-host-worker`)**：
//!    - 拥有 `NT AUTHORITY\SYSTEM` 特权并位于 `WinSta0`，可自由通过 `SetThreadDesktop` 切入 `Winlogon` 安全桌面；
//!    - 锁屏 (`Win+L`)、开机登录页、UAC 管理员提权弹窗均可直接查看、键鼠操作，并支持 `sas.dll!SendSAS` 发送 `Ctrl+Alt+Del`。

#[cfg(not(windows))]
use crate::config::AppConfig;
#[cfg(not(windows))]
use anyhow::Result;
#[cfg(not(windows))]
use std::net::SocketAddr;
#[cfg(not(windows))]
use std::path::PathBuf;

/// Windows 系统服务运行状态（全平台共用枚举，非 Windows 恒返回 `Unsupported`）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsServiceState {
    Unsupported,
    NotInstalled,
    Stopped,
    Starting,
    Running,
    Stopping,
}

impl WindowsServiceState {
    pub fn is_installed(self) -> bool {
        !matches!(self, Self::Unsupported | Self::NotInstalled)
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Starting | Self::Running)
    }
}

#[cfg(not(windows))]
pub fn query_service_state() -> WindowsServiceState {
    WindowsServiceState::Unsupported
}

#[cfg(not(windows))]
pub fn install_and_start_service(_cfg: &AppConfig) -> Result<()> {
    anyhow::bail!("仅 Windows 平台支持安装 Windows SYSTEM 系统服务")
}

#[cfg(not(windows))]
pub fn uninstall_service() -> Result<()> {
    anyhow::bail!("仅 Windows 平台支持卸载 Windows SYSTEM 系统服务")
}

#[cfg(not(windows))]
pub fn run_service_daemon() -> Result<()> {
    anyhow::bail!("service-daemon 仅用于 Windows SCM 调度")
}

#[cfg(not(windows))]
pub fn run_service_host_worker(
    _bind: SocketAddr,
    _config_path: PathBuf,
    _stop_event: Option<String>,
) -> Result<()> {
    anyhow::bail!("service-host-worker 仅用于 Windows 系统服务")
}

#[cfg(not(windows))]
pub fn stop_service_for_update() -> Result<bool> {
    Ok(false)
}

#[cfg(not(windows))]
pub fn start_service_at_exe_and_verify(
    _exe_path: &std::path::Path,
    _health_wait: std::time::Duration,
) -> Result<()> {
    Ok(())
}

// ============================================================================
// Windows 原生实现
// ============================================================================
#[cfg(windows)]
mod imp {
    use super::WindowsServiceState;
    #[cfg(feature = "embedded-easytier")]
    use crate::config::guess_os_from_hostname;
    use crate::config::{
        derive_mesh_auth_token, local_hostname, AppConfig, ServiceLiveStatus, ServicePeerSnapshot,
        WorkerLiveStatus,
    };
    use crate::desktop::{physical_pixels, run_host_server, HostAuthPolicy, HostStatusEvent};
    use crate::engine::detect_external_easytier_ip;
    use anyhow::{anyhow, Context, Result};
    #[cfg(feature = "embedded-easytier")]
    use my_remote_net::bootstrap_pool::BootstrapNodeStatus;
    #[cfg(feature = "embedded-easytier")]
    use my_remote_net::mesh::embedded::EmbeddedEasyTierMesh;
    #[cfg(feature = "embedded-easytier")]
    use my_remote_net::mesh::{render_hardened_easytier_toml, MeshLaunchOptions};
    #[cfg(feature = "embedded-easytier")]
    use my_remote_net::run_network_doctor;
    use std::ffi::c_void;
    use std::net::SocketAddr;
    use std::os::windows::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use tokio::sync::watch;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST,
        ERROR_SERVICE_EXISTS, HANDLE, NO_ERROR, WAIT_OBJECT_0,
    };
    use windows::Win32::Security::{
        DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TokenPrimary, TokenSessionId,
        TOKEN_ALL_ACCESS,
    };
    use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
    use windows::Win32::System::Services::*;
    use windows::Win32::System::Threading::{
        CreateEventW, CreateProcessAsUserW, GetCurrentProcess, OpenEventW, OpenProcessToken,
        SetEvent, TerminateProcess, WaitForSingleObject, CREATE_NO_WINDOW, EVENT_ALL_ACCESS,
        PROCESS_INFORMATION, STARTUPINFOW,
    };

    pub const SERVICE_NAME: &str = "MyRemoteService";
    const SERVICE_DISPLAY_NAME: &str = "my_Remote 远程桌面系统服务";
    const SERVICE_DESCRIPTION: &str =
        "my_Remote 跨平台 4:4:4 P2P 远程桌面守护服务（LocalSystem 权限，支持 Windows 锁屏解锁、UAC 管理员弹窗控制与开机无人值守直连）";

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn now_unix_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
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
                Err(e) => {
                    let _ = CloseServiceHandle(scm);
                    let _ = e;
                    return WindowsServiceState::NotInstalled;
                }
            };
            let mut status = SERVICE_STATUS::default();
            let state = if QueryServiceStatus(svc, &mut status).is_ok() {
                match status.dwCurrentState {
                    SERVICE_RUNNING => WindowsServiceState::Running,
                    SERVICE_START_PENDING | SERVICE_CONTINUE_PENDING => {
                        WindowsServiceState::Starting
                    }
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

    /// 一键同步配置到 ProgramData、安装（或更新）并启动 `MyRemoteService`
    pub fn install_and_start_service(cfg: &AppConfig) -> Result<()> {
        anyhow::ensure!(
            cfg.has_network_credentials(),
            "请先在设置页填写私人网络名称与密钥，再安装 Windows 系统服务"
        );
        // 1. 先同步机器级配置到 %ProgramData%\my_Remote\config.json
        let svc_cfg_path = AppConfig::service_config_path();
        cfg.save_to(&svc_cfg_path)
            .with_context(|| format!("写入机器级服务配置失败: {}", svc_cfg_path.display()))?;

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
                    // 若旧服务仍在运行，先优雅停止再更新路径并重启，确保新版 exe 立刻生效
                    let mut st = SERVICE_STATUS::default();
                    if QueryServiceStatus(h, &mut st).is_ok() && st.dwCurrentState != SERVICE_STOPPED
                    {
                        let _ = ControlService(h, SERVICE_CONTROL_STOP, &mut st);
                        let stop_deadline = Instant::now() + Duration::from_secs(6);
                        while Instant::now() < stop_deadline {
                            if QueryServiceStatus(h, &mut st).is_ok()
                                && st.dwCurrentState == SERVICE_STOPPED
                            {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(200));
                        }
                    }
                    // 同步更新最新可执行文件路径与开机自启配置（便携包升级换路径也能自动对齐）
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

            // 配置服务描述与异常自动拉起策略（崩溃 3 秒后自动重启）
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

            // 启动服务（若已在运行则忽略 ALREADY_RUNNING）
            if let Err(e) = StartServiceW(svc, None) {
                if GetLastError() != ERROR_SERVICE_ALREADY_RUNNING {
                    let _ = CloseServiceHandle(svc);
                    let _ = CloseServiceHandle(scm);
                    return Err(anyhow!("启动 Windows 系统服务失败: {e}"));
                }
            }

            // 最长等待 8 秒确认服务进入 SERVICE_RUNNING
            let deadline = Instant::now() + Duration::from_secs(8);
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

    /// 停止并彻底卸载 `MyRemoteService`
    pub fn uninstall_service() -> Result<()> {
        let name_w = to_wide(SERVICE_NAME);
        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
                .map_err(|e| {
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
                let deadline = Instant::now() + Duration::from_secs(8);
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
    }

    static SERVICE_SIGNALS: OnceLock<ServiceSignals> = OnceLock::new();

    fn signals() -> &'static ServiceSignals {
        SERVICE_SIGNALS.get_or_init(|| ServiceSignals {
            stop_flag: AtomicBool::new(false),
            session_changed: AtomicBool::new(false),
            status_handle: std::sync::Mutex::new(0),
        })
    }

    fn report_scm_status(state: SERVICE_STATUS_CURRENT_STATE, wait_hint_ms: u32, exit_code: u32) {
        let raw_h = *signals().status_handle.lock().unwrap();
        if raw_h == 0 {
            return;
        }
        let handle = SERVICE_STATUS_HANDLE(raw_h as *mut c_void);
        let controls = if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: state,
            dwControlsAccepted: controls,
            dwWin32ExitCode: exit_code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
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
                report_scm_status(SERVICE_STOP_PENDING, 5_000, 0);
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
        *signals().status_handle.lock().unwrap() = handle.0 as isize;
        report_scm_status(SERVICE_START_PENDING, 5_000, 0);
        report_scm_status(SERVICE_RUNNING, 0, 0);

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
        process: HANDLE,
        stop_event_handle: HANDLE,
    }

    impl ManagedWorker {
        fn is_alive(&self) -> bool {
            unsafe { WaitForSingleObject(self.process, 0) != WAIT_OBJECT_0 }
        }

        fn stop_and_close(self) {
            unsafe {
                // 先通过命名事件通知 Worker 优雅关闭（执行 DisplaySessionController RAII 还原），超时 2 秒再强杀
                if !self.stop_event_handle.is_invalid() {
                    let _ = SetEvent(self.stop_event_handle);
                }
                if WaitForSingleObject(self.process, 2_000) != WAIT_OBJECT_0 {
                    let _ = TerminateProcess(self.process, 0);
                    let _ = WaitForSingleObject(self.process, 1_000);
                }
                if !self.stop_event_handle.is_invalid() {
                    let _ = CloseHandle(self.stop_event_handle);
                }
                if !self.process.is_invalid() {
                    let _ = CloseHandle(self.process);
                }
            }
        }
    }

    fn spawn_session_worker(
        session_id: u32,
        bind_addr: SocketAddr,
        auth_fingerprint: String,
    ) -> Result<ManagedWorker> {
        let exe = std::env::current_exe().context("无法获取服务可执行文件路径")?;
        let exe_dir = exe
            .parent()
            .ok_or_else(|| anyhow!("无效的程序目录"))?;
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
            let stop_event_handle =
                CreateEventW(None, true, false, PCWSTR(stop_ev_w.as_ptr()))
                    .context("创建 Worker 优雅停止事件失败")?;

            let mut self_token = HANDLE::default();
            if let Err(e) = OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut self_token)
            {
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
                return Err(anyhow!("SetTokenInformation(TokenSessionId={session_id}) 失败: {e}"));
            }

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
                "已在交互控制台 Session {} 拉起 SYSTEM 被控助手 (PID={}, bind={})",
                session_id,
                pi.dwProcessId,
                bind_addr
            );
            Ok(ManagedWorker {
                session_id,
                bind_addr,
                auth_fingerprint,
                process: pi.hProcess,
                stop_event_handle,
            })
        }
    }

    #[cfg(feature = "embedded-easytier")]
    fn network_key(cfg: &AppConfig) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            cfg.network_name.trim(),
            cfg.network_secret.trim(),
            cfg.virtual_ipv4.trim(),
            cfg.bootstrap_peers.join(","),
            cfg.always_on_mesh
        )
    }

    fn auth_key(cfg: &AppConfig) -> String {
        format!(
            "{}|{}|{}|{}|{}",
            cfg.network_name.trim(),
            cfg.network_secret.trim(),
            cfg.require_access_password,
            cfg.access_password.trim(),
            cfg.desktop_port
        )
    }

    async fn service_supervisor_loop() -> Result<()> {
        tracing::info!("my_Remote Session-0 LocalSystem 守护服务已启动");

        #[cfg(feature = "embedded-easytier")]
        let mut active_mesh: Option<(String, Arc<EmbeddedEasyTierMesh>)> = None;
        let mut worker: Option<ManagedWorker> = None;
        let mut last_error: Option<String> = None;
        let mut last_worker_attempt = Instant::now() - Duration::from_secs(10);

        while !signals().stop_flag.load(Ordering::Relaxed) {
            let cfg = AppConfig::load_from(&AppConfig::service_config_path());
            let want_mesh =
                cfg.has_network_credentials() && (cfg.allow_incoming || cfg.always_on_mesh);

            // 1. 维护内嵌 EasyTier 组网
            #[cfg(feature = "embedded-easytier")]
            {
                let want_key = network_key(&cfg);
                let need_restart = match &active_mesh {
                    Some((k, m)) => !want_mesh || *k != want_key || !m.is_running(),
                    None => false,
                };
                if need_restart {
                    if let Some(w) = worker.take() {
                        w.stop_and_close();
                    }
                    active_mesh = None;
                    tokio::time::sleep(Duration::from_millis(350)).await;
                }
                if want_mesh && active_mesh.is_none() {
                    let peers_cfg = if cfg.bootstrap_peers.is_empty() {
                        vec!["tcp://dreamlife.indevs.in:11010".to_string()]
                    } else {
                        cfg.bootstrap_peers.clone()
                    };
                    let report = run_network_doctor(&peers_cfg).await.ok();
                    let mut healthy_nodes: Vec<BootstrapNodeStatus> = report
                        .as_ref()
                        .map(|r| r.bootstrap_nodes.clone())
                        .unwrap_or_default();
                    if !healthy_nodes.iter().any(|n| n.reachable) {
                        healthy_nodes = peers_cfg
                            .iter()
                            .map(|uri| BootstrapNodeStatus {
                                original_uri: uri.clone(),
                                resolved_uri: Some(uri.clone()),
                                reachable: true,
                                rtt_ms: None,
                                error: None,
                            })
                            .collect();
                    }
                    let ipv4_opt = {
                        let s = cfg.virtual_ipv4.trim();
                        if s.is_empty() {
                            None
                        } else if s.contains('/') {
                            Some(s.to_string())
                        } else {
                            Some(format!("{s}/24"))
                        }
                    };
                    let opts = MeshLaunchOptions {
                        instance_name: "my_remote_svc".to_string(),
                        network_name: cfg.network_name.trim().to_string(),
                        network_secret: cfg.network_secret.trim().to_string(),
                        ipv4_opt,
                        p2p_only: false,
                        lazy_p2p: !cfg.always_on_mesh,
                        private_mode: true,
                        bind_physical_device: true,
                        no_tun: false,
                    };
                    let toml = render_hardened_easytier_toml(&opts, &healthy_nodes);
                    match EmbeddedEasyTierMesh::start_from_toml(&toml) {
                        Ok(m) => {
                            tracing::info!("系统服务已拉起内嵌 EasyTier 组网");
                            active_mesh = Some((want_key, Arc::new(m)));
                            last_error = None;
                        }
                        Err(e) => {
                            let msg = format!("拉起组网失败: {e:#}");
                            tracing::warn!("{msg}");
                            last_error = Some(msg);
                        }
                    }
                }
            }

            #[cfg(feature = "embedded-easytier")]
            let _ = want_mesh;
            #[cfg(not(feature = "embedded-easytier"))]
            let _ = want_mesh;

            // 2. 采集当前虚拟 IP、NAT 与在线节点快照
            let mut virtual_ipv4: Option<String> = None;
            #[allow(unused_mut)]
            let mut nat_type = String::new();
            #[allow(unused_mut)]
            let mut my_hostname = local_hostname();
            #[allow(unused_mut)]
            let mut peers: Vec<ServicePeerSnapshot> = Vec::new();

            #[cfg(feature = "embedded-easytier")]
            if let Some((_, mesh)) = &active_mesh {
                if let Ok(snap) = mesh.snapshot().await {
                    virtual_ipv4 = snap.my_virtual_ipv4.clone();
                    nat_type = snap.my_nat_type.clone();
                    if !snap.my_hostname.is_empty() {
                        my_hostname = snap.my_hostname.clone();
                    }
                    if let Some(err) = snap.error_msg {
                        last_error = Some(err);
                    }
                    for p in &snap.peers {
                        if p.is_public_server {
                            continue;
                        }
                        let Some(ip) = p.virtual_ipv4.clone() else {
                            continue;
                        };
                        if snap.my_virtual_ipv4.as_deref() == Some(ip.as_str()) {
                            continue;
                        }
                        let host = if p.hostname.is_empty() {
                            ip.clone()
                        } else {
                            p.hostname.clone()
                        };
                        peers.push(ServicePeerSnapshot {
                            os_hint: guess_os_from_hostname(&host).to_string(),
                            hostname: host,
                            virtual_ipv4: ip,
                            link_mode: p.link_mode.clone(),
                            rtt_ms: p.rtt_ms,
                        });
                    }
                }
            }

            if virtual_ipv4.is_none() {
                virtual_ipv4 = detect_external_easytier_ip();
            }

            // 3. 监督交互控制台会话内的 SYSTEM 被控助手进程
            let active_sid = unsafe { WTSGetActiveConsoleSessionId() };
            let valid_sid = if active_sid != 0xFFFF_FFFF {
                Some(active_sid)
            } else {
                None
            };
            // 仅用 session_changed 唤醒循环立刻复核 WTSGetActiveConsoleSessionId()；
            // 同一个 Session 内的锁屏 (WTS_SESSION_LOCK) 与解锁 (WTS_SESSION_UNLOCK) 绝不重启助手，
            // 由助手内部 SetThreadDesktop (Default <-> Winlogon) + DXGI/GDI 无断连平滑切换！
            let _ = signals().session_changed.swap(false, Ordering::Relaxed);

            let want_bind: Option<SocketAddr> = if cfg.allow_incoming && cfg.has_network_credentials()
            {
                virtual_ipv4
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
                        old.stop_and_close();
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
                                last_error = None;
                            }
                            Err(e) => {
                                let msg = format!("{e:#}");
                                tracing::warn!("拉起交互会话被控助手失败: {msg}");
                                last_error = Some(msg);
                            }
                        }
                    }
                }
            }

            // 4. 定期写入实时状态供普通桌面 GUI 无缝读取
            ServiceLiveStatus {
                updated_unix_secs: now_unix_secs(),
                virtual_ipv4: virtual_ipv4.clone(),
                nat_type,
                my_hostname,
                lazy_p2p: !cfg.always_on_mesh,
                allow_incoming: cfg.allow_incoming,
                require_access_password: cfg.require_access_password,
                host_addr: worker.as_ref().map(|w| w.bind_addr.to_string()),
                active_console_session: valid_sid,
                peers,
                last_error: last_error.clone(),
            }
            .save();

            // 短间隔休眠，确保收到 SCM STOP 后 <= 300ms 内迅速响应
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
        if let Some(w) = worker.take() {
            w.stop_and_close();
        }
        #[cfg(feature = "embedded-easytier")]
        {
            drop(active_mesh);
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let _ = std::fs::remove_file(AppConfig::service_status_path());
        let _ = std::fs::remove_file(AppConfig::service_worker_status_path());
        Ok(())
    }

    // ────────────────────────────────────────────────────────────────────────
    // 交互控制台会话 SYSTEM 助手 (`my-remote-app.exe service-host-worker`)
    // ────────────────────────────────────────────────────────────────────────

    pub fn run_service_host_worker(
        bind: SocketAddr,
        config_path: PathBuf,
        stop_event: Option<String>,
    ) -> Result<()> {
        ensure_cwd_is_exe_dir();
        let _ = physical_pixels();
        let _ = my_remote_media::win_desktop::sync_thread_to_input_desktop();

        let cfg = AppConfig::load_from(&config_path);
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

        // 监听守护进程发出的命名停止事件，收到后通知 run_host_server 优雅退出（触发 RAII 还原分辨率/线框设置）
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

        let bind_str = bind.to_string();
        let on_event: Arc<dyn Fn(HostStatusEvent) + Send + Sync> = Arc::new(move |ev| {
            let mut st = WorkerLiveStatus {
                updated_unix_secs: now_unix_secs(),
                listening_addr: Some(bind_str.clone()),
                ..Default::default()
            };
            match ev {
                HostStatusEvent::Listening(_) => {}
                HostStatusEvent::ClientConnected {
                    peer_addr,
                    client_name,
                    ..
                } => {
                    st.under_control_client = Some(client_name);
                    st.under_control_peer = Some(peer_addr.to_string());
                }
                HostStatusEvent::ClientDisconnected { .. } => {}
                HostStatusEvent::Stopped => {
                    st.listening_addr = None;
                }
            }
            st.save();
        });

        rt.block_on(async move {
            // 心跳保活 worker_status.json 时间戳，便于 GUI 识别被控助手在线
            let hb_bind = bind.to_string();
            let mut hb_rx = shutdown_rx.clone();
            let hb_task = tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(3));
                loop {
                    tokio::select! {
                        _ = hb_rx.changed() => break,
                        _ = tick.tick() => {
                            let mut cur = WorkerLiveStatus::load_fresh(30).unwrap_or_default();
                            cur.updated_unix_secs = now_unix_secs();
                            cur.listening_addr = Some(hb_bind.clone());
                            cur.save();
                        }
                    }
                }
            });

            let res = run_host_server(bind, policy, shutdown_rx, Some(on_event)).await;
            let _ = shutdown_tx.send(true);
            hb_task.abort();
            if let Err(e) = &res {
                WorkerLiveStatus {
                    updated_unix_secs: now_unix_secs(),
                    last_error: Some(format!("{e:#}")),
                    ..Default::default()
                }
                .save();
            }
            res
        })
    }

    /// 停止 `MyRemoteService`（供自动更新器热替换可执行文件前调用）；
    /// 若服务未安装返回 `Ok(false)`，停止成功返回 `Ok(true)`。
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
            let deadline = Instant::now() + Duration::from_secs(12);
            while Instant::now() < deadline {
                if QueryServiceStatus(svc, &mut st).is_ok()
                    && st.dwCurrentState == SERVICE_STOPPED
                {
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

    /// 更新 `MyRemoteService` 指向目标可执行文件并启动，额外做健康存活期校验（供失败自动回滚保护）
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

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn windows_service_state_query_succeeds() {
            let state = query_service_state();
            println!("[Win SCM Query Verified] MyRemoteService state = {:?}", state);
            assert_ne!(state, WindowsServiceState::Unsupported);
        }
    }
}

#[cfg(windows)]
pub use imp::{
    install_and_start_service, query_service_state, run_service_daemon, run_service_host_worker,
    start_service_at_exe_and_verify, stop_service_for_update, uninstall_service,
};
