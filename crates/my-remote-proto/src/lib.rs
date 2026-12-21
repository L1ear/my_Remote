use anyhow::{anyhow, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub mod audio;
pub mod file_transfer;
pub mod mobile;
pub mod preview;

pub use audio::{
    AudioCodec, AudioDeviceInfo, AudioDirection, AudioFramePacket, RemoteAudioConfig,
    RemoteAudioState, AUDIO_FRAME_MS, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE,
    MAX_AUDIO_PACKET_BYTES,
};
pub use preview::{
    DesktopPreviewRequest, DesktopPreviewResponse, DesktopPreviewStatus, HostControlAction,
    HostControlRequest, HostControlResponse, HostControlStatus, DESKTOP_PREVIEW_PROTOCOL,
    HOST_CONTROL_PROTOCOL,
};

pub const PROTOCOL_VERSION: u16 = 1;
/// 桌面远控统一协议版本（v17：会话抢占/远程断开、手机扩展副屏模式、双向低延迟音频/麦克风与多设备并发会话）
pub const DESKTOP_PROTOCOL_VERSION: u16 = 17;
/// Two bidirectional streams are reserved for session control and clipboard traffic.
pub const MAX_ADDITIONAL_DISPLAYS: usize = 14;
pub const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024; // 32 MiB 防异常包保护

/// Stream 3 剪贴板流式分块大小（256 KiB，兼顾大吞吐与 HUD 丝滑进度反馈）
pub const CLIPBOARD_CHUNK_BYTES: usize = 256 * 1024;
/// Stream 3 单帧最大载荷上限（512 KiB）
pub const CLIPBOARD_STREAM_MAX_FRAME_BYTES: usize = 512 * 1024;
/// 单次剪贴板无损图片原始 RGBA 最大字节数（128 MiB，支持高达 8K 截图）
pub const MAX_CLIPBOARD_IMAGE_RAW_BYTES: u64 = 128 * 1024 * 1024;
/// 单次剪贴板文件/目录最大总字节数（2 GiB）
pub const MAX_CLIPBOARD_FILES_TOTAL_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// 单次剪贴板最多包含的文件与目录条目数
pub const MAX_CLIPBOARD_FILE_ENTRIES: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlatformOs {
    Windows,
    MacOs,
    Linux,
    Other,
}

impl PlatformOs {
    pub fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            Self::Other
        }
    }
}

/// 真实物理网络 NAT 类型（用于驱动打洞策略与 UI 诊断胶囊展示）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NatType {
    Cone,
    SymmetricPredictable { delta: i32 },
    SymmetricRandom,
    Unknown(String),
}

/// 当前远控会话的实际传输通路（用于仿 UU 远程顶部悬浮胶囊展示）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkMode {
    LanDirect,
    P2pDirect,
    MeshRelay { via_peer: String },
    CloudRelay { endpoint: String },
    Connecting,
}

/// 写代码/办公核心画质配置
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ColorMode {
    /// 4:4:4 像素级锐利文字（推荐日常写代码）
    Yuv444,
    /// 动态保 60fps + 画面停稳 150ms 后补发 4:4:4 无损脏区瓦片
    BuildToLossless444,
    /// 常规 4:2:0 省带宽模式
    Yuv420,
}

/// 脏矩形区域（屏幕增量更新单元）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// 跨系统程序员快捷键映射策略
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeymapProfile {
    /// 透传原始键位
    Native,
    /// Mac 控制 Win/Linux：Cmd+C/V 等编辑快捷键映射为 Ctrl，终端保留原生 Ctrl+C 中断
    MacToWinLinuxCoder,
    /// Win/Linux 控制 Mac：Ctrl 编辑快捷键映射为 Cmd
    WinLinuxToMacCoder,
}

/// 统一跨平台逻辑按键码（避免 Win/macOS/Linux 扫描码混乱）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LogicalKey {
    Char(char),
    Enter,
    Tab,
    Escape,
    Backspace,
    Delete,
    Space,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    Home,
    End,
    PageUp,
    PageDown,
    ShiftLeft,
    ShiftRight,
    ControlLeft,
    ControlRight,
    AltLeft,
    AltRight,
    MetaLeft,
    MetaRight,
    Function(u8),
    /// Native physical scan code. Windows encodes an extended key as 0xE0xx.
    Raw(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// 高优先级输入事件（独立 QUIC 流传输，不被视频大帧阻塞）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Physical pixel relative to the captured monitor's top-left corner.
    MouseMoveAbs { x: i32, y: i32 },
    MouseButton { button: MouseButton, pressed: bool },
    /// Signed Windows wheel units (120 per detent), positive right / up.
    MouseWheel { dx: i32, dy: i32 },
    Key { key: LogicalKey, pressed: bool },
    /// Release everything held by this session when the viewer loses focus.
    ReleaseAll,
    /// Physical pixel relative to a secondary monitor opened in this session.
    MouseMoveOnDisplay {
        display_id: u32,
        x: i32,
        y: i32,
    },
}

impl InputEvent {
    pub fn is_absolute_move(&self) -> bool {
        matches!(
            self,
            Self::MouseMoveAbs { .. } | Self::MouseMoveOnDisplay { .. }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteMonitor {
    pub id: u32,
    pub width: u32,
    pub height: u32,
}

/// Capture pixels and their destination rectangle in global input coordinates.
/// Windows uses virtual desktop pixels and macOS uses Quartz points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayInputArea {
    pub pixels: (u32, u32),
    pub origin: (f64, f64),
    pub extent: (f64, f64),
}

impl DisplayInputArea {
    pub fn map_pixel(self, x: i32, y: i32) -> Result<(f64, f64)> {
        anyhow::ensure!(
            x >= 0 && y >= 0 && (x as u32) < self.pixels.0 && (y as u32) < self.pixels.1,
            "鼠标超出采集屏幕"
        );
        anyhow::ensure!(
            self.extent.0 > 0.0 && self.extent.1 > 0.0,
            "无可用显示器边界"
        );
        Ok((
            self.origin.0 + (f64::from(x) + 0.5) * self.extent.0 / f64::from(self.pixels.0),
            self.origin.1 + (f64::from(y) + 0.5) * self.extent.1 / f64::from(self.pixels.1),
        ))
    }
}

/// 远控会话工作模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum SessionMode {
    /// 标准远程桌面控制（主屏 + 可选多副屏）
    #[default]
    Desktop,
    /// 无线扩展副屏模式（如手机作为电脑副屏：保留主机主屏不变，动态创建/共享扩展副屏）
    ExtendedDisplay {
        width: u32,
        height: u32,
        dpi_scale: u16,
    },
}

/// 握手请求
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientHello {
    pub protocol_version: u16,
    pub client_name: String,
    pub client_os: PlatformOs,
    pub auth_token: String,
    pub preferred_color_mode: ColorMode,
    pub preferred_keymap: KeymapProfile,
    /// 当目标主机正被其他设备控制时，是否经用户确认强制断开对方并接管控制权
    pub force_takeover: bool,
    /// 会话模式：标准远控桌面 或 无线扩展副屏
    pub session_mode: SessionMode,
}

/// v17 被控端在握手 `HostWelcome` 中显式宣告的会话能力集
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HostCapabilities {
    pub multi_monitor: bool,
    pub stream_quality: bool,
    pub file_transfer: bool,
    pub virtual_display: bool,
    pub secondary_resolution: bool,
    pub clipboard_bulk: bool,
    pub remote_audio: bool,
    pub remote_mic: bool,
    pub session_takeover: bool,
    pub extended_display_session: bool,
}

/// v17 双向子流显式类型头（在每条非控制双向流的首帧发送，彻底消除按顺序猜测的 Stream 3 与魔数选择器）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BiStreamHeader {
    /// 低优先级剪贴板大文件/图片双向流
    ClipboardBulk,
    /// 独立副屏视频流（`display_id >= 2`）
    SecondaryDisplay { display_id: u32 },
    /// 按需打开的双向文件传输 RPC/数据流
    FileTransfer,
    /// 高优先级双向远程音频流（被控端扬声器回传 + 主控端麦克风透传）
    Audio,
}

/// 通知提示严重级别（供主控端 HUD / 状态提示做结构化着色，无需解析中文提示子串）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum NoticeSeverity {
    #[default]
    Info,
    Success,
    Warning,
    Error,
}

/// 握手响应
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostWelcome {
    pub accepted: bool,
    pub reason: Option<String>,
    pub protocol_version: u16,
    pub host_name: String,
    pub host_os: PlatformOs,
    pub display_width: u32,
    pub display_height: u32,
    pub active_color_mode: ColorMode,
    pub capabilities: HostCapabilities,
    /// 若因「已有其他主控端连接」被拒，返回当前占用的主控端设备名称，供弹窗提示一键接管
    pub busy_by: Option<String>,
}

/// 远端主显示器支持的单个分辨率模式（去重后的宽高与最高刷新率）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayModeInfo {
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
}

/// 远端主显示器当前状态、可用分辨率列表与系统 DPI 缩放状态
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteDisplayState {
    pub current_width: u32,
    pub current_height: u32,
    pub current_refresh_hz: u32,
    /// 当前系统 DPI 缩放百分比（例如 100 / 125 / 150 / 175 / 200 / 225 / 250）
    pub current_scale_percent: u32,
    /// 当前平台支持的 DPI 缩放档位列表
    pub available_scales: Vec<u32>,
    /// 主显示器支持的所有去重分辨率（由高到低排序）
    pub available_modes: Vec<DisplayModeInfo>,
    /// 会话开始前的原始分辨率与缩放（用于一键恢复与断连自动还原）
    pub original_width: u32,
    pub original_height: u32,
    pub original_scale_percent: u32,
    /// 断开远控时是否自动恢复原始分辨率与缩放（默认 true）
    pub restore_on_disconnect: bool,
    /// 当前远端平台是否支持“拖窗/缩放仅显示线框”流畅模式（Windows 原生支持）
    pub supports_drag_wireframe: bool,
    /// 当前是否开启“拖窗/缩放仅显示线框”（拖动/缩放 Electron/Chromium 等重型窗口零重绘延迟，断连自动恢复）
    pub drag_wireframe: bool,
    /// 最近一次分辨率/缩放切换的提示或错误信息
    pub last_notice: Option<String>,
}

/// 远端会话隐私屏保与断开自动锁屏实时状态
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RemotePrivacyState {
    /// 远端平台与当前显示环境是否支持无黑屏隐私屏保（Windows 10 2004+ 且 DWM 开启）
    pub supports_privacy_curtain: bool,
    /// 远端平台是否支持会话结束后自动锁定操作系统桌面
    pub supports_auto_lock: bool,
    /// 当前会话是否请求开启隐私屏保
    pub privacy_curtain_enabled: bool,
    /// 当前隐私屏保遮挡窗是否已实际覆盖物理屏幕（切入安全桌面时会自动挂起并在返回普通桌面后恢复）
    pub privacy_curtain_active: bool,
    /// 当前会话断开（含主动断开、窗口关闭、网络超时）后是否自动锁定远端系统屏幕
    pub auto_lock_on_disconnect: bool,
    /// 最近一次隐私遮罩或锁屏状态说明 / 告警提示
    pub last_notice: Option<String>,
}

/// 远端会话虚拟显示器工作模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum VirtualDisplayMode {
    /// 未使用会话虚拟屏（正在采集物理显示器或系统已有显示器）
    #[default]
    Off,
    /// 远端无活动物理显示器，已自动挂载兜底虚拟屏防止黑屏
    AutoFallback,
    /// 仅使用虚拟屏（独占虚拟屏主屏并临时屏蔽原物理显示器，断开自动还原拓扑）
    Exclusive,
    /// 虚拟扩展副屏模式（保留原主屏不变，额外动态挂载 1~3 块虚拟扩展屏）
    Extended,
}

/// 远端被控端虚拟显示器与 HDR 状态快照（由被控端实时推送给 v14+ 主控端）
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RemoteVirtualDisplayState {
    /// 当前远端平台是否支持虚拟显示器（Windows 为 true）
    pub supported: bool,
    /// 虚拟显示器驱动（Parsec WHQL VDD）是否已就绪
    pub driver_ready: bool,
    /// 远端是否正在下载并安装虚拟显示器驱动
    pub driver_installing: bool,
    /// 已安装驱动版本标签（如 `"v0.45"`）
    pub driver_version: Option<String>,
    /// 当前虚拟屏运行模式
    pub mode: VirtualDisplayMode,
    /// 当前会话已主动挂载的虚拟屏数量（含独占主屏或扩展副屏）
    pub virtual_count: u32,
    /// 单次会话允许同时挂载的虚拟屏上限
    pub max_virtual_displays: u32,
    /// 是否支持从主控端一键触发远端下载并安装虚拟屏驱动
    pub can_install_driver: bool,
    /// 当前远端主屏是否处于 Windows HDR / 广色域模式（已自动启用 FP16 → SDR 色调映射）
    pub primary_is_hdr: bool,
    /// 最近一次虚拟屏操作的结果提示或错误信息
    pub last_notice: Option<String>,
}

/// 主控端下发给被控端的虚拟显示器操作指令
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VirtualDisplayAction {
    /// 在远端一键下载验签并安装虚拟显示器驱动
    InstallDriver,
    /// 启用「仅使用虚拟屏」（独占干净 SDR 虚拟主屏，屏蔽物理屏，断开自动还原；可选自动适配目标分辨率）
    EnableExclusive {
        width: Option<u32>,
        height: Option<u32>,
    },
    /// 动态新增一块虚拟扩展副屏（立即同步至顶部多屏标签栏，支持独立开窗）
    AddExtendedDisplay,
    /// 移除最近新增的一块虚拟扩展副屏
    RemoveLastExtendedDisplay,
    /// 关闭所有会话虚拟屏并还原原始物理显示器拓扑
    DisableAll,
    /// v15+: 动态新增一块虚拟扩展副屏并自动适配指定目标分辨率（如本机 2K/4K）
    AddExtendedDisplayWithSize {
        width: Option<u32>,
        height: Option<u32>,
    },
}

/// 系统标准光标形态（主控端直切本机 OS 原生矢量光标，高分屏锐利、零延迟）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StandardCursor {
    Default,
    Text,
    Pointer,
    Wait,
    Progress,
    Crosshair,
    Move,
    NotAllowed,
    Help,
    ResizeEw,
    ResizeNs,
    ResizeNwse,
    ResizeNesw,
    Grab,
    Grabbing,
    VerticalText,
    AllScroll,
    ZoomIn,
    ZoomOut,
}

/// 远端鼠标光标形态更新（标准系统光标 / 自定义 RGBA 位图哈希缓存 / 隐藏）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorShapeUpdate {
    /// 远端光标已隐藏（如全屏播放视频或 3D 游戏隐藏指针）
    Hidden,
    /// 系统标准光标
    Standard(StandardCursor),
    /// 首次出现的非标准自定义光标（Zstd 压缩的 RGBA8 像素 + 热点坐标）
    CustomBitmap {
        id: u64,
        width: u16,
        height: u16,
        hot_x: u16,
        hot_y: u16,
        rgba_zstd: Vec<u8>,
    },
    /// 命中已缓存的自定义光标（仅 8 字节哈希 ID）
    CachedCustom(u64),
}

/// Settings for one display in a desktop session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamQuality {
    pub bitrate_mbps: u8,
    pub max_fps: u8,
}

impl StreamQuality {
    pub const BITRATES_MBPS: [u8; 4] = [4, 8, 14, 30];
    pub const FRAME_RATES: [u8; 3] = [15, 30, 60];

    pub fn is_supported(self) -> bool {
        Self::BITRATES_MBPS.contains(&self.bitrate_mbps)
            && Self::FRAME_RATES.contains(&self.max_fps)
    }
}

impl Default for StreamQuality {
    fn default() -> Self {
        Self {
            bitrate_mbps: 8,
            max_fps: 60,
        }
    }
}

/// 双向控制流消息（Stream 0）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ControlMsg {
    Ping { seq: u64, client_ts_us: u64 },
    Pong { seq: u64, client_ts_us: u64, host_ts_us: u64 },
    SetColorMode(ColorMode),
    SetKeymapProfile(KeymapProfile),
    SwitchDisplay { display_index: u32 },
    RequestKeyFrame,
    ClipboardText(String),
    HudTelemetry(SessionHudSnapshot),
    /// 主控端主动查询远端显示器状态与可用模式
    QueryDisplayState,
    /// 被控端下发当前显示器状态与可用分辨率/DPI 列表
    DisplayState(RemoteDisplayState),
    /// 主控端请求切换远端分辨率、系统 DPI 缩放或线框拖窗模式（支持断连自动还原）
    SetDisplayConfig {
        width: Option<u32>,
        height: Option<u32>,
        scale_percent: Option<u32>,
        restore_on_disconnect: Option<bool>,
        drag_wireframe: Option<bool>,
    },
    /// 主控端请求一键恢复会话开始前的原始分辨率与 DPI 缩放
    RestoreOriginalDisplay,
    /// 被控端推送远端鼠标光标形态变化（仅形态变化时发送）
    CursorShape(CursorShapeUpdate),
    /// 主控端请求在远端 Windows 触发原生 Ctrl+Alt+Del 安全注意序列 (SAS，需被控端运行在 SYSTEM 系统服务模式)
    SendSecureAttentionSequence,
    /// Available secondary monitors on a negotiated v11 desktop connection.
    MonitorList(Vec<RemoteMonitor>),
    /// 主控端主动查询远端隐私屏保与自动锁屏状态
    QueryPrivacyState,
    /// 被控端推送当前隐私屏保与自动锁屏实时状态
    PrivacyState(RemotePrivacyState),
    /// 主控端实时修改本次会话的隐私屏保或断开自动锁屏开关
    SetPrivacyConfig {
        privacy_curtain: Option<bool>,
        auto_lock_on_disconnect: Option<bool>,
    },
    /// 主控端请求立即锁定远端计算机屏幕并结束本次远控会话
    EndSessionAndLockNow,
    /// 设置单个显示器的码率与帧率上限（Display 1 为主屏）
    SetStreamQuality {
        display_id: u32,
        quality: StreamQuality,
    },
    /// 主控端主动查询远端虚拟显示器与 HDR 状态
    QueryVirtualDisplayState,
    /// 被控端推送当前虚拟显示器与 HDR 状态
    VirtualDisplayState(RemoteVirtualDisplayState),
    /// 主控端请求切换/新增/关闭远端虚拟显示器或安装驱动
    VirtualDisplayCommand(VirtualDisplayAction),
    /// 主控端请求实时切换指定副屏（`display_id >= 2`，含虚拟扩展副屏与物理副屏）的分辨率
    SetMonitorResolution {
        display_id: u32,
        width: u32,
        height: u32,
    },
    /// 被控端通知当前主控端：会话已被另一设备接管或被控端手动断开
    SessionKicked {
        by_client: String,
        reason: String,
    },
    /// 主控端查询被控端音频与虚拟麦克风状态
    QueryAudioState,
    /// 被控端下发当前音频与虚拟麦克风实时状态
    AudioState(RemoteAudioState),
    /// 主控端实时修改远程扬声器、被控端静音与远程麦克风设置
    SetAudioConfig(RemoteAudioConfig),
    /// 主控端请求在被控端安装虚拟麦克风驱动（如 Windows VB-Cable）
    InstallVirtualMicDriver,
}

/// 文件剪贴板清单条目（相对路径统一使用 `/` 分隔，严禁 `..`、盘符或绝对路径）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardFileEntry {
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
}

/// 独立低优先级大容量剪贴板流消息（QUIC Stream 3 Bi-directional，优先级 -10，绝不阻塞键鼠与视频）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ClipboardStreamMsg {
    /// 开始传输无损 RGBA8 图片（经 Zstd 压缩后分块发送）
    ImageStart {
        transfer_id: u64,
        width: u32,
        height: u32,
        raw_rgba_len: u64,
        compressed_len: u64,
        /// 规范化 RGBA 像素的 SHA-256 指纹，用于接收端完整性校验与防回环去重
        content_sha256: [u8; 32],
    },
    /// 图片压缩数据分块
    ImageChunk {
        transfer_id: u64,
        data: Vec<u8>,
    },
    /// 图片分块发送完毕
    ImageFinish {
        transfer_id: u64,
    },
    /// 开始传输多文件/目录集合
    FilesStart {
        transfer_id: u64,
        total_bytes: u64,
        /// 顶层文件或文件夹名列表（接收完成后将对应的本地缓存绝对路径写入系统文件剪贴板）
        top_names: Vec<String>,
        entries: Vec<ClipboardFileEntry>,
    },
    /// 单个文件内容分块（对应 `entries[entry_index]`）
    FileChunk {
        transfer_id: u64,
        entry_index: u32,
        data: Vec<u8>,
    },
    /// 单个文件发送完成并附带 SHA-256 校验值
    FileEntryEnd {
        transfer_id: u64,
        entry_index: u32,
        sha256: [u8; 32],
    },
    /// 全部文件发送完毕，通知接收端原子挂载至系统剪贴板
    FilesFinish {
        transfer_id: u64,
    },
    /// 中途取消指定传输（如用户又复制了新的内容）
    Abort {
        transfer_id: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameCodec {
    /// 100% 像素级无损 4:4:4 瓦片（逐瓦片可逆 G-Delta 通道分离 + Zstd，向后兼容旧基准/回环测试）
    Lossless444TileZstd,
    /// 跨平台通用硬件低延迟 H.264 Annex-B 码流（Win MF / macOS VideoToolbox / Linux VA-API & NVENC）
    H264AnnexB,
    /// 共享字典批量 Zstd + 双向同步 4096-LRU 瓦片内容哈希缓存（静态/半静态网页与切标签页省流 50%~99%）
    Lossless444BatchZstd,
    /// 后续预留硬件编码格式
    Hevc420,
    Hevc444,
    Av1444,
    Vp9444,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncodedTile {
    pub rect: DirtyRect,
    pub data: Vec<u8>,
}

/// 单向视频/脏区瓦片流消息（Stream 2）
///
/// - 当 `codec == Lossless444TileZstd` 时：`tiles` 包含所有发生变化的 4:4:4 无损脏瓦片（逐瓦片独立 Zstd）；
/// - 当 `codec == Lossless444BatchZstd` 时：
///   - `tiles[0].rect.x` 携带标志位（bit 0 = 重置双向 LRU 缓存），`tiles[0].data` 为所有未命中瓦片拼接后的**单条共享字典 Zstd 流**（全部命中时为空）；
///   - `tiles[1..]` 按严格顺序描述每个脏瓦片的 `rect`：`data.len() == 16` 表示 128-bit 内容哈希缓存命中（零像素传输），`data.is_empty()` 表示未命中（像素按顺序取自 `tiles[0].data` 解压流并写入 LRU 缓存）；
/// - 当 `codec == H264AnnexB` 时：`tiles[0].rect` 表示编码后宽高，`tiles[0].data` 为 Annex-B 码流，
///   `tiles[1..]`（若存在，data 为空）携带本帧涉及的源桌面脏矩形提示，用于保留未动区域的 4:4:4 清晰度。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoFramePacket {
    pub frame_id: u64,
    pub timestamp_us: u64,
    pub screen_width: u32,
    pub screen_height: u32,
    pub codec: FrameCodec,
    /// true 表示画面停稳后的 4:4:4 无损锐化补帧（Build-to-Lossless），或 H.264 关键帧 (IDR)
    pub is_refinement: bool,
    pub tiles: Vec<EncodedTile>,
}

/// 仿 UU 远程顶部悬浮 HUD 所需的实时状态快照
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHudSnapshot {
    pub peer_name: String,
    pub link_mode: LinkMode,
    pub rtt_ms: f32,
    pub loss_rate: f32,
    pub fps: u16,
    pub bitrate_kbps: u32,
    pub color_mode: ColorMode,
    pub resolution: (u32, u32),
    pub local_nat: NatType,
    pub remote_nat: NatType,
    pub warnings: Vec<String>,
}

/// 写一条 4 字节大端长度前缀的二进制消息
pub async fn write_framed_msg<W, T>(writer: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = bincode::serialize(msg)?;
    if payload.len() > MAX_FRAME_BYTES {
        return Err(anyhow!("消息超过最大帧限制 ({} bytes)", payload.len()));
    }
    let len = payload.len() as u32;
    writer.write_all(&len.to_be_bytes()).await?;
    writer.write_all(&payload).await?;
    Ok(())
}

/// 读一条 4 字节大端长度前缀的二进制消息
pub async fn read_framed_msg<R, T>(reader: &mut R) -> Result<T>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    read_framed_msg_limited(reader, MAX_FRAME_BYTES).await
}

pub async fn read_framed_msg_limited<R: AsyncRead + Unpin, T: DeserializeOwned>(reader: &mut R, limit: usize) -> Result<T> {
    let buf = read_frame_payload_limited(reader, limit).await?;
    decode_frame_payload(&buf)
}

/// 读取一条 4 字节大端长度前缀帧的原始载荷（不反序列化，供首帧按魔数分流）
pub async fn read_frame_payload_limited<R: AsyncRead + Unpin>(reader: &mut R, limit: usize) -> Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > limit {
        return Err(anyhow!("收到非法超大帧 ({} bytes)", len));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(buf)
}

/// 以与 `read_framed_msg_limited` 完全一致的 bincode 选项反序列化一帧载荷
pub fn decode_frame_payload<T: DeserializeOwned>(buf: &[u8]) -> Result<T> {
    use bincode::Options;
    Ok(bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(buf.len() as u64)
        .deserialize(buf)?)
}

/// 读取一条带 4 字节大端长度前缀的消息，并精确区分「帧边界处的正常 EOF (`Ok(None)`)」
/// 与「半帧截断 / 超大帧 / 反序列化失败 / 底层流异常 (`Err`)」。
pub async fn read_framed_msg_limited_opt<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
    limit: usize,
) -> Result<Option<T>> {
    use bincode::Options;
    let mut len_buf = [0u8; 4];
    let mut filled = 0usize;
    while filled < 4 {
        let n = reader.read(&mut len_buf[filled..]).await?;
        if n == 0 {
            if filled == 0 {
                return Ok(None);
            }
            return Err(anyhow!("流在帧长度头处意外截断 ({filled}/4 bytes)"));
        }
        filled += n;
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > limit {
        return Err(anyhow!("收到非法超大帧 ({len} bytes > {limit})"));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let msg = bincode::DefaultOptions::new()
        .with_fixint_encoding()
        .with_limit(len as u64)
        .deserialize(&buf)?;
    Ok(Some(msg))
}

pub mod assistance;

#[cfg(test)]
mod display_tests {
    use super::*;

    #[test]
    fn secondary_pixels_map_to_negative_origin_and_retina_points() -> Result<()> {
        let left = DisplayInputArea {
            pixels: (1920, 1080),
            origin: (-1920.0, 100.0),
            extent: (1920.0, 1080.0),
        };
        assert_eq!(left.map_pixel(0, 0)?, (-1919.5, 100.5));
        assert_eq!(left.map_pixel(1919, 1079)?, (-0.5, 1179.5));
        assert!(left.map_pixel(-1, 10).is_err());
        assert!(left.map_pixel(1920, 10).is_err());

        let above = DisplayInputArea {
            pixels: (2880, 1800),
            origin: (120.0, -900.0),
            extent: (1440.0, 900.0),
        };
        assert_eq!(above.map_pixel(0, 0)?, (120.25, -899.75));
        assert_eq!(above.map_pixel(2879, 1799)?, (1559.75, -0.25));
        Ok(())
    }

    #[test]
    fn v17_protocol_messages_and_bi_stream_headers_roundtrip() -> Result<()> {
        let caps = HostCapabilities {
            multi_monitor: true,
            stream_quality: true,
            file_transfer: true,
            virtual_display: true,
            secondary_resolution: true,
            clipboard_bulk: true,
            remote_audio: true,
            remote_mic: true,
            session_takeover: true,
            extended_display_session: true,
        };
        let welcome = HostWelcome {
            accepted: true,
            reason: None,
            protocol_version: DESKTOP_PROTOCOL_VERSION,
            host_name: "TestHost".into(),
            host_os: PlatformOs::Windows,
            display_width: 2560,
            display_height: 1440,
            active_color_mode: ColorMode::BuildToLossless444,
            capabilities: caps,
            busy_by: Some("Other-PC".into()),
        };
        let w_bytes = bincode::serialize(&welcome)?;
        let w_dec: HostWelcome = bincode::deserialize(&w_bytes)?;
        assert_eq!(w_dec.protocol_version, DESKTOP_PROTOCOL_VERSION);
        assert_eq!(w_dec.capabilities, caps);
        assert_eq!(w_dec.busy_by.as_deref(), Some("Other-PC"));

        for hdr in [
            BiStreamHeader::ClipboardBulk,
            BiStreamHeader::SecondaryDisplay { display_id: 2 },
            BiStreamHeader::FileTransfer,
            BiStreamHeader::Audio,
        ] {
            let encoded = bincode::serialize(&hdr)?;
            let decoded: BiStreamHeader = bincode::deserialize(&encoded)?;
            assert_eq!(decoded, hdr);
        }

        let audio_pkt = AudioFramePacket {
            seq: 42,
            timestamp_us: 123456,
            direction: AudioDirection::HostSpeaker,
            sample_rate: AUDIO_SAMPLE_RATE,
            channels: 2,
            sample_count: AUDIO_FRAME_SAMPLES as u32,
            codec: AudioCodec::Qoa,
            data: vec![1, 2, 3, 4],
        };
        let audio_dec: AudioFramePacket = bincode::deserialize(&bincode::serialize(&audio_pkt)?)?;
        assert_eq!(audio_dec, audio_pkt);

        for sev in [
            NoticeSeverity::Info,
            NoticeSeverity::Success,
            NoticeSeverity::Warning,
            NoticeSeverity::Error,
        ] {
            let encoded = bincode::serialize(&sev)?;
            let decoded: NoticeSeverity = bincode::deserialize(&encoded)?;
            assert_eq!(decoded, sev);
        }

        let state = RemoteVirtualDisplayState {
            supported: true,
            driver_ready: true,
            driver_installing: false,
            driver_version: Some("v0.45".into()),
            mode: VirtualDisplayMode::Exclusive,
            virtual_count: 2,
            max_virtual_displays: 3,
            can_install_driver: true,
            primary_is_hdr: true,
            last_notice: Some("ok".into()),
        };
        let encoded = bincode::serialize(&ControlMsg::VirtualDisplayState(state.clone()))?;
        let decoded: ControlMsg = bincode::deserialize(&encoded)?;
        match decoded {
            ControlMsg::VirtualDisplayState(got) => assert_eq!(got, state),
            other => anyhow::bail!("unexpected variant: {other:?}"),
        }

        let cmd = VirtualDisplayAction::EnableExclusive {
            width: Some(2560),
            height: Some(1440),
        };
        let cmd_bytes = bincode::serialize(&ControlMsg::VirtualDisplayCommand(cmd))?;
        let cmd_dec: ControlMsg = bincode::deserialize(&cmd_bytes)?;
        match cmd_dec {
            ControlMsg::VirtualDisplayCommand(got) => assert_eq!(got, cmd),
            other => anyhow::bail!("unexpected variant: {other:?}"),
        }

        let sized_ext = VirtualDisplayAction::AddExtendedDisplayWithSize {
            width: Some(2560),
            height: Some(1440),
        };
        let sized_bytes = bincode::serialize(&ControlMsg::VirtualDisplayCommand(sized_ext))?;
        match bincode::deserialize::<ControlMsg>(&sized_bytes)? {
            ControlMsg::VirtualDisplayCommand(got) => assert_eq!(got, sized_ext),
            other => anyhow::bail!("unexpected variant: {other:?}"),
        }

        let sec_res = ControlMsg::SetMonitorResolution {
            display_id: 2,
            width: 2560,
            height: 1440,
        };
        let sec_bytes = bincode::serialize(&sec_res)?;
        match bincode::deserialize::<ControlMsg>(&sec_bytes)? {
            ControlMsg::SetMonitorResolution {
                display_id,
                width,
                height,
            } => assert_eq!((display_id, width, height), (2, 2560, 1440)),
            other => anyhow::bail!("unexpected variant: {other:?}"),
        }
        Ok(())
    }
}
