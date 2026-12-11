//! 跨平台系统守护服务子系统：
//! - **Windows (`windows.rs`)**：`LocalSystem` 无人值守系统服务 (`MyRemoteService`) + 交互会话 `SYSTEM` 被控助手；
//! - **macOS (`macos.rs` + `unix_common.rs`)**：root `LaunchDaemon` (`io.github.l1ear.my-remote.daemon`)；
//! - **Linux (`linux.rs` + `unix_common.rs`)**：root `systemd` 服务 (`my-remote.service`)；
//! - **共享监督核心 (`supervisor.rs` + `status_ipc.rs`)**：三端共用同一份 EasyTier 守护循环（异步网络诊断不阻塞心跳）与单一拥有者状态 IPC 写入器。

pub mod status_ipc;
pub mod supervisor;
pub mod update_ipc;

#[cfg(windows)]
mod windows;

#[cfg(unix)]
mod unix_common;

#[cfg(target_os = "macos")]
mod macos;

#[cfg(all(unix, not(target_os = "macos")))]
mod linux;

use std::time::{SystemTime, UNIX_EPOCH};

/// 跨平台系统守护服务运行状态（保留 `WindowsServiceState` 类型名以兼容既有快照与测试）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsServiceState {
    Unsupported,
    NotInstalled,
    Stopped,
    Starting,
    Running,
    #[cfg_attr(not(windows), allow(dead_code))]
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

/// 系统服务本身是否接管被控端桌面捕获（Windows `SYSTEM` 助手接管锁屏/UAC；macOS/Linux 由用户态 GUI 在图形会话中捕获）
pub fn service_manages_desktop_host() -> bool {
    cfg!(windows)
}

/// 当前平台系统守护服务的展示名称
pub fn platform_service_label() -> &'static str {
    #[cfg(windows)]
    {
        "Windows LocalSystem 系统服务"
    }
    #[cfg(target_os = "macos")]
    {
        "macOS LaunchDaemon 系统服务"
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "Linux systemd 系统服务"
    }
}

/// 当前平台系统守护服务运行中徽章文案
pub fn platform_service_short_badge() -> &'static str {
    #[cfg(windows)]
    {
        "已运行 (SYSTEM)"
    }
    #[cfg(target_os = "macos")]
    {
        "已运行 (LaunchDaemon)"
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        "已运行 (systemd)"
    }
}

pub(crate) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(windows)]
pub use windows::{
    install_and_start_service, install_and_start_service_for_owner, query_service_state,
    run_service_daemon, run_service_host_worker, start_service_at_exe_and_verify,
    stop_service_for_update, uninstall_service,
};
#[cfg(windows)]
pub(crate) use windows::spawn_detached_updater;

#[cfg(target_os = "macos")]
pub use macos::{
    install_and_start_service, install_and_start_service_for_owner, query_service_state,
    start_service_at_exe_and_verify, stop_service_for_update, uninstall_service,
};
#[cfg(target_os = "macos")]
pub(crate) use macos::{cleanup_updater_plist_on_exit, spawn_detached_updater};

#[cfg(all(unix, not(target_os = "macos")))]
pub use linux::{
    install_and_start_service, install_and_start_service_for_owner, query_service_state,
    start_service_at_exe_and_verify, stop_service_for_update, uninstall_service,
};
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) use linux::spawn_detached_updater;

#[cfg(unix)]
pub use unix_common::{run_service_daemon, run_service_host_worker};
