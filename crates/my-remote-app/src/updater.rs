//! 跨平台 GitHub Releases 自动更新引擎（Windows / macOS / Linux）
//!
//! 特性：
//! - **零 API 限流清单拉取**：直接拉取 `https://github.com/<owner>/<repo>/releases/latest/download/latest.json`
//!   （支持国内自定义加速镜像前缀自动优先尝试 + 直连回退）；
//! - **端到端安全校验**：强制验证整包 SHA-256，并在编译期嵌入公钥时强制执行 **Ed25519 数字签名校验**
//!   （签名绑定版本号 + 平台标识 + 文件名 + SHA-256 + 字节数，彻底防篡改、防降级与跨平台替换）；
//! - **原子热替换 + 系统守护服务无缝升级与自动回滚**：
//!   - Windows (`MyRemoteService` SYSTEM) / macOS (`LaunchDaemon`) / Linux (`systemd`) 统一流程：
//!     停止系统守护服务 → 原子备份旧版并写入新版（macOS 同步重签 `.app`）→ 启动服务并做 3 秒健康存活检测 → 若新版本崩溃自动回滚旧版并拉起，杜绝无人值守主机失联！

use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use my_remote_proto::DESKTOP_PROTOCOL_VERSION;
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// 当前程序语义化版本（来源于 Cargo.toml，在 GitHub Actions 发版时与 Tag 自动对齐）
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 默认兜底 GitHub 更新仓库（当本地编译未传 `MY_REMOTE_GITHUB_REPO` 且设置页留空时生效）
pub const DEFAULT_GITHUB_REPO: &str = "L1ear/my_Remote";

/// 编译期自动注入的默认 GitHub 仓库（GitHub Actions 会自动传入 `${{ github.repository }}`）
pub const BUILD_GITHUB_REPO: Option<&str> = option_env!("MY_REMOTE_GITHUB_REPO");

/// 编译期自动注入的 Ed25519 公钥（32 字节原始公钥的 Base64；嵌入后强制验签，不可绕过）
pub const BUILD_UPDATE_PUBKEY_B64: Option<&str> = option_env!("MY_REMOTE_UPDATE_PUBKEY");

/// 环境变量名：Ed25519 PKCS#8 私钥（Base64，仅供发版签名使用，绝不进客户端）
pub const ENV_SIGNING_KEY: &str = "MY_REMOTE_SIGNING_KEY";

/// `latest.json` 跨平台发布清单
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub version: String,
    #[serde(default)]
    pub protocol_version: u32,
    #[serde(default)]
    pub pub_date: String,
    #[serde(default)]
    pub notes: String,
    pub platforms: BTreeMap<String, PlatformAsset>,
}

/// 单个平台的发布包元数据
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformAsset {
    pub asset: String,
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub signature: Option<String>,
}

/// 检测到可安装的新版本信息
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct AvailableUpdate {
    pub version: String,
    pub protocol_version: u32,
    pub pub_date: String,
    pub notes: String,
    pub platform_key: String,
    pub asset: PlatformAsset,
    pub release_page_url: String,
    pub signature_enforced: bool,
}

/// 前端 GUI 展示用的实时更新状态
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum UpdateStatus {
    Idle,
    Checking,
    UpToDate {
        checked_version: String,
    },
    Available(AvailableUpdate),
    Downloading {
        version: String,
        downloaded: u64,
        total: u64,
    },
    Installing {
        version: String,
        stage: String,
    },
    Error(String),
}

/// 规范化用户输入或编译期注入的 GitHub 仓库为 `owner/repo`
pub fn normalize_github_repo(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
        .or_else(|| trimmed.strip_prefix("github.com/"))
        .unwrap_or(trimmed)
        .trim_end_matches(".git")
        .trim_matches('/');
    let mut parts = stripped.split('/');
    let owner = parts.next()?.trim();
    let repo = parts.next()?.trim();
    if owner.is_empty() || repo.is_empty() || parts.next().is_some() {
        return None;
    }
    let valid_part = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !valid_part(owner) || !valid_part(repo) {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

/// 计算实际生效的 GitHub 仓库（配置页覆盖优先 -> 编译期注入仓库 -> 默认官方仓库）
pub fn effective_github_repo(configured: &str) -> Option<String> {
    if !configured.trim().is_empty() {
        return normalize_github_repo(configured);
    }
    BUILD_GITHUB_REPO
        .and_then(normalize_github_repo)
        .or_else(|| normalize_github_repo(DEFAULT_GITHUB_REPO))
}

/// 当前二进制是否内嵌了有效的 Ed25519 公钥（嵌入后强制验签）
pub fn embedded_signing_pubkey() -> Option<String> {
    let raw = BUILD_UPDATE_PUBKEY_B64?.trim();
    if raw.is_empty() {
        return None;
    }
    let decoded = BASE64.decode(raw).ok()?;
    if decoded.len() == 32 {
        Some(raw.to_string())
    } else {
        None
    }
}

/// 返回当前运行平台对应的 `latest.json` 键名
pub fn current_platform_key() -> &'static str {
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        "windows-x86_64"
    }
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    {
        "windows-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        "macos-aarch64"
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        "macos-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        "linux-x86_64"
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        "linux-aarch64"
    }
    #[cfg(not(any(
        all(target_os = "windows", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "macos", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "linux", target_arch = "aarch64"),
    )))]
    {
        "unknown"
    }
}

/// 解析语义化版本 `(major, minor, patch, is_stable, pre_tag)`
fn parse_semver(raw: &str) -> Option<(u64, u64, u64, bool, String)> {
    let s = raw.trim().trim_start_matches(['v', 'V']);
    let (core, pre) = match s.split_once('-') {
        Some((c, p)) => (c, p.to_string()),
        None => (s, String::new()),
    };
    let mut nums = core.split('.');
    let major = nums.next()?.parse::<u64>().ok()?;
    let minor = nums.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = nums.next().unwrap_or("0").parse::<u64>().ok()?;
    Some((major, minor, patch, pre.is_empty(), pre))
}

/// 判断 `candidate` 是否严格高于 `current`
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let (Some(cur), Some(cand)) = (parse_semver(current), parse_semver(candidate)) else {
        return false;
    };
    cand > cur
}

/// 构造确定性签名原文（将版本、平台、文件名、SHA-256、体积强绑定，杜绝降级与替换攻击）
pub fn canonical_signing_payload(version: &str, platform_key: &str, asset: &PlatformAsset) -> String {
    let clean_ver = version.trim().trim_start_matches(['v', 'V']);
    format!(
        "my-remote-update-v1\n{clean_ver}\n{platform_key}\n{}\n{}\n{}",
        asset.asset.trim(),
        asset.sha256.trim().to_ascii_lowercase(),
        asset.size
    )
}

/// 生成全新 Ed25519 发版签名密钥对：返回 `(private_pkcs8_b64, public_raw32_b64)`
pub fn generate_signing_keypair() -> Result<(String, String)> {
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|_| anyhow!("生成 Ed25519 密钥对失败"))?;
    let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|_| anyhow!("解析生成的 Ed25519 密钥对失败"))?;
    Ok((
        BASE64.encode(pkcs8.as_ref()),
        BASE64.encode(kp.public_key().as_ref()),
    ))
}

/// 从 PKCS#8 Base64 私钥派生对应的 32 字节 Base64 公钥（供 GitHub Actions 自动注入编译期公钥）
pub fn derive_public_key_b64(private_pkcs8_b64: &str) -> Result<String> {
    let pkcs8_bytes = BASE64
        .decode(private_pkcs8_b64.trim())
        .context("MY_REMOTE_SIGNING_KEY Base64 解码失败")?;
    let kp = Ed25519KeyPair::from_pkcs8(&pkcs8_bytes)
        .or_else(|_| Ed25519KeyPair::from_pkcs8_maybe_unchecked(&pkcs8_bytes))
        .map_err(|_| anyhow!("无效的 Ed25519 PKCS#8 私钥"))?;
    Ok(BASE64.encode(kp.public_key().as_ref()))
}

/// 使用 Ed25519 私钥为单个平台资产生成 Base64 签名
pub fn sign_asset(
    private_pkcs8_b64: &str,
    version: &str,
    platform_key: &str,
    asset: &PlatformAsset,
) -> Result<String> {
    let pkcs8_bytes = BASE64
        .decode(private_pkcs8_b64.trim())
        .context("签名私钥 Base64 解码失败")?;
    let kp = Ed25519KeyPair::from_pkcs8(&pkcs8_bytes)
        .or_else(|_| Ed25519KeyPair::from_pkcs8_maybe_unchecked(&pkcs8_bytes))
        .map_err(|_| anyhow!("无效的 Ed25519 PKCS#8 私钥"))?;
    let payload = canonical_signing_payload(version, platform_key, asset);
    let sig = kp.sign(payload.as_bytes());
    Ok(BASE64.encode(sig.as_ref()))
}

/// 校验平台资产的 Ed25519 数字签名
pub fn verify_asset_signature(
    pubkey_b64: &str,
    version: &str,
    platform_key: &str,
    asset: &PlatformAsset,
) -> Result<()> {
    let sig_b64 = asset
        .signature
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("更新清单缺少 Ed25519 数字签名，已拒绝安装"))?;
    let pub_bytes = BASE64
        .decode(pubkey_b64.trim())
        .context("内置更新公钥 Base64 格式无效")?;
    ensure!(pub_bytes.len() == 32, "内置 Ed25519 公钥长度非法");
    let sig_bytes = BASE64
        .decode(sig_b64)
        .context("更新清单数字签名 Base64 格式无效")?;
    let payload = canonical_signing_payload(version, platform_key, asset);
    let verifier = UnparsedPublicKey::new(&ED25519, &pub_bytes);
    verifier
        .verify(payload.as_bytes(), &sig_bytes)
        .map_err(|_| anyhow!("Ed25519 数字签名校验不通过（安装包可能被篡改或公钥不匹配）"))
}

/// 计算本地文件 SHA-256（小写 hex）与文件字节数
pub fn hash_file_sha256(path: &Path) -> Result<(String, u64)> {
    let mut file = File::open(path).with_context(|| format!("无法打开文件 {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok((format!("{:x}", hasher.finalize()), total))
}

/// 生成 `latest.json`（供 GitHub Actions 或本地发版脚本调用）
pub fn build_release_manifest(
    version: &str,
    repo: &str,
    notes: &str,
    pub_date: String,
    assets: &[(String, PathBuf)],
    signing_key_b64: Option<&str>,
) -> Result<ReleaseManifest> {
    let clean_repo =
        normalize_github_repo(repo).ok_or_else(|| anyhow!("无效的 GitHub 仓库格式: {repo}"))?;
    let clean_ver = version.trim().trim_start_matches(['v', 'V']);
    ensure!(
        parse_semver(clean_ver).is_some(),
        "无效的版本号: {version}"
    );
    let tag = format!("v{clean_ver}");
    let mut platforms = BTreeMap::new();

    for (platform_key, path) in assets {
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| anyhow!("无效的文件路径: {}", path.display()))?
            .to_string();
        let (sha256, size) = hash_file_sha256(path)?;
        let url = format!("https://github.com/{clean_repo}/releases/download/{tag}/{file_name}");
        let mut entry = PlatformAsset {
            asset: file_name,
            url,
            sha256,
            size,
            signature: None,
        };
        if let Some(sk) = signing_key_b64.map(str::trim).filter(|s| !s.is_empty()) {
            entry.signature = Some(sign_asset(sk, clean_ver, platform_key, &entry)?);
        }
        platforms.insert(platform_key.clone(), entry);
    }

    ensure!(!platforms.is_empty(), "至少需要提供一个平台发布包");
    Ok(ReleaseManifest {
        version: clean_ver.to_string(),
        protocol_version: u32::from(DESKTOP_PROTOCOL_VERSION),
        pub_date,
        notes: notes.to_string(),
        platforms,
    })
}

/// 根据用户是否配置国内加速镜像前缀，生成按优先级排序的候选下载 URL（镜像优先，失败自动回退直连 GitHub）
pub fn build_candidate_urls(direct_url: &str, mirror_prefix: &str) -> Vec<String> {
    let direct = direct_url.trim();
    let mirror = mirror_prefix.trim();
    if mirror.is_empty() {
        return vec![direct.to_string()];
    }
    let normalized_prefix = if mirror.ends_with('/') {
        mirror.to_string()
    } else {
        format!("{mirror}/")
    };
    if direct.starts_with(&normalized_prefix) {
        return vec![direct.to_string()];
    }
    vec![format!("{normalized_prefix}{direct}"), direct.to_string()]
}

fn build_http_client(timeout_secs: u64) -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!("my_Remote/{CURRENT_VERSION}"))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(timeout_secs))
        .build()
        .context("初始化 HTTP 更新客户端失败")
}

/// 从 GitHub Releases 检查是否存在适用于当前平台的更新版本
pub async fn check_for_updates(
    repo: &str,
    mirror_prefix: &str,
) -> Result<Option<AvailableUpdate>> {
    let clean_repo = normalize_github_repo(repo)
        .ok_or_else(|| anyhow!("请先配置有效的 GitHub 仓库（格式：用户名/仓库名）"))?;
    let direct_manifest_url =
        format!("https://github.com/{clean_repo}/releases/latest/download/latest.json");
    let candidates = build_candidate_urls(&direct_manifest_url, mirror_prefix);
    let client = build_http_client(20)?;

    let mut last_err: Option<anyhow::Error> = None;
    let mut manifest_opt: Option<ReleaseManifest> = None;
    for url in &candidates {
        match client.get(url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.json::<ReleaseManifest>().await {
                Ok(m) => {
                    manifest_opt = Some(m);
                    break;
                }
                Err(e) => {
                    last_err = Some(anyhow!("解析 latest.json 失败 ({url}): {e}"));
                }
            },
            Ok(resp) => {
                let code = resp.status();
                last_err = Some(anyhow!(
                    "拉取更新清单失败 ({code} @ {url})，请确认仓库已发布 Release 且包含 latest.json"
                ));
            }
            Err(e) => {
                last_err = Some(anyhow!("连接更新源失败 ({url}): {e}"));
            }
        }
    }

    let manifest = match manifest_opt {
        Some(m) => m,
        None => {
            return Err(last_err.unwrap_or_else(|| anyhow!("无法获取 GitHub Releases 更新清单")))
        }
    };

    if !is_newer_version(CURRENT_VERSION, &manifest.version) {
        return Ok(None);
    }

    let platform_key = current_platform_key().to_string();
    let asset = manifest
        .platforms
        .get(&platform_key)
        .cloned()
        .ok_or_else(|| {
            anyhow!(
                "发现新版本 v{}，但清单中未包含当前平台 ({platform_key}) 的安装包",
                manifest.version
            )
        })?;

    ensure!(
        asset.sha256.len() == 64 && asset.sha256.bytes().all(|b| b.is_ascii_hexdigit()),
        "更新清单中的 SHA-256 格式无效"
    );

    let signature_enforced = if let Some(pubkey) = embedded_signing_pubkey() {
        verify_asset_signature(&pubkey, &manifest.version, &platform_key, &asset)?;
        true
    } else {
        false
    };

    let clean_ver = manifest.version.trim().trim_start_matches(['v', 'V']);
    Ok(Some(AvailableUpdate {
        version: clean_ver.to_string(),
        protocol_version: manifest.protocol_version,
        pub_date: manifest.pub_date,
        notes: manifest.notes,
        platform_key,
        asset,
        release_page_url: format!("https://github.com/{clean_repo}/releases/tag/v{clean_ver}"),
        signature_enforced,
    }))
}

/// 下载安装包并执行完整 SHA-256 + Ed25519 验签 + 安全解压到临时暂存目录
pub async fn download_and_stage_update<F>(
    update: &AvailableUpdate,
    mirror_prefix: &str,
    on_progress: F,
) -> Result<PathBuf>
where
    F: Fn(u64, u64) + Send + Sync,
{
    // 下载前再次复核签名（若嵌入公钥）
    if let Some(pubkey) = embedded_signing_pubkey() {
        verify_asset_signature(&pubkey, &update.version, &update.platform_key, &update.asset)?;
    }

    let base_tmp = std::env::temp_dir()
        .join("my_remote_update")
        .join(format!("v{}", update.version));
    let _ = fs::remove_dir_all(&base_tmp);
    fs::create_dir_all(&base_tmp).context("创建更新临时目录失败")?;

    let ext = if update.asset.asset.ends_with(".tar.gz") {
        "tar.gz"
    } else if update.asset.asset.ends_with(".zip") {
        "zip"
    } else {
        "pkg"
    };
    let pkg_path = base_tmp.join(format!("package.{ext}"));
    let staging_dir = base_tmp.join("staging");
    fs::create_dir_all(&staging_dir)?;

    let candidates = build_candidate_urls(&update.asset.url, mirror_prefix);
    let client = build_http_client(600)?;
    let mut last_err: Option<anyhow::Error> = None;
    let mut downloaded_ok = false;

    for url in &candidates {
        let _ = fs::remove_file(&pkg_path);
        match client.get(url).send().await {
            Ok(mut resp) if resp.status().is_success() => {
                let total = resp
                    .content_length()
                    .filter(|&n| n > 0)
                    .unwrap_or(update.asset.size);
                let mut file = File::create(&pkg_path).context("创建临时安装包文件失败")?;
                let mut hasher = Sha256::new();
                let mut downloaded = 0u64;
                let mut stream_err: Option<anyhow::Error> = None;

                while let Some(chunk_res) = resp.chunk().await.transpose() {
                    match chunk_res {
                        Ok(chunk) => {
                            if let Err(e) = file.write_all(&chunk) {
                                stream_err = Some(e.into());
                                break;
                            }
                            hasher.update(&chunk);
                            downloaded += chunk.len() as u64;
                            on_progress(downloaded, total.max(downloaded));
                        }
                        Err(e) => {
                            stream_err = Some(anyhow!("下载流中断 ({url}): {e}"));
                            break;
                        }
                    }
                }

                if let Some(e) = stream_err {
                    last_err = Some(e);
                    continue;
                }
                file.flush()?;
                drop(file);

                if update.asset.size > 0 && downloaded != update.asset.size {
                    last_err = Some(anyhow!(
                        "下载文件大小不匹配: got {} bytes, expected {} bytes",
                        downloaded,
                        update.asset.size
                    ));
                    continue;
                }
                let actual_sha = format!("{:x}", hasher.finalize());
                if !actual_sha.eq_ignore_ascii_case(&update.asset.sha256) {
                    last_err = Some(anyhow!(
                        "SHA-256 校验失败: got {actual_sha}, expected {}",
                        update.asset.sha256
                    ));
                    continue;
                }
                downloaded_ok = true;
                break;
            }
            Ok(resp) => {
                last_err = Some(anyhow!("下载安装包返回 HTTP {} ({url})", resp.status()));
            }
            Err(e) => {
                last_err = Some(anyhow!("请求安装包失败 ({url}): {e}"));
            }
        }
    }

    if !downloaded_ok {
        return Err(last_err.unwrap_or_else(|| anyhow!("下载更新包失败")));
    }

    // 同步解压并严格拦截任何路径穿越（Zip-Slip）
    let pkg_clone = pkg_path.clone();
    let stage_clone = staging_dir.clone();
    tokio::task::spawn_blocking(move || extract_archive_safely(&pkg_clone, &stage_clone))
        .await??;

    let bin_name = main_binary_name();
    let staged_bin = find_staged_binary(&staging_dir, bin_name)
        .ok_or_else(|| anyhow!("解压后的更新包内缺少主程序 {bin_name}"))?;

    // 如果压缩包多套了一层子目录，把 staged_bin 所在目录作为真正的 staging 根目录
    let real_staging_root = staged_bin
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or(staging_dir);

    verify_staged_binary_header(&staged_bin)?;
    Ok(real_staging_root)
}

fn main_binary_name() -> &'static str {
    #[cfg(windows)]
    {
        "my-remote-app.exe"
    }
    #[cfg(not(windows))]
    {
        "my-remote-app"
    }
}

fn prev_binary_name() -> &'static str {
    #[cfg(windows)]
    {
        "my-remote-app.prev.exe"
    }
    #[cfg(not(windows))]
    {
        "my-remote-app.prev"
    }
}

fn find_staged_binary(root: &Path, bin_name: &str) -> Option<PathBuf> {
    let direct = root.join(bin_name);
    if direct.is_file() {
        return Some(direct);
    }
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let nested = p.join(bin_name);
            if nested.is_file() {
                return Some(nested);
            }
        }
    }
    None
}

fn verify_staged_binary_header(path: &Path) -> Result<()> {
    let mut f = File::open(path)?;
    let mut magic = [0u8; 4];
    let n = f.read(&mut magic)?;
    ensure!(n >= 4, "更新包主程序文件过小");
    #[cfg(windows)]
    {
        ensure!(&magic[..2] == b"MZ", "更新包主程序不是合法的 Windows PE 可执行文件");
    }
    #[cfg(target_os = "linux")]
    {
        ensure!(&magic == b"\x7fELF", "更新包主程序不是合法的 Linux ELF 可执行文件");
    }
    #[cfg(target_os = "macos")]
    {
        let valid_macho = matches!(
            magic,
            [0xCF, 0xFA, 0xED, 0xFE]
                | [0xCE, 0xFA, 0xED, 0xFE]
                | [0xFE, 0xED, 0xFA, 0xCF]
                | [0xCA, 0xFE, 0xBA, 0xBE]
        );
        ensure!(valid_macho, "更新包主程序不是合法的 macOS Mach-O 可执行文件");
    }
    Ok(())
}

#[cfg(windows)]
fn extract_archive_safely(archive: &Path, dest: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    // 通过 PowerShell + .NET ZipFile 逐项校验路径后再解压，零额外 crate 依赖且 100% 防 Zip-Slip
    let script = r#"
param($zipPath, $destDir)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem
$destFull = [System.IO.Path]::GetFullPath($destDir)
if (-not $destFull.EndsWith([System.IO.Path]::DirectorySeparatorChar)) {
    $destFull += [System.IO.Path]::DirectorySeparatorChar
}
$zip = [System.IO.Compression.ZipFile]::OpenRead($zipPath)
try {
    foreach ($entry in $zip.Entries) {
        if ([string]::IsNullOrEmpty($entry.Name)) { continue }
        $rel = $entry.FullName -replace '/', '\'
        if ($rel.StartsWith('\') -or $rel.Contains('..') -or $rel.Contains(':')) {
            throw "Unsafe zip entry: $($entry.FullName)"
        }
        $target = [System.IO.Path]::GetFullPath((Join-Path $destDir $rel))
        if (-not $target.StartsWith($destFull, [System.StringComparison]::OrdinalIgnoreCase)) {
            throw "Zip-Slip blocked: $($entry.FullName)"
        }
        $parent = [System.IO.Path]::GetDirectoryName($target)
        if ($parent) { [System.IO.Directory]::CreateDirectory($parent) | Out-Null }
        [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $target, $true)
    }
} finally {
    $zip.Dispose()
}
"#;
    let script_path = dest.parent().unwrap_or(dest).join("extract_safe.ps1");
    fs::write(&script_path, script)?;
    let out = Command::new("powershell.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            &script_path.to_string_lossy(),
            &archive.to_string_lossy(),
            &dest.to_string_lossy(),
        ])
        .output()
        .context("调用 PowerShell 解压更新包失败")?;
    let _ = fs::remove_file(&script_path);
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("解压 Windows 更新包失败: {}", stderr.trim());
    }
    Ok(())
}

#[cfg(not(windows))]
fn extract_archive_safely(archive: &Path, dest: &Path) -> Result<()> {
    let list = Command::new("tar")
        .args(["-tzf", &archive.to_string_lossy()])
        .output()
        .context("调用 tar 校验更新包目录失败")?;
    ensure!(list.status.success(), "无法读取 tar.gz 更新包目录");
    for line in String::from_utf8_lossy(&list.stdout).lines() {
        let p = line.trim();
        if p.is_empty() {
            continue;
        }
        ensure!(
            !p.starts_with('/') && !p.split('/').any(|seg| seg == ".."),
            "更新包包含非法穿越路径: {p}"
        );
    }
    let out = Command::new("tar")
        .args([
            "-xzf",
            &archive.to_string_lossy(),
            "-C",
            &dest.to_string_lossy(),
        ])
        .output()
        .context("调用 tar 解压更新包失败")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        bail!("解压更新包失败: {}", stderr.trim());
    }
    Ok(())
}

fn dir_is_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".my_remote_write_probe_{}", std::process::id()));
    match File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// 启动独立的暂存更新助手进程（`staging/my-remote-app apply-update ...`），
/// 并在 Windows 需要重启系统服务或目标目录不可写时自动发起一次 UAC 提权。
pub fn launch_apply_update_helper(
    staging_dir: &Path,
    restart_service: bool,
    relaunch_gui: bool,
    currently_elevated: bool,
) -> Result<()> {
    let cur_exe = std::env::current_exe().context("无法获取当前程序路径")?;
    let target_dir = cur_exe
        .parent()
        .ok_or_else(|| anyhow!("无法定位程序安装目录"))?;
    let helper_exe = staging_dir.join(main_binary_name());
    ensure!(helper_exe.is_file(), "暂存目录缺少更新助手程序");

    let pid = std::process::id();
    let mut args = vec![
        "apply-update".to_string(),
        "--staging".to_string(),
        staging_dir.to_string_lossy().to_string(),
        "--target-dir".to_string(),
        target_dir.to_string_lossy().to_string(),
        "--wait-pid".to_string(),
        pid.to_string(),
    ];
    if restart_service {
        args.push("--restart-service".to_string());
    }
    if relaunch_gui {
        args.push("--relaunch-gui".to_string());
    }

    #[cfg(windows)]
    {
        let need_uac = (restart_service || !dir_is_writable(target_dir)) && !currently_elevated;
        if need_uac {
            spawn_windows_elevated(&helper_exe, &args)?;
        } else {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            Command::new(&helper_exe)
                .creation_flags(CREATE_NO_WINDOW)
                .args(&args)
                .spawn()
                .context("启动更新应用进程失败")?;
        }
        return Ok(());
    }

    #[cfg(not(windows))]
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&helper_exe, fs::Permissions::from_mode(0o755));
        }

        let need_elevate = (restart_service || !dir_is_writable(target_dir)) && !currently_elevated;
        if need_elevate {
            #[cfg(target_os = "macos")]
            {
                let sh_esc = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
                let as_esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
                let mut parts = vec![sh_esc(&helper_exe.to_string_lossy())];
                for a in &args {
                    parts.push(sh_esc(a));
                }
                // 后台启动更新助手，避免阻塞当前 GUI 退出（wait_pid 需要旧进程退出）
                let sh_cmd = format!("{} >/dev/null 2>&1 &", parts.join(" "));
                let script = format!(
                    "do shell script \"{}\" with administrator privileges",
                    as_esc(&sh_cmd)
                );
                let out = Command::new("/usr/bin/osascript")
                    .args(["-e", &script])
                    .output()
                    .context("调用 macOS 管理员授权启动更新助手失败")?;
                if !out.status.success() {
                    bail!(
                        "macOS 更新授权取消或失败: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
                return Ok(());
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                Command::new("pkexec")
                    .arg(&helper_exe)
                    .args(&args)
                    .spawn()
                    .context("调用 pkexec 提权启动更新助手失败（可改用新版 .deb 安装包覆盖更新）")?;
                return Ok(());
            }
        }

        Command::new(&helper_exe)
            .args(&args)
            .spawn()
            .context("启动更新应用进程失败")?;
        Ok(())
    }
}

#[cfg(windows)]
fn spawn_windows_elevated(exe: &Path, args: &[String]) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let quote_arg = |a: &str| -> String {
        if a.contains(' ') || a.contains('\t') || a.contains('"') {
            format!("\"{}\"", a.replace('"', "\\\""))
        } else {
            a.to_string()
        }
    };
    let params = args
        .iter()
        .map(|s| quote_arg(s))
        .collect::<Vec<_>>()
        .join(" ");

    let verb: Vec<u16> = "runas\0".encode_utf16().collect();
    let file_w: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let params_w: Vec<u16> = params.encode_utf16().chain(Some(0)).collect();
    let dir_w: Vec<u16> = exe
        .parent()
        .unwrap_or(Path::new("."))
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect();

    let rc = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file_w.as_ptr()),
            PCWSTR(params_w.as_ptr()),
            PCWSTR(dir_w.as_ptr()),
            SW_HIDE,
        )
    };
    ensure!(
        (rc.0 as isize) > 32,
        "管理员授权未通过或取消（错误码 {}）",
        rc.0 as isize
    );
    Ok(())
}

/// 等待旧进程优雅退出（最长 6 秒）
fn wait_for_parent_exit(pid: u32) {
    if pid == 0 {
        return;
    }
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
        };
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
                let _ = WaitForSingleObject(h, 6_000);
                let _ = CloseHandle(h);
                return;
            }
        }
    }
    std::thread::sleep(Duration::from_millis(800));
}

/// 执行原子文件替换、系统服务无缝重启 + 健康检测自动回滚、并重新拉起新版本 GUI
pub fn run_apply_update(
    staging_dir: PathBuf,
    target_dir: PathBuf,
    wait_pid: u32,
    restart_service: bool,
    relaunch_gui: bool,
) -> Result<()> {
    wait_for_parent_exit(wait_pid);

    let bin_name = main_binary_name();
    let prev_name = prev_binary_name();
    let staged_bin = staging_dir.join(bin_name);
    ensure!(
        staged_bin.is_file(),
        "暂存目录中缺少主程序 {}",
        staged_bin.display()
    );

    let target_bin = target_dir.join(bin_name);
    let prev_bin = target_dir.join(prev_name);

    // 1. 若安装了 Windows LocalSystem 系统服务，先优雅停止服务释放所有句柄
    let mut service_was_stopped = false;
    if restart_service {
        match crate::win_service::stop_service_for_update() {
            Ok(stopped) => service_was_stopped = stopped,
            Err(e) => {
                tracing::warn!("停止 MyRemoteService 时出现异常（继续尝试原子重命名替换）: {e:#}");
            }
        }
    }

    // 2. 原子备份旧主程序 -> .prev，失败最多重试 10 次（等待句柄完全释放）
    let mut backed_up = false;
    if target_bin.exists() {
        let _ = fs::remove_file(&prev_bin);
        for attempt in 0..10 {
            match fs::rename(&target_bin, &prev_bin) {
                Ok(()) => {
                    backed_up = true;
                    break;
                }
                Err(e) if attempt < 9 => {
                    tracing::debug!("等待旧程序句柄释放 ({attempt}/10): {e}");
                    std::thread::sleep(Duration::from_millis(300));
                }
                Err(e) => {
                    if service_was_stopped {
                        let _ = crate::win_service::start_service_at_exe_and_verify(
                            &target_bin,
                            Duration::ZERO,
                        );
                    }
                    return Err(anyhow!("备份旧程序失败: {e}"));
                }
            }
        }
    }

    // 3. 写入新主程序及附属运行库/脚本
    let copy_main_res = fs::copy(&staged_bin, &target_bin).map(|_| ());
    if let Err(e) = copy_main_res {
        if backed_up {
            let _ = fs::rename(&prev_bin, &target_bin);
        }
        if service_was_stopped {
            let _ =
                crate::win_service::start_service_at_exe_and_verify(&target_bin, Duration::ZERO);
        }
        return Err(anyhow!("写入新版本主程序失败（已自动回滚旧版）: {e}"));
    }

    #[cfg(windows)]
    refresh_windows_shell_icon_cache(&target_bin);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&target_bin, fs::Permissions::from_mode(0o755));
    }

    // macOS .app Bundle 热替换后同步 Info.plist 版本号并重新做 ad-hoc 签名，否则 Apple Silicon 会因签名失效拒绝拉起
    #[cfg(target_os = "macos")]
    if let Some(app_bundle) = target_dir
        .parent()
        .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("Contents"))
        .and_then(|p| p.parent())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("app"))
    {
        let info_plist = app_bundle.join("Contents/Info.plist");
        if info_plist.is_file() {
            let new_ver = env!("CARGO_PKG_VERSION");
            for key in ["CFBundleShortVersionString", "CFBundleVersion"] {
                let _ = Command::new("/usr/libexec/PlistBuddy")
                    .args([
                        "-c",
                        &format!("Set :{key} {new_ver}"),
                        &info_plist.to_string_lossy(),
                    ])
                    .output();
            }
        }
        let _ = Command::new("/usr/bin/codesign")
            .args(["--force", "--deep", "--sign", "-", &app_bundle.to_string_lossy()])
            .output();
        // Ad-hoc 签名绑定二进制 cdhash；热替换后旧 cdhash 在 TCC 中必然失效，重置残留条目使新版可重新干净弹窗授权
        my_remote_input::macos::reset_stale_accessibility_tcc();
    }

    // 同步其余附属文件（DLL / 启动脚本等，已存在且被占用的运行库忽略错误不阻塞）
    if let Ok(entries) = fs::read_dir(&staging_dir) {
        for entry in entries.flatten() {
            let src = entry.path();
            if !src.is_file() {
                continue;
            }
            let Some(name) = src.file_name() else {
                continue;
            };
            if name == bin_name {
                continue;
            }
            let dst = target_dir.join(name);
            let _ = fs::copy(&src, &dst);
        }
    }

    // 4. 若启用了系统服务，启动新服务并做 3 秒健康存活检测；崩溃则自动回滚旧版本！
    if service_was_stopped || (restart_service && crate::win_service::query_service_state().is_installed()) {
        if let Err(e) = crate::win_service::start_service_at_exe_and_verify(
            &target_bin,
            Duration::from_secs(3),
        ) {
            tracing::error!("新版本系统服务健康校验未通过，正在自动回滚旧版本: {e:#}");
            if backed_up && prev_bin.exists() {
                let _ = crate::win_service::stop_service_for_update();
                let broken = target_dir.join("my-remote-app.broken.exe");
                let _ = fs::remove_file(&broken);
                let _ = fs::rename(&target_bin, &broken);
                let _ = fs::rename(&prev_bin, &target_bin);
                let _ = crate::win_service::start_service_at_exe_and_verify(
                    &target_bin,
                    Duration::from_secs(2),
                );
            }
            return Err(anyhow!("新版本服务启动异常，已自动回滚至上一版本: {e:#}"));
        }
    }

    // 5. 拉起新版本 GUI（Unix 提权更新助手切勿以 root 身份启动图形界面，需回落到当前桌面用户）
    if relaunch_gui {
        #[cfg(target_os = "macos")]
        {
            let app_bundle = target_dir
                .parent()
                .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("Contents"))
                .and_then(|p| p.parent())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("app"));
            let launch_target = app_bundle.unwrap_or(target_bin.as_path());
            if crate::engine::is_process_elevated() {
                if let Ok(out) = Command::new("/usr/bin/stat")
                    .args(["-f", "%Su", "/dev/console"])
                    .output()
                {
                    let user = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if !user.is_empty() && user != "root" && user != "loginwindow" {
                        let _ = Command::new("/usr/bin/su")
                            .args([
                                "-l",
                                &user,
                                "-c",
                                &format!(
                                    "open -a '{}'",
                                    launch_target.to_string_lossy().replace('\'', "'\\''")
                                ),
                            ])
                            .spawn();
                    }
                }
            } else if let Some(bundle) = app_bundle {
                let _ = Command::new("/usr/bin/open").args(["-a"]).arg(bundle).spawn();
            } else {
                let _ = Command::new(&target_bin).current_dir(&target_dir).spawn();
            }
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            if !crate::engine::is_process_elevated() {
                let _ = Command::new(&target_bin).current_dir(&target_dir).spawn();
            }
        }
        #[cfg(windows)]
        {
            let _ = Command::new(&target_bin).current_dir(&target_dir).spawn();
        }
    }

    Ok(())
}

#[cfg(windows)]
fn notify_shell_path_updated(path: &Path) {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_UPDATEITEM, SHCNF_PATHW};
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    unsafe {
        SHChangeNotify(
            SHCNE_UPDATEITEM,
            SHCNF_PATHW,
            Some(wide.as_ptr().cast()),
            None,
        );
    }
}

/// 通知 Windows 资源管理器（`explorer.exe`）刷新原地热替换后的 `.exe` 及桌面/开始菜单/任务栏快捷方式图标缓存
#[cfg(windows)]
fn refresh_windows_shell_icon_cache(exe_path: &Path) {
    use windows::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};

    notify_shell_path_updated(exe_path);

    let mut lnk_candidates = Vec::new();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        let base = PathBuf::from(appdata);
        lnk_candidates.push(
            base.join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar\my_Remote.lnk"),
        );
        lnk_candidates.push(base.join(r"Microsoft\Windows\Start Menu\Programs\my_Remote\my_Remote.lnk"));
    }
    if let Some(progdata) = std::env::var_os("ProgramData") {
        lnk_candidates.push(
            PathBuf::from(progdata)
                .join(r"Microsoft\Windows\Start Menu\Programs\my_Remote\my_Remote.lnk"),
        );
    }
    if let Some(userprofile) = std::env::var_os("USERPROFILE") {
        lnk_candidates.push(PathBuf::from(userprofile).join(r"Desktop\my_Remote.lnk"));
    }
    if let Some(public) = std::env::var_os("PUBLIC") {
        lnk_candidates.push(PathBuf::from(public).join(r"Desktop\my_Remote.lnk"));
    }
    for lnk in lnk_candidates {
        if lnk.is_file() {
            notify_shell_path_updated(&lnk);
        }
    }

    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
}

/// 程序启动后异步清理上次热更新残留的 `.prev` 旧二进制与临时解压目录（零阻塞）
pub fn schedule_post_update_cleanup() {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(4));
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let prev = dir.join(prev_binary_name());
                let had_prev = prev.is_file();
                let _ = fs::remove_file(&prev);
                let _ = fs::remove_file(dir.join("my-remote-app.broken.exe"));
                #[cfg(windows)]
                if had_prev {
                    // 以当前桌面用户令牌再次广播一次图标缓存刷新，跨越 UAC 提权助手会话隔离
                    refresh_windows_shell_icon_cache(&exe);
                }
            }
        }
        let tmp_root = std::env::temp_dir().join("my_remote_update");
        if tmp_root.is_dir() {
            // 若当前进程不是在 staging 内运行，清理所有历史暂存目录
            let cur_in_tmp = std::env::current_exe()
                .map(|p| p.starts_with(&tmp_root))
                .unwrap_or(false);
            if !cur_in_tmp {
                let _ = fs::remove_dir_all(&tmp_root);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_comparison_handles_v_prefix_and_prerelease() {
        assert!(is_newer_version("0.1.0", "0.1.1"));
        assert!(is_newer_version("0.1.0", "v0.2.0"));
        assert!(is_newer_version("0.2.0-beta.1", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("0.2.0", "0.2.0-rc.1"));
    }

    #[test]
    fn github_repo_normalization_accepts_shorthand_and_full_url() {
        assert_eq!(
            normalize_github_repo("alice/my_Remote"),
            Some("alice/my_Remote".to_string())
        );
        assert_eq!(
            normalize_github_repo("https://github.com/alice/my_Remote.git/"),
            Some("alice/my_Remote".to_string())
        );
        assert_eq!(normalize_github_repo("invalid-repo"), None);
        assert_eq!(normalize_github_repo("a/b/c"), None);
    }

    #[test]
    fn candidate_urls_prioritize_mirror_with_direct_fallback() {
        let direct = "https://github.com/alice/my_Remote/releases/latest/download/latest.json";
        assert_eq!(build_candidate_urls(direct, ""), vec![direct.to_string()]);
        assert_eq!(
            build_candidate_urls(direct, "https://gh-proxy.com"),
            vec![
                format!("https://gh-proxy.com/{direct}"),
                direct.to_string()
            ]
        );
    }

    #[test]
    fn ed25519_keygen_sign_and_tamper_rejection() {
        let (priv_b64, pub_b64) = generate_signing_keypair().unwrap();
        assert_eq!(derive_public_key_b64(&priv_b64).unwrap(), pub_b64);

        let mut asset = PlatformAsset {
            asset: "my-remote-win-x64.zip".to_string(),
            url: "https://github.com/alice/my_Remote/releases/download/v0.2.0/my-remote-win-x64.zip"
                .to_string(),
            sha256: "a".repeat(64),
            size: 16_000_000,
            signature: None,
        };
        let sig = sign_asset(&priv_b64, "0.2.0", "windows-x86_64", &asset).unwrap();
        asset.signature = Some(sig);

        // 正确版本/平台/哈希校验通过
        verify_asset_signature(&pub_b64, "0.2.0", "windows-x86_64", &asset).unwrap();

        // 篡改版本号（防降级）或平台名或 SHA-256 必须立即拒绝
        assert!(verify_asset_signature(&pub_b64, "0.1.9", "windows-x86_64", &asset).is_err());
        assert!(verify_asset_signature(&pub_b64, "0.2.0", "linux-x86_64", &asset).is_err());
        let mut tampered = asset.clone();
        tampered.sha256 = "b".repeat(64);
        assert!(verify_asset_signature(&pub_b64, "0.2.0", "windows-x86_64", &tampered).is_err());
    }
}
