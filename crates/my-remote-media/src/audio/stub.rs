//! 非桌面平台（如 Android）的音频后端桩实现。

use super::HostAudioCapabilities;
use anyhow::{bail, Result};
use my_remote_proto::AudioDeviceInfo;

pub fn enumerate_playback_devices() -> Vec<AudioDeviceInfo> {
    Vec::new()
}

pub fn enumerate_capture_devices() -> Vec<AudioDeviceInfo> {
    Vec::new()
}

pub fn probe_host_audio_capabilities() -> HostAudioCapabilities {
    HostAudioCapabilities {
        speaker_loopback_supported: false,
        mute_host_supported: false,
        virtual_mic_ready: false,
        virtual_mic_device_id: None,
        virtual_mic_device_name: None,
        render_devices: Vec::new(),
        hint: Some("当前平台暂不支持桌面远程音频驱动".to_string()),
    }
}

pub struct PlatformAudioOutput;

impl PlatformAudioOutput {
    pub fn start(_device_id: Option<&str>, _channels: u8) -> Result<Self> {
        bail!("当前平台暂不支持桌面音频播放流")
    }
    pub fn push_pcm(&self, _interleaved_pcm: &[i16]) {}
    pub fn set_volume(&self, _volume: f32) {}
    pub fn set_muted(&self, _muted: bool) {}
    pub fn rms_level(&self) -> f32 {
        0.0
    }
    pub fn clear(&self) {}
}

pub struct PlatformAudioCapture;

impl PlatformAudioCapture {
    pub fn start_system_loopback(
        _on_frame: Box<dyn FnMut(Vec<i16>) + Send + 'static>,
    ) -> Result<Self> {
        bail!("当前平台暂不支持系统扬声器捕获")
    }

    pub fn start_microphone(
        _device_id: Option<&str>,
        _on_frame: Box<dyn FnMut(Vec<i16>) + Send + 'static>,
    ) -> Result<Self> {
        bail!("当前平台暂不支持桌面麦克风采集")
    }

    pub fn set_muted(&self, _muted: bool) {}
    pub fn set_gain(&self, _gain: f32) {}
    pub fn rms_level(&self) -> f32 {
        0.0
    }
    pub fn is_process_loopback(&self) -> bool {
        false
    }
}

pub struct PlatformMuteGuard;

impl PlatformMuteGuard {
    pub fn activate() -> Result<Self> {
        bail!("当前平台暂不支持静音守护")
    }
}

pub struct PlatformVirtualMic;

impl PlatformVirtualMic {
    pub fn start(_preferred_device_id: Option<&str>) -> Result<Self> {
        bail!("当前平台暂不支持虚拟麦克风注入")
    }
    pub fn push_pcm(&self, _mono_pcm: &[i16]) {}
    pub fn set_muted(&self, _muted: bool) {}
    pub fn device_id(&self) -> &str {
        ""
    }
    pub fn device_name(&self) -> &str {
        ""
    }
}
