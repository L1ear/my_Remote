//! Linux `systemd` (`my-remote.service`) 安装、卸载、查询与热升级管理。

use super::unix_common::{prepare_service_config_as_root, resolve_unix_owner_uid};
use super::WindowsServiceState;
use crate::config::{AppConfig, ServiceLiveStatus};
use crate::engine::is_process_elevated;
use anyhow::{anyhow, ensure, Context, Result};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

const LINUX_UNIT_NAME: &str = "my-remote.service";
const LINUX_UNIT_PATH: &str = "/etc/systemd/system/my-remote.service";

fn write_linux_unit(exe_path: &Path) -> Result<()> {
    let unit = format!(
        "[Unit]\n\
         Description=my_Remote 4:4:4 P2P Remote Desktop Mesh Daemon\n\
         After=network-online.target\n\
         Wants=network-online.target\n\n\
         [Service]\n\
         Type=simple\n\
         ExecStart=\"{exe}\" service-daemon\n\
         Restart=always\n\
         RestartSec=3\n\
         LimitNOFILE=65536\n\n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        exe = exe_path.display()
    );
    std::fs::write(LINUX_UNIT_PATH, unit)
        .with_context(|| format!("写入 systemd 服务配置失败: {LINUX_UNIT_PATH}"))?;
    std::fs::set_permissions(LINUX_UNIT_PATH, std::fs::Permissions::from_mode(0o644))
        .with_context(|| format!("设置 systemd 服务配置权限失败: {LINUX_UNIT_PATH}"))?;
    Ok(())
}

pub fn query_service_state() -> WindowsServiceState {
    let installed = Path::new(LINUX_UNIT_PATH).exists()
        || Path::new("/lib/systemd/system/my-remote.service").exists();
    if !installed {
        return WindowsServiceState::NotInstalled;
    }
    if let Ok(out) = Command::new("systemctl")
        .args(["is-active", LINUX_UNIT_NAME])
        .output()
    {
        let status = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return match status.as_str() {
            "active" => WindowsServiceState::Running,
            "activating" | "reloading" => WindowsServiceState::Starting,
            "deactivating" => WindowsServiceState::Stopping,
            _ => WindowsServiceState::Stopped,
        };
    }
    if ServiceLiveStatus::load_fresh(12).is_some() {
        WindowsServiceState::Running
    } else {
        WindowsServiceState::Stopped
    }
}

fn run_elevated_self_cmd(args: &[String]) -> Result<()> {
    let exe = std::env::current_exe().context("无法获取当前程序路径")?;
    let out = Command::new("pkexec")
        .arg(&exe)
        .args(args)
        .output()
        .map_err(|e| {
            anyhow!(
                "调用 pkexec 提权失败（可改为在终端运行 `sudo {} {}`）: {e}",
                exe.display(),
                args.join(" ")
            )
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("Linux 管理员授权取消或执行失败: {}", stderr.trim());
    }
    Ok(())
}

pub fn install_and_start_service(cfg: &AppConfig) -> Result<()> {
    install_and_start_service_for_owner(cfg, None, None)
}

pub fn install_and_start_service_for_owner(
    cfg: &AppConfig,
    _owner_sid: Option<&str>,
    from_config_path: Option<&Path>,
) -> Result<()> {
    if !is_process_elevated() {
        let cfg_dir = AppConfig::config_path()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(std::env::temp_dir);
        let _ = std::fs::create_dir_all(&cfg_dir);
        let _ = std::fs::set_permissions(&cfg_dir, std::fs::Permissions::from_mode(0o700));
        let tmp_cfg = cfg_dir.join(format!("install_cfg_{}.json", std::process::id()));
        cfg.save_to(&tmp_cfg)?;
        let _ = std::fs::set_permissions(&tmp_cfg, std::fs::Permissions::from_mode(0o600));
        let res = run_elevated_self_cmd(&[
            "install-service".to_string(),
            "--from-config".to_string(),
            tmp_cfg.to_string_lossy().to_string(),
        ]);
        let _ = std::fs::remove_file(&tmp_cfg);
        res?;
        return Ok(());
    }

    let exe = std::env::current_exe().context("无法获取当前程序路径")?;
    let owner_uid = resolve_unix_owner_uid(from_config_path);
    prepare_service_config_as_root(cfg, owner_uid)?;
    write_linux_unit(&exe)?;

    let reload = Command::new("systemctl")
        .args(["daemon-reload"])
        .output()
        .context("调用 systemctl daemon-reload 失败")?;
    ensure!(
        reload.status.success(),
        "systemctl daemon-reload 失败: {}",
        String::from_utf8_lossy(&reload.stderr).trim()
    );
    let en = Command::new("systemctl")
        .args(["enable", "--now", LINUX_UNIT_NAME])
        .output()
        .context("调用 systemctl enable --now 失败")?;
    ensure!(
        en.status.success(),
        "启用并启动 systemd 服务失败: {}",
        String::from_utf8_lossy(&en.stderr).trim()
    );
    let _ = Command::new("systemctl")
        .args(["restart", LINUX_UNIT_NAME])
        .output();

    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if query_service_state().is_active() {
            tracing::info!("Linux systemd 服务已安装并启动 ({})", exe.display());
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    anyhow::bail!(
        "系统守护服务已注册但未在预期时间内启动，请查看日志: {}",
        AppConfig::service_log_path().display()
    )
}

pub fn uninstall_service() -> Result<()> {
    if !is_process_elevated() {
        return run_elevated_self_cmd(&["uninstall-service".to_string()]);
    }

    let _ = Command::new("systemctl")
        .args(["disable", "--now", LINUX_UNIT_NAME])
        .output();
    let _ = std::fs::remove_file(LINUX_UNIT_PATH);
    let _ = Command::new("systemctl").args(["daemon-reload"]).output();
    let _ = std::fs::remove_file(AppConfig::service_status_path());
    let _ = std::fs::remove_file(AppConfig::service_update_ipc_path());
    let _ = std::fs::remove_file(AppConfig::service_config_path());
    tracing::info!("Linux systemd 服务已停止并卸载");
    Ok(())
}

pub fn stop_service_for_update() -> Result<bool> {
    if !query_service_state().is_installed() {
        return Ok(false);
    }
    let _ = Command::new("systemctl")
        .args(["stop", LINUX_UNIT_NAME])
        .output();
    std::thread::sleep(Duration::from_millis(400));
    Ok(true)
}

pub fn start_service_at_exe_and_verify(exe_path: &Path, health_wait: Duration) -> Result<()> {
    write_linux_unit(exe_path)?;
    let _ = Command::new("systemctl").args(["daemon-reload"]).output();
    let st = Command::new("systemctl")
        .args(["start", LINUX_UNIT_NAME])
        .output()
        .context("重启 Linux systemd 服务失败")?;
    ensure!(
        st.status.success(),
        "重启 Linux systemd 服务失败: {}",
        String::from_utf8_lossy(&st.stderr).trim()
    );

    let start_deadline = Instant::now() + Duration::from_secs(10);
    let mut running = false;
    while Instant::now() < start_deadline {
        if query_service_state().is_active() {
            running = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    if running && !health_wait.is_zero() {
        let health_deadline = Instant::now() + health_wait;
        while Instant::now() < health_deadline {
            std::thread::sleep(Duration::from_millis(350));
            if !query_service_state().is_active() {
                running = false;
                break;
            }
        }
    }
    ensure!(running, "新版本系统守护服务启动后未能保持稳定运行");
    Ok(())
}

/// 由 Linux `systemd` root 守护进程通过 `systemd-run` 拉起独立 transient unit 执行 `apply-update`，
/// 拥有独立 cgroup，彻底免疫 `systemctl stop my-remote.service` 误杀更新子进程。
pub(crate) fn spawn_detached_updater(exe_path: &Path, args: &[String]) -> Result<()> {
    let unit = format!("my-remote-updater-{}", std::process::id());
    let out = Command::new("systemd-run")
        .args(["--unit", &unit, "--collect", "--no-block", "--"])
        .arg(exe_path)
        .args(args)
        .output()
        .context("调用 systemd-run 拉起独立免密更新任务失败")?;
    ensure!(
        out.status.success(),
        "systemd-run 启动独立免密更新任务失败: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}
