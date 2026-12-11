//! macOS `LaunchDaemon` (`io.github.l1ear.my-remote.daemon`) 安装、卸载、查询与热升级管理。

use super::unix_common::{
    prepare_service_config_as_root, resolve_unix_owner_uid, run_chown_checked,
};
use super::WindowsServiceState;
use crate::config::{AppConfig, ServiceLiveStatus};
use crate::engine::is_process_elevated;
use anyhow::{ensure, Context, Result};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

const MAC_DAEMON_LABEL: &str = "io.github.l1ear.my-remote.daemon";
const MAC_PLIST_PATH: &str = "/Library/LaunchDaemons/io.github.l1ear.my-remote.daemon.plist";
const MAC_UPDATER_LABEL: &str = "io.github.l1ear.my-remote.updater";
const MAC_UPDATER_PLIST_PATH: &str = "/Library/LaunchDaemons/io.github.l1ear.my-remote.updater.plist";

fn escape_posix_sh(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn escape_applescript_str(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn write_macos_plist(exe_path: &Path) -> Result<()> {
    let log_path = AppConfig::service_log_path();
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>service-daemon</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        label = MAC_DAEMON_LABEL,
        exe = xml_escape(&exe_path.to_string_lossy()),
        log = xml_escape(&log_path.to_string_lossy()),
    );
    std::fs::write(MAC_PLIST_PATH, plist)
        .with_context(|| format!("写入 LaunchDaemon 配置失败: {MAC_PLIST_PATH}"))?;
    run_chown_checked("root:wheel", Path::new(MAC_PLIST_PATH))?;
    std::fs::set_permissions(MAC_PLIST_PATH, std::fs::Permissions::from_mode(0o644))
        .with_context(|| format!("设置 LaunchDaemon 配置权限失败: {MAC_PLIST_PATH}"))?;
    Ok(())
}

fn reload_and_start_macos_daemon(exe_path: &Path) -> Result<()> {
    write_macos_plist(exe_path)?;
    let target = format!("system/{MAC_DAEMON_LABEL}");
    let _ = Command::new("/bin/launchctl")
        .args(["bootout", &target])
        .output();
    let _ = Command::new("/bin/launchctl")
        .args(["enable", &target])
        .output();
    std::thread::sleep(Duration::from_millis(400));
    let boot = Command::new("/bin/launchctl")
        .args(["bootstrap", "system", MAC_PLIST_PATH])
        .output()
        .context("调用 launchctl bootstrap 失败")?;
    if !boot.status.success() {
        std::thread::sleep(Duration::from_millis(400));
        let _ = Command::new("/bin/launchctl")
            .args(["bootstrap", "system", MAC_PLIST_PATH])
            .output();
    }
    let kick = Command::new("/bin/launchctl")
        .args(["kickstart", "-k", &target])
        .output()
        .context("调用 launchctl kickstart 失败")?;
    ensure!(
        kick.status.success(),
        "启动 macOS LaunchDaemon 失败: {}",
        String::from_utf8_lossy(&kick.stderr).trim()
    );
    Ok(())
}

pub fn query_service_state() -> WindowsServiceState {
    if !Path::new(MAC_PLIST_PATH).exists() {
        return WindowsServiceState::NotInstalled;
    }
    if ServiceLiveStatus::load_fresh(12).is_some() {
        return WindowsServiceState::Running;
    }
    let target = format!("system/{MAC_DAEMON_LABEL}");
    if let Ok(out) = Command::new("/bin/launchctl")
        .args(["print", &target])
        .output()
    {
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if stdout.contains("state = running") {
                return WindowsServiceState::Running;
            }
            if stdout.contains("state = spawning") {
                return WindowsServiceState::Starting;
            }
        }
    }
    WindowsServiceState::Stopped
}

fn run_elevated_self_cmd(args: &[String]) -> Result<()> {
    let exe = std::env::current_exe().context("无法获取当前程序路径")?;
    let mut cmd_parts = vec![escape_posix_sh(&exe.to_string_lossy())];
    for a in args {
        cmd_parts.push(escape_posix_sh(a));
    }
    let sh_cmd = cmd_parts.join(" ");
    let script = format!(
        "do shell script \"{}\" with administrator privileges",
        escape_applescript_str(&sh_cmd)
    );
    let out = Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .output()
        .context("调用 macOS 管理员授权失败")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("macOS 管理员授权取消或执行失败: {}", stderr.trim());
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
    reload_and_start_macos_daemon(&exe)?;

    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if query_service_state().is_active() {
            tracing::info!("macOS LaunchDaemon 已安装并启动 ({})", exe.display());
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

    let target = format!("system/{MAC_DAEMON_LABEL}");
    let _ = Command::new("/bin/launchctl")
        .args(["bootout", &target])
        .output();
    let _ = std::fs::remove_file(MAC_PLIST_PATH);
    let _ = std::fs::remove_file(MAC_UPDATER_PLIST_PATH);
    let _ = std::fs::remove_file(AppConfig::service_status_path());
    let _ = std::fs::remove_file(AppConfig::service_update_ipc_path());
    let _ = std::fs::remove_file(AppConfig::service_config_path());
    tracing::info!("macOS LaunchDaemon 已停止并卸载");
    Ok(())
}

pub fn stop_service_for_update() -> Result<bool> {
    if !Path::new(MAC_PLIST_PATH).exists() {
        return Ok(false);
    }
    let target = format!("system/{MAC_DAEMON_LABEL}");
    let _ = Command::new("/bin/launchctl")
        .args(["bootout", &target])
        .output();
    std::thread::sleep(Duration::from_millis(400));
    Ok(true)
}

pub fn start_service_at_exe_and_verify(exe_path: &Path, health_wait: Duration) -> Result<()> {
    reload_and_start_macos_daemon(exe_path)?;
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

/// 由 root `LaunchDaemon` 拉起独立一次性 `io.github.l1ear.my-remote.updater` 任务执行 `apply-update`。
/// 独立 LaunchDaemon job 完全脱离主服务进程组，主服务执行 `bootout` 停止时不会误杀正在替换二进制的更新器。
pub(crate) fn spawn_detached_updater(exe_path: &Path, args: &[String]) -> Result<()> {
    let log_path = AppConfig::service_log_path();
    let mut prog_args_xml = format!(
        "        <string>{}</string>\n",
        xml_escape(&exe_path.to_string_lossy())
    );
    for a in args {
        prog_args_xml.push_str(&format!("        <string>{}</string>\n", xml_escape(a)));
    }
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{prog_args}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <false/>
    <key>LaunchOnlyOnce</key>
    <true/>
    <key>AbandonProcessGroup</key>
    <true/>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        label = MAC_UPDATER_LABEL,
        prog_args = prog_args_xml,
        log = xml_escape(&log_path.to_string_lossy()),
    );

    std::fs::write(MAC_UPDATER_PLIST_PATH, plist)
        .with_context(|| format!("写入一次性更新 LaunchDaemon 配置失败: {MAC_UPDATER_PLIST_PATH}"))?;
    run_chown_checked("root:wheel", Path::new(MAC_UPDATER_PLIST_PATH))?;
    std::fs::set_permissions(
        MAC_UPDATER_PLIST_PATH,
        std::fs::Permissions::from_mode(0o644),
    )
    .with_context(|| format!("设置一次性更新 LaunchDaemon 权限失败: {MAC_UPDATER_PLIST_PATH}"))?;

    let target = format!("system/{MAC_UPDATER_LABEL}");
    let _ = Command::new("/bin/launchctl")
        .args(["bootout", &target])
        .output();
    std::thread::sleep(Duration::from_millis(150));

    let boot = Command::new("/bin/launchctl")
        .args(["bootstrap", "system", MAC_UPDATER_PLIST_PATH])
        .output()
        .context("调用 launchctl bootstrap 启动一次性更新任务失败")?;
    if !boot.status.success() {
        let kick = Command::new("/bin/launchctl")
            .args(["kickstart", "-k", &target])
            .output()
            .context("调用 launchctl kickstart 启动一次性更新任务失败")?;
        ensure!(
            kick.status.success(),
            "启动 macOS 独立更新任务失败: bootstrap={}, kickstart={}",
            String::from_utf8_lossy(&boot.stderr).trim(),
            String::from_utf8_lossy(&kick.stderr).trim()
        );
    }
    Ok(())
}

/// 一次性更新助手退出前清理自己的临时 LaunchDaemon plist 文件。
pub(crate) fn cleanup_updater_plist_on_exit() {
    let _ = std::fs::remove_file(MAC_UPDATER_PLIST_PATH);
}

/// 主守护服务启动时清理超过 60 秒的过期一次性更新 plist（避免影响仍在做 3 秒健康校验的在途更新器）。
pub(crate) fn cleanup_stale_updater_plist() {
    let p = Path::new(MAC_UPDATER_PLIST_PATH);
    let Ok(meta) = std::fs::metadata(p) else {
        return;
    };
    let is_stale = meta
        .modified()
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > Duration::from_secs(60));
    if is_stale {
        let target = format!("system/{MAC_UPDATER_LABEL}");
        let _ = Command::new("/bin/launchctl")
            .args(["bootout", &target])
            .output();
        let _ = std::fs::remove_file(p);
    }
}
