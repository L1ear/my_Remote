//! 桌面缩略图预览协议（主控端在设备列表中选中某台设备时，按需拉取一帧低分辨率 JPEG 桌面快照）。
//!
//! 设计要点：
//! - 预览连接复用被控端同一 QUIC 端口与私人网络 mTLS 通道，首条双向流的首帧位置与 `ClientHello` 共用；
//! - 首帧前 2 字节（bincode fixint 小端 `u16`）为独立的 [`DESKTOP_PREVIEW_PROTOCOL`] 魔数，
//!   与 `ClientHello::protocol_version`（个位/十位数）永不冲突，因此新版被控端可零歧义分流，
//!   旧版被控端则会按「协议版本不匹配」拒绝，主控端据此优雅降级为「对端版本过旧」；
//! - 预览会话绝不触发「正在被控」状态、虚拟屏挂载、隐私屏保或唤醒显示器等副作用。

use serde::{Deserialize, Serialize};

use crate::PlatformOs;

/// 桌面预览请求/响应的首字段魔数（ASCII "PV"）
pub const DESKTOP_PREVIEW_PROTOCOL: u16 = 0x5650;
/// 主控端远程管理请求/响应的首字段魔数（ASCII "HC"，用于如「仅断开对方远控」等无会话管理指令）
pub const HOST_CONTROL_PROTOCOL: u16 = 0x4348;
/// 预览请求帧大小上限
pub const MAX_PREVIEW_REQUEST_BYTES: usize = 4096;
/// 预览响应帧大小上限（含 JPEG 载荷）
pub const MAX_PREVIEW_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// 预览缩略图最长边的硬上限（防止主控端请求过大尺寸拖慢被控端）
pub const MAX_PREVIEW_EDGE: u32 = 1280;

/// 主控端 → 被控端：请求一帧桌面缩略图
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopPreviewRequest {
    /// 固定为 [`DESKTOP_PREVIEW_PROTOCOL`]
    pub preview_protocol: u16,
    pub client_name: String,
    pub auth_token: String,
    /// 期望的缩略图最大宽高（被控端会再按 [`MAX_PREVIEW_EDGE`] 钳制，并保持原始宽高比）
    pub max_width: u32,
    pub max_height: u32,
}

impl DesktopPreviewRequest {
    pub fn new(client_name: String, auth_token: String, max_width: u32, max_height: u32) -> Self {
        Self {
            preview_protocol: DESKTOP_PREVIEW_PROTOCOL,
            client_name,
            auth_token,
            max_width,
            max_height,
        }
    }
}

/// 预览结果状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DesktopPreviewStatus {
    /// 成功，`jpeg` 含缩略图
    Ok,
    /// 被控端启用了固定访问密码，预览需要先完成密码鉴权连接
    NeedPassword,
    /// 鉴权失败（私人网络凭证不一致等）
    Unauthorized,
    /// 被控端关闭了「允许桌面预览」或当前鉴权模式不支持预览（如临时协助）
    Disabled,
    /// 被控端正处于远控会话中
    InSession,
    /// 采集失败（锁屏/显示器休眠/无屏幕录制权限等），`message` 含原因
    Unavailable,
}

/// 被控端 → 主控端：缩略图响应
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopPreviewResponse {
    /// 固定为 [`DESKTOP_PREVIEW_PROTOCOL`]（主控端据此识别旧版被控端返回的 `HostWelcome`）
    pub preview_protocol: u16,
    pub status: DesktopPreviewStatus,
    pub message: Option<String>,
    pub host_name: String,
    pub host_os: PlatformOs,
    /// 被控端主屏原始分辨率
    pub display_width: u32,
    pub display_height: u32,
    /// 缩略图实际分辨率
    pub image_width: u32,
    pub image_height: u32,
    /// 被控端完成采集时的 Unix 毫秒时间戳
    pub captured_unix_ms: u64,
    /// 当 `status == InSession` 时，返回当前正在控制本机的主控端设备名称（供「断开并接管 / 仅断开对方」展示）
    pub active_controller: Option<String>,
    pub jpeg: Vec<u8>,
}

impl DesktopPreviewResponse {
    pub fn status_only(status: DesktopPreviewStatus, message: Option<String>, host_name: String) -> Self {
        Self::status_with_controller(status, message, host_name, None)
    }

    pub fn status_with_controller(
        status: DesktopPreviewStatus,
        message: Option<String>,
        host_name: String,
        active_controller: Option<String>,
    ) -> Self {
        Self {
            preview_protocol: DESKTOP_PREVIEW_PROTOCOL,
            status,
            message,
            host_name,
            host_os: PlatformOs::current(),
            display_width: 0,
            display_height: 0,
            image_width: 0,
            image_height: 0,
            captured_unix_ms: 0,
            active_controller,
            jpeg: Vec::new(),
        }
    }
}

/// 判定一帧（已剥离 4 字节长度头的 bincode 载荷）是否为桌面预览请求
pub fn is_preview_request_frame(payload: &[u8]) -> bool {
    payload.len() >= 2 && u16::from_le_bytes([payload[0], payload[1]]) == DESKTOP_PREVIEW_PROTOCOL
}

/// 判定一帧（已剥离 4 字节长度头的 bincode 载荷）是否为无会话主机管理请求
pub fn is_host_control_request_frame(payload: &[u8]) -> bool {
    payload.len() >= 2 && u16::from_le_bytes([payload[0], payload[1]]) == HOST_CONTROL_PROTOCOL
}

/// 主控端 → 被控端：独立管理操作（无需建立完整桌面会话）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostControlAction {
    /// 断开目标主机上当前正在远控的其他设备
    DisconnectActiveController,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostControlRequest {
    pub control_protocol: u16,
    pub client_name: String,
    pub auth_token: String,
    pub action: HostControlAction,
}

impl HostControlRequest {
    pub fn disconnect_active(client_name: String, auth_token: String) -> Self {
        Self {
            control_protocol: HOST_CONTROL_PROTOCOL,
            client_name,
            auth_token,
            action: HostControlAction::DisconnectActiveController,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostControlStatus {
    Ok,
    NoActiveSession,
    NeedPassword,
    WrongPassword,
    Unauthorized,
    Unsupported,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostControlResponse {
    pub control_protocol: u16,
    pub status: HostControlStatus,
    pub disconnected_client: Option<String>,
    pub message: Option<String>,
}

impl HostControlResponse {
    pub fn new(
        status: HostControlStatus,
        disconnected_client: Option<String>,
        message: Option<String>,
    ) -> Self {
        Self {
            control_protocol: HOST_CONTROL_PROTOCOL,
            status,
            disconnected_client,
            message,
        }
    }
}

/// 在保持宽高比的前提下计算缩略图尺寸（不放大；结果宽高至少为 1，且为偶数以利于编码器）
pub fn fit_preview_size(src: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let (sw, sh) = (src.0.max(1), src.1.max(1));
    let mw = max.0.clamp(16, MAX_PREVIEW_EDGE);
    let mh = max.1.clamp(16, MAX_PREVIEW_EDGE);
    let scale = (f64::from(mw) / f64::from(sw))
        .min(f64::from(mh) / f64::from(sh))
        .min(1.0);
    let w = ((f64::from(sw) * scale).round() as u32).max(2) & !1;
    let h = ((f64::from(sh) * scale).round() as u32).max(2) & !1;
    (w.max(2), h.max(2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decode_frame_payload, ClientHello, ColorMode, KeymapProfile, DESKTOP_PROTOCOL_VERSION};

    #[test]
    fn preview_magic_never_collides_with_client_hello() {
        let hello = ClientHello {
            protocol_version: DESKTOP_PROTOCOL_VERSION,
            client_name: "a".into(),
            client_os: PlatformOs::Windows,
            auth_token: "t".into(),
            preferred_color_mode: ColorMode::Yuv444,
            preferred_keymap: KeymapProfile::Native,
            force_takeover: false,
            session_mode: crate::SessionMode::Desktop,
        };
        let hello_bytes = bincode::serialize(&hello).unwrap();
        assert!(!is_preview_request_frame(&hello_bytes));
        assert!(!is_host_control_request_frame(&hello_bytes));

        let req = DesktopPreviewRequest::new("viewer".into(), "tok".into(), 960, 540);
        let req_bytes = bincode::serialize(&req).unwrap();
        assert!(is_preview_request_frame(&req_bytes));
        assert!(!is_host_control_request_frame(&req_bytes));
        let back: DesktopPreviewRequest = decode_frame_payload(&req_bytes).unwrap();
        assert_eq!(back, req);

        let hc = HostControlRequest::disconnect_active("viewer".into(), "tok".into());
        let hc_bytes = bincode::serialize(&hc).unwrap();
        assert!(is_host_control_request_frame(&hc_bytes));
        assert!(!is_preview_request_frame(&hc_bytes));
        let hc_back: HostControlRequest = decode_frame_payload(&hc_bytes).unwrap();
        assert_eq!(hc_back, hc);
    }

    #[test]
    fn response_magic_rejects_legacy_welcome() {
        let welcome = crate::HostWelcome {
            accepted: false,
            reason: Some("桌面协议版本不匹配".into()),
            protocol_version: DESKTOP_PROTOCOL_VERSION,
            host_name: "h".into(),
            host_os: PlatformOs::Windows,
            display_width: 0,
            display_height: 0,
            active_color_mode: ColorMode::Yuv444,
            capabilities: Default::default(),
            busy_by: None,
        };
        let bytes = bincode::serialize(&welcome).unwrap();
        let parsed = decode_frame_payload::<DesktopPreviewResponse>(&bytes);
        assert!(parsed.map_or(true, |r| r.preview_protocol != DESKTOP_PREVIEW_PROTOCOL));
    }

    #[test]
    fn fit_preview_size_keeps_aspect_and_never_upscales() {
        assert_eq!(fit_preview_size((2560, 1440), (960, 600)), (960, 540));
        assert_eq!(fit_preview_size((1440, 2560), (960, 600)), (338, 600));
        assert_eq!(fit_preview_size((800, 600), (960, 600)), (800, 600));
        assert_eq!(fit_preview_size((3840, 2160), (9999, 9999)), (1280, 720));
        let (w, h) = fit_preview_size((1, 1), (960, 600));
        assert!(w >= 2 && h >= 2);
    }
}
