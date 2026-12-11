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

/// 返回编译期锁定的官方 GitHub 仓库（不受低权限用户配置影响，供 root/SYSTEM 守护服务独立验签）。
pub(crate) fn official_github_repo() -> String {
    BUILD_GITHUB_REPO
        .and_then(normalize_github_repo)
        .or_else(|| normalize_github_repo(DEFAULT_GITHUB_REPO))
        .unwrap_or_else(|| DEFAULT_GITHUB_REPO.to_string())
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

/// 由高权限守护服务直接通过 HTTPS（TLS 证书校验）向官方 GitHub Releases 拉取权威 `latest.json`，
/// 绝不经过外部镜像篡改源，附带短重试以应对偶发 TLS 抖动。
pub(crate) async fn fetch_official_manifest_direct(repo: &str) -> Result<ReleaseManifest> {
    let clean_repo =
        normalize_github_repo(repo).ok_or_else(|| anyhow!("无效的官方 GitHub 仓库: {repo}"))?;
    let url = format!("https://github.com/{clean_repo}/releases/latest/download/latest.json");
    let client = build_http_client(15)?;

    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..3 {
        match client.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => match resp.json::<ReleaseManifest>().await {
                Ok(m) => return Ok(m),
                Err(e) => last_err = Some(anyhow!("解析官方 latest.json 失败: {e}")),
            },
            Ok(resp) => {
                last_err = Some(anyhow!(
                    "直连官方更新清单返回 HTTP {} ({url})",
                    resp.status()
                ));
            }
            Err(e) => {
                last_err = Some(anyhow!("直连官方更新清单失败 ({url}): {e}"));
            }
        }
        if attempt < 2 {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("无法直连官方 GitHub Releases 清单")))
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

    let clean_ver = validate_safe_version_component(&manifest.version)?;
    Ok(Some(AvailableUpdate {
        version: clean_ver.clone(),
        protocol_version: manifest.protocol_version,
        pub_date: manifest.pub_date,
        notes: manifest.notes,
        platform_key,
        asset,
        release_page_url: format!("https://github.com/{clean_repo}/releases/tag/v{clean_ver}"),
        signature_enforced,
    }))
}

/// 已完成验签并安全解压到本次专属临时目录的更新载荷
#[derive(Debug, Clone)]
pub struct StagedUpdate {
    /// 本次更新专属创建的临时根目录（仅清理该目录，绝不碰其他目录）
    pub run_dir: PathBuf,
    /// 原始已校验压缩包路径（供 root/SYSTEM 守护服务独立拷贝、复核 SHA-256 并亲自解压，彻底防 TOCTOU）
    pub archive_path: PathBuf,
    /// 解压后包含新主程序的目录（位于 `run_dir` 内）
    pub staging_dir: PathBuf,
    /// 已校验主程序二进制的 SHA-256（供提权助手在复制落盘后复核，彻底防 TOCTOU）
    pub binary_sha256: String,
    /// 经严格白名单校验后的目标版本号
    pub version: String,
    /// 目标平台键名（如 `macos-aarch64` / `windows-x86_64`）
    pub platform_key: String,
    /// 清单资产元数据（含官方 SHA-256、体积与可选 Ed25519 签名）
    pub asset: PlatformAsset,
}

pub(crate) fn validate_safe_version_component(version: &str) -> Result<String> {
    let clean = version.trim().trim_start_matches(['v', 'V']);
    ensure!(
        !clean.is_empty() && clean.len() <= 64,
        "更新版本号长度无效: {:?}",
        version
    );
    ensure!(
        !clean.contains("..")
            && !clean.contains('/')
            && !clean.contains('\\')
            && !clean.contains(':')
            && clean
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')),
        "更新版本号包含非法路径字符: {:?}",
        version
    );
    Ok(clean.to_string())
}

fn update_temp_root_dir() -> PathBuf {
    std::env::temp_dir().join("my_remote_update")
}

/// 在 `parent` 下原子创建一个全新、不可预测的专属子目录（拒绝复用或删除已存在的同名路径/符号链接）
pub(crate) fn create_unique_temp_dir(parent: &Path, prefix: &str) -> Result<PathBuf> {
    if let Ok(meta) = fs::symlink_metadata(parent) {
        ensure!(
            !meta.file_type().is_symlink() && meta.is_dir(),
            "更新临时根目录异常（存在符号链接或非目录）: {}",
            parent.display()
        );
    } else {
        fs::create_dir_all(parent).context("创建更新临时根目录失败")?;
    }

    for _ in 0..32 {
        let candidate = parent.join(format!(
            "{prefix}-{}-{:016x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        let mut builder = fs::DirBuilder::new();
        builder.recursive(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        match builder.create(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(e).with_context(|| {
                    format!("创建本次专属更新临时目录失败: {}", candidate.display())
                });
            }
        }
    }
    bail!("无法创建唯一的更新临时目录")
}

/// 仅校验并清理位于 `temp_dir()/my_remote_update/` 或 `<service_data_dir>/update_staging/` 下的单次专属子目录（防符号链接与路径穿越）
pub(crate) fn is_safe_cleanup_subdir(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !(name.starts_with('v') || name.starts_with("backup-")) || !name.contains('-') {
        return false;
    }
    let Ok(canon_parent) = dir.parent().map(fs::canonicalize).unwrap_or_else(|| {
        Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing parent",
        ))
    }) else {
        return false;
    };
    let allowed_roots = [
        update_temp_root_dir(),
        crate::config::AppConfig::service_update_staging_root(),
    ];
    allowed_roots
        .iter()
        .filter_map(|r| fs::canonicalize(r).ok())
        .any(|canon_root| canon_parent == canon_root)
}

pub(crate) fn remove_owned_temp_dir(dir: &Path) {
    if is_safe_cleanup_subdir(dir) {
        let _ = fs::remove_dir_all(dir);
    }
}

pub(crate) struct ScopedOwnedTempDir(Option<PathBuf>);

impl ScopedOwnedTempDir {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    pub(crate) fn disarm(&mut self) -> PathBuf {
        self.0.take().expect("ScopedOwnedTempDir already disarmed")
    }
}

impl Drop for ScopedOwnedTempDir {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            remove_owned_temp_dir(&dir);
        }
    }
}

pub(crate) fn sha256_file_hex(path: &Path) -> Result<String> {
    let mut f = File::open(path).with_context(|| format!("读取文件校验哈希失败: {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// 下载安装包并执行完整 SHA-256 + Ed25519 验签 + 安全解压到本次专属创建的临时暂存目录
pub async fn download_and_stage_update<F>(
    update: &AvailableUpdate,
    mirror_prefix: &str,
    on_progress: F,
) -> Result<StagedUpdate>
where
    F: Fn(u64, u64) + Send + Sync,
{
    let clean_ver = validate_safe_version_component(&update.version)?;

    // 下载前再次复核签名（若嵌入公钥）
    if let Some(pubkey) = embedded_signing_pubkey() {
        verify_asset_signature(&pubkey, &update.version, &update.platform_key, &update.asset)?;
    }

    // 每次更新独立创建一个全新随机目录，严禁对可预测共享目录执行 remove_dir_all，
    // 失败时仅清理本次自己创建的目录，彻底杜绝符号链接/越界删除风险。
    let base_tmp = create_unique_temp_dir(&update_temp_root_dir(), &format!("v{clean_ver}"))?;
    let mut cleanup_guard = ScopedOwnedTempDir::new(base_tmp.clone());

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
    let binary_sha256 = sha256_file_hex(&staged_bin)?;
    let run_dir = cleanup_guard.disarm();
    Ok(StagedUpdate {
        run_dir,
        archive_path: pkg_path,
        staging_dir: real_staging_root,
        binary_sha256,
        version: clean_ver,
        platform_key: update.platform_key.clone(),
        asset: update.asset.clone(),
    })
}

pub(crate) fn main_binary_name() -> &'static str {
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

pub(crate) fn find_staged_binary(root: &Path, bin_name: &str) -> Option<PathBuf> {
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

pub(crate) fn verify_staged_binary_header(path: &Path) -> Result<()> {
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
pub(crate) fn extract_archive_safely(archive: &Path, dest: &Path) -> Result<()> {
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
pub(crate) fn extract_archive_safely(archive: &Path, dest: &Path) -> Result<()> {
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

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_apply_update_args(
    staging_dir: &Path,
    target_dir: &Path,
    wait_pid: u32,
    binary_sha256: &str,
    version: &str,
    cleanup_dir: &Path,
    restart_service: bool,
    relaunch_gui: bool,
) -> Result<Vec<String>> {
    let clean_ver = validate_safe_version_component(version)?;
    let mut args = vec![
        "apply-update".to_string(),
        "--staging".to_string(),
        staging_dir.to_string_lossy().to_string(),
        "--target-dir".to_string(),
        target_dir.to_string_lossy().to_string(),
        "--wait-pid".to_string(),
        wait_pid.to_string(),
        "--expected-bin-sha256".to_string(),
        binary_sha256.to_string(),
        "--new-version".to_string(),
        clean_ver,
        "--cleanup-dir".to_string(),
        cleanup_dir.to_string_lossy().to_string(),
    ];
    if restart_service {
        args.push("--restart-service".to_string());
    }
    if relaunch_gui {
        args.push("--relaunch-gui".to_string());
    }
    Ok(args)
}

/// 使用**当前已安装的可信主程序**（而非临时目录内刚解压的程序）启动原子更新助手，
/// 并在需要重启系统服务或目标安装目录不可写时仅对已安装的可信二进制发起一次提权；
/// 同时传入主程序 SHA-256 与本次专属临时目录，在复制到受保护目标目录后二次验签彻底防 TOCTOU。
pub fn launch_apply_update_helper(
    staged: &StagedUpdate,
    restart_service: bool,
    relaunch_gui: bool,
    currently_elevated: bool,
) -> Result<()> {
    let cur_exe = std::env::current_exe().context("无法获取当前程序路径")?;
    let target_dir = cur_exe
        .parent()
        .ok_or_else(|| anyhow!("无法定位程序安装目录"))?;
    let staged_bin = staged.staging_dir.join(main_binary_name());
    ensure!(staged_bin.is_file(), "暂存目录缺少新版主程序");
    let pid = std::process::id();
    let args = build_apply_update_args(
        &staged.staging_dir,
        target_dir,
        pid,
        &staged.binary_sha256,
        &staged.version,
        &staged.run_dir,
        restart_service,
        relaunch_gui,
    )?;

    #[cfg(windows)]
    {
        let need_uac = (restart_service || !dir_is_writable(target_dir)) && !currently_elevated;
        if need_uac {
            spawn_windows_elevated(&cur_exe, &args)?;
        } else {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            Command::new(&cur_exe)
                .creation_flags(CREATE_NO_WINDOW)
                .args(&args)
                .spawn()
                .context("启动更新应用进程失败")?;
        }
        return Ok(());
    }

    #[cfg(not(windows))]
    {
        let need_elevate = (restart_service || !dir_is_writable(target_dir)) && !currently_elevated;
        if need_elevate {
            #[cfg(target_os = "macos")]
            {
                let sh_esc = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
                let as_esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
                let mut parts = vec![sh_esc(&cur_exe.to_string_lossy())];
                for a in &args {
                    parts.push(sh_esc(a));
                }
                // 后台启动可信已安装程序执行更新，避免阻塞当前 GUI 退出（wait_pid 需要旧进程退出）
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
                    .arg(&cur_exe)
                    .args(&args)
                    .spawn()
                    .context("调用 pkexec 提权启动更新助手失败（可改用新版 .deb 安装包覆盖更新）")?;
                return Ok(());
            }
        }

        Command::new(&cur_exe)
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
    #[cfg(unix)]
    {
        let deadline = std::time::Instant::now() + Duration::from_secs(6);
        while std::time::Instant::now() < deadline {
            let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ESRCH) {
                    std::thread::sleep(Duration::from_millis(120));
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        return;
    }
    #[cfg(not(any(windows, unix)))]
    std::thread::sleep(Duration::from_millis(800));
}

/// 执行原子文件替换、落盘后 SHA-256 复核、系统服务无缝重启 + 健康检测自动回滚、并重新拉起新版本 GUI
#[allow(clippy::too_many_arguments)]
pub fn run_apply_update(
    staging_dir: PathBuf,
    target_dir: PathBuf,
    wait_pid: u32,
    restart_service: bool,
    relaunch_gui: bool,
    expected_bin_sha256: Option<String>,
    new_version: Option<String>,
    cleanup_dir: Option<PathBuf>,
) -> Result<()> {
    // 提权执行时严格限制目标目录必须是当前已安装程序所在目录，防止恶意构造 --target-dir 覆盖任意系统目录
    if let Ok(cur_exe) = std::env::current_exe() {
        if let Some(cur_dir) = cur_exe.parent() {
            let cur_in_tmp = cur_exe.starts_with(update_temp_root_dir());
            if !cur_in_tmp {
                if let (Ok(c_cur), Ok(c_tgt)) =
                    (fs::canonicalize(cur_dir), fs::canonicalize(&target_dir))
                {
                    ensure!(
                        c_cur == c_tgt,
                        "拒绝将更新应用到非本程序安装目录: {}",
                        target_dir.display()
                    );
                }
            }
        }
    }

    if let Some(ref expected) = expected_bin_sha256 {
        ensure!(
            expected.len() == 64 && expected.bytes().all(|b| b.is_ascii_hexdigit()),
            "更新参数中的主程序 SHA-256 格式无效"
        );
    }
    let validated_new_ver = match new_version {
        Some(ref v) => Some(validate_safe_version_component(v)?),
        None => None,
    };

    wait_for_parent_exit(wait_pid);

    let bin_name = main_binary_name();
    let prev_name = prev_binary_name();
    let staged_bin = staging_dir.join(bin_name);
    ensure!(
        staged_bin.is_file(),
        "暂存目录中缺少主程序 {}",
        staged_bin.display()
    );

    let macos_app_bundle = detect_macos_app_bundle(&target_dir);
    let target_bin = target_dir.join(bin_name);
    // macOS .app Bundle 的 Contents/MacOS 目录严禁混入 .prev / .broken / .sh / .txt 等非签名附属文件，
    // 否则会破坏 Sealed Resources 导致 codesign 校验失败并使 TCC 权限失效；且备份目录采用本次专属随机 0700 目录！
    let mut macos_backup_guard: Option<ScopedOwnedTempDir> = None;
    let backup_dir = if macos_app_bundle.is_some() {
        let d = create_unique_temp_dir(&update_temp_root_dir(), "backup")?;
        macos_backup_guard = Some(ScopedOwnedTempDir::new(d.clone()));
        d
    } else {
        target_dir.clone()
    };
    let mut prev_bin = backup_dir.join(prev_name);

    // 1. 若安装了系统守护服务，先优雅停止服务释放所有句柄
    let mut service_was_stopped = false;
    if restart_service {
        match crate::service::stop_service_for_update() {
            Ok(stopped) => service_was_stopped = stopped,
            Err(e) => {
                tracing::warn!("停止系统守护服务时出现异常（继续尝试原子重命名替换）: {e:#}");
            }
        }
    }

    // 2. 原子备份旧主程序 -> .prev（Windows 上即使当前进程就是已安装主程序本身，NTFS 也允许原地 rename；
    //    若上次残留的 .prev 仍被锁定，自动改用独立后缀确保重命名成功）
    let mut backed_up = false;
    if target_bin.exists() {
        if prev_bin.exists() && fs::remove_file(&prev_bin).is_err() {
            #[cfg(windows)]
            let fallback_prev = format!("my-remote-app.prev.{}.exe", std::process::id());
            #[cfg(not(windows))]
            let fallback_prev = format!("my-remote-app.prev.{}", std::process::id());
            prev_bin = backup_dir.join(fallback_prev);
        }
        for attempt in 0..10 {
            let move_res = fs::rename(&target_bin, &prev_bin).or_else(|_| {
                fs::copy(&target_bin, &prev_bin)?;
                fs::remove_file(&target_bin)
            });
            match move_res {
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
                        let _ = crate::service::start_service_at_exe_and_verify(
                            &target_bin,
                            Duration::ZERO,
                        );
                    }
                    return Err(anyhow!("备份旧程序失败: {e}"));
                }
            }
        }
    }

    // 3. 写入新主程序并在受保护的安装目录内二次校验文件头与 SHA-256（彻底消除暂存区 TOCTOU 风险）
    let copy_and_verify = fs::copy(&staged_bin, &target_bin)
        .map_err(anyhow::Error::from)
        .and_then(|_| verify_staged_binary_header(&target_bin))
        .and_then(|_| {
            if let Some(ref expected) = expected_bin_sha256 {
                let actual = sha256_file_hex(&target_bin)?;
                ensure!(
                    actual.eq_ignore_ascii_case(expected),
                    "新版主程序落盘后 SHA-256 校验不匹配（期望 {expected}，实际 {actual}）"
                );
            }
            Ok(())
        });
    if let Err(e) = copy_and_verify {
        let _ = fs::remove_file(&target_bin);
        if backed_up {
            let _ = fs::rename(&prev_bin, &target_bin).or_else(|_| {
                fs::copy(&prev_bin, &target_bin).map(|_| ())
            });
        }
        if service_was_stopped {
            let _ =
                crate::service::start_service_at_exe_and_verify(&target_bin, Duration::ZERO);
        }
        return Err(anyhow!("写入或校验新版本主程序失败（已自动回滚旧版）: {e:#}"));
    }

    #[cfg(windows)]
    refresh_windows_shell_icon_cache(&target_bin);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&target_bin, fs::Permissions::from_mode(0o755));
    }

    // 同步其余附属文件（仅适用于便携目录模式；macOS .app Bundle 严禁向 Contents/MacOS 写入脚本或说明文本！）
    if macos_app_bundle.is_none() {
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
    }

    // macOS .app Bundle 热替换后：清理历史残留杂项、同步 Info.plist 版本号，并使用本机持久代码签名证书签名，
    // 确保 Designated Requirement 恒定为 `identifier "io.github.l1ear.my-remote" and certificate root = H"..."`，
    // 使「屏幕录制」与「辅助功能」TCC 授权在后续所有版本升级中永久保留，无需删除重授！
    #[cfg(target_os = "macos")]
    if let Some(app_bundle) = &macos_app_bundle {
        let info_plist = app_bundle.join("Contents/Info.plist");
        if info_plist.is_file() {
            let new_ver = validated_new_ver
                .as_deref()
                .unwrap_or(env!("CARGO_PKG_VERSION"));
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
        if let Err(e) = sign_macos_app_bundle(app_bundle) {
            tracing::warn!("macOS 持久证书签名异常，回退 ad-hoc 签名兜底: {e:#}");
            let _ = Command::new("/usr/bin/codesign")
                .args(["--force", "--deep", "--sign", "-", &app_bundle.to_string_lossy()])
                .output();
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = &validated_new_ver;

    // 4. 若启用了系统服务，启动新服务并做 3 秒健康存活检测；崩溃则自动回滚旧版本！
    if service_was_stopped || (restart_service && crate::service::query_service_state().is_installed()) {
        if let Err(e) = crate::service::start_service_at_exe_and_verify(
            &target_bin,
            Duration::from_secs(3),
        ) {
            tracing::error!("新版本系统服务健康校验未通过，正在自动回滚旧版本: {e:#}");
            if backed_up && prev_bin.exists() {
                let _ = crate::service::stop_service_for_update();
                let broken = backup_dir.join("my-remote-app.broken.exe");
                let _ = fs::remove_file(&broken);
                let _ = fs::rename(&target_bin, &broken);
                let _ = fs::rename(&prev_bin, &target_bin).or_else(|_| {
                    fs::copy(&prev_bin, &target_bin).map(|_| ())
                });
                #[cfg(target_os = "macos")]
                if let Some(app_bundle) = &macos_app_bundle {
                    let _ = sign_macos_app_bundle(app_bundle);
                }
                let _ = crate::service::start_service_at_exe_and_verify(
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
                // 优先通过 `/bin/launchctl asuser <uid> /usr/bin/open -a <bundle>` 在当前桌面用户的
                // Aqua GUI bootstrap 会话中拉起新版 App（在 root LaunchDaemon 上下文中 100% 稳定），
                // 失败时再回退 `su -l <user> -c "open -a ..."`。
                let mut launched = false;
                if let Ok(out) = Command::new("/usr/bin/stat")
                    .args(["-f", "%u", "/dev/console"])
                    .output()
                {
                    let uid_str = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    if let Ok(uid) = uid_str.parse::<u32>() {
                        if uid != 0 {
                            if let Ok(st) = Command::new("/bin/launchctl")
                                .args(["asuser", &uid_str, "/usr/bin/open", "-a"])
                                .arg(launch_target)
                                .status()
                            {
                                if st.success() {
                                    launched = true;
                                }
                            }
                        }
                    }
                }
                if !launched {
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
            spawn_unelevated_gui(&target_bin, &target_dir);
        }
    }

    // 6. 仅清理本次更新专属创建的临时目录（绝不扫描或删除其他无关目录）
    if let Some(dir) = cleanup_dir {
        remove_owned_temp_dir(&dir);
    }
    drop(macos_backup_guard);
    #[cfg(target_os = "macos")]
    crate::service::cleanup_updater_plist_on_exit();

    Ok(())
}

#[cfg(windows)]
fn is_windows_session_zero() -> bool {
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::GetCurrentProcessId;
    let mut sid = 0u32;
    unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut sid).is_ok() && sid == 0 }
}

#[cfg(windows)]
fn spawn_unelevated_gui(target_bin: &Path, target_dir: &Path) {
    if crate::engine::is_process_elevated() {
        match try_spawn_via_explorer_shell_token(target_bin, target_dir, &["--no-deelevate"]) {
            Ok(true) => {
                tracing::info!(
                    exe = %target_bin.display(),
                    "已通过桌面 Shell 降权令牌拉起新版 GUI（Medium IL）"
                );
                return;
            }
            Ok(false) => {
                tracing::info!(
                    "桌面 Explorer 本身处于提权状态（UAC 已关闭或内置管理员），沿用当前令牌启动 GUI"
                );
            }
            Err(e) => {
                tracing::warn!(
                    "降权拉起新版 GUI 失败，回退常规启动（可能导致低权限截图软件全局热键受 UIPI 隔离）: {e:#}"
                );
            }
        }
        // 若当前在 Session 0（LocalSystem 无人值守守护服务），切勿回退在不可见的 Session 0 中拉起僵尸 GUI
        if is_windows_session_zero() {
            tracing::info!("当前处于 Session 0 且无活跃交互桌面会话，跳过重拉起 GUI");
            return;
        }
    }
    let _ = Command::new(target_bin).current_dir(target_dir).spawn();
}

/// Windows GUI 启动自愈降权：
/// 若当前 GUI 进程被旧版本更新助手、旧版安装器或管理员终端以 High IL 提权拉起，
/// 则自动借用同会话 `explorer.exe` 的普通用户主令牌（Medium IL）重新拉起自身并退出当前高权限外壳，
/// 彻底避免 Windows UIPI 屏蔽 PixPin / Snipaste 等普通权限截图软件的 `F1` 全局热键。
///
/// 返回 `true` 表示已成功拉起降权子进程，调用方应立即退出；返回 `false` 表示无需或无法降权，继续正常启动。
#[cfg(windows)]
pub fn try_relaunch_gui_unelevated(minimized: bool) -> bool {
    if !crate::engine::is_process_elevated() {
        return false;
    }
    let Ok(cur_exe) = std::env::current_exe() else {
        return false;
    };
    let work_dir = cur_exe
        .parent()
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let mut args = vec!["--no-deelevate"];
    if minimized {
        args.push("--minimized");
    }
    match try_spawn_via_explorer_shell_token(&cur_exe, &work_dir, &args) {
        Ok(true) => {
            tracing::info!(
                exe = %cur_exe.display(),
                minimized,
                "检测到 GUI 以管理员高权限启动，已借用桌面 Shell 令牌降权重启为 Medium IL"
            );
            true
        }
        Ok(false) => false,
        Err(e) => {
            tracing::warn!(
                "GUI 启动自愈降权失败，继续在当前进程运行（可能导致低权限截图热键受 UIPI 隔离）: {e:#}"
            );
            false
        }
    }
}

#[cfg(windows)]
fn format_windows_command_line(exe: &Path, extra_args: &[&str]) -> String {
    let mut cmd = format!("\"{}\"", exe.to_string_lossy());
    for arg in extra_args {
        cmd.push(' ');
        if arg.contains(' ') || arg.contains('\t') || arg.contains('"') {
            cmd.push('"');
            cmd.push_str(&arg.replace('"', "\\\""));
            cmd.push('"');
        } else {
            cmd.push_str(arg);
        }
    }
    cmd
}

/// 查找当前交互会话（若自身处于 Session 0 SYSTEM 服务上下文，则瞄准当前活跃控制台会话）内的 `explorer.exe` 进程 PID。
#[cfg(windows)]
fn find_session_explorer_pid() -> Option<(u32, bool)> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::RemoteDesktop::{
        ProcessIdToSessionId, WTSGetActiveConsoleSessionId,
    };
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};

    struct SnapGuard(HANDLE);
    impl Drop for SnapGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    unsafe {
        let mut my_session = 0u32;
        if ProcessIdToSessionId(GetCurrentProcessId(), &mut my_session).is_err() {
            return None;
        }
        let from_session_zero = my_session == 0;

        if !from_session_zero {
            let shell_hwnd = GetShellWindow();
            if !shell_hwnd.0.is_null() {
                let mut shell_pid = 0u32;
                GetWindowThreadProcessId(shell_hwnd, Some(&mut shell_pid));
                if shell_pid != 0 {
                    return Some((shell_pid, false));
                }
            }
        }

        let target_session = if from_session_zero {
            let active = WTSGetActiveConsoleSessionId();
            if active == 0xFFFF_FFFF {
                return None;
            }
            active
        } else {
            my_session
        };

        let Ok(snap_raw) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return None;
        };
        let snap = SnapGuard(snap_raw);
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap.0, &mut entry).is_err() {
            return None;
        }
        loop {
            let name_len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..name_len]);
            if name.eq_ignore_ascii_case("explorer.exe") {
                let mut proc_session = 0u32;
                if ProcessIdToSessionId(entry.th32ProcessID, &mut proc_session).is_ok()
                    && proc_session == target_session
                {
                    return Some((entry.th32ProcessID, from_session_zero));
                }
            }
            if Process32NextW(snap.0, &mut entry).is_err() {
                break;
            }
        }
    }
    None
}

/// 从提权进程（含 Session 0 LocalSystem 守护服务）中借用目标交互会话桌面 `explorer.exe` 的普通用户主令牌（Medium IL）启动目标进程，
/// 既支持从 Session 0 跨会话精准拉起桌面 GUI，又防止主工作台继承管理员权限（High IL）导致 Windows UIPI 拦截全局热键。
///
/// 返回 `Ok(true)` 表示已使用非提权令牌成功拉起子进程；
/// 返回 `Ok(false)` 表示同会话桌面 `explorer.exe` 本身亦处于提权状态（例如 UAC 已关闭），无需降权。
#[cfg(windows)]
fn try_spawn_via_explorer_shell_token(
    target_bin: &Path,
    target_dir: &Path,
    extra_args: &[&str],
) -> Result<bool> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        DuplicateTokenEx, GetTokenInformation, SecurityImpersonation, TokenElevation, TokenPrimary,
        TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_SESSIONID, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
        TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{
        CreateProcessAsUserW, CreateProcessWithTokenW, OpenProcess, OpenProcessToken,
        LOGON_WITH_PROFILE, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
        PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
    };

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    let (shell_pid, from_session_zero) = find_session_explorer_pid()
        .ok_or_else(|| anyhow!("当前活跃桌面会话未找到 explorer.exe 进程"))?;

    let exe_wide: Vec<u16> = target_bin.as_os_str().encode_wide().chain(Some(0)).collect();
    let dir_wide: Vec<u16> = target_dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let cmd_str = format_windows_command_line(target_bin, extra_args);
    let mut cmd_wide: Vec<u16> = cmd_str.encode_utf16().chain(Some(0)).collect();
    let mut desktop_wide: Vec<u16> = "winsta0\\default\0".encode_utf16().collect();

    unsafe {
        let shell_proc = HandleGuard(
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, shell_pid)
                .context("OpenProcess(explorer.exe) 失败")?,
        );

        let mut raw_shell_token = HANDLE::default();
        OpenProcessToken(
            shell_proc.0,
            TOKEN_DUPLICATE | TOKEN_QUERY,
            &mut raw_shell_token,
        )
        .context("OpenProcessToken(explorer.exe) 失败")?;
        let shell_token = HandleGuard(raw_shell_token);

        // 非 Session 0 场景下若 explorer.exe 本身已是提权状态（UAC 关闭 / 内置 Administrator），直接跳过降权避免无意义重启；
        // 若当前在 Session 0（LocalSystem 守护服务），则必须切入交互会话令牌，绝不可回落到不可见的 Session 0！
        if !from_session_zero {
            let mut elevation = TOKEN_ELEVATION::default();
            let mut ret_len = 0u32;
            if GetTokenInformation(
                shell_token.0,
                TokenElevation,
                Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            )
            .is_ok()
                && elevation.TokenIsElevated != 0
            {
                return Ok(false);
            }
        }

        let mut raw_primary_token = HANDLE::default();
        DuplicateTokenEx(
            shell_token.0,
            TOKEN_ASSIGN_PRIMARY
                | TOKEN_DUPLICATE
                | TOKEN_QUERY
                | TOKEN_ADJUST_DEFAULT
                | TOKEN_ADJUST_SESSIONID,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut raw_primary_token,
        )
        .context("DuplicateTokenEx 失败")?;
        let primary_token = HandleGuard(raw_primary_token);

        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            lpDesktop: if from_session_zero {
                PWSTR(desktop_wide.as_mut_ptr())
            } else {
                PWSTR::null()
            },
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        let res = CreateProcessWithTokenW(
            primary_token.0,
            LOGON_WITH_PROFILE,
            PCWSTR(exe_wide.as_ptr()),
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            PROCESS_CREATION_FLAGS(0),
            None,
            PCWSTR(dir_wide.as_ptr()),
            &si,
            &mut pi,
        );
        if let Err(token_err) = res {
            if from_session_zero {
                // 若 Secondary Logon 服务被禁用，Session 0 LocalSystem 回退使用 CreateProcessAsUserW 跨会话拉起
                let mut cmd_wide_fallback: Vec<u16> =
                    cmd_str.encode_utf16().chain(Some(0)).collect();
                CreateProcessAsUserW(
                    Some(primary_token.0),
                    PCWSTR(exe_wide.as_ptr()),
                    Some(PWSTR(cmd_wide_fallback.as_mut_ptr())),
                    None,
                    None,
                    false,
                    PROCESS_CREATION_FLAGS(0),
                    None,
                    PCWSTR(dir_wide.as_ptr()),
                    &si,
                    &mut pi,
                )
                .with_context(|| {
                    format!(
                        "CreateProcessWithTokenW ({token_err}) 与 CreateProcessAsUserW 跨会话启动 GUI 均失败"
                    )
                })?;
            } else {
                return Err(token_err).context("CreateProcessWithTokenW 失败");
            }
        }
        let _proc_guard = HandleGuard(pi.hProcess);
        let _thread_guard = HandleGuard(pi.hThread);
    }

    Ok(true)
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

fn detect_macos_app_bundle(target_dir: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        target_dir
            .parent()
            .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("Contents"))
            .and_then(|p| p.parent())
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("app"))
            .map(Path::to_path_buf)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = target_dir;
        None
    }
}

#[cfg(target_os = "macos")]
fn default_macos_codesign_store_dir() -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let sys_store = crate::config::AppConfig::service_data_dir().join("codesign");
    let sys_p12 = sys_store.join("identity.p12");
    if sys_p12.is_file() && File::open(&sys_p12).is_ok() {
        return sys_store;
    }
    if fs::create_dir_all(&sys_store).is_ok() && dir_is_writable(&sys_store) {
        if crate::engine::is_process_elevated() {
            let _ = Command::new("/usr/sbin/chown")
                .args(["root:admin", &sys_store.to_string_lossy()])
                .status();
        }
        let _ = fs::set_permissions(&sys_store, fs::Permissions::from_mode(0o770));
        return sys_store;
    }

    let user_base = std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join("Library/Application Support/my_Remote/codesign"))
        .unwrap_or_else(|| std::env::temp_dir().join("my_remote_codesign"));
    let _ = fs::create_dir_all(&user_base);
    let _ = fs::set_permissions(&user_base, fs::Permissions::from_mode(0o700));
    user_base
}

/// 清理 `*.app/Contents/MacOS` 目录下由旧版便携包误拷入的脚本/文本/备份残留，
/// 并使用本机持久自签名代码签名证书对 `.app` Bundle 执行完整签名与校验：
/// - 签名后的 Designated Requirement 固定为 `identifier "io.github.l1ear.my-remote" and certificate root = H"<SHA1>"`，
///   不再绑定随每次编译变化的 `cdhash`，后续任意自动更新或重装 `.pkg` 均 100% 保留「屏幕录制」与「辅助功能」授权；
/// - 仅在本机首次从旧版 `ad-hoc` 迁移至持久证书时执行一次性旧残留 TCC 清理（彻底免除手动去系统设置删除旧条目的麻烦）。
#[cfg(target_os = "macos")]
pub fn sign_macos_app_bundle(app_bundle: &Path) -> Result<()> {
    let store_dir = default_macos_codesign_store_dir();
    sign_macos_app_bundle_with_store(app_bundle, &store_dir, true).map(|_| ())
}

#[cfg(not(target_os = "macos"))]
pub fn sign_macos_app_bundle(app_bundle: &Path) -> Result<()> {
    let _ = app_bundle;
    Ok(())
}

#[cfg(target_os = "macos")]
fn sanitize_macos_bundle_macos_dir(app_bundle: &Path) {
    let macos_dir = app_bundle.join("Contents/MacOS");
    let Ok(entries) = fs::read_dir(&macos_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let is_stray = matches!(
            name,
            "README_DEPLOY.txt"
                | "run_mesh_unix.sh"
                | "my-remote-app.prev"
                | "my-remote-app.broken.exe"
                | ".DS_Store"
        ) || name.ends_with(".txt")
            || name.ends_with(".sh")
            || name.ends_with(".prev");
        if is_stray {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(target_os = "macos")]
fn ensure_macos_codesign_identity(store_dir: &Path) -> Result<(PathBuf, PathBuf, String)> {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(store_dir)
        .with_context(|| format!("创建代码签名证书目录失败: {}", store_dir.display()))?;
    let store_dir_buf = fs::canonicalize(store_dir).unwrap_or_else(|_| store_dir.to_path_buf());
    let store_dir = store_dir_buf.as_path();
    let p12_path = store_dir.join("identity.p12");
    let cert_path = store_dir.join("cert.pem");
    let pass_path = store_dir.join("passphrase.secret");

    if !p12_path.is_file() || !cert_path.is_file() || !pass_path.is_file() {
        let passphrase = format!("{:032x}{:032x}", rand::random::<u128>(), rand::random::<u128>());
        fs::write(&pass_path, passphrase.as_bytes()).context("写入签名密钥口令文件失败")?;
        let _ = fs::set_permissions(&pass_path, fs::Permissions::from_mode(0o660));

        let cnf_path = store_dir.join(format!("openssl_{}.cnf", std::process::id()));
        let key_path = store_dir.join(format!("key_{}.pem", std::process::id()));
        let openssl_cnf = "\
[req]\n\
distinguished_name = dn\n\
x509_extensions = v3_cs\n\
prompt = no\n\
\n\
[dn]\n\
CN = Lucidesk Local Code Signing\n\
O = Lucidesk\n\
\n\
[v3_cs]\n\
basicConstraints = critical,CA:FALSE\n\
keyUsage = critical,digitalSignature\n\
extendedKeyUsage = critical,codeSigning\n\
subjectKeyIdentifier = hash\n\
authorityKeyIdentifier = keyid:always,issuer\n";
        fs::write(&cnf_path, openssl_cnf).context("写入临时 openssl.cnf 失败")?;

        let req_out = Command::new("/usr/bin/openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                &key_path.to_string_lossy(),
                "-out",
                &cert_path.to_string_lossy(),
                "-days",
                "10950",
                "-config",
                &cnf_path.to_string_lossy(),
                "-extensions",
                "v3_cs",
            ])
            .output()
            .context("调用 /usr/bin/openssl 生成自签名代码证书失败")?;
        let _ = fs::remove_file(&cnf_path);
        if !req_out.status.success() {
            let _ = fs::remove_file(&key_path);
            bail!(
                "openssl req 失败: {}",
                String::from_utf8_lossy(&req_out.stderr).trim()
            );
        }

        let p12_arg = format!("file:{}", pass_path.to_string_lossy());
        let p12_out = Command::new("/usr/bin/openssl")
            .args([
                "pkcs12",
                "-export",
                "-name",
                "Lucidesk Local Code Signing",
                "-out",
                &p12_path.to_string_lossy(),
                "-inkey",
                &key_path.to_string_lossy(),
                "-in",
                &cert_path.to_string_lossy(),
                "-passout",
                &p12_arg,
            ])
            .output()
            .context("调用 /usr/bin/openssl 导出 PKCS#12 证书失败")?;
        let _ = fs::remove_file(&key_path);
        if !p12_out.status.success() {
            let _ = fs::remove_file(&p12_path);
            bail!(
                "openssl pkcs12 失败: {}",
                String::from_utf8_lossy(&p12_out.stderr).trim()
            );
        }

        let _ = fs::set_permissions(&p12_path, fs::Permissions::from_mode(0o660));
        let _ = fs::set_permissions(&cert_path, fs::Permissions::from_mode(0o644));
        if crate::engine::is_process_elevated() {
            for f in [&p12_path, &cert_path, &pass_path] {
                let _ = Command::new("/usr/sbin/chown")
                    .args(["root:admin", &f.to_string_lossy()])
                    .status();
            }
        }
    }

    let passphrase = fs::read_to_string(&pass_path)
        .context("读取签名密钥口令失败")?
        .trim()
        .to_string();
    ensure!(!passphrase.is_empty(), "签名密钥口令为空");

    let fp_out = Command::new("/usr/bin/openssl")
        .args([
            "x509",
            "-in",
            &cert_path.to_string_lossy(),
            "-noout",
            "-fingerprint",
            "-sha1",
        ])
        .output()
        .context("读取代码签名证书 SHA-1 指纹失败")?;
    ensure!(fp_out.status.success(), "openssl x509 指纹提取失败");
    let fp_raw = String::from_utf8_lossy(&fp_out.stdout);
    let cert_sha1: String = fp_raw
        .split('=')
        .next_back()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    ensure!(cert_sha1.len() == 40, "无效的证书 SHA-1 指纹: {fp_raw}");

    Ok((p12_path, cert_path, passphrase)).map(|(p12, _cert, pass)| (p12, PathBuf::from(cert_sha1), pass))
}

#[cfg(target_os = "macos")]
fn read_macos_keychain_search_list(domain: &str) -> Vec<String> {
    let Ok(out) = Command::new("/usr/bin/security")
        .args(["list-keychains", "-d", domain])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim().trim_matches('"').trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(target_os = "macos")]
fn restore_macos_keychain_search_list(domain: &str, keychains: &[String]) {
    let mut args: Vec<&str> = Vec::with_capacity(4 + keychains.len());
    args.extend_from_slice(&["list-keychains", "-d", domain, "-s"]);
    for kc in keychains {
        args.push(kc.as_str());
    }
    let _ = Command::new("/usr/bin/security").args(&args).output();
}

#[cfg(target_os = "macos")]
fn sign_macos_app_bundle_with_store(
    app_bundle: &Path,
    store_dir: &Path,
    run_one_time_tcc_migration: bool,
) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;

    static KEYCHAIN_LIST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _kc_lock = KEYCHAIN_LIST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    ensure!(
        app_bundle.is_dir(),
        "目标 .app Bundle 不存在: {}",
        app_bundle.display()
    );
    sanitize_macos_bundle_macos_dir(app_bundle);

    let (p12_path, sha1_holder, passphrase) = ensure_macos_codesign_identity(store_dir)?;
    let cert_sha1 = sha1_holder.to_string_lossy().to_string();

    // 在独立临时目录创建一次性隔离钥匙串执行签名（canonicalize 消除 /var -> /private/var 软链差异），
    // 临时挂载进当前域 keychain search list 供 macOS 14/15 Security.framework 检索身份，
    // 完成后在 Drop 中严格恢复原钥匙串列表并调用 delete-keychain 销毁，零弹窗、零残留。
    let raw_kc_dir = std::env::temp_dir().join(format!(
        "my_remote_kc_{}_{}",
        std::process::id(),
        rand::random::<u32>()
    ));
    fs::create_dir_all(&raw_kc_dir)?;
    let _ = fs::set_permissions(&raw_kc_dir, fs::Permissions::from_mode(0o700));
    let kc_dir = fs::canonicalize(&raw_kc_dir).unwrap_or(raw_kc_dir);
    let kc_path = kc_dir.join("ephemeral_cs.keychain-db");

    let orig_user_kcs = read_macos_keychain_search_list("user");
    let orig_system_kcs = if crate::engine::is_process_elevated() {
        Some(read_macos_keychain_search_list("system"))
    } else {
        None
    };

    struct EphemeralKeychainGuard {
        kc_dir: PathBuf,
        kc_path: PathBuf,
        orig_user_kcs: Vec<String>,
        orig_system_kcs: Option<Vec<String>>,
    }
    impl Drop for EphemeralKeychainGuard {
        fn drop(&mut self) {
            restore_macos_keychain_search_list("user", &self.orig_user_kcs);
            if let Some(ref sys_kcs) = self.orig_system_kcs {
                restore_macos_keychain_search_list("system", sys_kcs);
            }
            let _ = Command::new("/usr/bin/security")
                .args(["delete-keychain", &self.kc_path.to_string_lossy()])
                .output();
            let _ = fs::remove_dir_all(&self.kc_dir);
        }
    }
    let _guard = EphemeralKeychainGuard {
        kc_dir: kc_dir.clone(),
        kc_path: kc_path.clone(),
        orig_user_kcs: orig_user_kcs.clone(),
        orig_system_kcs: orig_system_kcs.clone(),
    };

    let kc_str = kc_path.to_string_lossy().to_string();
    let run_sec = |args: &[&str]| -> Result<()> {
        let out = Command::new("/usr/bin/security").args(args).output()?;
        if !out.status.success() {
            bail!(
                "security {} 失败: {}",
                args.first().copied().unwrap_or(""),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    };

    run_sec(&["create-keychain", "-p", &passphrase, &kc_str])?;
    run_sec(&["set-keychain-settings", "-lut", "7200", &kc_str])?;
    run_sec(&["unlock-keychain", "-p", &passphrase, &kc_str])?;

    // 关键修复：macOS 14/15 的 codesign 即便显式传入 --keychain，也仅在当前激活的 keychain search list
    // 中枚举 SecIdentity；必须将临时钥匙串前置加入搜索列表（并在 _guard Drop 时无损还原）。
    let mut user_list_args: Vec<&str> = Vec::with_capacity(5 + orig_user_kcs.len());
    user_list_args.extend_from_slice(&["list-keychains", "-d", "user", "-s", &kc_str]);
    for existing in &orig_user_kcs {
        if existing != &kc_str {
            user_list_args.push(existing.as_str());
        }
    }
    run_sec(&user_list_args)?;
    if let Some(ref sys_kcs) = orig_system_kcs {
        let mut sys_list_args: Vec<&str> = Vec::with_capacity(5 + sys_kcs.len());
        sys_list_args.extend_from_slice(&["list-keychains", "-d", "system", "-s", &kc_str]);
        for existing in sys_kcs {
            if existing != &kc_str {
                sys_list_args.push(existing.as_str());
            }
        }
        let _ = Command::new("/usr/bin/security").args(&sys_list_args).output();
    }

    run_sec(&[
        "import",
        &p12_path.to_string_lossy(),
        "-k",
        &kc_str,
        "-P",
        &passphrase,
        "-f",
        "pkcs12",
        "-A",
        "-T",
        "/usr/bin/codesign",
        "-T",
        "/usr/bin/security",
    ])?;
    run_sec(&[
        "set-key-partition-list",
        "-S",
        "apple-tool:,apple:,codesign:",
        "-s",
        "-k",
        &passphrase,
        &kc_str,
    ])?;

    // 移除隔离扩展属性避免 codesign resource fork 干扰
    let _ = Command::new("/usr/bin/xattr")
        .args(["-cr", &app_bundle.to_string_lossy()])
        .output();

    let bundle_str = app_bundle.to_string_lossy().to_string();
    let mut cs_out = Command::new("/usr/bin/codesign")
        .args([
            "--force",
            "--deep",
            "--timestamp=none",
            "--keychain",
            &kc_str,
            "--sign",
            &cert_sha1,
            &bundle_str,
        ])
        .output()
        .context("调用 /usr/bin/codesign 执行持久证书签名失败")?;
    if !cs_out.status.success() {
        // 兼容回退：部分 root/daemon 会话下不带 --keychain 直接按已挂载 search list + 唯一 40 位 SHA-1 匹配
        cs_out = Command::new("/usr/bin/codesign")
            .args([
                "--force",
                "--deep",
                "--timestamp=none",
                "--sign",
                &cert_sha1,
                &bundle_str,
            ])
            .output()
            .context("回退调用 /usr/bin/codesign 执行持久证书签名失败")?;
    }
    if !cs_out.status.success() {
        let diag_ident = Command::new("/usr/bin/security")
            .args(["find-identity", "-v", &kc_str])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        bail!(
            "codesign 签名失败: {} (find-identity: {})",
            String::from_utf8_lossy(&cs_out.stderr).trim(),
            diag_ident
        );
    }

    let verify_out = Command::new("/usr/bin/codesign")
        .args([
            "--verify",
            "--deep",
            "--strict",
            &app_bundle.to_string_lossy(),
        ])
        .output()
        .context("校验 .app Bundle 签名完整性失败")?;
    if !verify_out.status.success() {
        bail!(
            "codesign 严格完整性校验未通过: {}",
            String::from_utf8_lossy(&verify_out.stderr).trim()
        );
    }

    // 仅在本机首次从旧版 ad-hoc (cdhash) 迁移到持久证书时执行一次性旧残留 TCC 清理；
    // 写入标记后，后续所有版本更新绝不再调用 tccutil reset，确保授权永久留存！
    if run_one_time_tcc_migration {
        let migrated_flag = store_dir.join("tcc_migrated_v1");
        if !migrated_flag.is_file() {
            reset_all_legacy_adhoc_tcc_once();
            let _ = fs::write(&migrated_flag, format!("{cert_sha1}\n"));
            if crate::engine::is_process_elevated() {
                let _ = Command::new("/usr/sbin/chown")
                    .args(["root:admin", &migrated_flag.to_string_lossy()])
                    .status();
            }
            let _ = fs::set_permissions(&migrated_flag, fs::Permissions::from_mode(0o644));
        }
    }

    Ok(cert_sha1)
}

#[cfg(target_os = "macos")]
fn reset_all_legacy_adhoc_tcc_once() {
    let bundle_id = my_remote_input::macos::MACOS_BUNDLE_ID;
    for svc in ["Accessibility", "PostEvent", "ScreenCapture"] {
        let _ = Command::new("/usr/bin/tccutil")
            .args(["reset", svc, bundle_id])
            .output();
    }
    if crate::engine::is_process_elevated() {
        if let Ok(out) = Command::new("/usr/bin/stat")
            .args(["-f", "%Su", "/dev/console"])
            .output()
        {
            let user = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !user.is_empty() && user != "root" && user != "loginwindow" {
                for svc in ["Accessibility", "PostEvent", "ScreenCapture"] {
                    let _ = Command::new("/usr/bin/su")
                        .args([
                            "-l",
                            &user,
                            "-c",
                            &format!("/usr/bin/tccutil reset {svc} {bundle_id}"),
                        ])
                        .output();
                }
            }
        }
    }
}

/// 程序启动后异步清理上次热更新留在安装目录内的 `.prev` / `.broken` 旧二进制文件（零阻塞，不触碰共享临时目录）
pub fn schedule_post_update_cleanup() {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(4));
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                // 注意：macOS .app Bundle 不可在签名完成后再修改 Contents/MacOS 目录
                if detect_macos_app_bundle(dir).is_none() {
                    let prev = dir.join(prev_binary_name());
                    #[cfg(windows)]
                    let mut had_prev = prev.is_file();
                    let _ = fs::remove_file(&prev);
                    let _ = fs::remove_file(dir.join("my-remote-app.broken.exe"));
                    if let Ok(entries) = fs::read_dir(dir) {
                        for entry in entries.flatten() {
                            let p = entry.path();
                            if !p.is_file() {
                                continue;
                            }
                            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                                if name.starts_with("my-remote-app.prev.") {
                                    #[cfg(windows)]
                                    {
                                        had_prev = true;
                                    }
                                    let _ = fs::remove_file(&p);
                                }
                            }
                        }
                    }
                    #[cfg(windows)]
                    if had_prev {
                        // 以当前桌面用户令牌再次广播一次图标缓存刷新，跨越 UAC 提权助手会话隔离
                        refresh_windows_shell_icon_cache(&exe);
                    }
                }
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

    #[test]
    fn version_component_rejects_path_traversal_and_unsafe_chars() {
        assert_eq!(validate_safe_version_component("v0.10.4").unwrap(), "0.10.4");
        assert_eq!(
            validate_safe_version_component("0.10.4-rc.1").unwrap(),
            "0.10.4-rc.1"
        );
        assert!(validate_safe_version_component("").is_err());
        assert!(validate_safe_version_component("../escape").is_err());
        assert!(validate_safe_version_component("0.10.4/foo").is_err());
        assert!(validate_safe_version_component(r"0.10.4\foo").is_err());
        assert!(validate_safe_version_component("0.10.4:bar").is_err());
        assert!(validate_safe_version_component("0.10.4 bar").is_err());
    }

    #[test]
    fn unique_temp_dir_and_scoped_cleanup_never_touch_external_dirs() {
        let root = update_temp_root_dir();
        let d1 = create_unique_temp_dir(&root, "v0.10.4").unwrap();
        let d2 = create_unique_temp_dir(&root, "v0.10.4").unwrap();
        assert_ne!(d1, d2);
        assert!(is_safe_cleanup_subdir(&d1));
        assert!(is_safe_cleanup_subdir(&d2));
        // 绝不允许清理临时根目录本身或外部目录
        assert!(!is_safe_cleanup_subdir(&root));
        assert!(!is_safe_cleanup_subdir(&std::env::temp_dir()));

        remove_owned_temp_dir(&d1);
        assert!(!d1.exists(), "本次专属目录应被精准清理");
        assert!(d2.exists(), "其他并发/独立目录绝不可被误删");
        remove_owned_temp_dir(&d2);
        assert!(!d2.exists());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_persistent_codesign_preserves_designated_requirement_across_updates() {
        use std::os::unix::fs::PermissionsExt;

        let root = std::env::temp_dir().join(format!(
            "my_remote_cs_ut_{}_{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        let store = root.join("codesign_store");
        let app = root.join("my_Remote.app");
        let macos_dir = app.join("Contents/MacOS");
        fs::create_dir_all(&macos_dir).unwrap();

        let compile_dummy = |ret_code: u8, out_bin: &Path| {
            let src = root.join(format!("dummy_{ret_code}.c"));
            fs::write(&src, format!("int main(void) {{ return {ret_code}; }}\n")).unwrap();
            let st = Command::new("/usr/bin/clang")
                .args([
                    src.to_string_lossy().as_ref(),
                    "-o",
                    out_bin.to_string_lossy().as_ref(),
                ])
                .status()
                .expect("clang should compile dummy Mach-O");
            assert!(st.success());
            let _ = fs::set_permissions(out_bin, fs::Permissions::from_mode(0o755));
        };

        let write_plist = |ver: &str| {
            let plist = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key>
    <string>io.github.l1ear.my-remote.ut</string>
    <key>CFBundleExecutable</key>
    <string>my-remote-app</string>
    <key>CFBundleName</key>
    <string>Lucidesk</string>
    <key>CFBundleVersion</key>
    <string>{ver}</string>
    <key>CFBundleShortVersionString</key>
    <string>{ver}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
</dict>
</plist>"#
            );
            fs::write(app.join("Contents/Info.plist"), plist).unwrap();
        };

        let kcs_before = read_macos_keychain_search_list("user");

        // 模拟 v1.0.0（故意在 Contents/MacOS 混入旧版污染文件验证自动清理）
        let exe_path = macos_dir.join("my-remote-app");
        compile_dummy(11, &exe_path);
        fs::write(macos_dir.join("README_DEPLOY.txt"), b"legacy stray").unwrap();
        fs::write(macos_dir.join("run_mesh_unix.sh"), b"#!/bin/sh\n").unwrap();
        write_plist("1.0.0");

        let sha1_v1 = sign_macos_app_bundle_with_store(&app, &store, false).unwrap();
        assert!(!macos_dir.join("README_DEPLOY.txt").exists());
        assert!(!macos_dir.join("run_mesh_unix.sh").exists());
        assert_eq!(
            read_macos_keychain_search_list("user"),
            kcs_before,
            "一次性签名完成后必须无损还原用户原钥匙串搜索列表，严禁残留临时钥匙串"
        );

        let extract_dr = |bundle: &Path| -> String {
            let out = Command::new("/usr/bin/codesign")
                .args(["-d", "-r-", &bundle.to_string_lossy()])
                .output()
                .unwrap();
            assert!(out.status.success());
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            combined
                .lines()
                .find_map(|l| l.split_once("designated => ").map(|(_, r)| r.trim().to_string()))
                .expect("designated requirement line")
        };

        let dr_v1 = extract_dr(&app);
        assert!(
            dr_v1.contains("io.github.l1ear.my-remote.ut") && !dr_v1.contains("cdhash"),
            "DR 必须锚定 Bundle ID 与持久证书而非易变 cdhash: {dr_v1}"
        );

        // 模拟热升级至全新的二进制 v2.0.0，验证 DR 完全不变且通过旧版 TCC 规则校验！
        compile_dummy(22, &exe_path);
        write_plist("2.0.0");
        let sha1_v2 = sign_macos_app_bundle_with_store(&app, &store, false).unwrap();
        assert_eq!(sha1_v1, sha1_v2);
        let dr_v2 = extract_dr(&app);
        assert_eq!(dr_v1, dr_v2, "跨版本升级后 Designated Requirement 必须 100% 恒定");

        let check_tcc_compat = Command::new("/usr/bin/codesign")
            .args([
                "--verify",
                "-R",
                &format!("={dr_v1}"),
                &app.to_string_lossy(),
            ])
            .output()
            .unwrap();
        assert!(
            check_tcc_compat.status.success(),
            "升级后的 v2.0.0 必须直接满足 v1.0.0 记录在 TCC 中的 csreq: {}",
            String::from_utf8_lossy(&check_tcc_compat.stderr)
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn windows_deelevate_helpers_format_args_and_probe_explorer_safely() {
        let cmd = format_windows_command_line(
            Path::new(r"C:\Program Files\my_Remote\my-remote-app.exe"),
            &["--no-deelevate", "--minimized"],
        );
        assert_eq!(
            cmd,
            r#""C:\Program Files\my_Remote\my-remote-app.exe" --no-deelevate --minimized"#
        );

        // 非阻塞探针：在交互桌面会话中应能通过 GetShellWindow 或 ToolHelp 回落找到 explorer.exe，
        // 在无桌面的 GitHub Actions runner 中返回 None 也绝不崩溃。
        let pid = find_session_explorer_pid();
        if let Some((p, _)) = pid {
            assert!(p > 0);
        }
    }
}
