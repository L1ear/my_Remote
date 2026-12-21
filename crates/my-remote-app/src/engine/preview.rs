//! 主控端桌面缩略图预览拉取：
//! - 设备列表选中某台在线设备时，由前端按需（含定时刷新）发起 `RequestDesktopPreview`；
//! - 独立一次性 QUIC 连接（复用私人网络 mTLS 校验与证书钉扎），与正式远控会话完全隔离；
//! - 同一目标 IP 同时最多一个在途请求，结果经 [`PreviewHub`] 发件箱交付 GUI 线程，
//!   以独立脚本通道推送给 WebView（不进入高频克隆的 `EngineUiSnapshot`，避免大图拖慢状态同步）。

use super::lock_unpoisoned;
use crate::config::local_hostname;
use anyhow::{anyhow, Context};
use base64::Engine as _;
use my_remote_net::quic_transport::QuicViewerClient;
use my_remote_proto::preview::MAX_PREVIEW_RESPONSE_BYTES;
use my_remote_proto::{
    decode_frame_payload, read_frame_payload_limited, read_framed_msg_limited, write_framed_msg,
    DesktopPreviewRequest, DesktopPreviewResponse, DesktopPreviewStatus, HostControlRequest,
    HostControlResponse, PlatformOs, DESKTOP_PREVIEW_PROTOCOL, HOST_CONTROL_PROTOCOL,
};
use serde::Serialize;
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio::time::timeout;

/// 请求的缩略图尺寸上限（适配 Hub 预览舞台在 1.5x～2x 缩放下的清晰显示）
pub(super) const PREVIEW_MAX_SIZE: (u32, u32) = (1120, 700);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(7);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(9);

/// 推送给 Hub 前端的单条预览结果
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DesktopPreviewUpdate {
    pub target_ip: String,
    /// ok / password / unauthorized / disabled / busy / unavailable / unsupported / unreachable / error
    pub state: &'static str,
    pub message: Option<String>,
    pub image: Option<String>,
    pub host_name: String,
    pub host_os: &'static str,
    pub display_width: u32,
    pub display_height: u32,
    pub image_width: u32,
    pub image_height: u32,
    pub captured_unix_ms: u64,
    pub latency_ms: u64,
    /// 若目标设备正在被远控 (`state == "busy"`)，返回当前正在控制它的主控端名称
    pub active_controller: Option<String>,
}

impl DesktopPreviewUpdate {
    pub(super) fn failure(target_ip: &str, state: &'static str, message: impl Into<String>) -> Self {
        Self {
            target_ip: target_ip.to_string(),
            state,
            message: Some(message.into()),
            image: None,
            host_name: String::new(),
            host_os: "",
            display_width: 0,
            display_height: 0,
            image_width: 0,
            image_height: 0,
            captured_unix_ms: 0,
            latency_ms: 0,
            active_controller: None,
        }
    }
}

/// 引擎与 GUI 共享的预览发件箱 + 在途去重表
#[derive(Debug, Default)]
pub struct PreviewHub {
    outbox: Mutex<Vec<DesktopPreviewUpdate>>,
    inflight: Mutex<HashSet<String>>,
}

impl PreviewHub {
    /// 取出全部待推送结果（同一 IP 仅保留最新一条）
    pub fn drain(&self) -> Vec<DesktopPreviewUpdate> {
        let mut items = std::mem::take(&mut *lock_unpoisoned(&self.outbox));
        let mut seen = HashSet::new();
        items.reverse();
        items.retain(|u| seen.insert(u.target_ip.clone()));
        items.reverse();
        items
    }

    pub(super) fn try_begin(&self, ip: &str) -> bool {
        lock_unpoisoned(&self.inflight).insert(ip.to_string())
    }

    pub(super) fn publish(&self, update: DesktopPreviewUpdate) {
        lock_unpoisoned(&self.inflight).remove(&update.target_ip);
        lock_unpoisoned(&self.outbox).push(update);
    }
}

/// 失败原因分类：仅握手成功后的协议层异常才判定为「对端版本过旧」
#[derive(Debug)]
pub(super) enum PreviewFetchError {
    Unreachable(anyhow::Error),
    Legacy,
    Other(anyhow::Error),
}

pub(super) async fn fetch_desktop_preview(
    client: &QuicViewerClient,
    target_addr: SocketAddr,
    auth_token: String,
) -> std::result::Result<DesktopPreviewResponse, PreviewFetchError> {
    let conn = match timeout(CONNECT_TIMEOUT, client.connect(target_addr)).await {
        Ok(Ok(conn)) => conn,
        Ok(Err(e)) => {
            let msg = format!("{e:#}");
            return Err(
                if msg.contains(my_remote_net::quic_transport::MESH_CERT_FINGERPRINT_CHANGED_MARKER) {
                    PreviewFetchError::Other(anyhow!("设备身份证书已变更，请先连接一次并确认信任"))
                } else {
                    PreviewFetchError::Unreachable(e)
                },
            );
        }
        Err(_) => return Err(PreviewFetchError::Unreachable(anyhow!("连接超时"))),
    };
    let outcome = async {
        let (mut tx, mut rx) = conn.open_bi().await.map_err(|_| PreviewFetchError::Legacy)?;
        let request = DesktopPreviewRequest::new(
            local_hostname(),
            auth_token,
            PREVIEW_MAX_SIZE.0,
            PREVIEW_MAX_SIZE.1,
        );
        write_framed_msg(&mut tx, &request)
            .await
            .map_err(PreviewFetchError::Other)?;
        let _ = tx.finish();
        let payload = match timeout(
            RESPONSE_TIMEOUT,
            read_frame_payload_limited(&mut rx, MAX_PREVIEW_RESPONSE_BYTES),
        )
        .await
        {
            Err(_) => return Err(PreviewFetchError::Other(anyhow!("等待对端壁纸超时"))),
            Ok(Err(_)) => return Err(PreviewFetchError::Legacy),
            Ok(Ok(p)) => p,
        };
        match decode_frame_payload::<DesktopPreviewResponse>(&payload) {
            Ok(r) if r.preview_protocol == DESKTOP_PREVIEW_PROTOCOL => Ok(r),
            _ => Err(PreviewFetchError::Legacy),
        }
    }
    .await;
    conn.close(0u32.into(), b"preview done");
    outcome
}

fn os_key(os: PlatformOs) -> &'static str {
    match os {
        PlatformOs::Windows => "win",
        PlatformOs::MacOs => "mac",
        PlatformOs::Linux => "linux",
        PlatformOs::Other => "other",
    }
}

/// 将拉取结果映射为前端结构化预览状态
pub(super) fn to_update(
    target_ip: &str,
    started: Instant,
    result: std::result::Result<DesktopPreviewResponse, PreviewFetchError>,
) -> DesktopPreviewUpdate {
    let latency_ms = started.elapsed().as_millis() as u64;
    let resp = match result {
        Ok(r) => r,
        Err(PreviewFetchError::Legacy) => {
            return DesktopPreviewUpdate::failure(
                target_ip,
                "unsupported",
                "对方的 Lucidesk 版本较旧，升级后即可预览桌面",
            )
        }
        Err(PreviewFetchError::Unreachable(e)) => {
            return DesktopPreviewUpdate::failure(
                target_ip,
                "unreachable",
                format!("暂时无法连接到该设备（{e:#}）"),
            )
        }
        Err(PreviewFetchError::Other(e)) => {
            return DesktopPreviewUpdate::failure(target_ip, "error", format!("{e:#}"))
        }
    };
    let (state, default_msg) = match resp.status {
        DesktopPreviewStatus::Ok => ("ok", None),
        DesktopPreviewStatus::NeedPassword => ("password", Some("对方已启用访问密码，连接验证后即可查看".to_string())),
        DesktopPreviewStatus::Unauthorized => ("unauthorized", Some("私人网络凭证不一致，无法预览".to_string())),
        DesktopPreviewStatus::Disabled => ("disabled", Some("对方已关闭壁纸预览".to_string())),
        DesktopPreviewStatus::InSession => (
            "busy",
            Some(match resp.active_controller.as_deref() {
                Some(name) if !name.is_empty() => format!("正被「{name}」远程控制中"),
                _ => "该设备正在被远程控制".to_string(),
            }),
        ),
        DesktopPreviewStatus::Unavailable => ("unavailable", Some("暂未获取到对方的系统桌面壁纸".to_string())),
    };
    let image = (state == "ok" && !resp.jpeg.is_empty()).then(|| {
        format!(
            "data:image/jpeg;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&resp.jpeg)
        )
    });
    DesktopPreviewUpdate {
        target_ip: target_ip.to_string(),
        state: if state == "ok" && image.is_none() { "unavailable" } else { state },
        message: resp.message.or(default_msg),
        image,
        host_name: resp.host_name,
        host_os: os_key(resp.host_os),
        display_width: resp.display_width,
        display_height: resp.display_height,
        image_width: resp.image_width,
        image_height: resp.image_height,
        captured_unix_ms: resp.captured_unix_ms,
        latency_ms,
        active_controller: resp.active_controller,
    }
}

/// 发送独立管理指令：断开占用目标主机的其他主控端（不建立新的远控会话）
pub(super) async fn send_host_disconnect(
    target_addr: SocketAddr,
    network_token: &str,
    auth_token: String,
    expected_fingerprint: Option<&str>,
) -> anyhow::Result<HostControlResponse> {
    let client = QuicViewerClient::new_mesh_verified(network_token, expected_fingerprint)
        .context("初始化加密管理通道失败")?;
    let conn = timeout(CONNECT_TIMEOUT, client.connect(target_addr))
        .await
        .map_err(|_| anyhow!("连接目标主机超时"))??;
    let outcome = async {
        let (mut tx, mut rx) = conn.open_bi().await?;
        let req = HostControlRequest::disconnect_active(local_hostname(), auth_token);
        write_framed_msg(&mut tx, &req).await?;
        let _ = tx.finish();
        let resp: HostControlResponse = timeout(
            RESPONSE_TIMEOUT,
            read_framed_msg_limited(&mut rx, 4096),
        )
        .await
        .map_err(|_| anyhow!("等待主机响应超时"))??;
        anyhow::ensure!(
            resp.control_protocol == HOST_CONTROL_PROTOCOL,
            "目标主机版本较旧，不支持远程断开其他设备"
        );
        Ok(resp)
    }
    .await;
    conn.close(0u32.into(), b"host control done");
    outcome
}

/// 一次性拉取并发布结果（由 `EngineRuntime` 在受监管的后台任务中调用）
pub(super) async fn run_preview_task(
    hub: &PreviewHub,
    target_ip: String,
    target_addr: SocketAddr,
    network_token: String,
    expected_fingerprint: Option<String>,
) {
    let started = Instant::now();
    let update = match QuicViewerClient::new_mesh_verified(&network_token, expected_fingerprint.as_deref())
        .context("初始化加密通道失败")
    {
        Ok(client) => {
            let result = fetch_desktop_preview(&client, target_addr, network_token).await;
            to_update(&target_ip, started, result)
        }
        Err(e) => DesktopPreviewUpdate::failure(&target_ip, "error", format!("{e:#}")),
    };
    hub.publish(update);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_response(jpeg: Vec<u8>) -> DesktopPreviewResponse {
        DesktopPreviewResponse {
            preview_protocol: DESKTOP_PREVIEW_PROTOCOL,
            status: DesktopPreviewStatus::Ok,
            message: None,
            host_name: "studio".into(),
            host_os: PlatformOs::MacOs,
            display_width: 3024,
            display_height: 1964,
            image_width: 1078,
            image_height: 700,
            captured_unix_ms: 42,
            active_controller: None,
            jpeg,
        }
    }

    #[test]
    fn maps_statuses_to_frontend_states() {
        let t = Instant::now();
        let u = to_update("10.0.0.2", t, Ok(ok_response(vec![0xFF, 0xD8, 0xFF, 0xD9])));
        assert_eq!(u.state, "ok");
        assert!(u.image.as_deref().unwrap().starts_with("data:image/jpeg;base64,"));
        assert_eq!(u.host_os, "mac");

        let u = to_update("10.0.0.2", t, Ok(ok_response(Vec::new())));
        assert_eq!(u.state, "unavailable");

        let mut busy = ok_response(Vec::new());
        busy.status = DesktopPreviewStatus::InSession;
        let u = to_update("10.0.0.2", t, Ok(busy));
        assert_eq!(u.state, "busy");
        assert!(u.message.is_some());

        assert_eq!(to_update("ip", t, Err(PreviewFetchError::Legacy)).state, "unsupported");
        assert_eq!(
            to_update("ip", t, Err(PreviewFetchError::Unreachable(anyhow!("x")))).state,
            "unreachable"
        );
    }

    #[test]
    fn hub_dedupes_inflight_and_keeps_latest_per_ip() {
        let hub = PreviewHub::default();
        assert!(hub.try_begin("a"));
        assert!(!hub.try_begin("a"));
        hub.publish(DesktopPreviewUpdate::failure("a", "error", "1"));
        assert!(hub.try_begin("a"));
        hub.publish(DesktopPreviewUpdate::failure("a", "error", "2"));
        hub.publish(DesktopPreviewUpdate::failure("b", "error", "3"));
        let drained = hub.drain();
        assert_eq!(drained.len(), 2);
        assert_eq!(drained[0].message.as_deref(), Some("2"));
        assert_eq!(drained[1].target_ip, "b");
        assert!(hub.drain().is_empty());
    }
}
