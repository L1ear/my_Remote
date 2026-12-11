//! 被控端桌面缩略图预览服务：
//! - 与远控会话共用 QUIC 监听端口与鉴权策略，但**完全旁路**会话编排（不占用会话槽、不广播「正在被控」、
//!   不挂载虚拟屏、不唤醒显示器、不启用隐私屏保）；
//! - 每次按需创建一次性平台采集器抓取单帧主屏画面，面积平均降采样后编码为 JPEG；
//! - 进程级 3 秒结果缓存 + 串行采集闸门，防止多台主控端同时轮询时反复初始化 DXGI / ScreenCaptureKit。

use super::HostAuthPolicy;
use crate::config::{local_hostname, AppConfig};
use anyhow::{ensure, Context, Result};
use my_remote_media::ScreenCapturer;
use my_remote_net::quic_transport::{QuicConnection, SendStream};
use my_remote_proto::preview::fit_preview_size;
use my_remote_proto::{
    write_framed_msg, DesktopPreviewRequest, DesktopPreviewResponse, DesktopPreviewStatus,
    PlatformOs, DESKTOP_PREVIEW_PROTOCOL,
};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::time::timeout;

/// 同一尺寸的预览结果在该时间窗内直接复用
const PREVIEW_CACHE_TTL: Duration = Duration::from_secs(3);
/// 单帧采集的总预算（含采集器初始化后等待首帧）
const CAPTURE_BUDGET: Duration = Duration::from_millis(1800);
const JPEG_QUALITY: u8 = 80;

struct CachedPreview {
    at: Instant,
    max: (u32, u32),
    response: DesktopPreviewResponse,
}

static PREVIEW_CACHE: tokio::sync::Mutex<Option<CachedPreview>> =
    tokio::sync::Mutex::const_new(None);

/// 处理一次预览请求：写回响应后等待主控端读取并关闭连接
pub(super) async fn serve_preview(
    conn: &QuicConnection,
    mut tx: SendStream,
    request: DesktopPreviewRequest,
    auth: &HostAuthPolicy,
    slot: &Semaphore,
) -> Result<()> {
    let host_name = local_hostname();
    let allow_preview = AppConfig::load_effective_for_host().allow_desktop_preview;
    let response = match gate_preview(auth, &request, allow_preview, slot.available_permits() == 0) {
        Err(status) => DesktopPreviewResponse::status_only(status, None, host_name),
        Ok(()) => capture_preview_cached((request.max_width, request.max_height), host_name).await,
    };
    tracing::debug!(
        "桌面预览请求 {} ({}) → {:?} {}B",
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

async fn capture_preview_cached(max: (u32, u32), host_name: String) -> DesktopPreviewResponse {
    let max = (
        max.0.clamp(16, my_remote_proto::preview::MAX_PREVIEW_EDGE),
        max.1.clamp(16, my_remote_proto::preview::MAX_PREVIEW_EDGE),
    );
    // 持锁期间完成采集：天然串行化并发请求，后到者直接命中缓存
    let mut cache = PREVIEW_CACHE.lock().await;
    if let Some(hit) = cache.as_ref() {
        if hit.max == max && hit.at.elapsed() < PREVIEW_CACHE_TTL {
            return hit.response.clone();
        }
    }
    let result = tokio::task::spawn_blocking(move || capture_preview_blocking(max))
        .await
        .map_err(anyhow::Error::from)
        .and_then(|r| r);
    let response = match result {
        Ok(img) => DesktopPreviewResponse {
            preview_protocol: DESKTOP_PREVIEW_PROTOCOL,
            status: DesktopPreviewStatus::Ok,
            message: None,
            host_name,
            host_os: PlatformOs::current(),
            display_width: img.display.0,
            display_height: img.display.1,
            image_width: img.size.0,
            image_height: img.size.1,
            captured_unix_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default(),
            jpeg: img.jpeg,
        },
        Err(e) => {
            tracing::info!("桌面预览采集失败: {e:#}");
            return DesktopPreviewResponse::status_only(
                DesktopPreviewStatus::Unavailable,
                Some(format!("{e:#}")),
                host_name,
            );
        }
    };
    *cache = Some(CachedPreview {
        at: Instant::now(),
        max,
        response: response.clone(),
    });
    response
}

struct PreviewImage {
    display: (u32, u32),
    size: (u32, u32),
    jpeg: Vec<u8>,
}

fn capture_preview_blocking(max: (u32, u32)) -> Result<PreviewImage> {
    let mut capturer = create_preview_capturer()?;
    let deadline = Instant::now() + CAPTURE_BUDGET;
    let mut last_err = None;
    while Instant::now() < deadline {
        match capturer.capture_in_place(150) {
            Ok(Some(_)) => {
                last_err = None;
                break;
            }
            Ok(None) => {}
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(Duration::from_millis(60));
            }
        }
    }
    let (w, h) = capturer.display_size();
    let bgra = capturer.latest_bgra();
    let needed = (w as usize) * (h as usize) * 4;
    if w == 0 || h == 0 || bgra.len() < needed {
        return Err(last_err
            .unwrap_or_else(|| anyhow::anyhow!("未能采集到桌面画面（显示器可能已休眠或屏幕已锁定）")));
    }
    let size = fit_preview_size((w, h), max);
    let rgb = downscale_bgra_to_rgb(&bgra[..needed], (w, h), size);
    let jpeg = encode_jpeg(&rgb, size, JPEG_QUALITY)?;
    Ok(PreviewImage {
        display: (w, h),
        size,
        jpeg,
    })
}

fn create_preview_capturer() -> Result<Box<dyn ScreenCapturer>> {
    #[cfg(windows)]
    {
        // 预览绝不自动挂载虚拟屏：关闭 auto VDD，仅采集当前真实活动主屏
        Ok(Box::new(my_remote_media::dxgi::DxgiCapturer::new_with_virtual_display(false)?))
    }
    #[cfg(target_os = "macos")]
    {
        ensure!(
            my_remote_media::macos_capture::has_screen_capture_access(),
            "被控端尚未授予「屏幕录制」权限"
        );
        Ok(Box::new(my_remote_media::macos_capture::MacOsCapturer::new()?))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Box::new(
            my_remote_media::linux_capture::LinuxX11Capturer::new()
                .context("Linux X11 桌面采集不可用")?,
        ))
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Ok(Box::new(my_remote_media::SyntheticCodeCapturer::new(1920, 1080)))
    }
}

/// 面积平均（box filter）降采样：紧密排列 BGRA → 紧密排列 RGB
pub(super) fn downscale_bgra_to_rgb(src: &[u8], src_size: (u32, u32), dst_size: (u32, u32)) -> Vec<u8> {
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
            let row = &src[sy * sw * 4..(sy + 1) * sw * 4];
            for (x, &(x0, x1)) in x_spans.iter().enumerate() {
                let (mut b, mut g, mut r) = (0u32, 0u32, 0u32);
                for px in row[x0 * 4..x1 * 4].chunks_exact(4) {
                    b += u32::from(px[0]);
                    g += u32::from(px[1]);
                    r += u32::from(px[2]);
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
        "缩略图缓冲尺寸不匹配"
    );
    let mut out = Vec::with_capacity(rgb.len() / 8);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
        .encode(rgb, size.0, size.1, image::ExtendedColorType::Rgb8)
        .context("JPEG 编码失败")?;
    Ok(out)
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
    fn downscale_averages_blocks_and_swaps_channels() {
        // 4×2 BGRA：左 2×2 纯蓝，右 2×2 纯红 → 2×1 RGB
        let mut src = Vec::new();
        for _ in 0..2 {
            src.extend_from_slice(&[255, 0, 0, 255, 255, 0, 0, 255, 0, 0, 255, 255, 0, 0, 255, 255]);
        }
        let out = downscale_bgra_to_rgb(&src, (4, 2), (2, 1));
        assert_eq!(out, vec![0, 0, 255, 255, 0, 0]);

        // 非整数比例与 1:1 透传
        let src = vec![10u8; 7 * 5 * 4];
        let out = downscale_bgra_to_rgb(&src, (7, 5), (3, 2));
        assert_eq!(out.len(), 3 * 2 * 3);
        assert!(out.iter().all(|&v| v == 10));
        let out = downscale_bgra_to_rgb(&src, (7, 5), (7, 5));
        assert!(out.iter().all(|&v| v == 10));
    }

    #[test]
    #[ignore = "Requires an unlocked interactive desktop"]
    fn captures_real_desktop_thumbnail() -> Result<()> {
        let img = capture_preview_blocking((1120, 700))?;
        assert!(img.size.0 <= 1120 && img.size.1 <= 700);
        assert_eq!(&img.jpeg[..2], &[0xFF, 0xD8]);
        if let Ok(path) = std::env::var("LUCIDESK_PREVIEW_DUMP") {
            std::fs::write(path, &img.jpeg)?;
        }
        Ok(())
    }

    #[test]
    fn jpeg_encoder_emits_valid_soi_eoi_markers() -> Result<()> {
        let rgb = vec![128u8; 64 * 36 * 3];
        let jpeg = encode_jpeg(&rgb, (64, 36), 80)?;
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);
        Ok(())
    }
}
