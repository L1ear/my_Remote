//! 被控端 QUIC 握手认证、键盘映射解析与平台屏幕采集器初始化。

use super::{HostAuthPolicy, WRONG_PASSWORD_MARKER};
use crate::config::NEED_PASSWORD_MARKER;
use anyhow::{anyhow, ensure, Context, Result};
use my_remote_media::display_orchestrator::HostDisplayCoordinator;
use my_remote_media::ScreenCapturer;
use my_remote_net::quic_transport::{QuicConnection, QuicHostServer, RecvStream, SendStream};
use my_remote_proto::preview::is_preview_request_frame;
use my_remote_proto::{
    decode_frame_payload, read_frame_payload_limited, read_framed_msg_limited, ClientHello,
    DesktopPreviewRequest, KeymapProfile, PlatformOs, DESKTOP_PROTOCOL_VERSION,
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

/// 同一桌面端口上的首帧分流结果：完整远控会话握手，或一次性桌面缩略图预览请求
pub(super) enum HostRequest {
    Desktop(ClientHandshake),
    Preview {
        tx: SendStream,
        request: DesktopPreviewRequest,
    },
}

/// 读取首条双向流首帧并按 `DESKTOP_PREVIEW_PROTOCOL` 魔数分流
pub(super) async fn read_host_request(conn: &QuicConnection) -> Result<HostRequest> {
    timeout(Duration::from_secs(10), async {
        let (tx, mut rx) = conn.accept_bi().await?;
        let payload = read_frame_payload_limited(&mut rx, 4096).await?;
        if is_preview_request_frame(&payload) {
            let request = decode_frame_payload(&payload)?;
            Ok(HostRequest::Preview { tx, request })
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
