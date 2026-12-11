//! 免密自动更新守护进程本地 IPC 通道（macOS / Windows / Linux 通用）。
//!
//! 原理（与 UU 远程 / Chrome / Sparkle 特权守护更新一致）：
//! - root（macOS LaunchDaemon / Linux systemd）或 LocalSystem（Windows Service）守护进程启动时，
//!   在纯回环 `127.0.0.1:0` 绑定一次性本地端口并生成 256-bit 随机令牌，写入受严格权限保护的
//!   `service_update_ipc.json`（Unix 仅属主与 root 可读 `0600`；Windows 仅 SYSTEM/Admins 可写、Users 只读）。
//! - 普通权限桌面 GUI 下载更新包后，将元信息与压缩包路径发往守护进程；
//! - **纵深防本地提权（LPE-proof）**：
//!   1. 常量时间校验 256-bit 令牌；
//!   2. 强制 `platform_key == current_platform_key()` 且 `version > CURRENT_VERSION`（防降级）；
//!   3. 守护进程**独立执行权威校验**：若内置 Ed25519 公钥则强制验签，否则亲自直连编译期锁定的官方
//!      `https://github.com/L1ear/my_Remote/releases/latest/download/latest.json`（完整 TLS 校验）核对 SHA-256 与体积；
//!   4. 拒绝符号链接，先把原始压缩包拷贝至 root/SYSTEM 专属 `0700` 隔离目录再算 SHA-256 与安全解压，彻底消除 TOCTOU；
//!   5. 仅允许替换守护进程自身所在安装目录，并以脱离当前服务 job/cgroup 的独立特权进程执行 `apply-update`。

use crate::config::AppConfig;
use crate::updater::{
    self, PlatformAsset, ScopedOwnedTempDir, StagedUpdate, CURRENT_VERSION,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use my_remote_common::atomic_file::{
    read_to_string_atomic, write_atomic_preserving_acl, AtomicWriteOptions,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::future::Future;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const MAX_IPC_LINE_BYTES: u64 = 64 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UpdateIpcEndpoint {
    port: u16,
    token: String,
    daemon_version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DaemonUpdateRequest {
    token: String,
    version: String,
    platform_key: String,
    asset: PlatformAsset,
    archive_path: String,
    wait_gui_pid: u32,
    relaunch_gui: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DaemonUpdateResponse {
    ok: bool,
    message: String,
}

type VerifyFn = Arc<
    dyn Fn(String, String, PlatformAsset) -> Pin<Box<dyn Future<Output = Result<PlatformAsset>> + Send>>
        + Send
        + Sync,
>;
type SpawnDetachedFn = Arc<dyn Fn(&Path, &[String]) -> Result<()> + Send + Sync>;

fn generate_random_token_hex() -> String {
    let a: u128 = rand::random();
    let b: u128 = rand::random();
    format!("{a:032x}{b:032x}")
}

fn constant_time_token_eq(provided: &str, expected: &str) -> bool {
    let a = provided.as_bytes();
    let b = expected.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

fn write_endpoint_file(path: &Path, endpoint: &UpdateIpcEndpoint) -> Result<()> {
    let json = serde_json::to_string(endpoint)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        write_atomic_preserving_acl(path, json.as_bytes(), AtomicWriteOptions::config_private())
            .with_context(|| format!("写入更新 IPC 端点文件失败: {}", path.display()))?;

        // 将文件属主对齐到 config.json 属主（或 macOS 控制台用户），保持 0600 仅属主与 root 可读
        let owner_uid = fs::metadata(AppConfig::service_config_path())
            .ok()
            .map(|m| m.uid())
            .filter(|&u| u != 0)
            .or_else(|| {
                #[cfg(target_os = "macos")]
                {
                    std::process::Command::new("/usr/bin/stat")
                        .args(["-f", "%u", "/dev/console"])
                        .output()
                        .ok()
                        .and_then(|out| {
                            String::from_utf8_lossy(&out.stdout)
                                .trim()
                                .parse::<u32>()
                                .ok()
                        })
                        .filter(|&uid| uid != 0)
                }
                #[cfg(not(target_os = "macos"))]
                {
                    None
                }
            });
        if let Some(uid) = owner_uid {
            let _ = super::unix_common::run_chown_checked(&format!("{uid}:0"), path);
        }
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }

    #[cfg(windows)]
    {
        write_atomic_preserving_acl(path, json.as_bytes(), AtomicWriteOptions::status_public())
            .with_context(|| format!("写入更新 IPC 端点文件失败: {}", path.display()))?;
    }

    #[cfg(not(any(unix, windows)))]
    {
        write_atomic_preserving_acl(path, json.as_bytes(), AtomicWriteOptions::status_public())
            .with_context(|| format!("写入更新 IPC 端点文件失败: {}", path.display()))?;
    }

    Ok(())
}

/// 守护进程侧权威校验：内嵌 Ed25519 公钥时离线/在线强制验签，否则直连官方 GitHub HTTPS 核验清单。
async fn default_authoritative_verify(
    clean_ver: String,
    platform_key: String,
    claimed_asset: PlatformAsset,
) -> Result<PlatformAsset> {
    if let Some(pubkey) = updater::embedded_signing_pubkey() {
        updater::verify_asset_signature(&pubkey, &clean_ver, &platform_key, &claimed_asset)?;
        return Ok(claimed_asset);
    }

    let official_repo = updater::official_github_repo();
    let official_manifest = updater::fetch_official_manifest_direct(&official_repo)
        .await
        .with_context(|| {
            format!("守护服务未能直连官方仓库 {official_repo} 复核更新清单（可配置 Ed25519 公钥支持离线验签）")
        })?;
    let official_ver = updater::validate_safe_version_component(&official_manifest.version)?;
    ensure!(
        official_ver == clean_ver,
        "请求更新版本 v{clean_ver} 与官方最新版本 v{official_ver} 不一致，已拒绝免密安装"
    );
    let official_asset = official_manifest
        .platforms
        .get(&platform_key)
        .cloned()
        .ok_or_else(|| anyhow!("官方清单缺少当前平台 {platform_key} 的资产元数据"))?;
    ensure!(
        official_asset.sha256.len() == 64
            && official_asset.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
        "官方清单 SHA-256 格式无效"
    );
    ensure!(
        official_asset
            .sha256
            .eq_ignore_ascii_case(&claimed_asset.sha256)
            && official_asset.asset == claimed_asset.asset
            && (official_asset.size == 0 || official_asset.size == claimed_asset.size),
        "请求更新包元数据与官方 GitHub 清单不匹配，已拒绝免密安装"
    );
    Ok(official_asset)
}

fn copy_and_hash_archive_bounded(src: &Path, dst: &Path, expected_size: u64) -> Result<(String, u64)> {
    let meta = fs::symlink_metadata(src)
        .with_context(|| format!("无法读取待校验更新包元数据: {}", src.display()))?;
    ensure!(
        !meta.file_type().is_symlink() && meta.is_file(),
        "拒绝非普通文件或符号链接更新包: {}",
        src.display()
    );

    let max_read = if expected_size > 0 {
        ensure!(
            expected_size <= MAX_ARCHIVE_BYTES,
            "更新包体积超出安全上限 ({expected_size} bytes)"
        );
        expected_size.saturating_add(1)
    } else {
        MAX_ARCHIVE_BYTES.saturating_add(1)
    };

    let src_file =
        File::open(src).with_context(|| format!("无法打开待校验更新包: {}", src.display()))?;
    let mut reader = src_file.take(max_read);
    let mut dst_file =
        File::create(dst).with_context(|| format!("无法在受保护隔离区创建副本: {}", dst.display()))?;

    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        dst_file.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    dst_file.flush()?;

    if expected_size > 0 {
        ensure!(
            total == expected_size,
            "隔离拷贝后更新包大小不匹配: got {total}, expected {expected_size}"
        );
    } else {
        ensure!(
            total > 0 && total <= MAX_ARCHIVE_BYTES,
            "隔离拷贝后更新包体积非法: {total} bytes"
        );
    }
    Ok((format!("{:x}", hasher.finalize()), total))
}

struct ServerConfig {
    token: String,
    staging_root: PathBuf,
    current_version: String,
    verify_fn: VerifyFn,
    spawn_detached_fn: SpawnDetachedFn,
    in_progress: Arc<AtomicBool>,
}

async fn process_update_request(
    req: DaemonUpdateRequest,
    cfg: &ServerConfig,
) -> Result<()> {
    ensure!(
        constant_time_token_eq(&req.token, &cfg.token),
        "更新委托鉴权令牌无效"
    );
    let my_platform = updater::current_platform_key();
    ensure!(
        req.platform_key == my_platform,
        "更新平台不匹配: 请求={}, 本机={my_platform}",
        req.platform_key
    );
    let clean_ver = updater::validate_safe_version_component(&req.version)?;
    ensure!(
        updater::is_newer_version(&cfg.current_version, &clean_ver),
        "拒绝同版本或降级安装: 当前 v{}, 目标 v{clean_ver}",
        cfg.current_version
    );
    ensure!(
        req.asset.sha256.len() == 64 && req.asset.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
        "请求中的更新包 SHA-256 格式非法"
    );

    if cfg.in_progress.swap(true, Ordering::AcqRel) {
        bail!("已有自动更新任务正在进行中，请稍候");
    }

    let exec_res: Result<()> = async {
        // 1. 守护进程独立完成权威校验（内置 Ed25519 验签或直连官方 GitHub HTTPS 清单）
        let official_asset =
            (cfg.verify_fn)(clean_ver.clone(), req.platform_key.clone(), req.asset.clone()).await?;

        // 2. 在 root/SYSTEM 专属隔离目录内创建一次性 0700 子目录，先拷贝压缩包再核验 SHA-256（彻底防 TOCTOU）
        if let Err(e) = fs::create_dir_all(&cfg.staging_root) {
            bail!("创建受保护更新隔离根目录失败: {e}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&cfg.staging_root, fs::Permissions::from_mode(0o700));
        }
        let run_dir = updater::create_unique_temp_dir(&cfg.staging_root, &format!("v{clean_ver}"))?;
        let mut cleanup_guard = ScopedOwnedTempDir::new(run_dir.clone());

        let ext = if official_asset.asset.ends_with(".tar.gz") {
            "tar.gz"
        } else if official_asset.asset.ends_with(".zip") {
            "zip"
        } else {
            "pkg"
        };
        let private_archive = run_dir.join(format!("package.{ext}"));
        let staging_dir = run_dir.join("staging");
        fs::create_dir_all(&staging_dir)?;

        let src_archive = PathBuf::from(&req.archive_path);
        let dst_archive_clone = private_archive.clone();
        let expected_size = official_asset.size;
        let expected_sha = official_asset.sha256.clone();
        let (actual_sha, _copied_bytes) = tokio::task::spawn_blocking(move || {
            copy_and_hash_archive_bounded(&src_archive, &dst_archive_clone, expected_size)
        })
        .await??;
        ensure!(
            actual_sha.eq_ignore_ascii_case(&expected_sha),
            "更新包 SHA-256 校验不通过: got {actual_sha}, expected {expected_sha}"
        );

        // 3. 在受保护隔离区安全解压（防 Zip-Slip）并校验新主程序文件头与二进制 SHA-256
        let pkg_clone = private_archive.clone();
        let stage_clone = staging_dir.clone();
        tokio::task::spawn_blocking(move || updater::extract_archive_safely(&pkg_clone, &stage_clone))
            .await??;

        let bin_name = updater::main_binary_name();
        let staged_bin = updater::find_staged_binary(&staging_dir, bin_name)
            .ok_or_else(|| anyhow!("隔离解压后的更新包缺少主程序 {bin_name}"))?;
        let real_staging_root = staged_bin
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or(staging_dir);
        updater::verify_staged_binary_header(&staged_bin)?;
        let binary_sha256 = updater::sha256_file_hex(&staged_bin)?;

        // 4. 锁死安装目录为守护进程自身所在目录，并拉起脱离当前服务 job/cgroup 的独立特权更新助手
        let cur_exe = std::env::current_exe().context("守护进程无法解析自身可执行文件路径")?;
        let target_dir = cur_exe
            .parent()
            .ok_or_else(|| anyhow!("守护进程无法定位安装目录"))?;
        let args = updater::build_apply_update_args(
            &real_staging_root,
            target_dir,
            req.wait_gui_pid,
            &binary_sha256,
            &clean_ver,
            &run_dir,
            true,
            req.relaunch_gui,
        )?;

        (cfg.spawn_detached_fn)(&cur_exe, &args)?;
        tracing::info!(
            target_version = %clean_ver,
            wait_gui_pid = req.wait_gui_pid,
            "守护进程已校验通过并拉起独立免密更新助手"
        );
        // 清理责任正式移交给独立更新助手
        let _ = cleanup_guard.disarm();
        Ok(())
    }
    .await;

    if exec_res.is_err() {
        cfg.in_progress.store(false, Ordering::Release);
    }
    exec_res
}

async fn handle_client_connection(stream: TcpStream, cfg: Arc<ServerConfig>) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half.take(MAX_IPC_LINE_BYTES));
    let mut line = String::new();
    let resp = match tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut line)).await
    {
        Ok(Ok(n)) if n > 0 => match serde_json::from_str::<DaemonUpdateRequest>(line.trim()) {
            Ok(req) => match process_update_request(req, &cfg).await {
                Ok(()) => DaemonUpdateResponse {
                    ok: true,
                    message: "ok".to_string(),
                },
                Err(e) => {
                    tracing::warn!("免密更新请求被拒绝或执行失败: {e:#}");
                    DaemonUpdateResponse {
                        ok: false,
                        message: format!("{e:#}"),
                    }
                }
            },
            Err(e) => DaemonUpdateResponse {
                ok: false,
                message: format!("解析更新请求 JSON 失败: {e}"),
            },
        },
        _ => DaemonUpdateResponse {
            ok: false,
            message: "读取更新请求超时或连接已断开".to_string(),
        },
    };

    if let Ok(mut payload) = serde_json::to_string(&resp) {
        payload.push('\n');
        let _ = tokio::time::timeout(Duration::from_secs(3), write_half.write_all(payload.as_bytes()))
            .await;
        let _ = write_half.shutdown().await;
    }
}

/// 守护进程持有的免密更新 IPC 服务句柄（退出时自动中止监听并删除端点令牌文件）。
pub(crate) struct DaemonUpdateIpcServer {
    endpoint_path: PathBuf,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl DaemonUpdateIpcServer {
    /// 启动生产环境免密更新 IPC 服务（绑定 `127.0.0.1:0` 并写入受保护端点文件）。
    pub(crate) async fn start() -> Result<Self> {
        let verify_fn: VerifyFn = Arc::new(|ver, plat, asset| {
            Box::pin(default_authoritative_verify(ver, plat, asset))
        });
        let spawn_fn: SpawnDetachedFn = Arc::new(crate::service::spawn_detached_updater);
        Self::start_with_hooks(
            AppConfig::service_update_ipc_path(),
            AppConfig::service_update_staging_root(),
            CURRENT_VERSION.to_string(),
            verify_fn,
            spawn_fn,
        )
        .await
    }

    async fn start_with_hooks(
        endpoint_path: PathBuf,
        staging_root: PathBuf,
        current_version: String,
        verify_fn: VerifyFn,
        spawn_detached_fn: SpawnDetachedFn,
    ) -> Result<Self> {
        let listener = TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
            .await
            .context("绑定免密更新本地回环端口失败")?;
        let port = listener.local_addr()?.port();
        let token = generate_random_token_hex();
        let endpoint = UpdateIpcEndpoint {
            port,
            token: token.clone(),
            daemon_version: current_version.clone(),
        };
        write_endpoint_file(&endpoint_path, &endpoint)?;

        let cfg = Arc::new(ServerConfig {
            token,
            staging_root,
            current_version,
            verify_fn,
            spawn_detached_fn,
            in_progress: Arc::new(AtomicBool::new(false)),
        });

        let task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _peer)) => {
                        let cfg_clone = cfg.clone();
                        tokio::spawn(handle_client_connection(stream, cfg_clone));
                    }
                    Err(e) => {
                        tracing::debug!("更新 IPC accept 异常: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        });

        tracing::info!(
            port,
            endpoint = %endpoint_path.display(),
            "系统守护服务免密更新 IPC 通道已就绪"
        );
        Ok(Self {
            endpoint_path,
            task: Some(task),
        })
    }

    pub(crate) fn shutdown(&mut self) {
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
        let _ = fs::remove_file(&self.endpoint_path);
    }
}

impl Drop for DaemonUpdateIpcServer {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 由普通权限桌面 GUI 调用：委托正在运行的 root/SYSTEM 系统守护服务免密安装更新。
///
/// 返回 `Ok(())` 表示守护服务已完成独立安全校验并成功拉起独立特权更新助手（GUI 随后退出等待重启即可）；
/// 返回 `Err` 时调用方可无缝回退到常规管理员弹窗授权流程。
pub async fn request_daemon_update(staged: &StagedUpdate, relaunch_gui: bool) -> Result<()> {
    request_daemon_update_at(&AppConfig::service_update_ipc_path(), staged, relaunch_gui).await
}

async fn request_daemon_update_at(
    endpoint_path: &Path,
    staged: &StagedUpdate,
    relaunch_gui: bool,
) -> Result<()> {
    let text = read_to_string_atomic(endpoint_path)?
        .ok_or_else(|| anyhow!("系统守护服务尚未开启免密更新通道（可能正在运行旧版守护进程）"))?;
    let endpoint: UpdateIpcEndpoint =
        serde_json::from_str(&text).context("解析守护服务更新 IPC 端点信息失败")?;
    ensure!(endpoint.port > 0 && !endpoint.token.is_empty(), "更新 IPC 端点信息无效");

    let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, endpoint.port));
    let mut stream = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr))
        .await
        .context("连接系统守护服务免密更新通道超时")?
        .context("无法连接到系统守护服务免密更新通道")?;

    let req = DaemonUpdateRequest {
        token: endpoint.token,
        version: staged.version.clone(),
        platform_key: staged.platform_key.clone(),
        asset: staged.asset.clone(),
        archive_path: staged.archive_path.to_string_lossy().to_string(),
        wait_gui_pid: std::process::id(),
        relaunch_gui,
    };
    let mut req_line = serde_json::to_string(&req)?;
    req_line.push('\n');
    stream.write_all(req_line.as_bytes()).await?;
    stream.flush().await?;

    let mut reader = BufReader::new(stream.take(MAX_IPC_LINE_BYTES));
    let mut resp_line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(45), reader.read_line(&mut resp_line))
        .await
        .context("等待系统守护服务校验并启动免密更新超时")?
        .context("读取系统守护服务更新响应失败")?;
    ensure!(n > 0, "系统守护服务提前关闭了免密更新连接");

    let resp: DaemonUpdateResponse =
        serde_json::from_str(resp_line.trim()).context("解析守护服务更新响应 JSON 失败")?;
    ensure!(resp.ok, "{}", resp.message);

    // 守护服务已将压缩包拷贝至隔离区并拉起独立更新助手，GUI 立即清理自己的临时目录
    updater::remove_owned_temp_dir(&staged.run_dir);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn make_dummy_archive(dir: &Path, bin_bytes: &[u8]) -> (PathBuf, String, u64, String) {
        let payload_dir = dir.join("payload_src");
        fs::create_dir_all(&payload_dir).unwrap();
        let bin_name = updater::main_binary_name();
        let bin_path = payload_dir.join(bin_name);
        fs::write(&bin_path, bin_bytes).unwrap();

        #[cfg(not(windows))]
        let (asset_name, archive_path) = {
            let name = "my-remote-test.tar.gz".to_string();
            let out = dir.join(&name);
            let st = std::process::Command::new("tar")
                .args(["-czf", &out.to_string_lossy(), "-C", &payload_dir.to_string_lossy(), bin_name])
                .status()
                .unwrap();
            assert!(st.success());
            (name, out)
        };

        #[cfg(windows)]
        let (asset_name, archive_path) = {
            let name = "my-remote-test.zip".to_string();
            let out = dir.join(&name);
            let st = std::process::Command::new("powershell.exe")
                .args([
                    "-NoProfile",
                    "-Command",
                    &format!(
                        "Compress-Archive -Path '{}' -DestinationPath '{}' -Force",
                        bin_path.display(),
                        out.display()
                    ),
                ])
                .status()
                .unwrap();
            assert!(st.success());
            (name, out)
        };

        let (sha, size) = updater::hash_file_sha256(&archive_path).unwrap();
        (archive_path, sha, size, asset_name)
    }

    fn valid_platform_magic() -> Vec<u8> {
        #[cfg(windows)]
        {
            b"MZ\x90\x00dummy-pe-binary".to_vec()
        }
        #[cfg(target_os = "macos")]
        {
            vec![0xCF, 0xFA, 0xED, 0xFE, 0x0C, 0x00, 0x00, 0x01]
        }
        #[cfg(target_os = "linux")]
        {
            b"\x7fELFdummy-elf-binary".to_vec()
        }
    }

    #[tokio::test]
    async fn daemon_update_ipc_enforces_token_version_platform_and_stages_isolated_copy() {
        let tmp = tempfile::tempdir().unwrap();
        let endpoint_path = tmp.path().join("service_update_ipc.json");
        let staging_root = tmp.path().join("update_staging");
        let (archive_path, sha, size, asset_name) =
            make_dummy_archive(tmp.path(), &valid_platform_magic());

        let spawned_args: Arc<Mutex<Option<(PathBuf, Vec<String>)>>> = Arc::new(Mutex::new(None));
        let spawned_clone = spawned_args.clone();
        let expected_asset = PlatformAsset {
            asset: asset_name.clone(),
            url: "https://github.com/L1ear/my_Remote/releases/download/v9.9.9/test".to_string(),
            sha256: sha.clone(),
            size,
            signature: None,
        };
        let expected_for_verify = expected_asset.clone();

        let verify_fn: VerifyFn = Arc::new(move |ver, _plat, claimed| {
            let expected = expected_for_verify.clone();
            Box::pin(async move {
                ensure!(ver == "9.9.9", "unexpected version {ver}");
                ensure!(claimed.sha256 == expected.sha256, "sha mismatch");
                Ok(expected)
            })
        });
        let spawn_fn: SpawnDetachedFn = Arc::new(move |exe, args| {
            *spawned_clone.lock().unwrap() = Some((exe.to_path_buf(), args.to_vec()));
            Ok(())
        });

        let mut server = DaemonUpdateIpcServer::start_with_hooks(
            endpoint_path.clone(),
            staging_root.clone(),
            "0.16.3".to_string(),
            verify_fn,
            spawn_fn,
        )
        .await
        .unwrap();

        let base_staged = StagedUpdate {
            run_dir: tmp.path().join("gui_unused"),
            archive_path: archive_path.clone(),
            staging_dir: tmp.path().to_path_buf(),
            binary_sha256: "0".repeat(64),
            version: "9.9.9".to_string(),
            platform_key: updater::current_platform_key().to_string(),
            asset: expected_asset.clone(),
        };

        // 1. 降级版本必须被拒绝
        let mut downgrade = base_staged.clone();
        downgrade.version = "0.16.2".to_string();
        assert!(request_daemon_update_at(&endpoint_path, &downgrade, true)
            .await
            .is_err());

        // 2. 错误平台必须被拒绝
        let mut wrong_plat = base_staged.clone();
        wrong_plat.platform_key = "fake-os-arch".to_string();
        assert!(request_daemon_update_at(&endpoint_path, &wrong_plat, true)
            .await
            .is_err());

        // 3. 篡改后的 SHA-256 必须被拒绝
        let mut tampered = base_staged.clone();
        tampered.asset.sha256 = "f".repeat(64);
        assert!(request_daemon_update_at(&endpoint_path, &tampered, true)
            .await
            .is_err());

        // 4. 合法更新请求应完成隔离拷贝、哈希校验、解压并触发独立更新助手
        request_daemon_update_at(&endpoint_path, &base_staged, true)
            .await
            .expect("valid daemon-delegated update should succeed");

        let captured = spawned_args.lock().unwrap().clone().expect("spawner must run");
        assert!(captured.1.iter().any(|a| a == "apply-update"));
        assert!(captured.1.iter().any(|a| a == "--restart-service"));
        assert!(captured.1.iter().any(|a| a == "--relaunch-gui"));
        assert!(captured.1.iter().any(|a| a == "9.9.9"));

        // 确认隔离暂存区确实落盘并解压了新主程序（而非直接引用低权限目录）
        let staging_arg_idx = captured
            .1
            .iter()
            .position(|a| a == "--staging")
            .unwrap();
        let isolated_staging = PathBuf::from(&captured.1[staging_arg_idx + 1]);
        assert!(isolated_staging.starts_with(&staging_root));
        assert!(isolated_staging.join(updater::main_binary_name()).is_file());

        // 5. 并发重复请求应被拒绝
        assert!(request_daemon_update_at(&endpoint_path, &base_staged, true)
            .await
            .is_err());

        server.shutdown();
        assert!(!endpoint_path.exists());
    }
}
