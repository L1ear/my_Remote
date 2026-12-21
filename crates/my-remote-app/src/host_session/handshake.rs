//! 被控端 QUIC 握手认证、键盘映射解析与平台屏幕采集器初始化（含手机扩展副屏模式）。

use super::{HostAuthPolicy, WRONG_PASSWORD_MARKER};
use crate::config::NEED_PASSWORD_MARKER;
use anyhow::{anyhow, ensure, Context, Result};
use my_remote_media::display_orchestrator::HostDisplayCoordinator;
use my_remote_media::ScreenCapturer;
use my_remote_net::quic_transport::{QuicConnection, QuicHostServer, RecvStream, SendStream};
use my_remote_proto::preview::{is_host_control_request_frame, is_preview_request_frame};
use my_remote_proto::{
    decode_frame_payload, read_frame_payload_limited, read_framed_msg_limited, ClientHello,
    DesktopPreviewRequest, DisplayInputArea, HostControlRequest, KeymapProfile, PlatformOs,
    SessionMode, DESKTOP_PROTOCOL_VERSION,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;

#[cfg(windows)]
use my_remote_media::dxgi::DxgiCapturer;
#[cfg(target_os = "macos")]
use my_remote_media::macos_capture::MacOsCapturer;
#[cfg(target_os = "linux")]
use my_remote_media::linux_capture::LinuxX11Capturer;
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
use my_remote_media::SyntheticCodeCapturer;

pub(super) type ClientHandshake = (SendStream, RecvStream, ClientHello);

/// 同一桌面端口上的首帧分流结果：完整远控会话握手、桌面壁纸预览或独立主机控制指令
pub(super) enum HostRequest {
    Desktop(ClientHandshake),
    Preview {
        tx: SendStream,
        request: DesktopPreviewRequest,
    },
    Control {
        tx: SendStream,
        request: HostControlRequest,
    },
}

/// 读取首条双向流首帧并按协议魔数分流
pub(super) async fn read_host_request(conn: &QuicConnection) -> Result<HostRequest> {
    timeout(Duration::from_secs(10), async {
        let (tx, mut rx) = conn.accept_bi().await?;
        let payload = read_frame_payload_limited(&mut rx, 4096).await?;
        if is_preview_request_frame(&payload) {
            let request = decode_frame_payload(&payload)?;
            Ok(HostRequest::Preview { tx, request })
        } else if is_host_control_request_frame(&payload) {
            let request = decode_frame_payload(&payload)?;
            Ok(HostRequest::Control { tx, request })
        } else {
            let hello = decode_frame_payload(&payload)?;
            Ok(HostRequest::Desktop((tx, rx, hello)))
        }
    })
    .await?
}

pub(super) async fn read_client_hello(conn: &QuicConnection) -> Result<ClientHandshake> {
    timeout(Duration::from_secs(10), async {
        let (tx, mut rx) = conn.accept_bi().await?;
        let hello = read_framed_msg_limited(&mut rx, 4096).await?;
        Ok((tx, rx, hello))
    })
    .await?
}

pub(super) async fn accept_assistance_client(
    server: &QuicHostServer,
    auth: &HostAuthPolicy,
    lifetime: Duration,
) -> Result<(QuicConnection, ClientHandshake)> {
    timeout(lifetime, async {
        loop {
            let incoming = server.accept().await.context("共享已结束")?;
            let attempt = timeout(Duration::from_secs(10), async {
                let conn = incoming.await?;
                let hello = read_client_hello(&conn).await?;
                if let Err(error) = verify_auth(auth, &hello.2) {
                    conn.close(1u32.into(), b"invalid pairing or protocol");
                    return Err(error);
                }
                Ok::<_, anyhow::Error>((conn, hello))
            })
            .await;
            if let Ok(Ok(client)) = attempt {
                return Ok::<_, anyhow::Error>(client);
            }
        }
    })
    .await
    .context("连接邀请已过期")?
}

pub(super) fn verify_auth(policy: &HostAuthPolicy, hello: &ClientHello) -> Result<()> {
    ensure!(
        hello.protocol_version == DESKTOP_PROTOCOL_VERSION,
        "桌面协议版本不匹配 (主控端=v{}, 被控端=v{}，请同步升级两端程序)",
        hello.protocol_version,
        DESKTOP_PROTOCOL_VERSION
    );
    match policy {
        HostAuthPolicy::PairingCode(token) => {
            ensure!(hello.auth_token == *token, "配对码不匹配");
            Ok(())
        }
        HostAuthPolicy::Assistance(token) => {
            ensure!(hello.auth_token == *token, "协助凭据无效");
            Ok(())
        }
        HostAuthPolicy::MeshTrusted {
            network_token,
            password_token,
        } => match password_token {
            None => {
                ensure!(
                    hello.auth_token == *network_token,
                    "私人网络凭证不匹配，请确认双方使用相同的网络名称与密钥"
                );
                Ok(())
            }
            Some(pw_tok) => {
                if hello.auth_token == *pw_tok {
                    Ok(())
                } else if hello.auth_token == *network_token {
                    Err(anyhow!("{NEED_PASSWORD_MARKER}"))
                } else {
                    Err(anyhow!("{WRONG_PASSWORD_MARKER}"))
                }
            }
        },
    }
}

pub(super) fn resolve_keymap(hello: &ClientHello) -> KeymapProfile {
    match (
        hello.preferred_keymap,
        hello.client_os,
        PlatformOs::current(),
    ) {
        (KeymapProfile::Native, PlatformOs::MacOs, PlatformOs::Windows | PlatformOs::Linux) => {
            KeymapProfile::MacToWinLinuxCoder
        }
        (KeymapProfile::Native, PlatformOs::Windows | PlatformOs::Linux, PlatformOs::MacOs) => {
            KeymapProfile::WinLinuxToMacCoder
        }
        (explicit, _, _) => explicit,
    }
}

pub(super) fn create_platform_capturer(
    display_coord: &Arc<HostDisplayCoordinator>,
) -> Result<Box<dyn ScreenCapturer>> {
    #[cfg(windows)]
    {
        Ok(Box::new(DxgiCapturer::new_with_coordinator(
            display_coord.capture_bridge(),
        )?))
    }
    #[cfg(target_os = "macos")]
    {
        let _ = display_coord;
        Ok(Box::new(MacOsCapturer::new()?))
    }
    #[cfg(target_os = "linux")]
    {
        let _ = display_coord;
        Ok(Box::new(LinuxX11Capturer::new().context(
            "Linux X11 桌面采集不可用（请确认运行在 X11 图形会话且已配置 DISPLAY / XAUTHORITY）",
        )?))
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = display_coord;
        Ok(Box::new(SyntheticCodeCapturer::new(1920, 1080)))
    }
}

/// 按会话模式创建采集器：
/// - `SessionMode::Desktop`：采集主显示器（保留原有无头自动虚拟屏逻辑）；
/// - `SessionMode::ExtendedDisplay`：保持电脑主屏不动，挂载并独占采集一块新的扩展虚拟副屏（手机无线副屏）。
pub(super) fn create_capturer_for_mode(
    display_coord: &Arc<HostDisplayCoordinator>,
    mode: SessionMode,
) -> Result<(Box<dyn ScreenCapturer>, Option<DisplayInputArea>)> {
    match mode {
        SessionMode::Desktop => {
            display_coord.prepare_initial_display((1920, 1080));
            let cap = create_platform_capturer(display_coord)?;
            Ok((cap, None))
        }
        SessionMode::ExtendedDisplay { width, height, .. } => {
            create_extended_display_capturer(display_coord, width, height)
        }
    }
}

fn create_extended_display_capturer(
    display_coord: &Arc<HostDisplayCoordinator>,
    req_w: u32,
    req_h: u32,
) -> Result<(Box<dyn ScreenCapturer>, Option<DisplayInputArea>)> {
    let target_w = (req_w.clamp(800, 3840) & !1).max(800);
    let target_h = (req_h.clamp(600, 2160) & !1).max(600);

    #[cfg(windows)]
    {
        use std::collections::HashSet;
        if !my_remote_media::win_vdd::query_driver_status().is_ready() {
            anyhow::bail!(
                "电脑端尚未安装 Parsec 虚拟显示器驱动，请先在「手机连接」或「设置 → 显示」页面点击一键安装虚拟显示器驱动"
            );
        }
        let before: HashSet<[u16; 32]> = my_remote_media::dxgi::additional_displays()
            .unwrap_or_default()
            .into_iter()
            .map(|(dev, _, _)| dev)
            .collect();

        display_coord
            .add_extended(Some((target_w, target_h)))
            .context("创建扩展虚拟副屏失败，请确认 Parsec 虚拟显示器驱动已就绪")?;

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut chosen: Option<[u16; 32]> = None;
        while std::time::Instant::now() < deadline {
            if let Ok(list) = my_remote_media::dxgi::additional_displays() {
                if let Some((dev, _, _)) = list.iter().find(|(d, _, _)| !before.contains(d)) {
                    chosen = Some(*dev);
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(80));
        }

        // 若系统复用了某个既有副屏槽位，则回退取最后一个扩展屏
        let dev = match chosen {
            Some(d) => d,
            None => my_remote_media::dxgi::additional_displays()
                .ok()
                .and_then(|l| l.last().map(|(d, _, _)| *d))
                .context("扩展虚拟副屏已插入，但未能从 Windows 显示拓扑中识别出该副屏（请确认 Windows 处于「扩展」多屏模式）")?,
        };

        // 尽力匹配手机请求分辨率
        let _ = my_remote_media::display_control::set_device_resolution_by_name(
            &dev, target_w, target_h,
        );
        std::thread::sleep(Duration::from_millis(120));

        let cap = DxgiCapturer::for_display(dev)
            .context("打开扩展虚拟副屏 DXGI 采集通道失败")?;
        let area = cap.input_area();
        let size = cap.display_size();
        tracing::info!(
            "手机无线扩展副屏已就绪: {}×{} (请求 {}×{}, input_area={:?})",
            size.0,
            size.1,
            target_w,
            target_h,
            area
        );
        Ok((Box::new(cap), area))
    }

    #[cfg(target_os = "macos")]
    {
        let _ = (display_coord, target_w, target_h);
        let displays = my_remote_media::macos_capture::additional_displays()
            .context("查询 macOS 副屏列表失败")?;
        let (display_id, _, _) = displays.last().copied().context(
            "macOS 端未检测到可用的扩展副屏（请先使用 BetterDisplay 等工具创建虚拟副屏后再连接）",
        )?;
        let cap = MacOsCapturer::for_display(display_id)
            .context("打开 macOS 扩展副屏采集通道失败")?;
        let area = cap.input_area();
        Ok((Box::new(cap), area))
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (display_coord, target_w, target_h);
        anyhow::bail!("当前被控端系统暂不支持动态创建无线扩展副屏（目前支持 Windows 虚拟扩展副屏与 macOS 副屏）")
    }
}
