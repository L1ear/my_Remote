//! 主控端双向远程音频客户端：
//! - 绑定 `BiStreamHeader::Audio` 双向高优 QUIC 流；
//! - 接收被控端扬声器 QOA 音频包，解码并经本地 `AudioOutputHandle` 低延迟播放（支持本地音量、静音、设备切换与电平监测）；
//! - 按需开启本地麦克风 `AudioCaptureHandle`，经 QOA 编码 + DTX 静音压缩后上行至被控端虚拟麦克风。

use super::{lock_unpoisoned, EngineUiSnapshot, GuiWake, SessionId};
use anyhow::Result;
use my_remote_media::audio::{
    decode_audio_frame, AudioCaptureHandle, AudioOutputHandle, QoaStreamEncoder,
};
use my_remote_net::quic_transport::QuicConnection;
use my_remote_proto::{
    read_framed_msg_limited, write_framed_msg, AudioDirection, AudioFramePacket, BiStreamHeader,
    AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE, MAX_AUDIO_PACKET_BYTES,
};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub(super) enum ViewerAudioCmd {
    SetSpeakerMuted(bool),
    SetSpeakerVolume(u8),
    SetOutputDevice(Option<String>),
    SetMicEnabled(bool),
    SetMicMuted(bool),
    SetMicGain(u8),
    SetInputDevice(Option<String>),
}

struct ViewerAudioDevices {
    output: Option<AudioOutputHandle>,
    mic: Option<AudioCaptureHandle>,
    output_device_id: Option<String>,
    input_device_id: Option<String>,
    speaker_muted: bool,
    speaker_volume: u8,
    mic_enabled: bool,
    mic_muted: bool,
    mic_gain: u8,
}

pub(super) async fn run_viewer_audio_stream(
    conn: QuicConnection,
    session_id: SessionId,
    initial_volume: u8,
    mut cmd_rx: mpsc::UnboundedReceiver<ViewerAudioCmd>,
    state: Arc<Mutex<EngineUiSnapshot>>,
    wake: Arc<dyn Fn(GuiWake) + Send + Sync>,
    cancel: CancellationToken,
) -> Result<()> {
    let (mut send, mut recv) = conn.open_bi().await?;
    let _ = send.set_priority(8);
    write_framed_msg(&mut send, &BiStreamHeader::Audio).await?;
    tracing::info!("远程双向音频通道已建立 (viewer, session_id={session_id})");

    let (mic_pcm_tx, mut mic_pcm_rx) = mpsc::channel::<Vec<i16>>(24);
    let devices = Arc::new(Mutex::new(ViewerAudioDevices {
        output: None,
        mic: None,
        output_device_id: None,
        input_device_id: None,
        speaker_muted: false,
        speaker_volume: initial_volume.min(150),
        mic_enabled: false,
        mic_muted: false,
        mic_gain: 100,
    }));

    // 预启动本地扬声器播放流（失败时延迟到收到音频包再重试，避免无声卡机器阻断会话）
    {
        let devs_init = Arc::clone(&devices);
        let _ = tokio::task::spawn_blocking(move || {
            let mut g = lock_unpoisoned(&devs_init);
            if let Ok(out) = AudioOutputHandle::start(g.output_device_id.as_deref(), 2) {
                out.set_volume(f32::from(g.speaker_volume) / 100.0);
                out.set_muted(g.speaker_muted);
                g.output = Some(out);
            }
        })
        .await;
    }

    let speaker_rms_x1000 = Arc::new(AtomicU32::new(0));
    let mic_rms_x1000 = Arc::new(AtomicU32::new(0));
    let mic_active_flag = Arc::new(AtomicBool::new(false));

    // 1. 音频下行接收与解码播放任务
    let devs_rx = Arc::clone(&devices);
    let cancel_rx = cancel.clone();
    let spk_rms_rx = Arc::clone(&speaker_rms_x1000);
    let mut rx_task = tokio::spawn(async move {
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
            if pkt.direction != AudioDirection::HostSpeaker {
                continue;
            }
            if let Ok(pcm) =
                decode_audio_frame(pkt.codec, pkt.channels, pkt.sample_count, &pkt.data)
            {
                let g = lock_unpoisoned(&devs_rx);
                if let Some(out) = g.output.as_ref() {
                    out.push_pcm(&pcm);
                    spk_rms_rx.store((out.rms_level() * 1000.0) as u32, Ordering::Relaxed);
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    });

    // 2. 麦克风上行 QOA 编码与发送任务
    let cancel_tx = cancel.clone();
    let mut tx_task = tokio::spawn(async move {
        let mut encoder = QoaStreamEncoder::new(1)?;
        let mut seq = 0u64;
        while let Some(pcm) = tokio::select! {
            _ = cancel_tx.cancelled() => None,
            frame = mic_pcm_rx.recv() => frame,
        } {
            let (codec, data) = encoder.encode_frame(&pcm)?;
            seq = seq.wrapping_add(1);
            let pkt = AudioFramePacket {
                direction: AudioDirection::ClientMic,
                codec,
                sample_rate: AUDIO_SAMPLE_RATE,
                channels: 1,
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

    // 3. 本地控制命令处理 & 电平仪表刷新任务
    let devs_cmd = Arc::clone(&devices);
    let cancel_cmd = cancel.clone();
    let spk_rms_ui = Arc::clone(&speaker_rms_x1000);
    let mic_rms_ui = Arc::clone(&mic_rms_x1000);
    let mic_flag_ui = Arc::clone(&mic_active_flag);
    let mut meter_tick = tokio::time::interval(Duration::from_millis(120));
    meter_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut last_spk_bucket = 0u8;
    let mut last_mic_bucket = 0u8;

    loop {
        tokio::select! {
            _ = cancel_cmd.cancelled() => break,
            _ = &mut rx_task => break,
            _ = &mut tx_task => break,
            _ = meter_tick.tick() => {
                let (spk_lvl, mic_lvl) = {
                    let g = lock_unpoisoned(&devs_cmd);
                    let sl = g.output.as_ref().map(|o| o.rms_level()).unwrap_or_else(|| {
                        spk_rms_ui.load(Ordering::Relaxed) as f32 / 1000.0
                    });
                    let ml = if mic_flag_ui.load(Ordering::Relaxed) {
                        g.mic.as_ref().map(|m| m.rms_level()).unwrap_or(0.0)
                    } else {
                        0.0
                    };
                    mic_rms_ui.store((ml * 1000.0) as u32, Ordering::Relaxed);
                    (sl, ml)
                };
                let spk_b = (spk_lvl * 20.0).round() as u8;
                let mic_b = (mic_lvl * 20.0).round() as u8;
                if spk_b != last_spk_bucket || mic_b != last_mic_bucket {
                    last_spk_bucket = spk_b;
                    last_mic_bucket = mic_b;
                    let mut changed = false;
                    {
                        let mut st = lock_unpoisoned(&state);
                        if let Some(info) = st.session_mut(session_id) {
                            info.local_audio.speaker_level = spk_lvl;
                            info.local_audio.mic_level = mic_lvl;
                            changed = true;
                        }
                    }
                    if changed {
                        (wake)(GuiWake::StateChanged);
                    }
                }
            }
            Some(cmd) = cmd_rx.recv() => {
                let devs_op = Arc::clone(&devs_cmd);
                let tx_op = mic_pcm_tx.clone();
                let mic_flag_op = Arc::clone(&mic_flag_ui);
                let st_op = state.clone();
                let wake_op = wake.clone();
                let err_msg = tokio::task::spawn_blocking(move || -> Option<String> {
                    let mut g = lock_unpoisoned(&devs_op);
                    match cmd {
                        ViewerAudioCmd::SetSpeakerMuted(m) => {
                            g.speaker_muted = m;
                            if let Some(out) = g.output.as_ref() {
                                out.set_muted(m);
                            }
                            None
                        }
                        ViewerAudioCmd::SetSpeakerVolume(vol) => {
                            g.speaker_volume = vol.min(150);
                            if let Some(out) = g.output.as_ref() {
                                out.set_volume(f32::from(g.speaker_volume) / 100.0);
                            }
                            None
                        }
                        ViewerAudioCmd::SetOutputDevice(dev_id) => {
                            g.output_device_id = dev_id;
                            g.output = None;
                            match AudioOutputHandle::start(g.output_device_id.as_deref(), 2) {
                                Ok(out) => {
                                    out.set_volume(f32::from(g.speaker_volume) / 100.0);
                                    out.set_muted(g.speaker_muted);
                                    g.output = Some(out);
                                    None
                                }
                                Err(e) => Some(format!("切换播放设备失败: {e:#}")),
                            }
                        }
                        ViewerAudioCmd::SetMicEnabled(en) => {
                            g.mic_enabled = en;
                            if en {
                                if g.mic.is_none() {
                                    let tx_cb = tx_op;
                                    match AudioCaptureHandle::start_microphone(
                                        g.input_device_id.as_deref(),
                                        move |pcm| {
                                            let _ = tx_cb.try_send(pcm);
                                        },
                                    ) {
                                        Ok(handle) => {
                                            handle.set_muted(g.mic_muted);
                                            handle.set_gain(f32::from(g.mic_gain) / 100.0);
                                            g.mic = Some(handle);
                                            mic_flag_op.store(true, Ordering::Relaxed);
                                            None
                                        }
                                        Err(e) => {
                                            g.mic_enabled = false;
                                            mic_flag_op.store(false, Ordering::Relaxed);
                                            Some(format!("打开本地麦克风失败: {e:#}"))
                                        }
                                    }
                                } else {
                                    mic_flag_op.store(true, Ordering::Relaxed);
                                    None
                                }
                            } else {
                                g.mic = None;
                                mic_flag_op.store(false, Ordering::Relaxed);
                                None
                            }
                        }
                        ViewerAudioCmd::SetMicMuted(m) => {
                            g.mic_muted = m;
                            if let Some(mic) = g.mic.as_ref() {
                                mic.set_muted(m);
                            }
                            None
                        }
                        ViewerAudioCmd::SetMicGain(gain) => {
                            g.mic_gain = gain.min(200);
                            if let Some(mic) = g.mic.as_ref() {
                                mic.set_gain(f32::from(g.mic_gain) / 100.0);
                            }
                            None
                        }
                        ViewerAudioCmd::SetInputDevice(dev_id) => {
                            g.input_device_id = dev_id;
                            if g.mic_enabled {
                                g.mic = None;
                                let tx_cb = tx_op;
                                match AudioCaptureHandle::start_microphone(
                                    g.input_device_id.as_deref(),
                                    move |pcm| {
                                        let _ = tx_cb.try_send(pcm);
                                    },
                                ) {
                                    Ok(handle) => {
                                        handle.set_muted(g.mic_muted);
                                        handle.set_gain(f32::from(g.mic_gain) / 100.0);
                                        g.mic = Some(handle);
                                        mic_flag_op.store(true, Ordering::Relaxed);
                                        None
                                    }
                                    Err(e) => {
                                        g.mic_enabled = false;
                                        mic_flag_op.store(false, Ordering::Relaxed);
                                        Some(format!("切换麦克风设备失败: {e:#}"))
                                    }
                                }
                            } else {
                                None
                            }
                        }
                    }
                })
                .await
                .unwrap_or(None);

                if let Some(msg) = err_msg {
                    let mut st = lock_unpoisoned(&st_op);
                    st.toast = Some((msg, true));
                    if let Some(info) = st.session_mut(session_id) {
                        let g = lock_unpoisoned(&devs_cmd);
                        info.local_audio.mic_enabled = g.mic_enabled;
                    }
                    drop(st);
                    (wake_op)(GuiWake::StateChanged);
                }
            }
        }
    }

    rx_task.abort();
    tx_task.abort();
    let devs_drop = Arc::clone(&devices);
    let _ = tokio::task::spawn_blocking(move || {
        let mut g = lock_unpoisoned(&devs_drop);
        g.output = None;
        g.mic = None;
    })
    .await;
    Ok(())
}
