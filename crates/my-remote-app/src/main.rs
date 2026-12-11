#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand};
use my_remote_input::{DryRunInjector, InputInjector};
use my_remote_media::tile_codec::{Tile444Decoder, Tile444Encoder, DEFAULT_TILE_SIZE};
use my_remote_media::{ScreenCapturer, SyntheticCodeCapturer};
use my_remote_net::mesh::{render_hardened_easytier_toml, MeshLaunchOptions};
use my_remote_net::quic_transport::{
    QuicConnection, QuicHostServer, QuicViewerClient, DEFAULT_QUIC_PORT,
};
use my_remote_net::run_network_doctor;
use my_remote_proto::{
    read_framed_msg, write_framed_msg, ClientHello, ColorMode, ControlMsg, HostWelcome, InputEvent,
    KeymapProfile, LogicalKey, PlatformOs, VideoFramePacket, PROTOCOL_VERSION,
};
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod assistance;
mod autostart;
mod clipboard;
mod config;
mod engine;
mod file_transfer;
mod gui;
mod host_session;
mod keyboard;
mod privacy;
mod service;
mod tray;
mod updater;
mod vdd_installer;
mod viewer;
mod win_kbd_hook;

#[derive(Parser)]
#[command(
    name = "my-remote",
    version,
    about = "跨平台 2K/4K 4:4:4 P2P 远程桌面 (默认双击启动原生图形界面，亦支持全部 CLI 子命令)"
)]
struct Cli {
    /// 启动后直接隐藏至系统托盘后台常驻（适合开机自启）
    #[arg(long, default_value_t = false)]
    minimized: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// 启动原生跨平台图形界面（双击程序时的默认模式）
    Gui {
        /// 启动后直接隐藏至系统托盘后台常驻
        #[arg(long, default_value_t = false)]
        minimized: bool,
    },
    /// 共享当前主机主显示器，输出本次启动的桌面配对码（CLI 兼容模式）
    DesktopHost {
        /// 本机 EasyTier IP:端口；默认仅本机环回
        #[arg(long, default_value = "127.0.0.1:21180")]
        bind: SocketAddr,
    },
    /// 打开自适应 / 1:1 桌面窗口，连接已配对的主机（CLI 兼容模式）
    DesktopConnect {
        #[arg(long)]
        addr: SocketAddr,
        /// 被控端打印的临时配对码；省略时从标准输入读取
        #[arg(long)]
        pair: Option<String>,
        /// 只查看，关闭键鼠转发
        #[arg(long)]
        view_only: bool,
        /// 显示指定帧数后关闭窗口（0 为持续查看）
        #[arg(long, default_value_t = 0)]
        frames: u64,
    },
    /// 执行全链路网络诊断（物理网卡识别、Fake-IP 劫持检测、物理出口真实 NAT 探测、引导节点测速）
    Doctor {
        #[arg(
            long = "peer",
            default_values_t = vec![
                "tcp://dreamlife.indevs.in:11010".to_string(),
                "tcp://public.easytier.cn:11010".to_string()
            ]
        )]
        peers: Vec<String>,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        preview_config: bool,
    },

    /// 启动 QUIC 被控端原型（跑在 EasyTier P2P 虚拟内网上，实时推送 2K 4:4:4 无损脏矩形流）
    Host {
        #[arg(long, default_value_t = format!("0.0.0.0:{}", DEFAULT_QUIC_PORT))]
        bind: String,
        #[arg(long, default_value = "my-remote-dev-token")]
        token: String,
        #[arg(long, default_value_t = 2560)]
        width: u32,
        #[arg(long, default_value_t = 1440)]
        height: u32,
        #[arg(long, default_value_t = 30)]
        fps: u16,
    },

    /// 启动 QUIC 主控端原型（连接对端 EasyTier IP:21180，验证真实 RTT、4:4:4 无损解码与高优输入通道）
    Connect {
        /// 目标地址，例如 10.126.126.1:21180 或 127.0.0.1:21180
        #[arg(long)]
        addr: String,
        #[arg(long, default_value = "my-remote-dev-token")]
        token: String,
        /// 接收测试帧数后输出统计并退出（0 表示持续运行）
        #[arg(long, default_value_t = 60)]
        frames: u64,
    },

    /// 启动进程内嵌加固版 EasyTier（需开启 --features embedded-easytier）并实时监控 P2P 状态
    MeshUp {
        #[arg(long)]
        network: String,
        #[arg(long)]
        secret: String,
        #[arg(long)]
        ipv4: Option<String>,
        #[arg(long = "peer", default_values_t = vec!["tcp://dreamlife.indevs.in:11010".to_string()])]
        peers: Vec<String>,
        #[arg(long, default_value_t = false)]
        p2p_only: bool,
        /// 开启按需打洞（空闲时不主动扫端口打洞，仅在向对端发起远程连接/通信时触发 P2P）
        #[arg(long, default_value_t = false)]
        lazy_p2p: bool,
        #[arg(long, default_value_t = false)]
        no_tun: bool,
    },

    /// 一键安装并启动系统守护服务（Windows LocalSystem / macOS LaunchDaemon / Linux systemd）
    InstallService {
        /// 可选：从指定用户配置文件导入网络凭据到机器级服务配置
        #[arg(long)]
        from_config: Option<std::path::PathBuf>,
        /// [内部] Windows 提权安装时传入原桌面用户 SID，仅向该用户授予服务配置修改权
        #[arg(long, hide = true)]
        owner_sid: Option<String>,
    },

    /// 停止并卸载系统守护服务
    UninstallService,

    /// [内部] 由系统服务管理器（SCM / launchd / systemd）启动的后台守护进程
    #[command(hide = true)]
    ServiceDaemon,

    /// [内部] 由守护服务在交互控制台会话内拉起的 SYSTEM 权限桌面被控助手
    #[command(hide = true)]
    ServiceHostWorker {
        #[arg(long)]
        bind: SocketAddr,
        #[arg(long)]
        config: std::path::PathBuf,
        #[arg(long)]
        stop_event: Option<String>,
    },

    /// 生成 GitHub Releases 自动更新专用的 Ed25519 签名密钥对（私钥放 GitHub Secret，公钥自动嵌入客户端）
    UpdateKeygen,

    /// 从环境变量 MY_REMOTE_SIGNING_KEY 派生 Base64 公钥（供 CI 自动注入编译期公钥）
    UpdatePubkey,

    /// 生成并签名 GitHub Releases 更新清单 latest.json（支持多平台资产）
    UpdateManifest {
        /// 版本号，例如 0.2.0 或 v0.2.0
        #[arg(long)]
        version: String,
        /// GitHub 仓库（格式 owner/repo）
        #[arg(long)]
        repo: String,
        /// 更新说明文案（允许以 Markdown 列表 "- " 开头）
        #[arg(long, default_value = "", allow_hyphen_values = true)]
        notes: String,
        /// 发布时间（ISO-8601 UTC，省略时自动使用当前 UTC 秒级时间戳）
        #[arg(long, default_value = "")]
        pub_date: String,
        /// 平台资产映射，可重复传入，例如 --asset windows-x86_64=dist/my-remote-win-x64.zip
        #[arg(long = "asset", required = true)]
        assets: Vec<String>,
        /// 输出 latest.json 文件路径
        #[arg(long, default_value = "latest.json")]
        output: std::path::PathBuf,
    },

    /// 检查 GitHub Releases 是否存在适用于本机的新版本
    CheckUpdate {
        /// 可选覆盖 GitHub 仓库（格式 owner/repo）
        #[arg(long)]
        repo: Option<String>,
        /// 可选覆盖国内加速镜像前缀
        #[arg(long)]
        mirror: Option<String>,
    },

    /// [内部] 自动更新热替换助手（等待旧进程退出 -> 原子替换 -> 重启服务与健康回滚 -> 拉起新版 GUI）
    #[command(hide = true)]
    ApplyUpdate {
        #[arg(long)]
        staging: std::path::PathBuf,
        #[arg(long)]
        target_dir: std::path::PathBuf,
        #[arg(long, default_value_t = 0)]
        wait_pid: u32,
        #[arg(long, default_value_t = false)]
        restart_service: bool,
        #[arg(long, default_value_t = false)]
        relaunch_gui: bool,
        #[arg(long)]
        expected_bin_sha256: Option<String>,
        #[arg(long)]
        new_version: Option<String>,
        #[arg(long)]
        cleanup_dir: Option<std::path::PathBuf>,
    },

    /// [内部] 使用本机持久代码签名证书对 macOS .app Bundle 签名，跨版本更新永久保留 TCC 录屏/辅助功能授权
    #[command(hide = true)]
    SignMacosBundle {
        #[arg(long)]
        bundle: std::path::PathBuf,
    },
}

#[derive(Clone, Copy)]
enum LogTarget {
    Stderr,
    ServiceFile,
    GuiFile,
}

fn init_logging(target: LogTarget) {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(
            "info,easytier=warn,easytier::connector::udp_hole_punch::sym_to_cone=info,wgpu_core=warn,wgpu_hal=warn,naga=warn",
        )
    });
    let file_spec = match target {
        LogTarget::ServiceFile => Some((config::AppConfig::service_log_path(), 4 * 1024 * 1024)),
        LogTarget::GuiFile => Some((
            config::AppConfig::config_path().with_file_name("gui.log"),
            2 * 1024 * 1024,
        )),
        LogTarget::Stderr => None,
    };
    if let Some((log_path, max_bytes)) = file_spec {
        if let Some(parent) = log_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // 日志超过上限自动轮转清空，避免长期运行占满磁盘
        if let Ok(meta) = std::fs::metadata(&log_path) {
            if meta.len() > max_bytes {
                let _ = std::fs::write(&log_path, b"");
            }
        }
        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(std::sync::Mutex::new(file))
                .try_init();
            return;
        }
    }
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

fn desktop_size_supported((width, height): (u32, u32)) -> bool {
    width > 0
        && height > 0
        && width.max(height) <= 8192
        && u64::from(width) * u64::from(height) <= 16_777_216
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

#[cfg(windows)]
fn attach_parent_console_if_cli() {
    // 仅当存在 CLI 子命令/标志（排除无参双击或 --minimized 静默进托盘）时才挂载父终端控制台，
    // 确保双击启动 GUI 与后台服务 0 黑框，同时完整保留 PowerShell/CMD 下的 CLI 输出。
    let args: Vec<String> = std::env::args().skip(1).collect();
    let is_gui_launch =
        args.is_empty() || args.iter().all(|a| a == "gui" || a == "--minimized");
    if !is_gui_launch {
        unsafe {
            let _ = windows::Win32::System::Console::AttachConsole(
                windows::Win32::System::Console::ATTACH_PARENT_PROCESS,
            );
        }
    }
}

fn main() -> Result<()> {
    #[cfg(windows)]
    attach_parent_console_if_cli();

    let cli = Cli::parse();
    let log_target = match &cli.command {
        Some(
            Commands::ServiceDaemon
            | Commands::ServiceHostWorker { .. }
            | Commands::ApplyUpdate { .. },
        ) => LogTarget::ServiceFile,
        None | Some(Commands::Gui { .. }) if cfg!(windows) => LogTarget::GuiFile,
        _ => LogTarget::Stderr,
    };
    init_logging(log_target);

    match cli.command {
        Some(Commands::ServiceDaemon) => return service::run_service_daemon(),
        Some(Commands::ServiceHostWorker {
            bind,
            config,
            stop_event,
        }) => return service::run_service_host_worker(bind, config, stop_event),
        Some(Commands::InstallService {
            from_config,
            owner_sid,
        }) => {
            let cfg = match from_config.as_deref() {
                Some(path) => config::AppConfig::load_from(path),
                None => config::AppConfig::load(),
            };
            return service::install_and_start_service_for_owner(
                &cfg,
                owner_sid.as_deref(),
                from_config.as_deref(),
            );
        }
        Some(Commands::UninstallService) => return service::uninstall_service(),
        Some(Commands::UpdateKeygen) => {
            let (priv_b64, pub_b64) = updater::generate_signing_keypair()?;
            println!("=== my_Remote 自动更新 Ed25519 密钥对（请妥善保管私钥，切勿提交到 Git！）===");
            println!();
            println!("1. 添加到 GitHub 仓库 Settings -> Secrets and variables -> Actions -> Secrets:");
            println!("   Name : {}", updater::ENV_SIGNING_KEY);
            println!("   Value: {priv_b64}");
            println!();
            println!("2. 对应的公钥（GitHub Actions 会自动从私钥派生并注入客户端，无需手动提交）:");
            println!("   MY_REMOTE_UPDATE_PUBKEY={pub_b64}");
            return Ok(());
        }
        Some(Commands::UpdatePubkey) => {
            let sk = std::env::var(updater::ENV_SIGNING_KEY)
                .map_err(|_| anyhow!("未设置环境变量 {}", updater::ENV_SIGNING_KEY))?;
            println!("{}", updater::derive_public_key_b64(&sk)?);
            return Ok(());
        }
        Some(Commands::UpdateManifest {
            version,
            repo,
            notes,
            pub_date,
            assets,
            output,
        }) => {
            let mut parsed_assets = Vec::new();
            for item in assets {
                let Some((plat, path)) = item.split_once('=') else {
                    anyhow::bail!("--asset 参数格式应为 <platform>=<path>，收到: {item}");
                };
                parsed_assets.push((plat.trim().to_string(), std::path::PathBuf::from(path.trim())));
            }
            let signing_key = std::env::var(updater::ENV_SIGNING_KEY).ok();
            let date_str = if pub_date.trim().is_empty() {
                format!(
                    "{}",
                    SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs()
                )
            } else {
                pub_date
            };
            let manifest = updater::build_release_manifest(
                &version,
                &repo,
                &notes,
                date_str,
                &parsed_assets,
                signing_key.as_deref(),
            )?;
            if let Some(parent) = output.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            std::fs::write(&output, serde_json::to_string_pretty(&manifest)?)?;
            println!(
                "已生成 {} (version={}, platforms={}, signed={})",
                output.display(),
                manifest.version,
                manifest.platforms.len(),
                signing_key.as_deref().map(|s| !s.trim().is_empty()).unwrap_or(false)
            );
            return Ok(());
        }
        Some(Commands::ApplyUpdate {
            staging,
            target_dir,
            wait_pid,
            restart_service,
            relaunch_gui,
            expected_bin_sha256,
            new_version,
            cleanup_dir,
        }) => {
            return updater::run_apply_update(
                staging,
                target_dir,
                wait_pid,
                restart_service,
                relaunch_gui,
                expected_bin_sha256,
                new_version,
                cleanup_dir,
            );
        }
        Some(Commands::SignMacosBundle { bundle }) => {
            return updater::sign_macos_app_bundle(&bundle);
        }
        _ => {}
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    match cli.command {
        None => {
            let _ = host_session::physical_pixels();
            updater::schedule_post_update_cleanup();
            gui::run_gui(rt.handle().clone(), cli.minimized)
        }
        Some(Commands::Gui { minimized }) => {
            let _ = host_session::physical_pixels();
            updater::schedule_post_update_cleanup();
            gui::run_gui(rt.handle().clone(), cli.minimized || minimized)
        }
        Some(Commands::CheckUpdate { repo, mirror }) => {
            let cfg = config::AppConfig::load();
            let repo_raw = repo.as_deref().unwrap_or(&cfg.update_repo);
            let mirror_raw = mirror.as_deref().unwrap_or(&cfg.update_mirror_prefix);
            let target_repo = updater::effective_github_repo(repo_raw).ok_or_else(|| {
                anyhow!("尚未配置 GitHub 更新仓库，请传 --repo <owner>/<repo> 或在设置页配置")
            })?;
            println!(
                "当前版本 v{} ({})，正在检查 GitHub 仓库 {target_repo} ...",
                updater::CURRENT_VERSION,
                updater::current_platform_key()
            );
            match rt.block_on(updater::check_for_updates(&target_repo, mirror_raw))? {
                Some(upd) => {
                    println!(
                        "发现新版本 v{}（协议 v{}，发布时间 {}，签名强制校验={}）\n发布页面: {}\n下载地址: {}\n更新说明:\n{}",
                        upd.version,
                        upd.protocol_version,
                        if upd.pub_date.is_empty() { "-" } else { &upd.pub_date },
                        upd.signature_enforced,
                        upd.release_page_url,
                        upd.asset.url,
                        upd.notes
                    );
                }
                None => {
                    println!("当前已是最新版本 v{}。", updater::CURRENT_VERSION);
                }
            }
            Ok(())
        }
        Some(
            Commands::ServiceDaemon
            | Commands::ServiceHostWorker { .. }
            | Commands::InstallService { .. }
            | Commands::UninstallService
            | Commands::UpdateKeygen
            | Commands::UpdatePubkey
            | Commands::UpdateManifest { .. }
            | Commands::ApplyUpdate { .. }
            | Commands::SignMacosBundle { .. },
        ) => unreachable!(),
        Some(Commands::DesktopHost { bind }) => {
            host_session::physical_pixels()?;
            rt.block_on(host_session::host(bind))
        }
        Some(Commands::DesktopConnect {
            addr,
            pair,
            frames,
            view_only,
        }) => {
            host_session::physical_pixels()?;
            rt.block_on(viewer::connect(addr, pair, frames, view_only))
        }
        Some(Commands::Doctor {
            peers,
            json,
            preview_config,
        }) => rt.block_on(run_doctor(peers, json, preview_config)),
        Some(Commands::Host {
            bind,
            token,
            width,
            height,
            fps,
        }) => rt.block_on(run_host(bind.parse()?, token, width, height, fps)),
        Some(Commands::Connect {
            addr,
            token,
            frames,
        }) => rt.block_on(run_connect(addr.parse()?, token, frames)),
        Some(Commands::MeshUp {
            network,
            secret,
            ipv4,
            peers,
            p2p_only,
            lazy_p2p,
            no_tun,
        }) => rt.block_on(run_mesh_up(
            network, secret, ipv4, peers, p2p_only, lazy_p2p, no_tun,
        )),
    }
}

async fn run_doctor(peers: Vec<String>, json: bool, preview_config: bool) -> Result<()> {
    let report = run_network_doctor(&peers).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("====================================================");
    println!("  my_Remote Phase 1 网络与 P2P 穿透诊断报告");
    println!("====================================================\n");

    println!("[1] 网卡识别与虚拟/代理网卡过滤:");
    for nic in &report.all_nics {
        let tag = if nic.is_physical { "物理出口" } else { "已过滤  " };
        let reason = nic
            .reject_reason
            .as_deref()
            .map(|r| format!(" ({})", r))
            .unwrap_or_default();
        println!(
            "  - [{}] {:<20} ip={:<15} ifIndex={:<3} gw={:<5}{}",
            tag, nic.name, nic.ipv4, nic.if_index, nic.has_gateway, reason
        );
    }

    if let Some(best) = &report.selected_physical_nic {
        println!(
            "\n  => 选定最优物理出口: {} ({}, ifIndex={})",
            best.name, best.ipv4, best.if_index
        );
    } else {
        println!("\n  !! 未检测到可用物理网卡");
    }

    println!("\n[2] 代理 Fake-IP 劫持检测:");
    if report.dns_hijack_warnings.is_empty() {
        println!("  - 正常：STUN 域名均返回真实公网 IP（未被 198.18.x.x Fake-IP 劫持）");
    } else {
        for w in &report.dns_hijack_warnings {
            println!("  - [警告] {}", w);
        }
    }

    println!("\n[3] 物理出口直连 STUN 真实 NAT 类型探测 (绕过代理 TUN):");
    if let Some(stun) = &report.stun_report {
        println!("  - 真实公网 IP : {:?}", stun.public_ip);
        println!("  - STUN1 映射  : {:?}", stun.probe1_mapped);
        println!("  - STUN2 映射  : {:?}", stun.probe2_mapped);
        println!("  - 第二轮 STUN1: {:?}", stun.round2_probe1_mapped);
        println!("  - 真实 NAT 类型: {:?}", stun.nat_type);
    } else {
        println!("  - 探测失败（请检查 UDP 3478 是否被防火墙拦截）");
    }

    println!("\n[4] 引导节点池健康检查与测速 (DoH 真实 IP + 物理网卡直连):");
    for node in &report.bootstrap_nodes {
        if node.reachable {
            println!(
                "  - [可用] {:<35} -> {:<28} RTT={:.1} ms",
                node.original_uri,
                node.resolved_uri.as_deref().unwrap_or("-"),
                node.rtt_ms.unwrap_or(0.0)
            );
        } else {
            println!(
                "  - [剔除] {:<35} -> 失败: {}",
                node.original_uri,
                node.error.as_deref().unwrap_or("unknown")
            );
        }
    }

    if preview_config {
        println!("\n[5] 生成的加固版 EasyTier 配置预览:");
        let toml = render_hardened_easytier_toml(
            &MeshLaunchOptions::default(),
            &report.bootstrap_nodes,
        );
        println!("{}", toml);
    }

    Ok(())
}

async fn run_host(
    bind_addr: SocketAddr,
    expected_token: String,
    width: u32,
    height: u32,
    fps: u16,
) -> Result<()> {
    let server = QuicHostServer::bind(bind_addr)?;
    println!(
        "[Host] QUIC 被控服务已启动于 {} ({:?}, {}x{} @ {}fps 4:4:4 无损脏瓦片)",
        server.local_addr(),
        PlatformOs::current(),
        width,
        height,
        fps
    );

    while let Some(incoming) = server.accept().await {
        let token = expected_token.clone();
        tokio::spawn(async move {
            match incoming.await {
                Ok(conn) => {
                    let remote = conn.remote_address();
                    println!("[Host] 收到控制端连接: {}", remote);
                    if let Err(e) = handle_host_session(conn, token, width, height, fps).await {
                        eprintln!("[Host] 会话 {} 结束: {}", remote, e);
                    }
                }
                Err(e) => eprintln!("[Host] QUIC 握手失败: {}", e),
            }
        });
    }

    Ok(())
}

async fn handle_host_session(
    conn: QuicConnection,
    expected_token: String,
    width: u32,
    height: u32,
    fps: u16,
) -> Result<()> {
    // Stream 0 (Bi): 握手 + 控制流
    let (mut ctrl_tx, mut ctrl_rx) = conn.accept_bi().await?;
    let hello: ClientHello = read_framed_msg(&mut ctrl_rx).await?;
    let accepted = hello.protocol_version == PROTOCOL_VERSION && hello.auth_token == expected_token;
    let welcome = HostWelcome {
        accepted,
        reason: if accepted {
            None
        } else {
            Some("协议版本或令牌不匹配".to_string())
        },
        protocol_version: PROTOCOL_VERSION,
        host_name: format!("my-remote-host-{:?}", PlatformOs::current()),
        host_os: PlatformOs::current(),
        display_width: width,
        display_height: height,
        active_color_mode: ColorMode::Yuv444,
        capabilities: my_remote_proto::HostCapabilities::default(),
    };
    write_framed_msg(&mut ctrl_tx, &welcome).await?;
    if !accepted {
        return Err(anyhow!("拒绝未授权客户端 {}", hello.client_name));
    }

    println!(
        "[Host] 已鉴权控制端 {} ({:?})，模式={:?}",
        hello.client_name, hello.client_os, hello.preferred_keymap
    );

    // 控制流 Pong 应答任务
    let ctrl_task = tokio::spawn(async move {
        while let Ok(msg) = read_framed_msg::<_, ControlMsg>(&mut ctrl_rx).await {
            if let ControlMsg::Ping { seq, client_ts_us } = msg {
                let pong = ControlMsg::Pong {
                    seq,
                    client_ts_us,
                    host_ts_us: now_us(),
                };
                if write_framed_msg(&mut ctrl_tx, &pong).await.is_err() {
                    break;
                }
            }
        }
    });

    // Stream 1 (Uni): 接收高优先级键鼠输入流
    let conn_in = conn.clone();
    let keymap = hello.preferred_keymap;
    let input_task = tokio::spawn(async move {
        if let Ok(mut in_rx) = conn_in.accept_uni().await {
            let mut injector = DryRunInjector::new(keymap);
            while let Ok(ev) = read_framed_msg::<_, InputEvent>(&mut in_rx).await {
                let _ = injector.inject(ev);
            }
            println!("[Host] 输入流关闭，共处理 {} 条输入事件", injector.injected_count);
        }
    });

    // Stream 2 (Uni): 发送 2K/4K 4:4:4 无损脏矩形流
    let mut video_tx = conn.open_uni().await?;
    let mut capturer = SyntheticCodeCapturer::new(width, height);
    let mut encoder = Tile444Encoder::new(DEFAULT_TILE_SIZE, 3);
    let frame_interval = Duration::from_millis((1000 / fps.max(1)) as u64);

    let mut frame_id = 0u64;
    loop {
        let tick_start = Instant::now();
        if let Some(frame) = capturer.capture_next_frame(16)? {
            let force_key = frame_id == 0;
            if let Some(pkt) = encoder.encode_bgra(
                frame_id,
                frame.timestamp_us,
                frame.width,
                frame.height,
                &frame.bgra,
                force_key,
                !force_key,
            )? {
                if let Err(e) = write_framed_msg(&mut video_tx, &pkt).await {
                    eprintln!("[Host] 视频流发送结束: {}", e);
                    break;
                }
            }
            frame_id += 1;
        }
        let elapsed = tick_start.elapsed();
        if elapsed < frame_interval {
            tokio::time::sleep(frame_interval - elapsed).await;
        }
    }

    ctrl_task.abort();
    input_task.abort();
    Ok(())
}

async fn run_connect(remote_addr: SocketAddr, token: String, max_frames: u64) -> Result<()> {
    let client = QuicViewerClient::new()?;
    let connect_start = Instant::now();
    let conn = client.connect(remote_addr).await?;
    println!(
        "[Viewer] QUIC 已连接 {} (握手耗时 {:.1} ms)",
        remote_addr,
        connect_start.elapsed().as_secs_f64() * 1000.0
    );

    let (mut ctrl_tx, mut ctrl_rx) = conn.open_bi().await?;
    let hello = ClientHello {
        protocol_version: PROTOCOL_VERSION,
        client_name: format!("my-remote-viewer-{:?}", PlatformOs::current()),
        client_os: PlatformOs::current(),
        auth_token: token,
        preferred_color_mode: ColorMode::Yuv444,
        preferred_keymap: KeymapProfile::MacToWinLinuxCoder,
    };
    write_framed_msg(&mut ctrl_tx, &hello).await?;

    let welcome: HostWelcome = read_framed_msg(&mut ctrl_rx).await?;
    if !welcome.accepted {
        return Err(anyhow!(
            "被控端拒绝连接: {}",
            welcome.reason.unwrap_or_default()
        ));
    }
    println!(
        "[Viewer] 连接成功! 宿主机={} ({:?}), 分辨率={}x{}, 色彩={:?}",
        welcome.host_name,
        welcome.host_os,
        welcome.display_width,
        welcome.display_height,
        welcome.active_color_mode
    );

    // 测一次真实应用层 Ping/Pong RTT
    write_framed_msg(
        &mut ctrl_tx,
        &ControlMsg::Ping {
            seq: 1,
            client_ts_us: now_us(),
        },
    )
    .await?;
    if let ControlMsg::Pong { client_ts_us, .. } = read_framed_msg(&mut ctrl_rx).await? {
        let rtt_ms = (now_us().saturating_sub(client_ts_us)) as f64 / 1000.0;
        println!("[Viewer] 实测 QUIC 控制流 RTT = {:.2} ms", rtt_ms);
    }

    // 顺手测试高优先级输入流（模拟 Mac 按下 Cmd+C）
    let mut input_tx = conn.open_uni().await?;
    for ev in [
        InputEvent::Key {
            key: LogicalKey::MetaLeft,
            pressed: true,
        },
        InputEvent::Key {
            key: LogicalKey::Char('c'),
            pressed: true,
        },
        InputEvent::Key {
            key: LogicalKey::Char('c'),
            pressed: false,
        },
        InputEvent::Key {
            key: LogicalKey::MetaLeft,
            pressed: false,
        },
    ] {
        write_framed_msg(&mut input_tx, &ev).await?;
    }

    // 接收 2K/4K 4:4:4 视频/脏瓦片流并解码
    let mut video_rx = conn.accept_uni().await?;
    let mut decoder = Tile444Decoder::new();
    let start = Instant::now();
    let mut received_frames = 0u64;
    let mut total_compressed_bytes = 0usize;
    let mut total_tiles = 0usize;

    while let Ok(pkt) = read_framed_msg::<_, VideoFramePacket>(&mut video_rx).await {
        let pkt_bytes: usize = pkt.tiles.iter().map(|t| t.data.len()).sum();
        let tiles_applied = decoder.apply_packet(&pkt)?;
        received_frames += 1;
        total_compressed_bytes += pkt_bytes;
        total_tiles += tiles_applied;

        if received_frames == 1 {
            println!(
                "[Viewer] 首帧 4:4:4 关键帧解码完成: {}x{}, 瓦片数={}, 压缩体积={:.1} KB",
                pkt.screen_width,
                pkt.screen_height,
                tiles_applied,
                pkt_bytes as f64 / 1024.0
            );
        }

        if max_frames > 0 && received_frames >= max_frames {
            break;
        }
    }

    let secs = start.elapsed().as_secs_f64().max(0.001);
    let avg_kbps = (total_compressed_bytes as f64 * 8.0 / 1000.0) / secs;
    println!(
        "[Viewer] 压测汇总: 接收 {} 帧 (共 {} 个 4:4:4 无损脏瓦片), 耗时 {:.2}s, 有效 FPS={:.1}, 平均码率={:.1} kbps ({:.2} Mbps)",
        received_frames,
        total_tiles,
        secs,
        received_frames as f64 / secs,
        avg_kbps,
        avg_kbps / 1000.0
    );

    Ok(())
}

async fn run_mesh_up(
    network: String,
    secret: String,
    ipv4: Option<String>,
    peers: Vec<String>,
    p2p_only: bool,
    lazy_p2p: bool,
    no_tun: bool,
) -> Result<()> {
    let report = run_network_doctor(&peers).await?;
    let opts = MeshLaunchOptions {
        instance_name: "my_remote".to_string(),
        network_name: network,
        network_secret: secret,
        ipv4_opt: ipv4,
        p2p_only,
        lazy_p2p,
        private_mode: true,
        bind_physical_device: true,
        no_tun,
    };
    let toml = render_hardened_easytier_toml(&opts, &report.bootstrap_nodes);

    #[cfg(feature = "embedded-easytier")]
    {
        let mesh = my_remote_net::mesh::embedded::EmbeddedEasyTierMesh::start_from_toml(&toml)?;
        println!(
            "[Mesh] 内嵌加固版 EasyTier 已启动（打洞策略: {}，按 Ctrl+C 停止）...",
            if lazy_p2p {
                "按需打洞 lazy_p2p=true（空闲不主动打洞）"
            } else {
                "主动组网 lazy_p2p=false（后台自动维持 P2P）"
            }
        );
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    println!("\n[Mesh] 收到退出信号，正在优雅关闭...");
                    break;
                }
                _ = tokio::time::sleep(Duration::from_secs(3)) => {
                    if let Ok(snap) = mesh.snapshot().await {
                        println!(
                            "[Mesh] 本机={} ip={:?} NAT={} pub_ips={:?} | 在线对端={}",
                            snap.my_hostname,
                            snap.my_virtual_ipv4,
                            snap.my_nat_type,
                            snap.my_public_ips,
                            snap.peers.len()
                        );
                        for p in &snap.peers {
                            if !p.is_public_server {
                                println!(
                                    "  -> {:<18} ip={:<15} mode={:?} rtt={:?}ms nat={} protos={:?}",
                                    p.hostname,
                                    p.virtual_ipv4.as_deref().unwrap_or("-"),
                                    p.link_mode,
                                    p.rtt_ms,
                                    p.nat_type,
                                    p.protos
                                );
                            }
                        }
                    }
                }
            }
        }
        return Ok(());
    }

    #[cfg(not(feature = "embedded-easytier"))]
    {
        let _ = toml;
        Err(anyhow!(
            "当前二进制未开启内嵌 EasyTier，请使用 `cargo run -p my-remote-app --features embedded-easytier -- mesh-up ...` 编译运行"
        ))
    }
}
