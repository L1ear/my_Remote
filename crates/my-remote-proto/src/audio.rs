//! 双向远程音频协议定义（被控端系统扬声器回传 + 主控端麦克风透传 + 被控端虚拟声卡状态）。

use serde::{Deserialize, Serialize};

/// 统一远控音频采样率（48 kHz，兼顾音乐保真与语音低延迟）
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
/// 单帧音频时长（20 ms）
pub const AUDIO_FRAME_MS: u32 = 20;
/// 48 kHz × 20 ms = 每声道 960 样本
pub const AUDIO_FRAME_SAMPLES: usize =
    (AUDIO_SAMPLE_RATE as usize * AUDIO_FRAME_MS as usize) / 1000;
/// 单条音频数据包最大字节上限（64 KiB）
pub const MAX_AUDIO_PACKET_BYTES: usize = 64 * 1024;

/// 远程音频流编码格式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioCodec {
    /// QOA (Quite OK Audio) 自适应 4-tap LMS 编码（~3.2 bits/sample，48kHz 立体声 ~307 kbps，零帧前瞻延迟）
    Qoa,
    /// 静音帧（DTX 不连续传输，载荷为空，零带宽开销）
    Silence,
    /// 16-bit LE PCM + Zstd 压缩（无损兜底）
    Pcm16Zstd,
}

/// 远程音频方向
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioDirection {
    /// 被控端系统扬声器声音 -> 主控端扬声器播放
    HostSpeaker,
    /// 主控端麦克风采集 -> 被控端虚拟麦克风 / 目标播放设备
    ClientMic,
}

/// 双向音频独立子流 (`BiStreamHeader::Audio`) 上的单帧音频包
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFramePacket {
    pub seq: u64,
    pub timestamp_us: u64,
    pub direction: AudioDirection,
    pub sample_rate: u32,
    pub channels: u8,
    pub sample_count: u32,
    pub codec: AudioCodec,
    pub data: Vec<u8>,
}

/// 单个系统音频输入/输出设备信息
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_virtual_cable: bool,
}

/// 被控端音频能力、驱动状态与当前流状态快照
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RemoteAudioState {
    /// 被控端是否支持系统声音采集回传
    pub speaker_supported: bool,
    /// 当前是否正在采集并回传被控端系统声音
    pub speaker_streaming: bool,
    /// 是否支持「被控端本机静音」（主控端仍正常收听，断开自动还原）
    pub supports_mute_host_speaker: bool,
    /// 当前是否已开启被控端本机静音
    pub host_speaker_muted: bool,
    /// 被控端是否支持接收主控端麦克风透传
    pub mic_supported: bool,
    /// 被控端虚拟麦克风驱动（Windows VB-Cable / macOS BlackHole / Linux 虚拟源）是否已就绪
    pub virtual_mic_ready: bool,
    /// 被控端是否正在安装虚拟麦克风驱动
    pub virtual_mic_installing: bool,
    /// 是否支持从主控端触发在被控端安装虚拟麦克风驱动
    pub can_install_virtual_mic: bool,
    /// 当前用于承接远程麦克风的被控端设备名称
    pub virtual_mic_device_name: Option<String>,
    /// 被控端当前是否正在写入远程麦克风音频
    pub mic_receiving: bool,
    /// 被控端可选的远程麦克风输出目标设备列表（虚拟声卡排在最前）
    pub host_mic_targets: Vec<AudioDeviceInfo>,
    /// 当前选中的被控端远程麦克风目标设备 ID（None 表示自动优选虚拟声卡）
    pub selected_host_mic_target_id: Option<String>,
    /// 最近一次音频操作状态说明或告警
    pub last_notice: Option<String>,
}

/// 主控端下发给被控端的实时音频配置补丁
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RemoteAudioConfig {
    /// 开关被控端系统扬声器声音回传
    pub speaker_enabled: Option<bool>,
    /// 开关「被控端本机扬声器静音」（防现场外放，断开自动还原）
    pub mute_host_speaker: Option<bool>,
    /// 开关主控端麦克风透传
    pub mic_enabled: Option<bool>,
    /// 指定被控端接收远程麦克风的输出设备 ID（`Some("")` 表示自动优选虚拟声卡）
    pub host_mic_target_id: Option<String>,
}
