//! Windows 原生 WASAPI 远程音频后端：
//! - 扬声器采集优先使用 Windows 10 2004+ 进程级 Loopback (`VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`,
//!   排除自身进程树)，在被控端本机静音时仍可满音量采集系统声音且无自激回声；低版本自动回退标准 Endpoint Loopback；
//! - 支持 `IAudioEndpointVolume` 被控端静音守护（Drop 自动还原）；
//! - 共享模式 WASAPI 渲染与录音，支持热切换默认设备恢复 (`AUDCLNT_E_DEVICE_INVALIDATED`)；
//! - 自动识别 VB-Cable (`CABLE Input`) 等虚拟音频线缆实现远程麦克风注入。

use super::codec::pcm_rms_level;
use super::dsp::{AudioJitterBuffer, StreamingResampler};
use super::{is_virtual_audio_cable_name, is_virtual_mic_render_name, HostAudioCapabilities};
use anyhow::{anyhow, bail, Context, Result};
use my_remote_proto::{AudioDeviceInfo, AUDIO_FRAME_SAMPLES, AUDIO_SAMPLE_RATE};
use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::{implement, Interface, GUID, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, PROPERTYKEY, RPC_E_CHANGED_MODE, WAIT_OBJECT_0,
};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, DEVICE_STATE_ACTIVE,
    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IAgileObject,
    IAgileObject_Impl, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, SetEvent, WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;

const WAVE_FORMAT_PCM_TAG: u32 = 0x0001;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u32 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE_TAG: u32 = 0xFFFE;
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

/// `PKEY_Device_FriendlyName` = `{a45c254e-df1c-4efd-8020-67d146a850e0}`, pid 14
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    fn init_mta() -> Self {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let should_uninit = hr.is_ok() && hr != RPC_E_CHANGED_MODE;
        Self { should_uninit }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn pwstr_to_string_and_free(pw: PWSTR) -> String {
    if pw.is_null() {
        return String::new();
    }
    let s = unsafe { pw.to_string().unwrap_or_default() };
    unsafe { CoTaskMemFree(Some(pw.0 as *const _)) };
    s
}

fn device_id_string(dev: &IMMDevice) -> String {
    unsafe { dev.GetId().map(pwstr_to_string_and_free).unwrap_or_default() }
}

fn device_friendly_name(dev: &IMMDevice) -> String {
    unsafe {
        let Ok(store): Result<IPropertyStore, _> = dev.OpenPropertyStore(STGM_READ) else {
            return String::new();
        };
        let Ok(val) = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME) else {
            return String::new();
        };
        val.to_string()
    }
}

fn create_enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("创建 WASAPI IMMDeviceEnumerator 失败")
    }
}

fn enumerate_devices_for_flow(flow: windows::Win32::Media::Audio::EDataFlow) -> Vec<AudioDeviceInfo> {
    let _com = ComGuard::init_mta();
    let Ok(en) = create_enumerator() else {
        return Vec::new();
    };
    let default_id = unsafe {
        en.GetDefaultAudioEndpoint(flow, eConsole)
            .ok()
            .map(|d| device_id_string(&d))
            .unwrap_or_default()
    };
    let Ok(collection) = (unsafe { en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) }) else {
        return Vec::new();
    };
    let count = unsafe { collection.GetCount().unwrap_or(0) };
    let mut out = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let Ok(dev) = (unsafe { collection.Item(idx) }) else {
            continue;
        };
        let id = device_id_string(&dev);
        if id.is_empty() {
            continue;
        }
        let name = device_friendly_name(&dev);
        let display_name = if name.is_empty() { id.clone() } else { name };
        let is_default = !default_id.is_empty() && id == default_id;
        let is_virtual_cable = is_virtual_audio_cable_name(&display_name);
        out.push(AudioDeviceInfo {
            id,
            name: display_name,
            is_default,
            is_virtual_cable,
        });
    }
    // 默认设备优先，其次虚拟线缆
    out.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

pub fn enumerate_playback_devices() -> Vec<AudioDeviceInfo> {
    enumerate_devices_for_flow(eRender)
}

pub fn enumerate_capture_devices() -> Vec<AudioDeviceInfo> {
    enumerate_devices_for_flow(eCapture)
}

pub fn probe_host_audio_capabilities() -> HostAudioCapabilities {
    let render_devices = enumerate_playback_devices();
    let vmic = render_devices
        .iter()
        .find(|d| is_virtual_mic_render_name(&d.name))
        .cloned();
    let virtual_mic_ready = vmic.is_some();
    let hint = if virtual_mic_ready {
        None
    } else {
        Some("未检测到虚拟麦克风驱动（如 VB-Cable），点击一键安装即可将本地麦克风透传到远端应用".to_string())
    };
    HostAudioCapabilities {
        speaker_loopback_supported: !render_devices.is_empty(),
        mute_host_supported: !render_devices.is_empty(),
        virtual_mic_ready,
        virtual_mic_device_id: vmic.as_ref().map(|d| d.id.clone()),
        virtual_mic_device_name: vmic.as_ref().map(|d| d.name.clone()),
        render_devices,
        hint,
    }
}

fn find_device_by_id_or_default(
    en: &IMMDeviceEnumerator,
    flow: windows::Win32::Media::Audio::EDataFlow,
    device_id: Option<&str>,
) -> Result<IMMDevice> {
    if let Some(id) = device_id.filter(|s| !s.trim().is_empty()) {
        let wide: Vec<u16> = OsString::from(id).encode_wide().chain(Some(0)).collect();
        if let Ok(dev) = unsafe { en.GetDevice(PCWSTR(wide.as_ptr())) } {
            return Ok(dev);
        }
        // 允许按名称前缀回退匹配
        if let Ok(col) = unsafe { en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) } {
            let cnt = unsafe { col.GetCount().unwrap_or(0) };
            for i in 0..cnt {
                if let Ok(dev) = unsafe { col.Item(i) } {
                    let name = device_friendly_name(&dev);
                    if name.eq_ignore_ascii_case(id) {
                        return Ok(dev);
                    }
                }
            }
        }
    }
    unsafe {
        en.GetDefaultAudioEndpoint(flow, eConsole)
            .context("未找到默认 WASAPI 音频设备")
    }
}

#[derive(Clone, Copy)]
enum SampleFmt {
    Float32,
    Int16,
    Int32,
}

#[derive(Clone, Copy)]
struct ParsedWaveFormat {
    sample_rate: u32,
    channels: u16,
    block_align: usize,
    sample_fmt: SampleFmt,
}

unsafe fn parse_wave_format(fmt_ptr: *const WAVEFORMATEX) -> Result<ParsedWaveFormat> {
    let fmt = *fmt_ptr;
    let tag = fmt.wFormatTag as u32;
    let bits = fmt.wBitsPerSample;
    let sample_fmt = if tag == WAVE_FORMAT_IEEE_FLOAT_TAG {
        SampleFmt::Float32
    } else if tag == WAVE_FORMAT_PCM_TAG {
        match bits {
            16 => SampleFmt::Int16,
            32 => SampleFmt::Int32,
            other => bail!("不支持的 PCM 位深: {other}"),
        }
    } else if tag == WAVE_FORMAT_EXTENSIBLE_TAG {
        let ext = &*(fmt_ptr as *const WAVEFORMATEXTENSIBLE);
        let sub = ext.SubFormat;
        if sub == SUBTYPE_IEEE_FLOAT {
            SampleFmt::Float32
        } else if sub == SUBTYPE_PCM {
            match bits {
                16 => SampleFmt::Int16,
                32 => SampleFmt::Int32,
                other => bail!("不支持的 EXTENSIBLE PCM 位深: {other}"),
            }
        } else {
            bail!("不支持的 WASAPI 音频子格式: {:?}", sub);
        }
    } else {
        bail!("不支持的 WAVEFORMATEX 标签: {tag}");
    };

    Ok(ParsedWaveFormat {
        sample_rate: fmt.nSamplesPerSec,
        channels: fmt.nChannels,
        block_align: fmt.nBlockAlign as usize,
        sample_fmt,
    })
}

fn decode_wasapi_bytes_to_f32(raw: &[u8], fmt: ParsedWaveFormat, out: &mut Vec<f32>) {
    out.clear();
    match fmt.sample_fmt {
        SampleFmt::Float32 => {
            for chunk in raw.chunks_exact(4) {
                out.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
            }
        }
        SampleFmt::Int16 => {
            for chunk in raw.chunks_exact(2) {
                let v = i16::from_le_bytes([chunk[0], chunk[1]]);
                out.push(f32::from(v) / 32768.0);
            }
        }
        SampleFmt::Int32 => {
            for chunk in raw.chunks_exact(4) {
                let v = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                out.push((v as f64 / 2147483648.0) as f32);
            }
        }
    }
}

/// 异步 Process Loopback 激活回调（实现 `IAgileObject` 以满足 Windows COM 自由线程约束）
#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ProcessLoopbackActivationHandler {
    event: HANDLE,
    result: Arc<Mutex<Option<Result<IAudioClient>>>>,
}

impl IAgileObject_Impl for ProcessLoopbackActivationHandler_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for ProcessLoopbackActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        activateoperation: windows::core::Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let outcome = (|| -> Result<IAudioClient> {
            let op = activateoperation
                .as_ref()
                .ok_or_else(|| anyhow!("ActivateCompleted 收到空操作句柄"))?;
            let mut hr = windows::core::HRESULT(0);
            let mut iface = None;
            unsafe { op.GetActivateResult(&mut hr, &mut iface)? };
            hr.ok().context("Process Loopback 激活返回失败 HRESULT")?;
            let unk = iface.ok_or_else(|| anyhow!("Process Loopback 返回空接口"))?;
            let client: IAudioClient = unk
                .cast()
                .context("无法将 Process Loopback 对象转换为 IAudioClient")?;
            Ok(client)
        })();

        if let Ok(mut guard) = self.result.lock() {
            *guard = Some(outcome);
        }
        unsafe {
            let _ = SetEvent(self.event);
        }
        Ok(())
    }
}

/// 尝试通过 Windows 10 2004+ `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` 激活排除当前进程树的系统音频捕获。
fn try_activate_process_loopback() -> Result<IAudioClient> {
    unsafe {
        let event = CreateEventW(None, false, false, None).context("CreateEventW 失败")?;
        let _event_guard = HandleGuard(event);

        let result_slot = Arc::new(Mutex::new(None));
        let handler: IActivateAudioInterfaceCompletionHandler = ProcessLoopbackActivationHandler {
            event,
            result: Arc::clone(&result_slot),
        }
        .into();

        let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: GetCurrentProcessId(),
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };

        let mut prop = PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_BLOB,
                    wReserved1: 0,
                    wReserved2: 0,
                    wReserved3: 0,
                    Anonymous: PROPVARIANT_0_0_0 {
                        blob: BLOB {
                            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                            pBlobData: (&mut params as *mut AUDIOCLIENT_ACTIVATION_PARAMS)
                                .cast::<u8>(),
                        },
                    },
                }),
            },
        };

        let _op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&prop as *const PROPVARIANT),
            &handler,
        )
        .context("ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK) 失败")?;

        let wait = WaitForSingleObject(event, 3000);
        // 避免 PROPVARIANT Drop 尝试 CoTaskMemFree 栈上指针 `params`：手动归零再 drop
        std::ptr::write_bytes(&mut prop as *mut PROPVARIANT, 0, 1);

        if wait != WAIT_OBJECT_0 {
            bail!("等待 Process Loopback 激活超时");
        }

        let res = result_slot
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .ok_or_else(|| anyhow!("Process Loopback 回调未写入结果"))?;
        res
    }
}

fn build_pcm16_48k_format(channels: u16) -> WAVEFORMATEX {
    let block_align = channels * 2;
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM_TAG as u16,
        nChannels: channels,
        nSamplesPerSec: AUDIO_SAMPLE_RATE,
        nAvgBytesPerSec: AUDIO_SAMPLE_RATE * u32::from(block_align),
        nBlockAlign: block_align,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

// ---------------------------------------------------------------------------
// 1. 扬声器播放流 (AudioOutputHandle)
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

        let dev_id_owned = device_id.map(|s| s.to_string());
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);

        let jitter_t = Arc::clone(&jitter);
        let volume_t = Arc::clone(&volume_pct);
        let muted_t = Arc::clone(&muted);
        let rms_t = Arc::clone(&rms_x1000);
        let stop_t = Arc::clone(&stop);

        let thread = std::thread::Builder::new()
            .name("lucidesk-wasapi-out".into())
            .spawn(move || {
                let _com = ComGuard::init_mta();
                run_render_loop(
                    dev_id_owned.as_deref(),
                    ch,
                    jitter_t,
                    volume_t,
                    muted_t,
                    rms_t,
                    stop_t,
                    init_tx,
                );
            })
            .context("创建 WASAPI 播放线程失败")?;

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
                bail!("初始化 WASAPI 播放流超时")
            }
        }
    }

    pub fn push_pcm(&self, interleaved_pcm: &[i16]) {
        if let Ok(mut jb) = self.jitter.lock() {
            jb.push(interleaved_pcm);
        }
    }

    pub fn set_volume(&self, volume: f32) {
        let pct = (volume.clamp(0.0, 2.0) * 100.0).round() as u32;
        self.volume_pct.store(pct, Ordering::Relaxed);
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
fn run_render_loop(
    device_id: Option<&str>,
    channels: u8,
    jitter: Arc<Mutex<AudioJitterBuffer>>,
    volume_pct: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
    rms_x1000: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
    init_tx: std::sync::mpsc::SyncSender<Result<()>>,
) {
    let mut init_tx = Some(init_tx);
    let desired = build_pcm16_48k_format(u16::from(channels));

    while !stop.load(Ordering::Relaxed) {
        let setup = (|| -> Result<(IAudioClient, IAudioRenderClient, u32, HandleGuard)> {
            let en = create_enumerator()?;
            let dev = find_device_by_id_or_default(&en, eRender, device_id)?;
            let client: IAudioClient = unsafe {
                dev.Activate(CLSCTX_ALL, None)
                    .context("激活 WASAPI 播放 IAudioClient 失败")?
            };
            // 40ms 共享模式缓冲区，带自动重采样/声道转换
            let buffer_duration_hns = 400_000i64; // 40ms (100ns ticks)
            let flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            unsafe {
                client
                    .Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        flags,
                        buffer_duration_hns,
                        0,
                        &desired,
                        None,
                    )
                    .context("初始化 WASAPI 播放流失败")?;
            }
            let event = unsafe { CreateEventW(None, false, false, None)? };
            let event_guard = HandleGuard(event);
            unsafe { client.SetEventHandle(event)? };
            let buffer_frames = unsafe { client.GetBufferSize()? };
            let render: IAudioRenderClient = unsafe { client.GetService()? };
            unsafe { client.Start()? };
            Ok((client, render, buffer_frames, event_guard))
        })();

        let (client, render, buffer_frames, event_guard) = match setup {
            Ok(v) => {
                if let Some(tx) = init_tx.take() {
                    let _ = tx.send(Ok(()));
                }
                v
            }
            Err(e) => {
                if let Some(tx) = init_tx.take() {
                    let _ = tx.send(Err(e));
                    return;
                }
                tracing::warn!("WASAPI 播放设备重连失败，1s 后重试: {e:#}");
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };

        let mut scratch = Vec::<i16>::new();
        let ch = channels as usize;

        while !stop.load(Ordering::Relaxed) {
            unsafe {
                let _ = WaitForSingleObject(event_guard.0, 25);
            }
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let padding = match unsafe { client.GetCurrentPadding() } {
                Ok(p) => p,
                Err(e) => {
                    if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        tracing::info!("WASAPI 播放设备变更，自动重建播放流");
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                }
            };
            let avail_frames = buffer_frames.saturating_sub(padding) as usize;
            if avail_frames == 0 {
                continue;
            }
            let sample_cnt = avail_frames * ch;
            scratch.resize(sample_cnt, 0);
            let gain = volume_pct.load(Ordering::Relaxed) as f32 / 100.0;
            let is_muted = muted.load(Ordering::Relaxed);
            if let Ok(mut jb) = jitter.lock() {
                jb.pop_into_i16(&mut scratch, gain, is_muted);
            } else {
                scratch.fill(0);
            }
            let rms = (pcm_rms_level(&scratch) * 1000.0) as u32;
            rms_x1000.store(rms, Ordering::Relaxed);

            let buf_ptr = match unsafe { render.GetBuffer(avail_frames as u32) } {
                Ok(p) => p,
                Err(e) => {
                    if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        break;
                    }
                    continue;
                }
            };
            unsafe {
                std::ptr::copy_nonoverlapping(
                    scratch.as_ptr().cast::<u8>(),
                    buf_ptr,
                    sample_cnt * 2,
                );
                let _ = render.ReleaseBuffer(avail_frames as u32, 0);
            }
        }

        unsafe {
            let _ = client.Stop();
        }
    }
}

// ---------------------------------------------------------------------------
// 2. 系统扬声器 Loopback 与本地麦克风采集 (AudioCaptureHandle)
// ---------------------------------------------------------------------------

pub struct PlatformAudioCapture {
    muted: Arc<AtomicBool>,
    gain_pct: Arc<AtomicU32>,
    rms_x1000: Arc<AtomicU32>,
    is_proc_loopback: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl PlatformAudioCapture {
    pub fn start_system_loopback(on_frame: Box<dyn FnMut(Vec<i16>) + Send + 'static>) -> Result<Self> {
        Self::start_inner(CaptureKind::SystemLoopback, None, on_frame)
    }

    pub fn start_microphone(
        device_id: Option<&str>,
        on_frame: Box<dyn FnMut(Vec<i16>) + Send + 'static>,
    ) -> Result<Self> {
        Self::start_inner(
            CaptureKind::Microphone,
            device_id.map(|s| s.to_string()),
            on_frame,
        )
    }

    fn start_inner(
        kind: CaptureKind,
        device_id: Option<String>,
        on_frame: Box<dyn FnMut(Vec<i16>) + Send + 'static>,
    ) -> Result<Self> {
        let muted = Arc::new(AtomicBool::new(false));
        let gain_pct = Arc::new(AtomicU32::new(100));
        let rms_x1000 = Arc::new(AtomicU32::new(0));
        let is_proc_loopback = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));

        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<Result<()>>(1);
        let muted_t = Arc::clone(&muted);
        let gain_t = Arc::clone(&gain_pct);
        let rms_t = Arc::clone(&rms_x1000);
        let proc_t = Arc::clone(&is_proc_loopback);
        let stop_t = Arc::clone(&stop);

        let name = match kind {
            CaptureKind::SystemLoopback => "lucidesk-wasapi-loopback",
            CaptureKind::Microphone => "lucidesk-wasapi-mic",
        };

        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let _com = ComGuard::init_mta();
                run_capture_loop(
                    kind,
                    device_id.as_deref(),
                    on_frame,
                    muted_t,
                    gain_t,
                    rms_t,
                    proc_t,
                    stop_t,
                    init_tx,
                );
            })
            .context("创建 WASAPI 采集线程失败")?;

        match init_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                muted,
                gain_pct,
                rms_x1000,
                is_proc_loopback,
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
                bail!("初始化 WASAPI 采集流超时")
            }
        }
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    pub fn set_gain(&self, gain: f32) {
        let pct = (gain.clamp(0.0, 3.0) * 100.0).round() as u32;
        self.gain_pct.store(pct, Ordering::Relaxed);
    }

    pub fn rms_level(&self) -> f32 {
        self.rms_x1000.load(Ordering::Relaxed) as f32 / 1000.0
    }

    pub fn is_process_loopback(&self) -> bool {
        self.is_proc_loopback.load(Ordering::Relaxed)
    }
}

impl Drop for PlatformAudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[derive(Clone, Copy)]
enum CaptureKind {
    SystemLoopback,
    Microphone,
}

#[allow(clippy::too_many_arguments)]
fn run_capture_loop(
    kind: CaptureKind,
    device_id: Option<&str>,
    mut on_frame: Box<dyn FnMut(Vec<i16>) + Send + 'static>,
    muted: Arc<AtomicBool>,
    gain_pct: Arc<AtomicU32>,
    rms_x1000: Arc<AtomicU32>,
    is_proc_loopback: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    init_tx: std::sync::mpsc::SyncSender<Result<()>>,
) {
    let mut init_tx = Some(init_tx);
    let dst_channels: u8 = match kind {
        CaptureKind::SystemLoopback => 2,
        CaptureKind::Microphone => 1,
    };
    let frame_samples = AUDIO_FRAME_SAMPLES * dst_channels as usize;

    while !stop.load(Ordering::Relaxed) {
        let setup = (|| -> Result<(
            IAudioClient,
            IAudioCaptureClient,
            ParsedWaveFormat,
            Option<HandleGuard>,
            bool,
        )> {
            match kind {
                CaptureKind::SystemLoopback => {
                    // 优先尝试 Windows 10 2004+ 进程级 Loopback（独立于主音量静音）
                    match try_activate_process_loopback() {
                        Ok(client) => {
                            let desired = build_pcm16_48k_format(2);
                            let event = unsafe { CreateEventW(None, false, false, None)? };
                            let event_guard = HandleGuard(event);
                            let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                                | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                            let init_res = unsafe {
                                client.Initialize(
                                    AUDCLNT_SHAREMODE_SHARED,
                                    flags,
                                    400_000,
                                    0,
                                    &desired,
                                    None,
                                )
                            };
                            if init_res.is_ok() {
                                unsafe {
                                    client.SetEventHandle(event)?;
                                    let cap: IAudioCaptureClient = client.GetService()?;
                                    client.Start()?;
                                    let parsed = parse_wave_format(&desired)?;
                                    tracing::info!(
                                        "WASAPI 进程级 Loopback 启动成功（支持被控端本机静音）"
                                    );
                                    return Ok((client, cap, parsed, Some(event_guard), true));
                                }
                            } else if let Err(e) = init_res {
                                tracing::debug!(
                                    "进程级 Loopback Initialize 失败，回退标准 Endpoint Loopback: {e:#}"
                                );
                            }
                        }
                        Err(e) => {
                            tracing::debug!(
                                "进程级 Loopback 激活不可用，回退标准 Endpoint Loopback: {e:#}"
                            );
                        }
                    }

                    // 回退标准 Render Endpoint Loopback
                    let en = create_enumerator()?;
                    let dev = find_device_by_id_or_default(&en, eRender, None)?;
                    let client: IAudioClient = unsafe { dev.Activate(CLSCTX_ALL, None)? };
                    let mix_ptr = unsafe { client.GetMixFormat()? };
                    let parsed = unsafe { parse_wave_format(mix_ptr) };
                    let init_res = unsafe {
                        client.Initialize(
                            AUDCLNT_SHAREMODE_SHARED,
                            AUDCLNT_STREAMFLAGS_LOOPBACK,
                            400_000,
                            0,
                            mix_ptr,
                            None,
                        )
                    };
                    unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
                    init_res.context("标准 WASAPI Endpoint Loopback 初始化失败")?;
                    let cap: IAudioCaptureClient = unsafe { client.GetService()? };
                    unsafe { client.Start()? };
                    Ok((client, cap, parsed?, None, false))
                }
                CaptureKind::Microphone => {
                    let en = create_enumerator()?;
                    let dev = find_device_by_id_or_default(&en, eCapture, device_id)?;
                    let client: IAudioClient = unsafe { dev.Activate(CLSCTX_ALL, None)? };
                    let mix_ptr = unsafe { client.GetMixFormat()? };
                    let parsed = unsafe { parse_wave_format(mix_ptr) };
                    let event = unsafe { CreateEventW(None, false, false, None)? };
                    let event_guard = HandleGuard(event);
                    let init_res = unsafe {
                        client.Initialize(
                            AUDCLNT_SHAREMODE_SHARED,
                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                            400_000,
                            0,
                            mix_ptr,
                            None,
                        )
                    };
                    unsafe { CoTaskMemFree(Some(mix_ptr.cast())) };
                    init_res.context("WASAPI 麦克风采集初始化失败")?;
                    unsafe { client.SetEventHandle(event)? };
                    let cap: IAudioCaptureClient = unsafe { client.GetService()? };
                    unsafe { client.Start()? };
                    Ok((client, cap, parsed?, Some(event_guard), false))
                }
            }
        })();

        let (client, capture, src_fmt, event_guard, proc_loopback) = match setup {
            Ok(v) => {
                is_proc_loopback.store(v.4, Ordering::Relaxed);
                if let Some(tx) = init_tx.take() {
                    let _ = tx.send(Ok(()));
                }
                v
            }
            Err(e) => {
                if let Some(tx) = init_tx.take() {
                    let _ = tx.send(Err(e));
                    return;
                }
                tracing::warn!("WASAPI 采集设备重连失败，1s 后重试: {e:#}");
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };

        let mut resampler = StreamingResampler::new(
            src_fmt.sample_rate,
            src_fmt.channels,
            AUDIO_SAMPLE_RATE,
            dst_channels,
        );
        let mut f32_buf = Vec::<f32>::new();
        let mut pending_pcm = Vec::<i16>::with_capacity(frame_samples * 4);
        let mut last_audio_at = Instant::now();
        let mut emitted_idle_silence = 0u8;

        while !stop.load(Ordering::Relaxed) {
            if let Some(ref ev) = event_guard {
                unsafe {
                    let _ = WaitForSingleObject(ev.0, 20);
                }
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
            if stop.load(Ordering::Relaxed) {
                break;
            }

            let mut got_packet = false;
            loop {
                let next_len = match unsafe { capture.GetNextPacketSize() } {
                    Ok(n) => n,
                    Err(e) => {
                        if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                            tracing::info!("WASAPI 采集设备变更，自动重建采集流");
                            got_packet = true;
                            // 退出外层循环重建
                            unsafe {
                                let _ = client.Stop();
                            }
                            break;
                        }
                        0
                    }
                };
                if next_len == 0 {
                    break;
                }
                let mut data_ptr = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                let hr = unsafe {
                    capture.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                };
                if let Err(e) = hr {
                    if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        break;
                    }
                    break;
                }
                got_packet = true;
                if num_frames > 0 {
                    let silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0
                        || data_ptr.is_null();
                    if silent {
                        let zeros = vec![0.0f32; num_frames as usize * src_fmt.channels as usize];
                        resampler.push_f32(&zeros, &mut pending_pcm);
                    } else {
                        let byte_len = num_frames as usize * src_fmt.block_align;
                        let slice = unsafe { std::slice::from_raw_parts(data_ptr, byte_len) };
                        decode_wasapi_bytes_to_f32(slice, src_fmt, &mut f32_buf);
                        resampler.push_f32(&f32_buf, &mut pending_pcm);
                    }
                }
                unsafe {
                    let _ = capture.ReleaseBuffer(num_frames);
                }
            }

            if got_packet {
                last_audio_at = Instant::now();
                emitted_idle_silence = 0;
            } else if matches!(kind, CaptureKind::SystemLoopback)
                && last_audio_at.elapsed() >= Duration::from_millis(25)
                && emitted_idle_silence < 3
            {
                // 系统完全无声时补发 3 帧静音让接收端柔和淡出，随后零包休眠
                pending_pcm.resize(pending_pcm.len() + frame_samples, 0);
                emitted_idle_silence += 1;
                last_audio_at = Instant::now();
            }

            let is_muted = muted.load(Ordering::Relaxed);
            let gain = gain_pct.load(Ordering::Relaxed) as f32 / 100.0;
            while pending_pcm.len() >= frame_samples {
                let mut frame: Vec<i16> = pending_pcm.drain(..frame_samples).collect();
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

            // 检查热插拔失效标志
            if let Err(e) = unsafe { client.GetCurrentPadding() } {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    tracing::info!("WASAPI 采集流检测到设备失效，重建中 (proc={proc_loopback})");
                    break;
                }
            }
        }

        unsafe {
            let _ = client.Stop();
        }
    }
}

// ---------------------------------------------------------------------------
// 3. 被控端扬声器静音守护 (HostSpeakerMuteGuard)
// ---------------------------------------------------------------------------

pub struct PlatformMuteGuard {
    device_id: String,
    previous_muted: bool,
}

impl PlatformMuteGuard {
    pub fn activate() -> Result<Self> {
        let _com = ComGuard::init_mta();
        let en = create_enumerator()?;
        let dev = unsafe {
            en.GetDefaultAudioEndpoint(eRender, eConsole)
                .context("未找到默认音频输出设备，无法静音")?
        };
        let device_id = device_id_string(&dev);
        let vol: IAudioEndpointVolume = unsafe {
            dev.Activate(CLSCTX_ALL, None)
                .context("激活 IAudioEndpointVolume 失败")?
        };
        let previous_muted = unsafe { vol.GetMute().unwrap_or_default().as_bool() };
        if !previous_muted {
            unsafe {
                vol.SetMute(true, std::ptr::null())
                    .context("静音本机扬声器失败")?;
            }
            tracing::info!("已启用被控端本机扬声器静音守护 (device={device_id})");
        }
        Ok(Self {
            device_id,
            previous_muted,
        })
    }
}

impl Drop for PlatformMuteGuard {
    fn drop(&mut self) {
        if self.previous_muted {
            return;
        }
        let _com = ComGuard::init_mta();
        if let Ok(en) = create_enumerator() {
            if let Ok(dev) = find_device_by_id_or_default(&en, eRender, Some(&self.device_id)) {
                if let Ok(vol) = unsafe { dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) } {
                    let _ = unsafe { vol.SetMute(false, std::ptr::null()) };
                    tracing::info!("已自动还原被控端本机扬声器静音状态");
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 4. 被控端虚拟麦克风注入 (HostVirtualMicHandle)
// ---------------------------------------------------------------------------

pub struct PlatformVirtualMic {
    output: PlatformAudioOutput,
    device_id: String,
    device_name: String,
}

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
            bail!("未检测到虚拟麦克风音频设备（如 VB-Cable CABLE Input），请先一键安装虚拟麦克风驱动");
        };

        let output = PlatformAudioOutput::start(Some(&dev.id), 1)?;
        tracing::info!("远端虚拟麦克风注入通道已打开: {}", dev.name);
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
