//! Unix（macOS LaunchDaemon / Linux systemd）共享的 root 守护主循环与配置权限收紧工具。

use super::now_unix_secs;
use super::status_ipc::write_service_status;
use super::supervisor::MeshSupervisor;
use crate::config::{local_hostname, AppConfig, ServiceLiveStatus};
use crate::engine::is_process_elevated;
use anyhow::{ensure, Context, Result};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub(super) fn resolve_unix_owner_uid(from_config_path: Option<&Path>) -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    if let Some(p) = from_config_path {
        if let Ok(meta) = std::fs::metadata(p) {
            let uid = meta.uid();
            if uid != 0 {
                return Some(uid);
            }
        }
    }
    for key in ["PKEXEC_UID", "SUDO_UID"] {
        if let Ok(val) = std::env::var(key) {
            if let Ok(uid) = val.trim().parse::<u32>() {
                if uid != 0 {
                    return Some(uid);
                }
            }
        }
    }
    None
}

pub(super) fn run_chown_checked(owner_spec: &str, target: &Path) -> Result<()> {
    #[cfg(target_os = "macos")]
    let chown_bin = "/usr/sbin/chown";
    #[cfg(not(target_os = "macos"))]
    let chown_bin = "chown";

    let out = Command::new(chown_bin)
        .arg(owner_spec)
        .arg(target)
        .output()
        .with_context(|| format!("调用 {chown_bin} 修改 {} 属主失败", target.display()))?;
    ensure!(
        out.status.success(),
        "{chown_bin} {owner_spec} {} 失败: {}",
        target.display(),
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(())
}

/// 将配置同步到机器级服务目录，并严格收紧 `config.json` 权限为 `0600`（仅属主与 root 可读写）。
pub(super) fn prepare_service_config_as_root(
    cfg: &AppConfig,
    owner_uid: Option<u32>,
) -> Result<()> {
    let dir = AppConfig::service_data_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("创建系统服务目录失败: {}", dir.display()))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("设置系统服务目录权限失败: {}", dir.display()))?;

    let svc_cfg_path = AppConfig::service_config_path();
    let existing = AppConfig::load_from(&svc_cfg_path);
    let should_write =
        !svc_cfg_path.exists() || cfg.has_network_credentials() || !existing.has_network_credentials();
    if should_write {
        cfg.save_to(&svc_cfg_path)
            .with_context(|| format!("写入机器级服务配置失败: {}", svc_cfg_path.display()))?;
    }

    let owner_spec = match owner_uid.filter(|&u| u != 0) {
        Some(uid) => format!("{uid}:0"),
        None => "0:0".to_string(),
    };
    run_chown_checked(&owner_spec, &svc_cfg_path)?;
    std::fs::set_permissions(&svc_cfg_path, std::fs::Permissions::from_mode(0o600))
        .with_context(|| format!("收紧机器级服务配置权限失败: {}", svc_cfg_path.display()))?;
    Ok(())
}

pub fn run_service_host_worker(
    _bind: SocketAddr,
    _config_path: PathBuf,
    _stop_event: Option<String>,
) -> Result<()> {
    anyhow::bail!("service-host-worker 仅用于 Windows 交互会话 SYSTEM 助手")
}

/// Unix root 后台守护主循环：复用共享 `MeshSupervisor` 维护 EasyTier P2P 并实时写入共享状态文件。
pub fn run_service_daemon() -> Result<()> {
    ensure!(
        is_process_elevated(),
        "service-daemon 必须由 root 权限运行（请通过系统服务 launchd / systemd 启动）"
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("初始化守护进程 Tokio 运行时失败")?;
    rt.block_on(unix_daemon_loop())
}

async fn unix_daemon_loop() -> Result<()> {
    tracing::info!("my_Remote Unix root 系统守护服务已启动");
    #[cfg(target_os = "macos")]
    super::macos::cleanup_stale_updater_plist();

    let mut update_ipc = match super::update_ipc::DaemonUpdateIpcServer::start().await {
        Ok(srv) => Some(srv),
        Err(e) => {
            tracing::warn!("启动系统服务免密更新 IPC 失败（更新将回退到管理员提权弹窗）: {e:#}");
            None
        }
    };

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

    let mut mesh_sup = MeshSupervisor::new();
    let mut last_valid_cfg: Option<AppConfig> = None;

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

    loop {
        let cfg = AppConfig::load_or_keep(&AppConfig::service_config_path(), &mut last_valid_cfg);
        let mesh_snap = mesh_sup.reconcile(&cfg).await;

        write_service_status(&ServiceLiveStatus {
            updated_unix_secs: now_unix_secs(),
            virtual_ipv4: mesh_snap.virtual_ipv4,
            nat_type: mesh_snap.nat_type,
            my_hostname: mesh_snap.my_hostname,
            lazy_p2p: !cfg.always_on_mesh,
            allow_incoming: cfg.allow_incoming,
            require_access_password: cfg.require_access_password,
            host_addr: None,
            active_console_session: None,
            peers: mesh_snap.peers,
            last_error: mesh_snap.mesh_error,
        });

        tokio::select! {
            _ = sigterm.recv() => {
                tracing::info!("收到 SIGTERM，正在优雅关闭 Unix 系统守护服务...");
                break;
            }
            _ = sigint.recv() => {
                tracing::info!("收到 SIGINT，正在优雅关闭 Unix 系统守护服务...");
                break;
            }
            _ = tokio::time::sleep(Duration::from_millis(1500)) => {}
        }
    }

    if let Some(ipc) = update_ipc.as_mut() {
        ipc.shutdown();
    }
    mesh_sup.shutdown().await;
    let _ = std::fs::remove_file(AppConfig::service_status_path());
    Ok(())
}
