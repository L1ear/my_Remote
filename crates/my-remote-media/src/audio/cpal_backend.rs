//! macOS / Linux 跨平台音频后端（基于 `cpal`，Linux 搭配 `parec`/`pactl`/`pacat` 实现零驱动系统回环与虚拟麦克风，
//! macOS 搭配 BlackHole 检测与 CoreAudio 静音守护）。

use super::codec::pcm_rms_level;
use super::dsp::{AudioJitterBuffer, StreamingResampler};
use super::{is_virtual_audio_cable_name, HostAudioCapabilities};
#[cfg(target_os = "macos")]
use super::is_virtual_mic_render_name;
use anyhow::{anyhow, bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use my_remote_proto::{AudioDeviceInfo, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

pub fn enumerate_playback_devices() -> Vec<AudioDeviceInfo> {
    let host = cpal::default_host();
    let default_name = host
        .default_output_device()
        .and_then(|d| d.name().ok())
        .unwrap_or_default();
    let Ok(devices) = host.output_devices() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dev in devices {
        let Ok(name) = dev.name() else {
            continue;
        };
        let is_default = !default_name.is_empty() && name == default_name;
        let is_virtual_cable = is_virtual_audio_cable_name(&name);
        out.push(AudioDeviceInfo {
            id: name.clone(),
            name,
            is_default,
            is_virtual_cable,
        });
    }
    out.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

pub fn enumerate_capture_devices() -> Vec<AudioDeviceInfo> {
    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .and_then(|d| d.name().ok())
        .unwrap_or_default();
    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for dev in devices {
        let Ok(name) = dev.name() else {
            continue;
        };
        let is_default = !default_name.is_empty() && name == default_name;
        let is_virtual_cable = is_virtual_audio_cable_name(&name);
        out.push(AudioDeviceInfo {
            id: name.clone(),
            name,
            is_default,
            is_virtual_cable,
        });
    }
    out.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

#[cfg(target_os = "linux")]
fn has_command(cmd: &str) -> bool {
    std::process::Command::new("which")
        .arg(cmd)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn probe_host_audio_capabilities() -> HostAudioCapabilities {
    let render_devices = enumerate_playback_devices();
    #[cfg(target_os = "linux")]
    {
        let has_pulse = has_command("pactl") && has_command("parec") && has_command("pacat");
        HostAudioCapabilities {
            speaker_loopback_supported: has_pulse,
            mute_host_supported: has_command("pactl"),
            virtual_mic_ready: has_pulse,
            virtual_mic_device_id: has_pulse.then(|| "lucidesk_vmic_sink".to_string()),
            virtual_mic_device_name: has_pulse
                .then(|| "Lucidesk Remote Microphone (PulseAudio/PipeWire)".to_string()),
            render_devices,
            hint: if has_pulse {
                None
            } else {
                Some("请安装 pulseaudio-utils 以启用 Linux 系统声音与虚拟麦克风".to_string())
            },
        }
    }

    #[cfg(target_os = "macos")]
    {
        let input_devices = enumerate_capture_devices();
        let loopback_dev = input_devices
            .iter()
            .find(|d| is_virtual_audio_cable_name(&d.name))
            .cloned();
        let vmic_dev = render_devices
            .iter()
            .find(|d| is_virtual_mic_render_name(&d.name))
            .cloned();
        let ready = vmic_dev.is_some();
        HostAudioCapabilities {
            speaker_loopback_supported: loopback_dev.is_some(),
            mute_host_supported: true,
            virtual_mic_ready: ready,
            virtual_mic_device_id: vmic_dev.as_ref().map(|d| d.id.clone()),
            virtual_mic_device_name: vmic_dev.as_ref().map(|d| d.name.clone()),
            render_devices,
            hint: if ready && loopback_dev.is_some() {
                None
            } else {
                Some("macOS 端建议通过 `brew install blackhole-2ch` 安装 BlackHole 虚拟音频线缆以支持远程扬声器与麦克风".to_string())
            },
        }
    }
}

// ---------------------------------------------------------------------------
// 1. 扬声器播放流 (cpal)
// ---------------------------------------------------------------------------

pub struct PlatformAudioOutput {
    jitter: Arc<Mutex<AudioJitterBuffer>>,
    volume_pct: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
    rms_x1000: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl PlatformAudioOutput {
    pub fn start(device_id: Option<&str>, channels: u8) -> Result<Self> {
        let ch = channels.clamp(1, 2);
        let jitter = Arc::new(Mutex::new(AudioJitterBuffer::new(
            AUDIO_SAMPLE_RATE,
            ch,
            40,
            140,
        )));
        let volume_pct = Arc::new(AtomicU32::new(100));
        let muted = Arc::new(AtomicBool::new(false));
        let rms_x1000 = Arc::new(AtomicU32::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let dev_id = device_id.map(|s| s.to_string());
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let jitter_t = Arc::clone(&jitter);
        let vol_t = Arc::clone(&volume_pct);
        let muted_t = Arc::clone(&muted);
        let rms_t = Arc::clone(&rms_x1000);
        let stop_t = Arc::clone(&stop);

        let thread = std::thread::Builder::new()
            .name("lucidesk-cpal-out".into())
            .spawn(move || {
                let res = (|| -> Result<cpal::Stream> {
                    let host = cpal::default_host();
                    let device = find_cpal_output(&host, dev_id.as_deref())?;
                    let def_cfg = device
                        .default_output_config()
                        .context("读取音频输出设备默认配置失败")?;
                    let out_channels = def_cfg.channels() as usize;
                    let out_rate = def_cfg.sample_rate().0;
                    let stream_cfg: cpal::StreamConfig = def_cfg.clone().into();
                    let sample_fmt = def_cfg.sample_format();

                    let mut rs = StreamingResampler::new(
                        AUDIO_SAMPLE_RATE,
                        u16::from(ch),
                        out_rate,
                        out_channels.min(2) as u8,
                    );
                    let mut in_tmp = Vec::<i16>::new();
                    let mut out_tmp = Vec::<i16>::new();
                    let err_fn = |err| tracing::warn!("cpal 播放流回调错误: {err}");

                    let stream = match sample_fmt {
                        cpal::SampleFormat::F32 => device.build_output_stream(
                            &stream_cfg,
                            move |data: &mut [f32], _| {
                                fill_cpal_output(
                                    data.len(),
                                    out_channels,
                                    out_rate,
                                    ch as usize,
                                    &jitter_t,
                                    &vol_t,
                                    &muted_t,
                                    &rms_t,
                                    &mut rs,
                                    &mut in_tmp,
                                    &mut out_tmp,
                                );
                                for (dst, &s) in data.iter_mut().zip(out_tmp.iter()) {
                                    *dst = f32::from(s) / 32768.0;
                                }
                            },
                            err_fn,
                            None,
                        )?,
                        cpal::SampleFormat::I16 => device.build_output_stream(
                            &stream_cfg,
                            move |data: &mut [i16], _| {
                                fill_cpal_output(
                                    data.len(),
                                    out_channels,
                                    out_rate,
                                    ch as usize,
                                    &jitter_t,
                                    &vol_t,
                                    &muted_t,
                                    &rms_t,
                                    &mut rs,
                                    &mut in_tmp,
                                    &mut out_tmp,
                                );
                                let n = data.len().min(out_tmp.len());
                                data[..n].copy_from_slice(&out_tmp[..n]);
                                if n < data.len() {
                                    data[n..].fill(0);
                                }
                            },
                            err_fn,
                            None,
                        )?,
                        other => bail!("暂不支持的输出采样格式: {other:?}"),
                    };
                    stream.play().context("启动 cpal 播放流失败")?;
                    Ok(stream)
                })();

                match res {
                    Ok(stream) => {
                        let _ = init_tx.send(Ok(()));
                        while !stop_t.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        drop(stream);
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                    }
                }
            })
            .context("创建 cpal 播放线程失败")?;

        match init_rx.recv_timeout(Duration::from_secs(4)) {
            Ok(Ok(())) => Ok(Self {
                jitter,
                volume_pct,
                muted,
                rms_x1000,
                stop,
                thread: Some(thread),
            }),
            Ok(Err(e)) => {
                stop.store(true, Ordering::Relaxed);
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                let _ = thread.join();
                bail!("初始化音频播放流超时")
            }
        }
    }

    pub fn push_pcm(&self, interleaved_pcm: &[i16]) {
        if let Ok(mut jb) = self.jitter.lock() {
            jb.push(interleaved_pcm);
        }
    }

    pub fn set_volume(&self, volume: f32) {
        self.volume_pct
            .store((volume.clamp(0.0, 2.0) * 100.0).round() as u32, Ordering::Relaxed);
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn rms_level(&self) -> f32 {
        self.rms_x1000.load(Ordering::Relaxed) as f32 / 1000.0
    }

    pub fn clear(&self) {
        if let Ok(mut jb) = self.jitter.lock() {
            jb.clear();
        }
    }
}

impl Drop for PlatformAudioOutput {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn fill_cpal_output(
    out_samples: usize,
    out_channels: usize,
    out_rate: u32,
    in_channels: usize,
    jitter: &Arc<Mutex<AudioJitterBuffer>>,
    vol_pct: &Arc<AtomicU32>,
    muted: &Arc<AtomicBool>,
    rms_x1000: &Arc<AtomicU32>,
    resampler: &mut StreamingResampler,
    in_tmp: &mut Vec<i16>,
    out_tmp: &mut Vec<i16>,
) {
    let out_frames = out_samples / out_channels.max(1);
    let need_in_frames = ((out_frames as u64 * u64::from(AUDIO_SAMPLE_RATE))
        .div_ceil(u64::from(out_rate.max(8_000)))) as usize;
    in_tmp.resize(need_in_frames * in_channels, 0);
    let gain = vol_pct.load(Ordering::Relaxed) as f32 / 100.0;
    let is_muted = muted.load(Ordering::Relaxed);
    if let Ok(mut jb) = jitter.lock() {
        jb.pop_into_i16(in_tmp, gain, is_muted);
    } else {
        in_tmp.fill(0);
    }
    rms_x1000.store((pcm_rms_level(in_tmp) * 1000.0) as u32, Ordering::Relaxed);

    out_tmp.clear();
    resampler.push_i16(in_tmp, out_tmp);
    // 若输出设备超过 2 声道（如 5.1），将立体声扩展到前两个声道
    if out_channels > 2 {
        let stereo_ch = out_channels.min(2);
        let mut expanded = vec![0i16; out_samples];
        let frames = (out_tmp.len() / stereo_ch).min(out_frames);
        for f in 0..frames {
            expanded[f * out_channels] = out_tmp[f * stereo_ch];
            expanded[f * out_channels + 1] = out_tmp[f * stereo_ch + 1];
        }
        *out_tmp = expanded;
    } else {
        out_tmp.resize(out_samples, 0);
    }
}

fn find_cpal_output(host: &cpal::Host, device_id: Option<&str>) -> Result<cpal::Device> {
    if let Some(id) = device_id.filter(|s| !s.trim().is_empty()) {
        if let Ok(devices) = host.output_devices() {
            for dev in devices {
                if dev
                    .name()
                    .map(|n| n.eq_ignore_ascii_case(id))
                    .unwrap_or(false)
                {
                    return Ok(dev);
                }
            }
        }
    }
    host.default_output_device()
        .ok_or_else(|| anyhow!("未找到默认音频输出设备"))
}

fn find_cpal_input(host: &cpal::Host, device_id: Option<&str>) -> Result<cpal::Device> {
    if let Some(id) = device_id.filter(|s| !s.trim().is_empty()) {
        if let Ok(devices) = host.input_devices() {
            for dev in devices {
                if dev
                    .name()
                    .map(|n| n.eq_ignore_ascii_case(id))
                    .unwrap_or(false)
                {
                    return Ok(dev);
                }
            }
        }
    }
    host.default_input_device()
        .ok_or_else(|| anyhow!("未找到默认音频输入设备"))
}

// ---------------------------------------------------------------------------
// 2. 系统扬声器采集 & 麦克风采集
// ---------------------------------------------------------------------------

pub struct PlatformAudioCapture {
    muted: Arc<AtomicBool>,
    gain_pct: Arc<AtomicU32>,
    rms_x1000: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    #[cfg(any(target_os = "linux", test))]
    parec: Option<std::process::Child>,
}

impl PlatformAudioCapture {
    pub fn start_system_loopback(on_frame: Box<dyn FnMut(Vec<i16>) + Send + 'static>) -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            Self::start_linux_parec(on_frame)
        }
        #[cfg(target_os = "macos")]
        {
            let loopback_name = enumerate_capture_devices()
                .into_iter()
                .find(|d| is_virtual_audio_cable_name(&d.name))
                .map(|d| d.id)
                .ok_or_else(|| {
                    anyhow!("macOS 未检测到 BlackHole 等虚拟音频捕获设备，请先安装 BlackHole 2ch")
                })?;
            Self::start_cpal_capture(Some(loopback_name), 2, on_frame)
        }
    }

    pub fn start_microphone(
        device_id: Option<&str>,
        on_frame: Box<dyn FnMut(Vec<i16>) + Send + 'static>,
    ) -> Result<Self> {
        Self::start_cpal_capture(device_id.map(|s| s.to_string()), 1, on_frame)
    }

    #[cfg(target_os = "linux")]
    fn start_linux_parec(mut on_frame: Box<dyn FnMut(Vec<i16>) + Send + 'static>) -> Result<Self> {
        use std::io::Read;
        use std::process::{Command, Stdio};

        let muted = Arc::new(AtomicBool::new(false));
        let gain_pct = Arc::new(AtomicU32::new(100));
        let rms_x1000 = Arc::new(AtomicU32::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let child = Command::new("parec")
            .args([
                "--device=@DEFAULT_MONITOR@",
                "--rate=48000",
                "--channels=2",
                "--format=s16le",
                "--latency-msec=20",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("启动 parec 系统扬声器采集失败（需要 pulseaudio-utils）")?;
        // Keep the process in the owner even when reader initialization fails.
        let mut capture = Self {
            muted,
            gain_pct,
            rms_x1000,
            stop,
            thread: None,
            parec: Some(child),
        };
        let mut stdout = capture.parec.as_mut().and_then(|child| child.stdout.take())
            .ok_or_else(|| anyhow!("无法获取 parec stdout"))?;

        let muted_t = Arc::clone(&capture.muted);
        let gain_t = Arc::clone(&capture.gain_pct);
        let rms_t = Arc::clone(&capture.rms_x1000);
        let stop_t = Arc::clone(&capture.stop);

        let thread = std::thread::Builder::new()
            .name("lucidesk-parec-loopback".into())
            .spawn(move || {
                let frame_samples = AUDIO_FRAME_SAMPLES * 2;
                let mut raw = vec![0u8; frame_samples * 2];
                while !stop_t.load(Ordering::Relaxed) {
                    if stdout.read_exact(&mut raw).is_err() {
                        break;
                    }
                    let mut pcm = Vec::with_capacity(frame_samples);
                    let is_muted = muted_t.load(Ordering::Relaxed);
                    let gain = gain_t.load(Ordering::Relaxed) as f32 / 100.0;
                    if is_muted {
                        pcm.resize(frame_samples, 0);
                        rms_t.store(0, Ordering::Relaxed);
                    } else {
                        for pair in raw.chunks_exact(2) {
                            let s = i16::from_le_bytes([pair[0], pair[1]]);
                            let v = (f32::from(s) * gain)
                                .clamp(f32::from(i16::MIN), f32::from(i16::MAX))
                                as i16;
                            pcm.push(v);
                        }
                        rms_t.store((pcm_rms_level(&pcm) * 1000.0) as u32, Ordering::Relaxed);
                    }
                    on_frame(pcm);
                }
            })
            .context("创建 parec 采集线程失败")?;

        capture.thread = Some(thread);
        Ok(capture)
    }

    fn start_cpal_capture(
        device_id: Option<String>,
        dst_channels: u8,
        on_frame: Box<dyn FnMut(Vec<i16>) + Send + 'static>,
    ) -> Result<Self> {
        let muted = Arc::new(AtomicBool::new(false));
        let gain_pct = Arc::new(AtomicU32::new(100));
        let rms_x1000 = Arc::new(AtomicU32::new(0));
        let stop = Arc::new(AtomicBool::new(false));

        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let muted_t = Arc::clone(&muted);
        let gain_t = Arc::clone(&gain_pct);
        let rms_t = Arc::clone(&rms_x1000);
        let stop_t = Arc::clone(&stop);

        let thread = std::thread::Builder::new()
            .name("lucidesk-cpal-in".into())
            .spawn(move || {
                let res = (|| -> Result<cpal::Stream> {
                    let host = cpal::default_host();
                    let device = find_cpal_input(&host, device_id.as_deref())?;
                    let def_cfg = device
                        .default_input_config()
                        .context("读取音频输入设备默认配置失败")?;
                    let in_channels = def_cfg.channels();
                    let in_rate = def_cfg.sample_rate().0;
                    let stream_cfg: cpal::StreamConfig = def_cfg.clone().into();
                    let sample_fmt = def_cfg.sample_format();

                    let frame_samples = AUDIO_FRAME_SAMPLES * dst_channels as usize;
                    let state = Arc::new(Mutex::new((
                        StreamingResampler::new(in_rate, in_channels, AUDIO_SAMPLE_RATE, dst_channels),
                        Vec::<i16>::with_capacity(frame_samples * 4),
                        on_frame,
                    )));
                    let err_fn = |err| tracing::warn!("cpal 采集流回调错误: {err}");

                    let stream = match sample_fmt {
                        cpal::SampleFormat::F32 => {
                            let st = Arc::clone(&state);
                            device.build_input_stream(
                                &stream_cfg,
                                move |data: &[f32], _| {
                                    drain_captured_f32(
                                        data,
                                        frame_samples,
                                        &st,
                                        &muted_t,
                                        &gain_t,
                                        &rms_t,
                                    );
                                },
                                err_fn,
                                None,
                            )?
                        }
                        cpal::SampleFormat::I16 => {
                            let st = Arc::clone(&state);
                            device.build_input_stream(
                                &stream_cfg,
                                move |data: &[i16], _| {
                                    let f32s: Vec<f32> =
                                        data.iter().map(|&s| f32::from(s) / 32768.0).collect();
                                    drain_captured_f32(
                                        &f32s,
                                        frame_samples,
                                        &st,
                                        &muted_t,
                                        &gain_t,
                                        &rms_t,
                                    );
                                },
                                err_fn,
                                None,
                            )?
                        }
                        other => bail!("暂不支持的输入采样格式: {other:?}"),
                    };
                    stream.play().context("启动 cpal 采集流失败")?;
                    Ok(stream)
                })();

                match res {
                    Ok(stream) => {
                        let _ = init_tx.send(Ok(()));
                        while !stop_t.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(25));
                        }
                        drop(stream);
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                    }
                }
            })
            .context("创建 cpal 采集线程失败")?;

        match init_rx.recv_timeout(Duration::from_secs(4)) {
            Ok(Ok(())) => Ok(Self {
                muted,
                gain_pct,
                rms_x1000,
                stop,
                thread: Some(thread),
                #[cfg(any(target_os = "linux", test))]
                parec: None,
            }),
            Ok(Err(e)) => {
                stop.store(true, Ordering::Relaxed);
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                let _ = thread.join();
                bail!("初始化音频采集流超时")
            }
        }
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_gain(&self, gain: f32) {
        self.gain_pct
            .store((gain.clamp(0.0, 3.0) * 100.0).round() as u32, Ordering::Relaxed);
    }

    pub fn rms_level(&self) -> f32 {
        self.rms_x1000.load(Ordering::Relaxed) as f32 / 1000.0
    }

    pub fn is_process_loopback(&self) -> bool {
        false
    }
}

impl Drop for PlatformAudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // A suspended monitor may never write again. Close its pipe before
        // joining the reader, which can be blocked inside read_exact.
        #[cfg(any(target_os = "linux", test))]
        if let Some(mut child) = self.parec.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

type CaptureCallbackState = (
    StreamingResampler,
    Vec<i16>,
    Box<dyn FnMut(Vec<i16>) + Send + 'static>,
);

fn drain_captured_f32(
    data: &[f32],
    frame_samples: usize,
    state: &Arc<Mutex<CaptureCallbackState>>,
    muted: &Arc<AtomicBool>,
    gain_pct: &Arc<AtomicU32>,
    rms_x1000: &Arc<AtomicU32>,
) {
    let Ok(mut guard) = state.lock() else {
        return;
    };
    let (resampler, pending, on_frame) = &mut *guard;
    resampler.push_f32(data, pending);
    let is_muted = muted.load(Ordering::Relaxed);
    let gain = gain_pct.load(Ordering::Relaxed) as f32 / 100.0;
    while pending.len() >= frame_samples {
        let mut frame: Vec<i16> = pending.drain(..frame_samples).collect();
        if is_muted {
            frame.fill(0);
            rms_x1000.store(0, Ordering::Relaxed);
        } else {
            if (gain - 1.0).abs() > 0.01 {
                for s in &mut frame {
                    *s = (f32::from(*s) * gain)
                        .clamp(f32::from(i16::MIN), f32::from(i16::MAX))
                        as i16;
                }
            }
            rms_x1000.store((pcm_rms_level(&frame) * 1000.0) as u32, Ordering::Relaxed);
        }
        on_frame(frame);
    }
}

// ---------------------------------------------------------------------------
// 3. 被控端静音守护
// ---------------------------------------------------------------------------

pub struct PlatformMuteGuard {
    previous_muted: bool,
}

impl PlatformMuteGuard {
    pub fn activate() -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            let out = std::process::Command::new("pactl")
                .args(["get-sink-mute", "@DEFAULT_SINK@"])
                .output()
                .context("调用 pactl 查询静音状态失败")?;
            let text = String::from_utf8_lossy(&out.stdout);
            let previous_muted = text.contains("yes");
            if !previous_muted {
                let _ = std::process::Command::new("pactl")
                    .args(["set-sink-mute", "@DEFAULT_SINK@", "1"])
                    .status();
            }
            Ok(Self { previous_muted })
        }
        #[cfg(target_os = "macos")]
        {
            let out = std::process::Command::new("osascript")
                .args(["-e", "output muted of (get volume settings)"])
                .output()
                .context("调用 osascript 查询静音状态失败")?;
            let previous_muted = String::from_utf8_lossy(&out.stdout).trim() == "true";
            if !previous_muted {
                let _ = std::process::Command::new("osascript")
                    .args(["-e", "set volume with output muted"])
                    .status();
            }
            Ok(Self { previous_muted })
        }
    }
}

impl Drop for PlatformMuteGuard {
    fn drop(&mut self) {
        if self.previous_muted {
            return;
        }
        #[cfg(target_os = "linux")]
        {
            let _ = std::process::Command::new("pactl")
                .args(["set-sink-mute", "@DEFAULT_SINK@", "0"])
                .status();
        }
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("osascript")
                .args(["-e", "set volume without output muted"])
                .status();
        }
    }
}

// ---------------------------------------------------------------------------
// 4. 被控端虚拟麦克风注入
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
pub struct PlatformVirtualMic {
    device_id: String,
    device_name: String,
    muted: Arc<AtomicBool>,
    tx: std::sync::mpsc::SyncSender<Vec<i16>>,
    null_sink_module: Option<String>,
    remap_source_module: Option<String>,
    thread: Option<JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl PlatformVirtualMic {
    pub fn start(_preferred_device_id: Option<&str>) -> Result<Self> {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let sink_out = Command::new("pactl")
            .args([
                "load-module",
                "module-null-sink",
                "sink_name=lucidesk_vmic_sink",
                "sink_properties=device.description=Lucidesk_Remote_Mic_Sink",
            ])
            .output()
            .context("创建 PulseAudio/PipeWire 虚拟接收端失败")?;
        if !sink_out.status.success() {
            bail!("pactl load-module module-null-sink 失败");
        }
        let null_sink_module = String::from_utf8_lossy(&sink_out.stdout).trim().to_string();

        let src_out = Command::new("pactl")
            .args([
                "load-module",
                "module-remap-source",
                "master=lucidesk_vmic_sink.monitor",
                "source_name=lucidesk_vmic_source",
                "source_properties=device.description=Lucidesk_Remote_Microphone",
            ])
            .output();
        let remap_source_module = src_out
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty());

        let mut child = Command::new("pacat")
            .args([
                "--playback",
                "--device=lucidesk_vmic_sink",
                "--rate=48000",
                "--channels=1",
                "--format=s16le",
                "--latency-msec=20",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("启动 pacat 写入虚拟麦克风失败")?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("无法获取 pacat stdin"))?;

        let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<i16>>(32);
        let muted = Arc::new(AtomicBool::new(false));
        let muted_t = Arc::clone(&muted);
        let thread = std::thread::Builder::new()
            .name("lucidesk-pacat-vmic".into())
            .spawn(move || {
                let mut bytes = Vec::<u8>::new();
                while let Ok(pcm) = rx.recv() {
                    bytes.clear();
                    if muted_t.load(Ordering::Relaxed) {
                        bytes.resize(pcm.len() * 2, 0);
                    } else {
                        for s in pcm {
                            bytes.extend_from_slice(&s.to_le_bytes());
                        }
                    }
                    if stdin.write_all(&bytes).is_err() {
                        break;
                    }
                }
                drop(stdin);
                let _ = child.kill();
                let _ = child.wait();
            })
            .context("创建 pacat 虚拟麦写入线程失败")?;

        Ok(Self {
            device_id: "lucidesk_vmic_sink".to_string(),
            device_name: "Lucidesk Remote Microphone (PulseAudio/PipeWire)".to_string(),
            muted,
            tx,
            null_sink_module: Some(null_sink_module),
            remap_source_module,
            thread: Some(thread),
        })
    }

    pub fn push_pcm(&self, mono_pcm: &[i16]) {
        let _ = self.tx.try_send(mono_pcm.to_vec());
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }
}

#[cfg(target_os = "linux")]
impl Drop for PlatformVirtualMic {
    fn drop(&mut self) {
        // 先销毁 sender 让后台线程退出，再卸载 PulseAudio 虚拟模块
        let (dummy_tx, _) = std::sync::mpsc::sync_channel(1);
        self.tx = dummy_tx;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Some(ref id) = self.remap_source_module {
            let _ = std::process::Command::new("pactl")
                .args(["unload-module", id])
                .status();
        }
        if let Some(ref id) = self.null_sink_module {
            let _ = std::process::Command::new("pactl")
                .args(["unload-module", id])
                .status();
        }
    }
}

#[cfg(target_os = "macos")]
pub struct PlatformVirtualMic {
    output: PlatformAudioOutput,
    device_id: String,
    device_name: String,
}

#[cfg(target_os = "macos")]
impl PlatformVirtualMic {
    pub fn start(preferred_device_id: Option<&str>) -> Result<Self> {
        let devices = enumerate_playback_devices();
        let target = if let Some(pref) = preferred_device_id.filter(|s| !s.trim().is_empty()) {
            devices
                .iter()
                .find(|d| d.id == pref || d.name.eq_ignore_ascii_case(pref))
                .cloned()
        } else {
            devices
                .iter()
                .find(|d| is_virtual_mic_render_name(&d.name))
                .cloned()
        };
        let Some(dev) = target else {
            bail!("未检测到 BlackHole 虚拟音频设备，请通过 `brew install blackhole-2ch` 安装后重试");
        };
        let output = PlatformAudioOutput::start(Some(&dev.id), 1)?;
        Ok(Self {
            output,
            device_id: dev.id,
            device_name: dev.name,
        })
    }

    pub fn push_pcm(&self, mono_pcm: &[i16]) {
        self.output.push_pcm(mono_pcm);
    }

    pub fn set_muted(&self, muted: bool) {
        self.output.set_muted(muted);
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }
}

#[cfg(test)]
#[test]
fn silent_loopback_does_not_block_session_shutdown() {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    let mut child = Command::new("sleep")
        .arg("5")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let _ = pipe.read_exact(&mut [0u8; 1]);
    });
    let capture = PlatformAudioCapture {
        muted: Arc::new(AtomicBool::new(false)),
        gain_pct: Arc::new(AtomicU32::new(100)),
        rms_x1000: Arc::new(AtomicU32::new(0)),
        stop: Arc::new(AtomicBool::new(false)),
        thread: Some(reader),
        parec: Some(child),
    };
    let start = Instant::now();
    drop(capture);
    assert!(start.elapsed() < Duration::from_secs(2));
}
