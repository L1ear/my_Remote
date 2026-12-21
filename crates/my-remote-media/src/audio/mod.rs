//! 跨平台远程音频引擎：系统扬声器采集（Loopback）、被控端静音守护、扬声器低延迟播放、
//! 本地麦克风采集与远端虚拟麦克风注入。

pub mod codec;
pub mod dsp;

#[cfg(windows)]
mod windows;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod cpal_backend;
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod stub;

#[cfg(windows)]
use self::windows as platform;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use self::cpal_backend as platform;
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
use self::stub as platform;

pub use codec::{decode_audio_frame, is_pcm_silence, pcm_rms_level, QoaStreamEncoder};
pub use dsp::{AudioJitterBuffer, StreamingResampler};

use anyhow::Result;
use my_remote_proto::AudioDeviceInfo;

/// 识别常见虚拟音频线缆 / 虚拟麦克风设备名称（大小写不敏感）
pub fn is_virtual_audio_cable_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "vb-audio",
        "cable input",
        "cable output",
        "cable-a",
        "cable-b",
        "voicemeeter",
        "blackhole",
        "lucidesk",
        "virtual audio",
        "virtual cable",
        "steam streaming",
        "vb-cable",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

/// 识别适合作为"远端虚拟麦克风输入端"的音频播放设备（向其写入 PCM，远端应用从对应虚拟麦采集）
pub fn is_virtual_mic_render_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.contains("cable output") {
        return false;
    }
    [
        "cable input",
        "vb-audio",
        "vb-cable",
        "voicemeeter input",
        "voicemeeter aux input",
        "voicemeeter vaio",
        "blackhole",
        "lucidesk",
        "virtual audio",
        "virtual cable",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

/// 被控端音频能力探测结果
#[derive(Debug, Clone)]
pub struct HostAudioCapabilities {
    pub speaker_loopback_supported: bool,
    pub mute_host_supported: bool,
    pub virtual_mic_ready: bool,
    pub virtual_mic_device_id: Option<String>,
    pub virtual_mic_device_name: Option<String>,
    pub render_devices: Vec<AudioDeviceInfo>,
    pub hint: Option<String>,
}

/// 枚举本机音频播放设备（扬声器 / 耳机 / 虚拟线缆输入端）
pub fn enumerate_playback_devices() -> Vec<AudioDeviceInfo> {
    platform::enumerate_playback_devices()
}

/// 枚举本机音频录音设备（麦克风 / 线路输入）
pub fn enumerate_capture_devices() -> Vec<AudioDeviceInfo> {
    platform::enumerate_capture_devices()
}

/// 探测本机作为被控端时的远程音频与虚拟麦克风能力
pub fn probe_host_audio_capabilities() -> HostAudioCapabilities {
    platform::probe_host_audio_capabilities()
}

/// 实时音频播放流句柄（支持热调音量、静音、实时电平读取，Drop 时自动优雅关闭线程）
pub struct AudioOutputHandle {
    inner: platform::PlatformAudioOutput,
}

impl AudioOutputHandle {
    pub fn start(device_id: Option<&str>, channels: u8) -> Result<Self> {
        Ok(Self {
            inner: platform::PlatformAudioOutput::start(device_id, channels)?,
        })
    }

    pub fn push_pcm(&self, interleaved_pcm: &[i16]) {
        self.inner.push_pcm(interleaved_pcm);
    }

    pub fn set_volume(&self, volume: f32) {
        self.inner.set_volume(volume);
    }

    pub fn set_muted(&self, muted: bool) {
        self.inner.set_muted(muted);
    }

    pub fn rms_level(&self) -> f32 {
        self.inner.rms_level()
    }

    pub fn clear(&self) {
        self.inner.clear();
    }
}

/// 实时音频采集流句柄（系统扬声器 Loopback 或本地麦克风，固定输出 48kHz 20ms PCM 帧）
pub struct AudioCaptureHandle {
    inner: platform::PlatformAudioCapture,
}

impl AudioCaptureHandle {
    /// 启动系统扬声器音频捕获（固定输出 48kHz 立体声 20ms = 1920 个 i16 样本）
    pub fn start_system_loopback<F>(on_frame: F) -> Result<Self>
    where
        F: FnMut(Vec<i16>) + Send + 'static,
    {
        Ok(Self {
            inner: platform::PlatformAudioCapture::start_system_loopback(Box::new(on_frame))?,
        })
    }

    /// 启动本地麦克风采集（固定输出 48kHz 单声道 20ms = 960 个 i16 样本）
    pub fn start_microphone<F>(device_id: Option<&str>, on_frame: F) -> Result<Self>
    where
        F: FnMut(Vec<i16>) + Send + 'static,
    {
        Ok(Self {
            inner: platform::PlatformAudioCapture::start_microphone(device_id, Box::new(on_frame))?,
        })
    }

    pub fn set_muted(&self, muted: bool) {
        self.inner.set_muted(muted);
    }

    pub fn set_gain(&self, gain: f32) {
        self.inner.set_gain(gain);
    }

    pub fn rms_level(&self) -> f32 {
        self.inner.rms_level()
    }

    /// Windows 10 2004+ 进程级 Loopback 模式返回 true（支持被控端扬声器静音而主控端仍正常收听）
    pub fn is_process_loopback(&self) -> bool {
        self.inner.is_process_loopback()
    }
}

/// 被控端本机扬声器静音守护：激活时静音本机扬声器，Drop 时自动恢复原始静音状态。
pub struct HostSpeakerMuteGuard {
    _inner: platform::PlatformMuteGuard,
}

impl HostSpeakerMuteGuard {
    pub fn activate() -> Result<Self> {
        Ok(Self {
            _inner: platform::PlatformMuteGuard::activate()?,
        })
    }
}

/// 被控端虚拟麦克风注入句柄（接收主控端发来的 48kHz 单声道 PCM，注入到本机虚拟麦克风）
pub struct HostVirtualMicHandle {
    inner: platform::PlatformVirtualMic,
}

impl HostVirtualMicHandle {
    pub fn start(preferred_device_id: Option<&str>) -> Result<Self> {
        Ok(Self {
            inner: platform::PlatformVirtualMic::start(preferred_device_id)?,
        })
    }

    pub fn push_pcm(&self, mono_pcm: &[i16]) {
        self.inner.push_pcm(mono_pcm);
    }

    pub fn set_muted(&self, muted: bool) {
        self.inner.set_muted(muted);
    }

    pub fn device_id(&self) -> &str {
        self.inner.device_id()
    }

    pub fn device_name(&self) -> &str {
        self.inner.device_name()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_audio_cable_detection_identifies_common_drivers() {
        assert!(is_virtual_audio_cable_name("CABLE Input (VB-Audio Virtual Cable)"));
        assert!(is_virtual_audio_cable_name("CABLE Output (VB-Audio Virtual Cable)"));
        assert!(is_virtual_audio_cable_name("BlackHole 2ch"));
        assert!(is_virtual_audio_cable_name("VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)"));
        assert!(is_virtual_audio_cable_name("Lucidesk Remote Microphone"));
        assert!(!is_virtual_audio_cable_name("Realtek High Definition Audio Speakers"));

        assert!(is_virtual_mic_render_name("CABLE Input (VB-Audio Virtual Cable)"));
        assert!(!is_virtual_mic_render_name("CABLE Output (VB-Audio Virtual Cable)"));
        assert!(is_virtual_mic_render_name("BlackHole 2ch"));
    }

    #[test]
    fn audio_device_enumeration_does_not_panic() {
        let _ = enumerate_playback_devices();
        let _ = enumerate_capture_devices();
        let caps = probe_host_audio_capabilities();
        assert!(caps.render_devices.len() < 512);
    }
}
