//! 跨平台系统守护服务：
//! - **Windows**：`LocalSystem` 无人值守系统服务 (`MyRemoteService`) + 交互会话 `SYSTEM` 被控助手（支持锁屏解锁、UAC 与开机直连）
//! - **macOS**：root `LaunchDaemon` (`io.github.l1ear.my-remote.daemon`) 独占 EasyTier + `utun` 虚拟网卡，桌面 GUI 以当前用户运行（保留屏幕录制/辅助功能 TCC、剪贴板与托盘）
//! - **Linux**：root `systemd` 服务 (`my-remote.service`) 独占 EasyTier + `tun` 虚拟网卡，桌面 GUI 以当前桌面用户运行（兼容 X11 / Wayland 采集与键鼠注入）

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

// ============================================================================
// Unix 原生实现（macOS LaunchDaemon / Linux systemd）
// ============================================================================
#[cfg(unix)]
mod unix_imp {
    use super::WindowsServiceState;
    #[cfg(feature = "embedded-easytier")]
    use crate::config::guess_os_from_hostname;
    use crate::config::{local_hostname, AppConfig, ServiceLiveStatus, ServicePeerSnapshot};
    use crate::engine::{detect_external_easytier_ip, is_process_elevated};
    #[cfg(not(target_os = "macos"))]
    use anyhow::anyhow;
    use anyhow::{ensure, Context, Result};
    #[cfg(feature = "embedded-easytier")]
    use my_remote_net::bootstrap_pool::BootstrapNodeStatus;
    #[cfg(feature = "embedded-easytier")]
    use my_remote_net::mesh::embedded::EmbeddedEasyTierMesh;
    #[cfg(feature = "embedded-easytier")]
    use my_remote_net::mesh::{render_hardened_easytier_toml, MeshLaunchOptions};
    #[cfg(feature = "embedded-easytier")]
    use my_remote_net::run_network_doctor;
    use std::net::SocketAddr;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    #[cfg(feature = "embedded-easytier")]
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    #[cfg(target_os = "macos")]
    const MAC_DAEMON_LABEL: &str = "io.github.l1ear.my-remote.daemon";
    #[cfg(target_os = "macos")]
    const MAC_PLIST_PATH: &str = "/Library/LaunchDaemons/io.github.l1ear.my-remote.daemon.plist";

    #[cfg(not(target_os = "macos"))]
    const LINUX_UNIT_NAME: &str = "my-remote.service";
    #[cfg(not(target_os = "macos"))]
    const LINUX_UNIT_PATH: &str = "/etc/systemd/system/my-remote.service";

    fn now_unix_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    #[cfg(target_os = "macos")]
    fn escape_posix_sh(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\\''"))
    }

    #[cfg(target_os = "macos")]
    fn escape_applescript_str(s: &str) -> String {
        s.replace('\\', "\\\\").replace('"', "\\\"")
    }

    #[cfg(target_os = "macos")]
    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }

    fn resolve_unix_owner_uid(from_config_path: Option<&Path>) -> Option<u32> {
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

    /// 将配置同步到机器级服务目录，并严格收紧 `config.json` 权限为 `0600`（仅属主与 root 可读写）：
    /// - 若由特定桌面用户提权安装，归属 `<owner_uid>:0` (`0600`)，该用户的 GUI 可热同步配置且 root 守护服务可读写；
    /// - 本机其他任何账户（含 macOS 同属 `staff` 组的其他账户与 Linux 普通账户）均无权读取或篡改远控凭据；
    /// - 若由纯 root 无交互安装，归属 `0:0` (`0600`) 仅 root 可访问。
    fn prepare_service_config_as_root(cfg: &AppConfig, owner_uid: Option<u32>) -> Result<()> {
        let dir = AppConfig::service_data_dir();
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("创建系统服务目录失败: {}", dir.display()))?;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755));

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
        #[cfg(target_os = "macos")]
        let chown_bin = "/usr/sbin/chown";
        #[cfg(not(target_os = "macos"))]
        let chown_bin = "chown";
        let _ = Command::new(chown_bin)
            .arg(&owner_spec)
            .arg(&svc_cfg_path)
            .status();
        std::fs::set_permissions(&svc_cfg_path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("收紧机器级服务配置权限失败: {}", svc_cfg_path.display()))?;
        Ok(())
    }

    #[cfg(target_os = "macos")]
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
        let _ = Command::new("/usr/sbin/chown")
            .args(["root:wheel", MAC_PLIST_PATH])
            .status();
        let _ = std::fs::set_permissions(MAC_PLIST_PATH, std::fs::Permissions::from_mode(0o644));
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn reload_and_start_macos_daemon(exe_path: &Path) -> Result<()> {
        write_macos_plist(exe_path)?;
        let target = format!("system/{MAC_DAEMON_LABEL}");
        let _ = Command::new("/bin/launchctl")
            .args(["bootout", &target])
            .output();
        // 先解除可能存在的 launchd disabled 覆盖标记，否则 bootstrap 会报 I/O error (5)
        let _ = Command::new("/bin/launchctl")
            .args(["enable", &target])
            .output();
        // 对齐旧守护进程收到 SIGTERM 后的 300ms 优雅退场等待
        std::thread::sleep(Duration::from_millis(400));
        let boot = Command::new("/bin/launchctl")
            .args(["bootstrap", "system", MAC_PLIST_PATH])
            .output()
            .context("调用 launchctl bootstrap 失败")?;
        if !boot.status.success() {
            // 若旧实例仍在退场（EINPROGRESS），短暂等待后再重试一次 bootstrap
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

    #[cfg(not(target_os = "macos"))]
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
        let _ = std::fs::set_permissions(LINUX_UNIT_PATH, std::fs::Permissions::from_mode(0o644));
        Ok(())
    }

    /// 只读查询系统守护服务状态（普通桌面用户可直接调用）
    pub fn query_service_state() -> WindowsServiceState {
        #[cfg(target_os = "macos")]
        {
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

        #[cfg(not(target_os = "macos"))]
        {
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
    }

    #[cfg(target_os = "macos")]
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

    #[cfg(not(target_os = "macos"))]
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

    /// 安装（或更新）并启动系统守护服务；非 root 调用时仅对短暂的安装命令提权，GUI 始终保持普通用户运行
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

        #[cfg(target_os = "macos")]
        reload_and_start_macos_daemon(&exe)?;

        #[cfg(not(target_os = "macos"))]
        {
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
        }

        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if query_service_state().is_active() {
                tracing::info!("系统守护服务已安装并启动 ({})", exe.display());
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        anyhow::bail!(
            "系统守护服务已注册但未在预期时间内启动，请查看日志: {}",
            AppConfig::service_log_path().display()
        )
    }

    /// 停止并卸载系统守护服务
    pub fn uninstall_service() -> Result<()> {
        if !is_process_elevated() {
            return run_elevated_self_cmd(&["uninstall-service".to_string()]);
        }

        #[cfg(target_os = "macos")]
        {
            let target = format!("system/{MAC_DAEMON_LABEL}");
            let _ = Command::new("/bin/launchctl")
                .args(["bootout", &target])
                .output();
            let _ = std::fs::remove_file(MAC_PLIST_PATH);
        }

        #[cfg(not(target_os = "macos"))]
        {
            let _ = Command::new("systemctl")
                .args(["disable", "--now", LINUX_UNIT_NAME])
                .output();
            let _ = std::fs::remove_file(LINUX_UNIT_PATH);
            let _ = Command::new("systemctl").args(["daemon-reload"]).output();
        }

        let _ = std::fs::remove_file(AppConfig::service_status_path());
        let _ = std::fs::remove_file(AppConfig::service_config_path());
        tracing::info!("系统守护服务已停止并卸载");
        Ok(())
    }

    pub fn stop_service_for_update() -> Result<bool> {
        #[cfg(target_os = "macos")]
        {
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
        #[cfg(not(target_os = "macos"))]
        {
            if !query_service_state().is_installed() {
                return Ok(false);
            }
            let _ = Command::new("systemctl")
                .args(["stop", LINUX_UNIT_NAME])
                .output();
            std::thread::sleep(Duration::from_millis(400));
            Ok(true)
        }
    }

    pub fn start_service_at_exe_and_verify(
        exe_path: &Path,
        health_wait: Duration,
    ) -> Result<()> {
        #[cfg(target_os = "macos")]
        reload_and_start_macos_daemon(exe_path)?;
        #[cfg(not(target_os = "macos"))]
        {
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
        }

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

    pub fn run_service_host_worker(
        _bind: SocketAddr,
        _config_path: PathBuf,
        _stop_event: Option<String>,
    ) -> Result<()> {
        anyhow::bail!("service-host-worker 仅用于 Windows 交互会话 SYSTEM 助手")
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

    /// Unix root 后台守护主循环：负责维护 EasyTier P2P 虚拟网卡并将在线设备/IP 写入共享状态文件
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
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut sigint =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;

        #[cfg(feature = "embedded-easytier")]
        let mut active_mesh: Option<(String, Arc<EmbeddedEasyTierMesh>)> = None;
        #[allow(unused_mut)]
        let mut last_error: Option<String> = None;
        let mut last_valid_cfg: Option<AppConfig> = None;

        // 启动首拍立即落盘初始心跳（避免首次 STUN/引导节点测速耗时期间普通用户 GUI 读不到存活状态）
        {
            let init_cfg =
                AppConfig::load_or_keep(&AppConfig::service_config_path(), &mut last_valid_cfg);
            ServiceLiveStatus {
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
            }
            .save();
            let _ = std::fs::set_permissions(
                AppConfig::service_status_path(),
                std::fs::Permissions::from_mode(0o644),
            );
        }

        loop {
            let cfg =
                AppConfig::load_or_keep(&AppConfig::service_config_path(), &mut last_valid_cfg);
            let want_mesh = cfg.has_network_credentials();

            #[cfg(feature = "embedded-easytier")]
            {
                let want_key = network_key(&cfg);
                let need_restart = match &active_mesh {
                    Some((k, m)) => !want_mesh || *k != want_key || !m.is_running(),
                    None => false,
                };
                if need_restart {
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
                            tracing::info!("Unix 系统服务已拉起内嵌 EasyTier 组网");
                            active_mesh = Some((want_key, Arc::new(m)));
                            last_error = None;
                        }
                        Err(e) => {
                            let msg = format!("拉起组网失败: {e:#}");
                            tracing::warn!("{msg}");
                            last_error = Some(msg);
                        }
                    }
                } else if !want_mesh {
                    last_error = None;
                }
            }
            #[cfg(not(feature = "embedded-easytier"))]
            let _ = want_mesh;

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
                    } else if virtual_ipv4.is_some() {
                        last_error = None;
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
                            nat_type: p.nat_type.clone(),
                            protos: p.protos.clone(),
                        });
                    }
                }
            }

            if virtual_ipv4.is_none() && want_mesh {
                virtual_ipv4 = detect_external_easytier_ip();
            }

            ServiceLiveStatus {
                updated_unix_secs: now_unix_secs(),
                virtual_ipv4,
                nat_type,
                my_hostname,
                lazy_p2p: !cfg.always_on_mesh,
                allow_incoming: cfg.allow_incoming,
                require_access_password: cfg.require_access_password,
                host_addr: None,
                active_console_session: None,
                peers,
                last_error: last_error.clone(),
            }
            .save();
            let _ = std::fs::set_permissions(
                AppConfig::service_status_path(),
                std::fs::Permissions::from_mode(0o644),
            );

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

        #[cfg(feature = "embedded-easytier")]
        {
            drop(active_mesh);
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let _ = std::fs::remove_file(AppConfig::service_status_path());
        Ok(())
    }
}

#[cfg(unix)]
pub use unix_imp::{
    install_and_start_service, install_and_start_service_for_owner, query_service_state,
    run_service_daemon, run_service_host_worker, start_service_at_exe_and_verify,
    stop_service_for_update, uninstall_service,
};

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
        DuplicateTokenEx, GetTokenInformation, SecurityImpersonation, SetTokenInformation,
        TokenPrimary, TokenSessionId, TokenUIAccess, TokenUser, TOKEN_ALL_ACCESS, TOKEN_QUERY,
        TOKEN_USER,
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

    pub(crate) fn is_valid_windows_sid(s: &str) -> bool {
        let mut parts = s.split('-');
        if parts.next() != Some("S") {
            return false;
        }
        let rest: Vec<&str> = parts.collect();
        rest.len() >= 3 && rest.iter().all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    }

    /// 将当前进程令牌对应的用户 SID 格式化为标准字符串（如 `S-1-5-21-...`），无需额外 Win32 特性依赖。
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

    fn run_icacls(args: &[String]) {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;
        let _ = std::process::Command::new("icacls")
            .creation_flags(CREATE_NO_WINDOW_FLAG)
            .args(args)
            .output();
    }

    /// 收紧 `%ProgramData%\my_Remote` 与机器级 `config.json` 的 NTFS ACL：
    /// - 目录本身仅向 `SYSTEM` 与 `Administrators` 授予继承的完全控制，向 `Users` 仅授非继承的目录遍历 (`RX`)；
    /// - 含远控凭据的 `config.json` 禁用继承，仅限 `SYSTEM`、`Administrators` 以及安装该服务的当前用户 SID 可读写，
    ///   杜绝本机其他本地账户读取或篡改私人网络密钥/访问密码；
    /// - 非敏感状态文件 `service_status.json` / `worker_status.json` 仅向 `Users` 授只读 (`R`) 供桌面 GUI 展示在线态。
    fn harden_service_data_permissions(owner_sid: Option<&str>) {
        let dir = AppConfig::service_data_dir();
        let _ = std::fs::create_dir_all(&dir);
        let dir_s = dir.to_string_lossy().to_string();
        run_icacls(&[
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
        ]);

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
            run_icacls(&args);
        }

        for status_path in [
            AppConfig::service_status_path(),
            AppConfig::service_worker_status_path(),
        ] {
            if !status_path.exists() {
                let _ = std::fs::write(&status_path, "{}");
            }
            run_icacls(&[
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
            ]);
        }
    }

    /// 非管理员桌面 GUI 触发服务安装/卸载时，仅对短暂的 CLI 助手发起一次 UAC 提权，不重启整个 GUI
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

    /// 一键同步配置到 ProgramData、安装（或更新）并启动 `MyRemoteService`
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

        // 1. 收紧机器级共享目录与 config.json 权限并同步配置（保留已存在的有效网络凭据，不被空默认配置覆盖）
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
                    // 同步更新最新可执行文件路径与开机自启配置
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

            // 为 Session-1 的 SYSTEM 被控助手开启 TokenUIAccess=1（LocalSystem 持有 SE_TCB_NAME 可直接授权，无需额外签名），
            // 确保被控端 Windows 10/11 的 SendInput 可合法触发系统级 Alt+Tab 切窗器与 UIAccess 权限窗口输入。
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

        #[cfg(feature = "embedded-easytier")]
        let mut active_mesh: Option<(String, Arc<EmbeddedEasyTierMesh>)> = None;
        let mut worker: Option<ManagedWorker> = None;
        let mut last_error: Option<String> = None;
        let mut last_valid_cfg: Option<AppConfig> = None;
        let mut last_worker_attempt = Instant::now() - Duration::from_secs(10);

        while !signals().stop_flag.load(Ordering::Relaxed) {
            let cfg =
                AppConfig::load_or_keep(&AppConfig::service_config_path(), &mut last_valid_cfg);
            // 只要已配置私人网络凭据，守护服务即保持 EasyTier 组网就绪（常驻关闭时为 0 打洞 lazy_p2p 待机），
            // 确保即使关闭「允许被控」，普通桌面 GUI 仍可随时一键远控其他设备。
            let want_mesh = cfg.has_network_credentials();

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
                    } else if virtual_ipv4.is_some() {
                        last_error = None;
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
                            nat_type: p.nat_type.clone(),
                            protos: p.protos.clone(),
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
        // 注意：绝不在主线程或 Tokio 线程池调用 SetThreadDesktop，保持整个 Tokio 运行时固定在
        // `winsta0\default`，避免锁屏启动时污染阻塞线程池导致解锁后 ChangeDisplaySettingsExW / SetDisplayConfig 失败；
        // 仅专用采集/输入/光标 OS 线程按需动态跟随活动输入桌面。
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

        #[test]
        fn current_user_sid_formats_and_validates_strictly() {
            let sid = current_user_sid_string().expect("current process should have a user SID");
            assert!(is_valid_windows_sid(&sid), "unexpected SID format: {sid}");
            assert!(!is_valid_windows_sid("S-1-5-21;whoami"));
            assert!(!is_valid_windows_sid("BUILTIN\\Users"));
            assert!(!is_valid_windows_sid(""));
        }
    }
}

#[cfg(windows)]
pub use imp::{
    install_and_start_service, install_and_start_service_for_owner, query_service_state,
    run_service_daemon, run_service_host_worker, start_service_at_exe_and_verify,
    stop_service_for_update, uninstall_service,
};
