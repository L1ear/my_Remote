//! 被控端桌面壁纸预览服务（仿 UU 远程方案）：
//! - 与远控会话共用 QUIC 监听端口与鉴权策略，但**完全旁路**会话编排（不占用会话槽、不广播「正在被控」、
//!   不触发屏幕采集/屏幕录制权限、不挂载虚拟屏、不唤醒显示器、不暴露当前打开的窗口内容）；
//! - 仅读取本机当前系统桌面壁纸（Windows 含服务态下读取活动控制台用户注册表与 `TranscodedWallpaper`；
//!   macOS 支持 Sonoma/Sequoia `Index.plist` + `sips` 原生解码 HEIC/动态壁纸与旧版 `desktoppicture.db`；
//!   Linux 支持 GNOME/KDE/XFCE/feh/nitrogen），锁屏或息屏时仍可正常返回壁纸；
//! - 按 `(壁纸源指纹, 修改时间, 文件大小, 目标尺寸)` 缓存编码结果，壁纸未变更时零 I/O 毫秒级命中。

use super::slot::HostSessionSlot;
use super::HostAuthPolicy;
use crate::config::{local_hostname, AppConfig};
use anyhow::{ensure, Context, Result};
use my_remote_net::quic_transport::{QuicConnection, SendStream};
use my_remote_proto::preview::fit_preview_size;
use my_remote_proto::{
    write_framed_msg, DesktopPreviewRequest, DesktopPreviewResponse, DesktopPreviewStatus,
    HostControlAction, HostControlRequest, HostControlResponse, HostControlStatus, PlatformOs,
    DESKTOP_PREVIEW_PROTOCOL, HOST_CONTROL_PROTOCOL,
};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};
use tokio::time::timeout;

const JPEG_QUALITY: u8 = 84;
/// 防止损坏或畸形巨型文件拖垮内存（单张壁纸文件上限 64 MiB）
const MAX_WALLPAPER_FILE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
enum WallpaperSource {
    File(PathBuf),
    SolidColor([u8; 3]),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheKey {
    source: WallpaperSource,
    mtime_nanos: u128,
    file_len: u64,
    max: (u32, u32),
}

struct CachedPreview {
    key: CacheKey,
    response: DesktopPreviewResponse,
}

static PREVIEW_CACHE: tokio::sync::Mutex<Option<CachedPreview>> =
    tokio::sync::Mutex::const_new(None);

/// 处理一次壁纸预览请求：写回响应后等待主控端读取并关闭连接
pub(super) async fn serve_preview(
    conn: &QuicConnection,
    mut tx: SendStream,
    request: DesktopPreviewRequest,
    auth: &HostAuthPolicy,
    slot: &HostSessionSlot,
) -> Result<()> {
    let host_name = local_hostname();
    let allow_preview = AppConfig::load_effective_for_host().allow_desktop_preview;
    let active_ctrl = slot.active_client_name();
    let response = match gate_preview(auth, &request, allow_preview, active_ctrl.is_some()) {
        Err(DesktopPreviewStatus::InSession) => DesktopPreviewResponse::status_with_controller(
            DesktopPreviewStatus::InSession,
            None,
            host_name,
            active_ctrl,
        ),
        Err(status) => DesktopPreviewResponse::status_only(status, None, host_name),
        Ok(()) => load_wallpaper_cached((request.max_width, request.max_height), host_name).await,
    };
    tracing::debug!(
        "桌面壁纸预览请求 {} ({}) → {:?} {}B",
        request.client_name,
        conn.remote_address(),
        response.status,
        response.jpeg.len()
    );
    write_framed_msg(&mut tx, &response).await?;
    tx.finish()?;
    let _ = timeout(Duration::from_secs(3), conn.closed()).await;
    Ok(())
}

/// 处理独立管理控制请求（如：不断开自己当前其他会话的情况下，单独断开占用目标主机的其他主控端）
pub(super) async fn serve_host_control(
    conn: &QuicConnection,
    mut tx: SendStream,
    request: HostControlRequest,
    auth: &HostAuthPolicy,
    slot: &HostSessionSlot,
) -> Result<()> {
    let auth_check = gate_host_control(auth, &request);
    let response = match auth_check {
        Err(status) => HostControlResponse::new(
            status,
            None,
            match status {
                HostControlStatus::NeedPassword => {
                    Some("该主机已开启访问密码保护，请输入密码".into())
                }
                HostControlStatus::WrongPassword => Some("访问密码不正确".into()),
                HostControlStatus::Unauthorized => Some("无权操作该主机".into()),
                _ => None,
            },
        ),
        Ok(()) => match request.action {
            HostControlAction::DisconnectActiveController => {
                let by = if request.client_name.trim().is_empty() {
                    "其他设备".to_string()
                } else {
                    request.client_name.clone()
                };
                let reason = format!("设备「{by}」已主动断开了当前远控连接");
                if let Some(prev) = slot.kick_active(by, reason).await {
                    tracing::info!(
                        "响应来自 {} ({}) 的独立断开指令，已断开原主控端「{}」",
                        request.client_name,
                        conn.remote_address(),
                        prev
                    );
                    HostControlResponse::new(
                        HostControlStatus::Ok,
                        Some(prev.clone()),
                        Some(format!("已断开「{prev}」的远控连接")),
                    )
                } else {
                    HostControlResponse::new(
                        HostControlStatus::NoActiveSession,
                        None,
                        Some("当前没有正在进行的远控会话".into()),
                    )
                }
            }
        },
    };
    write_framed_msg(&mut tx, &response).await?;
    tx.finish()?;
    let _ = timeout(Duration::from_secs(3), conn.closed()).await;
    Ok(())
}

pub(super) fn gate_host_control(
    auth: &HostAuthPolicy,
    request: &HostControlRequest,
) -> std::result::Result<(), HostControlStatus> {
    if request.control_protocol != HOST_CONTROL_PROTOCOL {
        return Err(HostControlStatus::Unauthorized);
    }
    let token = request.auth_token.as_str();
    match auth {
        HostAuthPolicy::Assistance(_) => Err(HostControlStatus::Unauthorized),
        HostAuthPolicy::PairingCode(expected) => {
            if token == expected {
                Ok(())
            } else {
                Err(HostControlStatus::Unauthorized)
            }
        }
        HostAuthPolicy::MeshTrusted {
            network_token,
            password_token,
        } => match password_token {
            None if token == network_token => Ok(()),
            None => Err(HostControlStatus::Unauthorized),
            Some(pw) if token == pw => Ok(()),
            Some(_) if token == network_token => Err(HostControlStatus::NeedPassword),
            Some(_) => Err(HostControlStatus::WrongPassword),
        },
    }
}

/// 纯逻辑鉴权与策略闸门（先鉴权，再判定本机策略与会话占用，避免向未授权方泄露状态）
pub(super) fn gate_preview(
    auth: &HostAuthPolicy,
    request: &DesktopPreviewRequest,
    allow_preview: bool,
    session_active: bool,
) -> std::result::Result<(), DesktopPreviewStatus> {
    if request.preview_protocol != DESKTOP_PREVIEW_PROTOCOL {
        return Err(DesktopPreviewStatus::Unauthorized);
    }
    let token = request.auth_token.as_str();
    match auth {
        HostAuthPolicy::Assistance(_) => return Err(DesktopPreviewStatus::Disabled),
        HostAuthPolicy::PairingCode(expected) => {
            if token != expected {
                return Err(DesktopPreviewStatus::Unauthorized);
            }
        }
        HostAuthPolicy::MeshTrusted {
            network_token,
            password_token,
        } => match password_token {
            None if token == network_token => {}
            None => return Err(DesktopPreviewStatus::Unauthorized),
            Some(pw) if token == pw => {}
            Some(_) if token == network_token => return Err(DesktopPreviewStatus::NeedPassword),
            Some(_) => return Err(DesktopPreviewStatus::Unauthorized),
        },
    }
    if !allow_preview {
        return Err(DesktopPreviewStatus::Disabled);
    }
    if session_active {
        return Err(DesktopPreviewStatus::InSession);
    }
    Ok(())
}

async fn load_wallpaper_cached(max: (u32, u32), host_name: String) -> DesktopPreviewResponse {
    let max = (
        max.0.clamp(16, my_remote_proto::preview::MAX_PREVIEW_EDGE),
        max.1.clamp(16, my_remote_proto::preview::MAX_PREVIEW_EDGE),
    );
    let mut cache = PREVIEW_CACHE.lock().await;
    let prev_key = cache.as_ref().map(|c| c.key.clone());

    let probe = tokio::task::spawn_blocking(move || probe_and_encode_wallpaper(max, prev_key))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r);

    match probe {
        Ok(ProbeOutcome::CacheHit) => {
            if let Some(hit) = cache.as_ref() {
                return hit.response.clone();
            }
            DesktopPreviewResponse::status_only(
                DesktopPreviewStatus::Unavailable,
                Some("壁纸缓存未就绪".into()),
                host_name,
            )
        }
        Ok(ProbeOutcome::Fresh { key, image }) => {
            let response = DesktopPreviewResponse {
                preview_protocol: DESKTOP_PREVIEW_PROTOCOL,
                status: DesktopPreviewStatus::Ok,
                message: None,
                host_name,
                host_os: PlatformOs::current(),
                display_width: image.display.0,
                display_height: image.display.1,
                image_width: image.size.0,
                image_height: image.size.1,
                captured_unix_ms: std::time::SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or_default(),
                active_controller: None,
                jpeg: image.jpeg,
            };
            *cache = Some(CachedPreview {
                key,
                response: response.clone(),
            });
            response
        }
        Err(e) => {
            tracing::info!("读取系统桌面壁纸失败: {e:#}");
            DesktopPreviewResponse::status_only(
                DesktopPreviewStatus::Unavailable,
                Some(format!("{e:#}")),
                host_name,
            )
        }
    }
}

struct PreviewImage {
    display: (u32, u32),
    size: (u32, u32),
    jpeg: Vec<u8>,
}

enum ProbeOutcome {
    CacheHit,
    Fresh { key: CacheKey, image: PreviewImage },
}

fn probe_and_encode_wallpaper(max: (u32, u32), prev_key: Option<CacheKey>) -> Result<ProbeOutcome> {
    let source = resolve_platform_wallpaper()?;
    let (mtime_nanos, file_len) = match &source {
        WallpaperSource::File(path) => {
            let meta = std::fs::metadata(path)
                .with_context(|| format!("无法读取壁纸文件属性: {}", path.display()))?;
            ensure!(
                meta.len() > 0 && meta.len() <= MAX_WALLPAPER_FILE_BYTES,
                "壁纸文件大小异常 ({} bytes)",
                meta.len()
            );
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            (mtime, meta.len())
        }
        WallpaperSource::SolidColor(_) => (0, 0),
    };
    let key = CacheKey {
        source: source.clone(),
        mtime_nanos,
        file_len,
        max,
    };
    if prev_key.as_ref() == Some(&key) {
        return Ok(ProbeOutcome::CacheHit);
    }

    let image = match &source {
        WallpaperSource::File(path) => encode_wallpaper_file(path, max)?,
        WallpaperSource::SolidColor(rgb) => encode_solid_color_wallpaper(*rgb, max)?,
    };
    Ok(ProbeOutcome::Fresh { key, image })
}

fn encode_solid_color_wallpaper(color: [u8; 3], max: (u32, u32)) -> Result<PreviewImage> {
    let display = query_primary_display_size().unwrap_or((1920, 1080));
    let size = fit_preview_size(display, (max.0.min(160), max.1.min(100)));
    let mut rgb = Vec::with_capacity((size.0 as usize) * (size.1 as usize) * 3);
    for _ in 0..(size.0 as usize) * (size.1 as usize) {
        rgb.extend_from_slice(&color);
    }
    let jpeg = encode_jpeg(&rgb, size, JPEG_QUALITY)?;
    Ok(PreviewImage { display, size, jpeg })
}

fn encode_wallpaper_file(path: &Path, max: (u32, u32)) -> Result<PreviewImage> {
    #[cfg(target_os = "macos")]
    if let Ok(img) = macos_wallpaper::encode_with_native_tools(path, max) {
        return Ok(img);
    }
    encode_wallpaper_with_image_crate(path, max)
}

fn encode_wallpaper_with_image_crate(path: &Path, max: (u32, u32)) -> Result<PreviewImage> {
    let reader = image::ImageReader::open(path)
        .with_context(|| format!("无法打开壁纸文件: {}", path.display()))?
        .with_guessed_format()
        .context("无法识别壁纸图片格式")?;
    let decoded = reader.decode().context("解码壁纸图片失败")?;
    let rgb_img = decoded.to_rgb8();
    let (sw, sh) = rgb_img.dimensions();
    ensure!(sw > 0 && sh > 0, "壁纸尺寸无效");
    let size = fit_preview_size((sw, sh), max);
    let scaled = if size == (sw, sh) {
        rgb_img.into_raw()
    } else {
        downscale_rgb_box(rgb_img.as_raw(), (sw, sh), size)
    };
    let jpeg = encode_jpeg(&scaled, size, JPEG_QUALITY)?;
    let display = query_primary_display_size().unwrap_or((sw, sh));
    Ok(PreviewImage { display, size, jpeg })
}

/// 面积平均（box filter）降采样：紧密排列 RGB → 紧密排列 RGB（无混叠锯齿）
fn downscale_rgb_box(src: &[u8], src_size: (u32, u32), dst_size: (u32, u32)) -> Vec<u8> {
    let (sw, sh) = (src_size.0 as usize, src_size.1 as usize);
    let (dw, dh) = (dst_size.0.max(1) as usize, dst_size.1.max(1) as usize);
    let span = |i: usize, src_len: usize, dst_len: usize| {
        let a = i * src_len / dst_len;
        let b = ((i + 1) * src_len / dst_len).clamp(a + 1, src_len.max(a + 1));
        (a.min(src_len.saturating_sub(1)), b.min(src_len))
    };
    let x_spans: Vec<(usize, usize)> = (0..dw).map(|x| span(x, sw, dw)).collect();
    let mut out = vec![0u8; dw * dh * 3];
    let mut acc = vec![0u32; dw * 3];
    for y in 0..dh {
        let (y0, y1) = span(y, sh, dh);
        acc.fill(0);
        for sy in y0..y1 {
            let row = &src[sy * sw * 3..(sy + 1) * sw * 3];
            for (x, &(x0, x1)) in x_spans.iter().enumerate() {
                let (mut r, mut g, mut b) = (0u32, 0u32, 0u32);
                for px in row[x0 * 3..x1 * 3].chunks_exact(3) {
                    r += u32::from(px[0]);
                    g += u32::from(px[1]);
                    b += u32::from(px[2]);
                }
                let a = &mut acc[x * 3..x * 3 + 3];
                a[0] += r;
                a[1] += g;
                a[2] += b;
            }
        }
        let rows = (y1 - y0) as u32;
        let dst_row = &mut out[y * dw * 3..(y + 1) * dw * 3];
        for (x, &(x0, x1)) in x_spans.iter().enumerate() {
            let count = rows * (x1 - x0) as u32;
            for c in 0..3 {
                dst_row[x * 3 + c] = ((acc[x * 3 + c] + count / 2) / count.max(1)) as u8;
            }
        }
    }
    out
}

fn encode_jpeg(rgb: &[u8], size: (u32, u32), quality: u8) -> Result<Vec<u8>> {
    ensure!(
        rgb.len() == (size.0 as usize) * (size.1 as usize) * 3,
        "壁纸缩略图缓冲尺寸不匹配"
    );
    let mut out = Vec::with_capacity(rgb.len() / 8);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
        .encode(rgb, size.0, size.1, image::ExtendedColorType::Rgb8)
        .context("壁纸 JPEG 编码失败")?;
    Ok(out)
}

fn query_primary_display_size() -> Option<(u32, u32)> {
    #[cfg(windows)]
    {
        win_wallpaper::query_primary_display_size()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn resolve_platform_wallpaper() -> Result<WallpaperSource> {
    #[cfg(windows)]
    {
        win_wallpaper::resolve_wallpaper()
    }
    #[cfg(target_os = "macos")]
    {
        macos_wallpaper::resolve_wallpaper()
    }
    #[cfg(target_os = "linux")]
    {
        linux_wallpaper::resolve_wallpaper()
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Ok(WallpaperSource::SolidColor([32, 42, 68]))
    }
}

/// 解析形如 `"12 120 215"` 的纯色背景配置
#[cfg(any(windows, test))]
fn parse_rgb_triplet(s: &str) -> Option<[u8; 3]> {
    let mut parts = s.split_whitespace();
    let r = parts.next()?.parse::<u8>().ok()?;
    let g = parts.next()?.parse::<u8>().ok()?;
    let b = parts.next()?.parse::<u8>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some([r, g, b])
}

/// 解析 Windows `TranscodedImageCache` 二进制值：跳过 24 字节头后读取以 NUL 结尾的 UTF-16LE 路径
#[cfg(any(windows, test))]
fn parse_windows_transcoded_image_cache(bytes: &[u8]) -> Option<String> {
    if bytes.len() <= 26 {
        return None;
    }
    let mut units = Vec::new();
    for pair in bytes[24..].chunks_exact(2) {
        let u = u16::from_le_bytes([pair[0], pair[1]]);
        if u == 0 {
            break;
        }
        units.push(u);
    }
    let s = String::from_utf16_lossy(&units).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// 将 `file:///...` URL 还原为本地文件路径（支持 `%XX` UTF-8 百分号解码）
#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn parse_file_url_to_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim().trim_matches('\'').trim_matches('"');
    if trimmed.is_empty() {
        return None;
    }
    let path_str = if let Some(rest) = trimmed.strip_prefix("file://localhost") {
        percent_decode(rest)
    } else if let Some(rest) = trimmed.strip_prefix("file://") {
        percent_decode(rest)
    } else {
        trimmed.to_string()
    };
    if path_str.is_empty() {
        return None;
    }
    if let Some(sub) = path_str.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return Some(PathBuf::from(home).join(sub));
        }
    }
    Some(PathBuf::from(path_str))
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ───────────────────────────── Windows 系统壁纸读取 ─────────────────────────────

#[cfg(windows)]
mod win_wallpaper {
    use super::{parse_rgb_triplet, parse_windows_transcoded_image_cache, WallpaperSource};
    use anyhow::{anyhow, Result};
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_USER};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, HKEY_USERS,
        KEY_READ, REG_BINARY, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE,
    };
    use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SystemParametersInfoW, SM_CXSCREEN, SM_CYSCREEN, SPI_GETDESKWALLPAPER,
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    };

    pub(super) fn query_primary_display_size() -> Option<(u32, u32)> {
        unsafe {
            let w = GetSystemMetrics(SM_CXSCREEN);
            let h = GetSystemMetrics(SM_CYSCREEN);
            (w > 0 && h > 0).then_some((w as u32, h as u32))
        }
    }

    pub(super) fn resolve_wallpaper() -> Result<WallpaperSource> {
        // 1. 优先读取活动控制台登录用户的注册表与 TranscodedWallpaper（兼容 LocalSystem 系统服务 Worker）
        if let Some(sid) = active_console_user_sid() {
            if let Some(src) = resolve_from_user_hive(HKEY_USERS, &format!("{sid}\\")) {
                return Ok(src);
            }
        }
        // 2. 普通用户进程直接读取 HKCU + SPI_GETDESKWALLPAPER
        if let Some(src) = resolve_from_user_hive(HKEY_CURRENT_USER, "") {
            return Ok(src);
        }
        if let Some(path) = query_spi_wallpaper().filter(|p| p.is_file()) {
            return Ok(WallpaperSource::File(path));
        }
        // 3. 无人登录锁屏态兜底系统内置默认壁纸
        for fallback in default_windows_wallpapers() {
            if fallback.is_file() {
                return Ok(WallpaperSource::File(fallback));
            }
        }
        Err(anyhow!("未能找到当前 Windows 桌面壁纸"))
    }

    fn resolve_from_user_hive(root: HKEY, prefix: &str) -> Option<WallpaperSource> {
        let desktop_key = format!("{prefix}Control Panel\\Desktop");
        let wallpaper_val = reg_read_string(root, &desktop_key, "WallPaper")
            .map(|s| expand_system_root(&s));
        let tic_val = reg_read_binary(root, &desktop_key, "TranscodedImageCache")
            .and_then(|b| parse_windows_transcoded_image_cache(&b))
            .map(|s| expand_system_root(&s));

        let appdata = reg_read_string(
            root,
            &format!("{prefix}Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\Shell Folders"),
            "AppData",
        )
        .or_else(|| (prefix.is_empty()).then(|| std::env::var("APPDATA").ok()).flatten());

        let transcoded = appdata.map(|a| {
            PathBuf::from(a)
                .join("Microsoft")
                .join("Windows")
                .join("Themes")
                .join("TranscodedWallpaper")
        });

        let has_wallpaper_path = wallpaper_val
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());

        if has_wallpaper_path {
            // Windows 10/11 会把任意格式壁纸 / 幻灯片当前帧 / Windows 聚焦实时转码为标准 JPEG 到 TranscodedWallpaper
            if let Some(tw) = transcoded.as_deref().filter(|p| p.is_file()) {
                return Some(WallpaperSource::File(tw.to_path_buf()));
            }
            if let Some(wp) = wallpaper_val.as_deref().map(Path::new).filter(|p| p.is_file()) {
                return Some(WallpaperSource::File(wp.to_path_buf()));
            }
            if let Some(tic) = tic_val.as_deref().map(Path::new).filter(|p| p.is_file()) {
                return Some(WallpaperSource::File(tic.to_path_buf()));
            }
        } else if wallpaper_val.is_some() {
            // 显式设为空字符串通常表示选择了「纯色」背景
            let colors_key = format!("{prefix}Control Panel\\Colors");
            if let Some(rgb) = reg_read_string(root, &colors_key, "Background")
                .and_then(|s| parse_rgb_triplet(&s))
            {
                return Some(WallpaperSource::SolidColor(rgb));
            }
        }
        None
    }

    fn active_console_user_sid() -> Option<String> {
        unsafe {
            let session_id = WTSGetActiveConsoleSessionId();
            if session_id == u32::MAX {
                return None;
            }
            let mut token = HANDLE::default();
            if WTSQueryUserToken(session_id, &mut token).is_err() {
                return None;
            }
            let sid = token_user_sid_string(token);
            let _ = CloseHandle(token);
            sid
        }
    }

    unsafe fn token_user_sid_string(token: HANDLE) -> Option<String> {
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed == 0 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
        .ok()?;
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
            out.push_str(&format!("-{sub}"));
        }
        let valid = out.starts_with("S-1-")
            && out.bytes().all(|b| b.is_ascii_digit() || b == b'-' || b == b'S');
        valid.then_some(out)
    }

    fn query_spi_wallpaper() -> Option<PathBuf> {
        let mut buf = [0u16; 1024];
        unsafe {
            SystemParametersInfoW(
                SPI_GETDESKWALLPAPER,
                buf.len() as u32,
                Some(buf.as_mut_ptr().cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            )
            .ok()?;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let s = OsString::from_wide(&buf[..len]).to_string_lossy().trim().to_string();
        (!s.is_empty()).then(|| PathBuf::from(expand_system_root(&s)))
    }

    fn expand_system_root(raw: &str) -> String {
        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let lower = raw.to_ascii_lowercase();
        for pat in ["%systemroot%", "%windir%"] {
            if let Some(pos) = lower.find(pat) {
                let mut out = String::with_capacity(raw.len() + sys_root.len());
                out.push_str(&raw[..pos]);
                out.push_str(&sys_root);
                out.push_str(&raw[pos + pat.len()..]);
                return out;
            }
        }
        raw.to_string()
    }

    fn default_windows_wallpapers() -> [PathBuf; 2] {
        let root = PathBuf::from(
            std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()),
        )
        .join("Web")
        .join("Wallpaper")
        .join("Windows");
        [root.join("img0.jpg"), root.join("img19.jpg")]
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn reg_read_string(root: HKEY, subkey: &str, value: &str) -> Option<String> {
        let sub_w = to_wide_nul(subkey);
        let val_w = to_wide_nul(value);
        unsafe {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(root, PCWSTR(sub_w.as_ptr()), Some(0), KEY_READ, &mut hkey).is_err() {
                return None;
            }
            let mut ty = REG_VALUE_TYPE::default();
            let mut byte_len = 0u32;
            let ok = RegQueryValueExW(
                hkey,
                PCWSTR(val_w.as_ptr()),
                None,
                Some(&mut ty),
                None,
                Some(&mut byte_len),
            )
            .is_ok();
            if !ok || (ty != REG_SZ && ty != REG_EXPAND_SZ) || byte_len == 0 {
                let _ = RegCloseKey(hkey);
                return None;
            }
            let mut raw = vec![0u8; byte_len as usize];
            let res = RegQueryValueExW(
                hkey,
                PCWSTR(val_w.as_ptr()),
                None,
                Some(&mut ty),
                Some(raw.as_mut_ptr()),
                Some(&mut byte_len),
            );
            let _ = RegCloseKey(hkey);
            if res.is_err() {
                return None;
            }
            let units: Vec<u16> = raw[..(byte_len as usize).min(raw.len())]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&u| u != 0)
                .collect();
            Some(String::from_utf16_lossy(&units).trim().to_string())
        }
    }

    fn reg_read_binary(root: HKEY, subkey: &str, value: &str) -> Option<Vec<u8>> {
        let sub_w = to_wide_nul(subkey);
        let val_w = to_wide_nul(value);
        unsafe {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(root, PCWSTR(sub_w.as_ptr()), Some(0), KEY_READ, &mut hkey).is_err() {
                return None;
            }
            let mut ty = REG_VALUE_TYPE::default();
            let mut byte_len = 0u32;
            let ok = RegQueryValueExW(
                hkey,
                PCWSTR(val_w.as_ptr()),
                None,
                Some(&mut ty),
                None,
                Some(&mut byte_len),
            )
            .is_ok();
            if !ok || ty != REG_BINARY || byte_len == 0 || byte_len > 65536 {
                let _ = RegCloseKey(hkey);
                return None;
            }
            let mut raw = vec![0u8; byte_len as usize];
            let res = RegQueryValueExW(
                hkey,
                PCWSTR(val_w.as_ptr()),
                None,
                Some(&mut ty),
                Some(raw.as_mut_ptr()),
                Some(&mut byte_len),
            );
            let _ = RegCloseKey(hkey);
            if res.is_err() {
                return None;
            }
            raw.truncate(byte_len as usize);
            Some(raw)
        }
    }
}

// ───────────────────────────── macOS 系统壁纸读取 ─────────────────────────────

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, PartialEq, Eq)]
enum MacIndexCandidate {
    File(PathBuf),
    AerialAsset(String),
    SolidColor([u8; 3]),
}

/// 解析 macOS 14+ `Index.plist` 转换后的 JSON（同时支持 `Files[].relative` 与 base64 嵌套 `Configuration`）
#[cfg(any(target_os = "macos", test))]
fn extract_macos_index_candidates<F>(
    root: &serde_json::Value,
    mut decode_config_plist: F,
) -> Vec<MacIndexCandidate>
where
    F: FnMut(&[u8]) -> Option<serde_json::Value>,
{
    use base64::Engine as _;
    let mut out = Vec::new();
    let mut sections: Vec<&serde_json::Value> = Vec::new();
    if let Some(v) = root.get("AllSpacesAndDisplays") {
        sections.push(v);
    }
    if let Some(map) = root.get("Displays").and_then(|v| v.as_object()) {
        sections.extend(map.values());
    }
    if let Some(map) = root.get("Spaces").and_then(|v| v.as_object()) {
        for space in map.values() {
            if let Some(v) = space.get("Default") {
                sections.push(v);
            }
            if let Some(dmap) = space.get("Displays").and_then(|v| v.as_object()) {
                sections.extend(dmap.values());
            }
        }
    }
    if let Some(v) = root.get("SystemDefault") {
        sections.push(v);
    }

    for sec in sections {
        let Some(choices) = sec
            .pointer("/Desktop/Content/Choices")
            .and_then(|v| v.as_array())
        else {
            continue;
        };
        for choice in choices {
            let provider = choice
                .get("Provider")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if let Some(files) = choice.get("Files").and_then(|v| v.as_array()) {
                for f in files {
                    if let Some(rel) = f.get("relative").and_then(|v| v.as_str()) {
                        if let Some(path) = parse_file_url_to_path(rel) {
                            out.push(MacIndexCandidate::File(path));
                        }
                    }
                }
            }
            if let Some(cfg_b64) = choice.get("Configuration").and_then(|v| v.as_str()) {
                if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(cfg_b64) {
                    if let Some(cfg) = decode_config_plist(&raw) {
                        if let Some(rel) = cfg.pointer("/url/relative").and_then(|v| v.as_str()) {
                            if let Some(path) = parse_file_url_to_path(rel) {
                                out.push(MacIndexCandidate::File(path));
                            }
                        }
                        if provider.contains("aerial") {
                            if let Some(id) = cfg.get("assetID").and_then(|v| v.as_str()) {
                                out.push(MacIndexCandidate::AerialAsset(id.to_string()));
                            }
                        }
                        if provider.contains("color") {
                            if let Some(arr) = cfg
                                .pointer("/color/components")
                                .and_then(|v| v.as_array())
                                .filter(|a| a.len() >= 3)
                            {
                                let f = |i: usize| {
                                    (arr[i].as_f64().unwrap_or(0.0).clamp(0.0, 1.0) * 255.0)
                                        .round() as u8
                                };
                                out.push(MacIndexCandidate::SolidColor([f(0), f(1), f(2)]));
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

#[cfg(target_os = "macos")]
mod macos_wallpaper {
    use super::{
        extract_macos_index_candidates, parse_file_url_to_path, MacIndexCandidate, PreviewImage,
        WallpaperSource, JPEG_QUALITY,
    };
    use anyhow::{anyhow, Context, Result};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    pub(super) fn resolve_wallpaper() -> Result<WallpaperSource> {
        let home = std::env::var("HOME").map(PathBuf::from).ok();

        // 1. macOS 14 Sonoma / 15 Sequoia / 16+ Index.plist（零权限弹窗、支持静态/动态/航拍/纯色）
        if let Some(home_dir) = &home {
            let index = home_dir
                .join("Library/Application Support/com.apple.wallpaper/Store/Index.plist");
            if index.is_file() {
                if let Some(root) = plutil_file_to_json(&index) {
                    let candidates = extract_macos_index_candidates(&root, plutil_bytes_to_json);
                    for c in candidates {
                        match c {
                            MacIndexCandidate::File(p) if p.is_file() => {
                                return Ok(WallpaperSource::File(p));
                            }
                            MacIndexCandidate::AerialAsset(id) => {
                                if let Some(p) = resolve_aerial_asset(home_dir, &id) {
                                    return Ok(WallpaperSource::File(p));
                                }
                            }
                            MacIndexCandidate::SolidColor(rgb) => {
                                return Ok(WallpaperSource::SolidColor(rgb));
                            }
                            _ => {}
                        }
                    }
                }
            }

            // 2. macOS 13 Ventura 及更早版本：只读查询 Dock/desktoppicture.db
            let db = home_dir.join("Library/Application Support/Dock/desktoppicture.db");
            if db.is_file() {
                if let Some(path) = query_legacy_dock_db(&db) {
                    return Ok(WallpaperSource::File(path));
                }
            }
        }

        // 3. 兜底系统自带默认壁纸
        let sys_dir = Path::new("/System/Library/Desktop Pictures");
        for name in [
            "Sequoia.heic",
            "Sonoma.heic",
            "Ventura.heic",
            "Monterey.heic",
            "Big Sur.heic",
            "Catalina.heic",
            "Mojave.heic",
        ] {
            let p = sys_dir.join(name);
            if p.is_file() {
                return Ok(WallpaperSource::File(p));
            }
        }
        if let Ok(entries) = std::fs::read_dir(sys_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file()
                    && matches!(
                        p.extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).as_deref(),
                        Some("heic" | "jpg" | "jpeg" | "png" | "tiff" | "tif")
                    )
                {
                    return Ok(WallpaperSource::File(p));
                }
            }
        }
        Err(anyhow!("未能读取当前 macOS 桌面壁纸"))
    }

    /// 使用系统内置 `sips`（及 `.mov` 航拍壁纸的 `qlmanage`）原生解码 HEIC/动态/TIFF/WebP/JPEG 并缩放到 JPEG
    pub(super) fn encode_with_native_tools(path: &Path, max: (u32, u32)) -> Result<PreviewImage> {
        let max_edge = max.0.max(max.1);
        let is_video = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "mov" | "mp4" | "m4v"));

        let tmp_dir = tempfile::tempdir().context("创建壁纸临时目录失败")?;
        let source_img = if is_video {
            let status = Command::new("/usr/bin/qlmanage")
                .args(["-t", "-s", &max_edge.to_string(), "-o"])
                .arg(tmp_dir.path())
                .arg(path)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .context("调用 qlmanage 抽取航拍壁纸帧失败")?;
            anyhow::ensure!(status.success(), "qlmanage 抽取航拍壁纸帧失败");
            std::fs::read_dir(tmp_dir.path())?
                .flatten()
                .map(|e| e.path())
                .find(|p| p.is_file())
                .ok_or_else(|| anyhow!("qlmanage 未生成航拍壁纸缩略图"))?
        } else {
            path.to_path_buf()
        };

        let out_jpg = tmp_dir.path().join("wallpaper.jpg");
        let status = Command::new("/usr/bin/sips")
            .args([
                "-Z",
                &max_edge.to_string(),
                "-s",
                "format",
                "jpeg",
                "-s",
                "formatOptions",
                &JPEG_QUALITY.to_string(),
            ])
            .arg(&source_img)
            .arg("--out")
            .arg(&out_jpg)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("调用 sips 转码 macOS 壁纸失败")?;
        anyhow::ensure!(status.success() && out_jpg.is_file(), "sips 转码壁纸失败");

        let size = image::image_dimensions(&out_jpg).unwrap_or((max.0, max.1));
        let jpeg = std::fs::read(&out_jpg).context("读取 sips 输出壁纸失败")?;
        anyhow::ensure!(!jpeg.is_empty(), "sips 输出壁纸为空");
        Ok(PreviewImage {
            display: size,
            size,
            jpeg,
        })
    }

    fn resolve_aerial_asset(home_dir: &Path, asset_id: &str) -> Option<PathBuf> {
        let safe_id = asset_id.trim();
        if safe_id.is_empty() || safe_id.contains('/') || safe_id.contains("..") {
            return None;
        }
        let candidates = [
            PathBuf::from(format!(
                "/Library/Application Support/com.apple.idleassetsd/Snapshots/{safe_id}.jpg"
            )),
            PathBuf::from(format!(
                "/Library/Application Support/com.apple.idleassetsd/Snapshots/{safe_id}.png"
            )),
            home_dir.join(format!(
                "Library/Application Support/com.apple.wallpaper/aerials/thumbnails/{safe_id}.png"
            )),
            home_dir.join(format!(
                "Library/Application Support/com.apple.wallpaper/aerials/thumbnails/{safe_id}.jpg"
            )),
            PathBuf::from(format!(
                "/Library/Application Support/com.apple.idleassetsd/Customer/4KSDR240FPS/{safe_id}.mov"
            )),
        ];
        candidates.into_iter().find(|p| p.is_file())
    }

    fn query_legacy_dock_db(db: &Path) -> Option<PathBuf> {
        let out = Command::new("/usr/bin/sqlite3")
            .arg("-readonly")
            .arg(db)
            .arg("SELECT value FROM data ORDER BY rowid DESC LIMIT 8;")
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            if let Some(p) = parse_file_url_to_path(line).filter(|p| p.is_file()) {
                return Some(p);
            }
        }
        None
    }

    fn plutil_file_to_json(path: &Path) -> Option<serde_json::Value> {
        let out = Command::new("/usr/bin/plutil")
            .args(["-convert", "json", "-o", "-"])
            .arg(path)
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| serde_json::from_slice(&out.stdout).ok())
            .flatten()
    }

    fn plutil_bytes_to_json(bytes: &[u8]) -> Option<serde_json::Value> {
        let mut child = Command::new("/usr/bin/plutil")
            .args(["-convert", "json", "-o", "-", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(bytes);
        }
        let out = child.wait_with_output().ok()?;
        out.status
            .success()
            .then(|| serde_json::from_slice(&out.stdout).ok())
            .flatten()
    }
}

// ───────────────────────────── Linux 系统壁纸读取 ─────────────────────────────

#[cfg(any(target_os = "linux", test))]
fn parse_linux_plasma_wallpaper(contents: &str) -> Option<PathBuf> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("Image=") {
            if let Some(p) = parse_file_url_to_path(val) {
                return Some(p);
            }
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_linux_fehbg(contents: &str) -> Option<PathBuf> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        // `feh --no-fehbg --bg-fill '/home/user/wall.jpg'`
        if let Some(start) = trimmed.find('\'') {
            if let Some(end) = trimmed[start + 1..].find('\'') {
                let candidate = &trimmed[start + 1..start + 1 + end];
                if !candidate.is_empty() {
                    return Some(PathBuf::from(candidate));
                }
            }
        }
    }
    None
}

/// 解析 `#RRGGBB` 十六进制纯色壁纸（如 GNOME `primary-color` 返回 `'#2c001e'`）
#[cfg(any(target_os = "linux", test))]
fn parse_hex_rgb(raw: &str) -> Option<[u8; 3]> {
    let s = raw.trim().trim_matches('\'').trim_matches('"');
    let hex = s.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

#[cfg(target_os = "linux")]
mod linux_wallpaper {
    use super::{
        parse_file_url_to_path, parse_hex_rgb, parse_linux_fehbg, parse_linux_plasma_wallpaper,
        WallpaperSource,
    };
    use anyhow::{anyhow, Result};
    use std::path::PathBuf;
    use std::process::Command;

    pub(super) fn resolve_wallpaper() -> Result<WallpaperSource> {
        // 1. GNOME / Ubuntu / Cinnamon / MATE
        let prefer_dark = run_cmd("gsettings", &["get", "org.gnome.desktop.interface", "color-scheme"])
            .is_some_and(|s| s.contains("prefer-dark"));
        let gsettings_queries: &[(&str, &str)] = if prefer_dark {
            &[
                ("org.gnome.desktop.background", "picture-uri-dark"),
                ("org.gnome.desktop.background", "picture-uri"),
                ("org.cinnamon.desktop.background", "picture-uri"),
                ("org.mate.background", "picture-filename"),
            ]
        } else {
            &[
                ("org.gnome.desktop.background", "picture-uri"),
                ("org.gnome.desktop.background", "picture-uri-dark"),
                ("org.cinnamon.desktop.background", "picture-uri"),
                ("org.mate.background", "picture-filename"),
            ]
        };
        for &(schema, key) in gsettings_queries {
            if let Some(val) = run_cmd("gsettings", &["get", schema, key]) {
                if let Some(p) = parse_file_url_to_path(&val).filter(|p| p.is_file()) {
                    return Ok(WallpaperSource::File(p));
                }
            }
        }

        // 2. KDE Plasma 5/6
        if let Ok(home) = std::env::var("HOME") {
            let home = PathBuf::from(home);
            let plasma = home.join(".config/plasma-org.kde.plasma.desktop-appletsrc");
            if let Ok(txt) = std::fs::read_to_string(&plasma) {
                if let Some(p) = parse_linux_plasma_wallpaper(&txt).filter(|p| p.is_file()) {
                    return Ok(WallpaperSource::File(p));
                }
            }
            // 3. feh / nitrogen
            if let Ok(txt) = std::fs::read_to_string(home.join(".fehbg")) {
                if let Some(p) = parse_linux_fehbg(&txt).filter(|p| p.is_file()) {
                    return Ok(WallpaperSource::File(p));
                }
            }
            if let Ok(txt) = std::fs::read_to_string(home.join(".config/nitrogen/bg-saved.cfg")) {
                for line in txt.lines() {
                    if let Some(val) = line.trim().strip_prefix("file=") {
                        let p = PathBuf::from(val.trim());
                        if p.is_file() {
                            return Ok(WallpaperSource::File(p));
                        }
                    }
                }
            }
        }

        // 4. XFCE
        if let Some(out) = run_cmd("xfconf-query", &["-c", "xfce4-desktop", "-l", "-v"]) {
            for line in out.lines() {
                if line.contains("last-image") {
                    if let Some(val) = line.split_whitespace().nth(1) {
                        let p = PathBuf::from(val);
                        if p.is_file() {
                            return Ok(WallpaperSource::File(p));
                        }
                    }
                }
            }
        }

        // 5. GNOME / Cinnamon / MATE 纯色桌面背景兜底
        for schema in [
            "org.gnome.desktop.background",
            "org.cinnamon.desktop.background",
            "org.mate.background",
        ] {
            if let Some(val) = run_cmd("gsettings", &["get", schema, "primary-color"]) {
                if let Some(rgb) = parse_hex_rgb(&val) {
                    return Ok(WallpaperSource::SolidColor(rgb));
                }
            }
        }

        Err(anyhow!("未能读取当前 Linux 桌面壁纸"))
    }

    fn run_cmd(bin: &str, args: &[&str]) -> Option<String> {
        let out = Command::new(bin).args(args).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(token: &str) -> DesktopPreviewRequest {
        DesktopPreviewRequest::new("viewer".into(), token.into(), 960, 540)
    }

    #[test]
    fn gate_checks_auth_before_policy_and_busy_state() {
        let mesh = HostAuthPolicy::MeshTrusted {
            network_token: "net".into(),
            password_token: None,
        };
        assert_eq!(gate_preview(&mesh, &req("net"), true, false), Ok(()));
        assert_eq!(
            gate_preview(&mesh, &req("bad"), false, true),
            Err(DesktopPreviewStatus::Unauthorized)
        );
        assert_eq!(
            gate_preview(&mesh, &req("net"), false, true),
            Err(DesktopPreviewStatus::Disabled)
        );
        assert_eq!(
            gate_preview(&mesh, &req("net"), true, true),
            Err(DesktopPreviewStatus::InSession)
        );

        let pw = HostAuthPolicy::MeshTrusted {
            network_token: "net".into(),
            password_token: Some("pw".into()),
        };
        assert_eq!(
            gate_preview(&pw, &req("net"), true, false),
            Err(DesktopPreviewStatus::NeedPassword)
        );
        assert_eq!(gate_preview(&pw, &req("pw"), true, false), Ok(()));
        assert_eq!(
            gate_preview(&pw, &req("x"), true, false),
            Err(DesktopPreviewStatus::Unauthorized)
        );

        let assist = HostAuthPolicy::Assistance("a".into());
        assert_eq!(
            gate_preview(&assist, &req("a"), true, false),
            Err(DesktopPreviewStatus::Disabled)
        );

        let mut forged = req("net");
        forged.preview_protocol = 16;
        assert_eq!(
            gate_preview(&mesh, &forged, true, false),
            Err(DesktopPreviewStatus::Unauthorized)
        );
    }

    #[test]
    fn downscale_rgb_box_averages_blocks() {
        // 4×2 RGB：左 2×2 纯蓝，右 2×2 纯红 → 2×1 RGB
        let mut src = Vec::new();
        for _ in 0..2 {
            src.extend_from_slice(&[0, 0, 255, 0, 0, 255, 255, 0, 0, 255, 0, 0]);
        }
        assert_eq!(downscale_rgb_box(&src, (4, 2), (2, 1)), vec![0, 0, 255, 255, 0, 0]);

        let flat = vec![42u8; 7 * 5 * 3];
        let out = downscale_rgb_box(&flat, (7, 5), (3, 2));
        assert_eq!(out.len(), 3 * 2 * 3);
        assert!(out.iter().all(|&v| v == 42));
    }

    #[test]
    fn parsers_handle_windows_macos_and_linux_wallpaper_metadata() {
        // Windows TranscodedImageCache
        let mut tic = vec![0u8; 24];
        for u in r"C:\Users\Test\wall.jpg".encode_utf16().chain(Some(0)) {
            tic.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(
            parse_windows_transcoded_image_cache(&tic).as_deref(),
            Some(r"C:\Users\Test\wall.jpg")
        );
        assert_eq!(parse_rgb_triplet("0 120 215"), Some([0, 120, 215]));
        assert_eq!(parse_rgb_triplet("invalid"), None);

        // URL percent decoding
        assert_eq!(
            parse_file_url_to_path("'file:///System/Library/Desktop%20Pictures/Sonoma.heic'"),
            Some(PathBuf::from("/System/Library/Desktop Pictures/Sonoma.heic"))
        );

        // macOS Index.plist JSON extraction
        let idx = serde_json::json!({
            "AllSpacesAndDisplays": {
                "Desktop": {
                    "Content": {
                        "Choices": [{
                            "Provider": "com.apple.wallpaper.choice.image",
                            "Files": [{ "relative": "file:///Users/a/My%20Wall.jpg" }]
                        }]
                    }
                }
            }
        });
        assert_eq!(
            extract_macos_index_candidates(&idx, |_| None),
            vec![MacIndexCandidate::File(PathBuf::from("/Users/a/My Wall.jpg"))]
        );

        // Linux KDE Plasma & fehbg
        assert_eq!(
            parse_linux_plasma_wallpaper("[Containments][1]\nImage=file:///usr/share/wall%201.png\n"),
            Some(PathBuf::from("/usr/share/wall 1.png"))
        );
        assert_eq!(
            parse_linux_fehbg("#!/bin/sh\nfeh --no-fehbg --bg-fill '/home/u/bg.jpg'\n"),
            Some(PathBuf::from("/home/u/bg.jpg"))
        );
        assert_eq!(parse_hex_rgb("'#2c001e'"), Some([0x2c, 0x00, 0x1e]));
        assert_eq!(parse_hex_rgb("#fff"), None);
    }

    #[test]
    fn jpeg_encoder_and_solid_color_wallpaper_work() -> Result<()> {
        let img = encode_solid_color_wallpaper([20, 120, 220], (1120, 700))?;
        assert_eq!(&img.jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&img.jpeg[img.jpeg.len() - 2..], &[0xFF, 0xD9]);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn reads_and_encodes_real_windows_system_wallpaper() -> Result<()> {
        let first = probe_and_encode_wallpaper((1120, 700), None)?;
        let key = match first {
            ProbeOutcome::Fresh { key, image } => {
                assert_eq!(&image.jpeg[..2], &[0xFF, 0xD8]);
                assert!(image.size.0 <= 1120 && image.size.1 <= 700);
                if let Ok(path) = std::env::var("LUCIDESK_WALLPAPER_DUMP") {
                    std::fs::write(path, &image.jpeg)?;
                }
                key
            }
            ProbeOutcome::CacheHit => panic!("first probe cannot be cache hit"),
        };
        // 相同壁纸第二次探测必须直接命中元数据缓存（零重编码）
        assert!(matches!(
            probe_and_encode_wallpaper((1120, 700), Some(key))?,
            ProbeOutcome::CacheHit
        ));
        Ok(())
    }
}
