//! 被控端双向远程音频管线：
//! - 下行 (`HostSpeaker`)：采集系统扬声器（Windows 进程级 Loopback / Linux parec / macOS BlackHole），
//!   经纯 Rust QOA 编码 + 静音 DTX 发送至主控端；支持「被控端本机静音」RAII 守护（断开自动还原）；
//! - 上行 (`ClientMic`)：接收主控端麦克风 QOA 帧，解码并注入被控端虚拟麦克风（Windows VB-Cable / Linux PulseAudio / macOS BlackHole）；
//! - 支持一键在被控端安装虚拟麦克风驱动并实时推送最新 `RemoteAudioState`。

use super::lock_unpoisoned;
use anyhow::Result;
use my_remote_media::audio::{
    decode_audio_frame, probe_host_audio_capabilities, AudioCaptureHandle, HostSpeakerMuteGuard,
    HostVirtualMicHandle, QoaStreamEncoder,
};
use my_remote_net::quic_transport::{RecvStream, SendStream};
use my_remote_proto::{
    read_framed_msg_limited, write_framed_msg, AudioDirection, AudioFramePacket, ControlMsg,
    RemoteAudioConfig, RemoteAudioState, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE,
    MAX_AUDIO_PACKET_BYTES,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

struct HostAudioInner {
    speaker_enabled: bool,
    mute_host_speaker: bool,
    mic_enabled: bool,
    host_mic_device_id: Option<String>,
    virtual_mic_installing: bool,
    last_notice: Option<String>,
    stream_attached: bool,
    capture: Option<AudioCaptureHandle>,
    mute_guard: Option<HostSpeakerMuteGuard>,
    virtual_mic: Option<HostVirtualMicHandle>,
    pcm_tx: Option<mpsc::Sender<Vec<i16>>>,
}

pub(super) struct HostAudioController {
    trusted_session: bool,
    extended_display: bool,
    cancel: CancellationToken,
    ctrl_out_tx: mpsc::Sender<ControlMsg>,
    stream_bound: AtomicBool,
    inner: Mutex<HostAudioInner>,
    #[allow(dead_code)]
    state_notify: Notify,
}

impl HostAudioController {
    pub(super) fn new(
        trusted_session: bool,
        extended_display: bool,
        ctrl_out_tx: mpsc::Sender<ControlMsg>,
        cancel: CancellationToken,
    ) -> Arc<Self> {
        // 默认策略：普通桌面远控默认开启远端扬声器声音；副屏显示模式默认静音避免重复外放
        let default_speaker = trusted_session && !extended_display;
        Arc::new(Self {
            trusted_session,
            extended_display,
            cancel,
            ctrl_out_tx,
            stream_bound: AtomicBool::new(false),
            inner: Mutex::new(HostAudioInner {
                speaker_enabled: default_speaker,
                mute_host_speaker: false,
                mic_enabled: false,
                host_mic_device_id: None,
                virtual_mic_installing: false,
                last_notice: None,
                stream_attached: false,
                capture: None,
                mute_guard: None,
                virtual_mic: None,
                pcm_tx: None,
            }),
            state_notify: Notify::new(),
        })
    }

    pub(super) fn snapshot(&self) -> RemoteAudioState {
        let caps = probe_host_audio_capabilities();
        let guard = lock_unpoisoned(&self.inner);
        let active_mic_id = guard
            .virtual_mic
            .as_ref()
            .map(|m| m.device_id().to_string())
            .or_else(|| guard.host_mic_device_id.clone())
            .or_else(|| caps.virtual_mic_device_id.clone());
        let active_mic_name = guard
            .virtual_mic
            .as_ref()
            .map(|m| m.device_name().to_string())
            .or_else(|| caps.virtual_mic_device_name.clone());

        RemoteAudioState {
            speaker_supported: caps.speaker_loopback_supported && !self.extended_display,
            speaker_streaming: guard.speaker_enabled,
            supports_mute_host_speaker: caps.mute_host_supported && !self.extended_display,
            host_speaker_muted: guard.mute_guard.is_some(),
            mic_supported: cfg!(any(windows, target_os = "macos", target_os = "linux")),
            virtual_mic_ready: caps.virtual_mic_ready,
            virtual_mic_installing: guard.virtual_mic_installing,
            can_install_virtual_mic: cfg!(windows) && self.trusted_session,
            virtual_mic_device_name: active_mic_name,
            mic_receiving: guard.mic_enabled && guard.virtual_mic.is_some(),
            host_mic_targets: caps.render_devices,
            selected_host_mic_target_id: active_mic_id,
            last_notice: guard.last_notice.clone().or(caps.hint),
        }
    }

    pub(super) async fn push_state(self: &Arc<Self>) {
        let this = Arc::clone(self);
        let snap = tokio::task::spawn_blocking(move || this.snapshot())
            .await
            .unwrap_or_default();
        let _ = self.ctrl_out_tx.send(ControlMsg::AudioState(snap)).await;
    }

    /// 绑定并驱动 `BiStreamHeader::Audio` 双向 QUIC 音频流
    pub(super) async fn serve_audio_stream(
        self: Arc<Self>,
        mut send: SendStream,
        mut recv: RecvStream,
    ) -> Result<()> {
        if self.stream_bound.swap(true, Ordering::AcqRel) {
            anyhow::bail!("音频通道已建立，拒绝重复打开");
        }
        // 音频高优先级（高于普通视频帧 0，低于控制与键鼠流）
        let _ = send.set_priority(8);
        tracing::info!("远程双向音频通道已建立 (host)");

        let (pcm_tx, mut pcm_rx) = mpsc::channel::<Vec<i16>>(24);
        {
            let mut g = lock_unpoisoned(&self.inner);
            g.stream_attached = true;
            g.pcm_tx = Some(pcm_tx);
        }

        // 启动初始扬声器采集与静音状态
        let this_init = Arc::clone(&self);
        let _ = tokio::task::spawn_blocking(move || {
            this_init.reconcile_devices_sync();
        })
        .await;
        self.push_state().await;

        let cancel_tx = self.cancel.clone();
        let writer_task = tokio::spawn(async move {
            let mut encoder = QoaStreamEncoder::new(2)?;
            let mut seq = 0u64;
            while let Some(pcm) = tokio::select! {
                _ = cancel_tx.cancelled() => None,
                frame = pcm_rx.recv() => frame,
            } {
                let (codec, data) = encoder.encode_frame(&pcm)?;
                seq = seq.wrapping_add(1);
                let pkt = AudioFramePacket {
                    direction: AudioDirection::HostSpeaker,
                    codec,
                    sample_rate: AUDIO_SAMPLE_RATE,
                    channels: 2,
                    sample_count: AUDIO_FRAME_SAMPLES as u32,
                    seq,
                    timestamp_us: crate::now_us(),
                    data,
                };
                write_framed_msg(&mut send, &pkt).await?;
            }
            let _ = send.finish();
            Ok::<(), anyhow::Error>(())
        });

        let this_rx = Arc::clone(&self);
        let cancel_rx = self.cancel.clone();
        let reader_task = tokio::spawn(async move {
            loop {
                let pkt = tokio::select! {
                    _ = cancel_rx.cancelled() => break,
                    res = read_framed_msg_limited::<_, AudioFramePacket>(&mut recv, MAX_AUDIO_PACKET_BYTES) => {
                        match res {
                            Ok(p) => p,
                            Err(_) => break,
                        }
                    }
                };
                if pkt.direction != AudioDirection::ClientMic {
                    continue;
                }
                if let Ok(pcm) = decode_audio_frame(
                    pkt.codec,
                    pkt.channels,
                    pkt.sample_count,
                    &pkt.data,
                ) {
                    let g = lock_unpoisoned(&this_rx.inner);
                    if g.mic_enabled {
                        if let Some(vmic) = g.virtual_mic.as_ref() {
                            vmic.push_pcm(&pcm);
                        }
                    }
                }
            }
            Ok::<(), anyhow::Error>(())
        });

        tokio::select! {
            _ = self.cancel.cancelled() => {}
            _ = writer_task => {}
            _ = reader_task => {}
        }

        // 通道断开时立刻回收采集、虚拟麦与静音守护（保证本机扬声器立即还原）
        let this_clean = Arc::clone(&self);
        let _ = tokio::task::spawn_blocking(move || {
            this_clean.teardown_sync();
        })
        .await;
        self.stream_bound.store(false, Ordering::Release);
        Ok(())
    }

    /// 应用主控端发来的音频配置变更
    pub(super) async fn apply_config(self: &Arc<Self>, cfg: RemoteAudioConfig) {
        if !self.trusted_session {
            return;
        }
        let this = Arc::clone(self);
        let _ = tokio::task::spawn_blocking(move || {
            {
                let mut g = lock_unpoisoned(&this.inner);
                if let Some(v) = cfg.speaker_enabled {
                    g.speaker_enabled = v && !this.extended_display;
                }
                if let Some(v) = cfg.mute_host_speaker {
                    g.mute_host_speaker = v && !this.extended_display;
                }
                if let Some(v) = cfg.mic_enabled {
                    g.mic_enabled = v;
                }
                if let Some(dev_str) = cfg.host_mic_target_id {
                    let dev_opt = (!dev_str.is_empty()).then_some(dev_str);
                    let changed = g.host_mic_device_id != dev_opt;
                    g.host_mic_device_id = dev_opt;
                    if changed {
                        g.virtual_mic = None;
                    }
                }
                g.last_notice = None;
            }
            this.reconcile_devices_sync();
        })
        .await;
        self.push_state().await;
    }

    /// 触发被控端一键安装虚拟麦克风驱动（Windows VB-Cable）
    pub(super) fn trigger_install_virtual_mic(self: &Arc<Self>) {
        if !self.trusted_session {
            return;
        }
        {
            let mut g = lock_unpoisoned(&self.inner);
            if g.virtual_mic_installing {
                return;
            }
            g.virtual_mic_installing = true;
            g.last_notice = Some("正在远端下载并安装虚拟麦克风驱动（VB-Cable），请稍候...".into());
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            this.push_state().await;
            let result = crate::audio_driver_installer::install_virtual_mic_driver().await;
            {
                let mut g = lock_unpoisoned(&this.inner);
                g.virtual_mic_installing = false;
                match result {
                    Ok(msg) => g.last_notice = Some(msg),
                    Err(e) => g.last_notice = Some(format!("安装虚拟麦克风驱动失败: {e:#}")),
                }
            }
            let this_rec = Arc::clone(&this);
            let _ = tokio::task::spawn_blocking(move || this_rec.reconcile_devices_sync()).await;
            this.push_state().await;
        });
    }

    /// 会话关闭时的确定性清理：立刻释放扬声器采集、虚拟麦克风并还原被控端静音状态
    pub(super) fn teardown_sync(&self) {
        let mut g = lock_unpoisoned(&self.inner);
        g.stream_attached = false;
        g.pcm_tx = None;
        g.capture = None;
        g.virtual_mic = None;
        g.mute_guard = None;
    }

    fn reconcile_devices_sync(&self) {
        let mut g = lock_unpoisoned(&self.inner);

        // 1. 扬声器采集
        if g.stream_attached && g.speaker_enabled {
            if g.capture.is_none() {
                if let Some(tx) = g.pcm_tx.clone() {
                    match AudioCaptureHandle::start_system_loopback(move |pcm| {
                        let _ = tx.try_send(pcm);
                    }) {
                        Ok(handle) => {
                            g.capture = Some(handle);
                        }
                        Err(e) => {
                            tracing::warn!("启动被控端系统扬声器采集失败: {e:#}");
                            g.speaker_enabled = false;
                            g.last_notice = Some(format!("开启远端声音失败: {e:#}"));
                        }
                    }
                }
            }
        } else {
            g.capture = None;
        }

        // 2. 被控端本机静音守护
        if g.stream_attached && g.mute_host_speaker {
            if g.mute_guard.is_none() {
                match HostSpeakerMuteGuard::activate() {
                    Ok(guard) => {
                        g.mute_guard = Some(guard);
                        #[cfg(windows)]
                        if g.capture
                            .as_ref()
                            .is_some_and(|c| !c.is_process_loopback())
                        {
                            g.last_notice = Some(
                                "已静音被控端本机扬声器（当前系统未启用进程级音频隔离，若主控端无声请关闭此选项）"
                                    .into(),
                            );
                        }
                    }
                    Err(e) => {
                        tracing::warn!("静音被控端扬声器失败: {e:#}");
                        g.mute_host_speaker = false;
                        g.last_notice = Some(format!("静音被控端失败: {e:#}"));
                    }
                }
            }
        } else {
            g.mute_guard = None;
        }

        // 3. 远端虚拟麦克风注入
        if g.stream_attached && g.mic_enabled {
            if g.virtual_mic.is_none() {
                let pref = g.host_mic_device_id.clone();
                match HostVirtualMicHandle::start(pref.as_deref()) {
                    Ok(vmic) => {
                        g.virtual_mic = Some(vmic);
                    }
                    Err(e) => {
                        tracing::warn!("开启远端虚拟麦克风失败: {e:#}");
                        g.mic_enabled = false;
                        g.last_notice = Some(format!("{e:#}"));
                    }
                }
            }
        } else {
            g.virtual_mic = None;
        }
    }
}

impl Drop for HostAudioController {
    fn drop(&mut self) {
        self.teardown_sync();
    }
}
