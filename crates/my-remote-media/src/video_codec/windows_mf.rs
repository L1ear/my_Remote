//! Windows 原生 Media Foundation 硬件 H.264 编解码器
//!
//! - 编码器优先通过 `MFTEnumEx(MFT_ENUM_FLAG_HARDWARE)` 自动激活本机 **NVIDIA NVENC / AMD AMF (VCN) / Intel QSV** 硬件 MFT，
//!   同时兼容异步硬件 MFT (`IMFMediaEventGenerator`) 与 D3D11 设备管理器，并自动回退至 Windows 内置同步 H.264 MFT；
//! - 解码器自动启用 Windows 内置 `CMSH264DecoderMFT` 低延迟模式，精确处理 `MF_E_TRANSFORM_STREAM_CHANGE`、`MF_MT_DEFAULT_STRIDE`
//!   与 `MF_MT_MINIMUM_DISPLAY_APERTURE` 裁切（杜绝 1080p 底部绿边）；
//! - 零外部 DLL，无需安装 FFmpeg 或微软商店 HEVC 付费扩展，Windows 10/11 开箱即用。

use super::{
    annex_b_contains_idr, bgra_to_nv12, compute_encode_dimensions, EncodedH264Frame, Nv12Frame,
    VideoDecoder, VideoEncoder, VideoEncoderConfig,
};
use anyhow::{anyhow, Context, Result};
use std::mem::ManuallyDrop;
use std::sync::Once;
use windows::core::{Interface, GUID, PWSTR};
use windows::Win32::Foundation::{HMODULE, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED,
};
use windows::Win32::System::Variant::VARIANT;

static MF_INIT: Once = Once::new();

/// 硬件 H.264 帧级最高允许量化参数上限（严禁大面积切窗/深浅色切换时退化为 QP 40~51 的 16×16 粗糙宏块方框）
const MAX_ALLOWED_FRAME_QP: u32 = 30;

fn ensure_mf_started() -> Result<()> {
    let mut init_err: Option<String> = None;
    MF_INIT.call_once(|| unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_err() && hr != RPC_E_CHANGED_MODE {
            init_err = Some(format!("CoInitializeEx 失败: {hr:?}"));
            return;
        }
        if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
            init_err = Some(format!("MFStartup 失败: {e}"));
        }
    });
    if let Some(err) = init_err {
        return Err(anyhow!(err));
    }
    // 确保当前工作线程也处于 COM 多线程单元
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        if hr.is_err() && hr != RPC_E_CHANGED_MODE {
            return Err(anyhow!("线程 CoInitializeEx 失败: {hr:?}"));
        }
    }
    Ok(())
}

#[inline]
fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
fn unpack_u64(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, (v & 0xFFFF_FFFF) as u32)
}

fn create_d3d11_device_manager() -> Result<(ID3D11Device, IMFDXGIDeviceManager)> {
    unsafe {
        let mut device = None;
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            flags,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
        let device = device.context("D3D11CreateDevice 未返回设备")?;
        if let Ok(mt) = device.cast::<windows::Win32::Graphics::Direct3D11::ID3D11Multithread>() {
            let _ = mt.SetMultithreadProtected(true);
        }
        let mut reset_token = 0u32;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut reset_token, &mut manager)?;
        let manager = manager.context("MFCreateDXGIDeviceManager 返回空")?;
        manager.ResetDevice(&device, reset_token)?;
        Ok((device, manager))
    }
}

fn get_activate_friendly_name(act: &IMFActivate) -> String {
    unsafe {
        let mut pwstr = PWSTR::null();
        let mut len = 0u32;
        if act
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pwstr, &mut len)
            .is_ok()
            && !pwstr.is_null()
        {
            let s = pwstr.to_string().unwrap_or_default();
            CoTaskMemFree(Some(pwstr.0 as *const _));
            if !s.is_empty() {
                return s;
            }
        }
    }
    "Windows MF H.264 MFT".to_string()
}

fn enumerate_mfts(
    category: GUID,
    flags: MFT_ENUM_FLAG,
    input_type: Option<&MFT_REGISTER_TYPE_INFO>,
    output_type: Option<&MFT_REGISTER_TYPE_INFO>,
) -> Result<Vec<IMFActivate>> {
    unsafe {
        let mut ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        MFTEnumEx(
            category,
            flags,
            input_type.map(|t| t as *const _),
            output_type.map(|t| t as *const _),
            &mut ptr,
            &mut count,
        )?;
        let mut out = Vec::with_capacity(count as usize);
        if !ptr.is_null() && count > 0 {
            let slice = std::slice::from_raw_parts_mut(ptr, count as usize);
            for slot in slice.iter_mut() {
                if let Some(act) = slot.take() {
                    out.push(act);
                }
            }
            CoTaskMemFree(Some(ptr as *const _));
        }
        Ok(out)
    }
}

pub struct MfH264Encoder {
    transform: IMFTransform,
    event_gen: Option<IMFMediaEventGenerator>,
    codec_api: Option<ICodecAPI>,
    _d3d_keepalive: Option<(ID3D11Device, IMFDXGIDeviceManager)>,
    backend: String,
    is_async: bool,
    provides_samples: bool,
    output_buf_min_size: u32,
    enc_w: u32,
    enc_h: u32,
    max_fps: u32,
    frame_index: u64,
    pending_need_input: u32,
    nv12_scratch: Vec<u8>,
}

// COM 已在多线程单元 (COINIT_MULTITHREADED) 初始化，实例仅归单一编码线程独占使用
unsafe impl Send for MfH264Encoder {}

impl MfH264Encoder {
    pub fn new(cfg: VideoEncoderConfig) -> Result<Self> {
        ensure_mf_started()?;
        let (enc_w, enc_h) = compute_encode_dimensions(cfg.src_width, cfg.src_height);
        let h264_out = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        // 第一优先级：硬件编码 MFT（NVENC / AMD AMF / Intel QSV）
        // 第二优先级：Windows 内置同步 H.264 编码 MFT
        let search_passes: &[(&str, MFT_ENUM_FLAG)] = &[
            (
                "HW",
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            ),
            (
                "SW",
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            ),
        ];

        let mut last_err = anyhow!("未找到可用的 Windows Media Foundation H.264 编码器");
        for (tier, flags) in search_passes {
            let activates = match enumerate_mfts(
                MFT_CATEGORY_VIDEO_ENCODER,
                *flags,
                None,
                Some(&h264_out),
            ) {
                Ok(list) => list,
                Err(e) => {
                    last_err = e;
                    continue;
                }
            };
            for act in activates {
                let name = get_activate_friendly_name(&act);
                match Self::try_activate(&act, &name, tier, enc_w, enc_h, cfg) {
                    Ok(enc) => {
                        tracing::info!(
                            "已启用 Windows H.264 编码器: {} ({}×{} @ {}fps, quality={}, cap={:.1} Mbps, gop={}, async={})",
                            enc.backend,
                            enc.enc_w,
                            enc.enc_h,
                            enc.max_fps,
                            cfg.quality,
                            cfg.bitrate_bps as f64 / 1e6,
                            cfg.gop_frames,
                            enc.is_async
                        );
                        return Ok(enc);
                    }
                    Err(e) => {
                        tracing::debug!("跳过 MFT 编码器 [{name}] ({tier}): {e:#}");
                        last_err = e;
                    }
                }
            }
        }
        Err(last_err)
    }

    fn try_activate(
        act: &IMFActivate,
        friendly_name: &str,
        tier: &str,
        enc_w: u32,
        enc_h: u32,
        cfg: VideoEncoderConfig,
    ) -> Result<Self> {
        let max_fps = cfg.max_fps;
        let bitrate_bps = cfg.bitrate_bps;
        let peak_bitrate_bps = bitrate_bps.saturating_mul(2);
        let quality = cfg.quality.clamp(10, 100);
        let gop_frames = cfg.gop_frames.max(60);
        unsafe {
            let transform: IMFTransform = act.ActivateObject()?;

            // 1. 解锁异步硬件 MFT，并在支持 D3D11 时注入设备管理器
            let mut is_async = false;
            let mut d3d_keepalive = None;
            if let Ok(attrs) = transform.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                    is_async = true;
                }
                if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0 {
                    if let Ok((dev, mgr)) = create_d3d11_device_manager() {
                        let unk: windows::core::IUnknown = mgr.cast()?;
                        let _ = transform.ProcessMessage(
                            MFT_MESSAGE_SET_D3D_MANAGER,
                            unk.as_raw() as usize,
                        );
                        d3d_keepalive = Some((dev, mgr));
                    }
                }
            }

            // 2. 配置低延迟 + 长 GOP + 质量优先码控 + MaxQP=30 上限（关闭 B 帧、半静态不注水、杜绝大运动 16×16 宏块崩塌）
            let codec_api = transform.cast::<ICodecAPI>().ok();
            let configure_codec_api = |api: &ICodecAPI| -> &'static str {
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
                let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &VARIANT::from(gop_frames));
                // 手动选择的码率用 VBR；旧会话保持质量优先，并保留 2× 突发窗口。
                let rc_mode = if !cfg.use_target_bitrate
                    && api
                        .SetValue(
                            &CODECAPI_AVEncCommonRateControlMode,
                            &VARIANT::from(eAVEncCommonRateControlMode_Quality.0 as u32),
                        )
                        .is_ok()
                {
                    let _ = api.SetValue(&CODECAPI_AVEncCommonQuality, &VARIANT::from(quality));
                    let _ = api.SetValue(
                        &CODECAPI_AVEncCommonMaxBitRate,
                        &VARIANT::from(peak_bitrate_bps),
                    );
                    "Quality"
                } else if api
                    .SetValue(
                        &CODECAPI_AVEncCommonRateControlMode,
                        &VARIANT::from(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32),
                    )
                    .is_ok()
                {
                    let _ =
                        api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate_bps));
                    let _ = api.SetValue(
                        &CODECAPI_AVEncCommonMaxBitRate,
                        &VARIANT::from(peak_bitrate_bps),
                    );
                    "PeakConstrainedVBR"
                } else {
                    let _ = api.SetValue(
                        &CODECAPI_AVEncCommonRateControlMode,
                        &VARIANT::from(eAVEncCommonRateControlMode_LowDelayVBR.0 as u32),
                    );
                    let _ =
                        api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bitrate_bps));
                    let _ = api.SetValue(
                        &CODECAPI_AVEncCommonMaxBitRate,
                        &VARIANT::from(peak_bitrate_bps),
                    );
                    "LowDelayVBR"
                };
                // 锁死最差帧量化参数上限（常规/高码率 MaxQP=30 防 16×16 马赛克；窄带宽档 <=8 Mbps 放宽至 36 兼顾流量控制）
                let effective_max_qp = if cfg.use_target_bitrate && bitrate_bps <= 8_000_000 {
                    36u32
                } else {
                    MAX_ALLOWED_FRAME_QP
                };
                let _ = api.SetValue(
                    &CODECAPI_AVEncVideoMaxQP,
                    &VARIANT::from(effective_max_qp),
                );
                rc_mode
            };
            let mut active_rc = "Default";
            if let Some(api) = &codec_api {
                active_rc = configure_codec_api(api);
            }

            // 3. 设置输出媒体类型 (H.264 Annex-B)
            let out_type = MFCreateMediaType()?;
            out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            out_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate_bps)?;
            out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            out_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(enc_w, enc_h))?;
            out_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(max_fps.max(1), 1))?;
            out_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
            out_type.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
            if transform.SetOutputType(0, &out_type, 0).is_err() {
                // 部分 MFT 对 Profile 敏感，回退不指定 Profile 重试
                let _ = out_type.DeleteItem(&MF_MT_MPEG2_PROFILE);
                transform
                    .SetOutputType(0, &out_type, 0)
                    .context("SetOutputType(H264) 失败")?;
            }

            // 4. 协商输入媒体类型 (NV12)
            let in_type = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            in_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(enc_w, enc_h))?;
            in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(max_fps.max(1), 1))?;
            in_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
            in_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, enc_w)?;
            in_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            in_type.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            if transform.SetInputType(0, &in_type, 0).is_err() {
                // 某些硬件 MFT 偏好直接使用 GetInputAvailableType 返回的模板
                let mut matched = false;
                for idx in 0..32 {
                    let Ok(avail) = transform.GetInputAvailableType(0, idx) else {
                        break;
                    };
                    if avail.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                        let _ = avail.SetUINT64(&MF_MT_FRAME_SIZE, pack_u64(enc_w, enc_h));
                        let _ = avail.SetUINT64(&MF_MT_FRAME_RATE, pack_u64(max_fps.max(1), 1));
                        if transform.SetInputType(0, &avail, 0).is_ok() {
                            matched = true;
                            break;
                        }
                    }
                }
                if !matched {
                    anyhow::bail!("SetInputType(NV12) 不被支持");
                }
            }

            // 协商完输入/输出媒体类型后再次确认质量优先码控与长 GOP，防止部分显卡驱动在 SetInputType 时重置 ICodecAPI
            if let Some(api) = &codec_api {
                active_rc = configure_codec_api(api);
            }

            let out_info = transform.GetOutputStreamInfo(0)?;
            let provides_samples =
                (out_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0
                    || (out_info.dwFlags & MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32) != 0;
            let output_buf_min_size = out_info.cbSize.max(512 * 1024);

            // 启动流
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

            let event_gen = if is_async {
                Some(transform.cast::<IMFMediaEventGenerator>()?)
            } else {
                None
            };

            Ok(Self {
                transform,
                event_gen,
                codec_api,
                _d3d_keepalive: d3d_keepalive,
                backend: format!("{friendly_name} [{tier}/{active_rc}]"),
                is_async,
                provides_samples,
                output_buf_min_size,
                enc_w,
                enc_h,
                max_fps: max_fps.max(1),
                frame_index: 0,
                pending_need_input: 0,
                nv12_scratch: Vec::new(),
            })
        }
    }

    fn build_nv12_sample(&self, timestamp_us: u64) -> Result<IMFSample> {
        unsafe {
            let buf = MFCreateMemoryBuffer(self.nv12_scratch.len() as u32)?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(
                self.nv12_scratch.as_ptr(),
                ptr,
                self.nv12_scratch.len(),
            );
            buf.Unlock()?;
            buf.SetCurrentLength(self.nv12_scratch.len() as u32)?;

            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            let sample_time = (timestamp_us as i64).saturating_mul(10);
            let duration = (10_000_000i64) / (self.max_fps as i64);
            sample.SetSampleTime(sample_time)?;
            sample.SetSampleDuration(duration)?;
            Ok(sample)
        }
    }

    fn pull_one_output(&mut self) -> Result<Option<Vec<u8>>> {
        unsafe {
            for _ in 0..4 {
                let alloc_sample = if self.provides_samples {
                    None
                } else {
                    let s = MFCreateSample()?;
                    let b = MFCreateMemoryBuffer(self.output_buf_min_size)?;
                    s.AddBuffer(&b)?;
                    Some(s)
                };

                let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(alloc_sample),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let res = self.transform.ProcessOutput(0, &mut out_buf, &mut status);

                // 无论成功或失败，必须释放 COM 指针防止泄漏
                let sample = ManuallyDrop::into_inner(std::ptr::read(&out_buf[0].pSample));
                let _events = ManuallyDrop::into_inner(std::ptr::read(&out_buf[0].pEvents));

                match res {
                    Ok(()) => {
                        let Some(sample) = sample else {
                            return Ok(None);
                        };
                        let contig = sample.ConvertToContiguousBuffer()?;
                        let mut ptr = std::ptr::null_mut();
                        let mut cur_len = 0u32;
                        contig.Lock(&mut ptr, None, Some(&mut cur_len))?;
                        let bytes = if cur_len > 0 && !ptr.is_null() {
                            std::slice::from_raw_parts(ptr, cur_len as usize).to_vec()
                        } else {
                            Vec::new()
                        };
                        contig.Unlock()?;
                        if bytes.is_empty() {
                            return Ok(None);
                        } else {
                            return Ok(Some(bytes));
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        let new_type = self.transform.GetOutputAvailableType(0, 0)?;
                        self.transform.SetOutputType(0, &new_type, 0)?;
                        continue;
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Ok(None)
        }
    }
}

impl VideoEncoder for MfH264Encoder {
    fn backend_name(&self) -> String {
        self.backend.clone()
    }

    fn encode_dimensions(&self) -> (u32, u32) {
        (self.enc_w, self.enc_h)
    }

    fn encode_bgra(
        &mut self,
        bgra: &[u8],
        src_w: u32,
        src_h: u32,
        timestamp_us: u64,
        force_keyframe: bool,
    ) -> Result<Option<EncodedH264Frame>> {
        bgra_to_nv12(
            bgra,
            src_w,
            src_h,
            self.enc_w,
            self.enc_h,
            &mut self.nv12_scratch,
        );

        let want_idr = force_keyframe || self.frame_index == 0;
        if want_idr {
            if let Some(api) = &self.codec_api {
                unsafe {
                    let _ = api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32));
                }
            }
        }

        let sample = self.build_nv12_sample(timestamp_us)?;
        self.frame_index += 1;

        if self.is_async {
            let gen = self
                .event_gen
                .as_ref()
                .context("异步 MFT 缺少 IMFMediaEventGenerator")?
                .clone();

            let mut fed = false;
            if self.pending_need_input > 0 {
                unsafe {
                    self.transform.ProcessInput(0, &sample, 0)?;
                }
                self.pending_need_input -= 1;
                fed = true;
            }

            let mut latest_annex_b: Option<Vec<u8>> = None;
            // 有界非阻塞事件泵：喂入当前帧并取回最新压缩输出（低延迟硬件 MFT 通常 1~3ms 内返回）；
            // 绝不使用阻塞式 `GetEvent(0)`，避免锁屏解锁 / 显卡热切换 / 虚拟屏拓扑变更时异步 MFT 永久卡死视频采集线程！
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
            let mut events_handled = 0u32;
            while events_handled < 24 {
                let ev = unsafe {
                    match gen.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(
                        MF_EVENT_FLAG_NO_WAIT.0 as u32,
                    )) {
                        Ok(e) => e,
                        Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                            if fed && latest_annex_b.is_some() {
                                break;
                            }
                            if std::time::Instant::now() >= deadline {
                                anyhow::bail!(
                                    "Windows 硬件 H.264 编码器事件等待超时 (fed={fed}, has_out={})，触发重建或降级",
                                    latest_annex_b.is_some()
                                );
                            }
                            std::thread::sleep(std::time::Duration::from_millis(1));
                            continue;
                        }
                        Err(e) => return Err(e.into()),
                    }
                };
                events_handled += 1;
                let ev_type = unsafe { ev.GetType()? };
                if ev_type == 1 {
                    // MEError (1): 硬件编码器内部设备失效/桌面切换异常，立即报错重建
                    let status = unsafe { ev.GetStatus() };
                    anyhow::bail!("Windows 硬件 H.264 编码器报告 MEError ({status:?})");
                }
                if ev_type == METransformNeedInput.0 as u32 {
                    if !fed {
                        unsafe {
                            self.transform.ProcessInput(0, &sample, 0)?;
                        }
                        fed = true;
                    } else {
                        self.pending_need_input += 1;
                        // 若已喂入但硬件编码器希望再多吃 1 帧才产出首包，提前返回等待下一帧
                        if latest_annex_b.is_none() {
                            break;
                        }
                    }
                } else if ev_type == METransformHaveOutput.0 as u32 {
                    if let Some(bytes) = self.pull_one_output()? {
                        if let Some(prev) = &mut latest_annex_b {
                            prev.extend_from_slice(&bytes);
                        } else {
                            latest_annex_b = Some(bytes);
                        }
                    }
                }
            }

            if let Some(mut annex_b) = latest_annex_b {
                if let Some(rewritten) = super::sps_vui::rewrite_annex_b_sps_zero_latency(&annex_b)
                {
                    annex_b = rewritten;
                }
                let is_keyframe = annex_b_contains_idr(&annex_b);
                return Ok(Some(EncodedH264Frame {
                    annex_b,
                    is_keyframe,
                    width: self.enc_w,
                    height: self.enc_h,
                }));
            }
            return Ok(None);
        }

        // 同步 MFT 路径
        unsafe {
            match self.transform.ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    let _ = self.pull_one_output()?;
                    self.transform.ProcessInput(0, &sample, 0)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        let mut combined: Option<Vec<u8>> = None;
        while let Some(bytes) = self.pull_one_output()? {
            if let Some(prev) = &mut combined {
                prev.extend_from_slice(&bytes);
            } else {
                combined = Some(bytes);
            }
        }
        if let Some(mut annex_b) = combined {
            if let Some(rewritten) = super::sps_vui::rewrite_annex_b_sps_zero_latency(&annex_b) {
                annex_b = rewritten;
            }
            let is_keyframe = annex_b_contains_idr(&annex_b);
            Ok(Some(EncodedH264Frame {
                annex_b,
                is_keyframe,
                width: self.enc_w,
                height: self.enc_h,
            }))
        } else {
            Ok(None)
        }
    }
}

pub struct MfH264Decoder {
    transform: IMFTransform,
    backend: String,
    provides_samples: bool,
    output_buf_min_size: u32,
    coded_w: u32,
    coded_h: u32,
    visible_w: u32,
    visible_h: u32,
    target_w: u32,
    target_h: u32,
    stride: u32,
    has_decoded_any: bool,
}

unsafe impl Send for MfH264Decoder {}

impl MfH264Decoder {
    pub fn new() -> Result<Self> {
        ensure_mf_started()?;
        let h264_in = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let activates = enumerate_mfts(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&h264_in),
            None,
        )?;

        let mut last_err = anyhow!("未找到 Windows Media Foundation H.264 解码器");
        for act in activates {
            let name = get_activate_friendly_name(&act);
            match Self::try_activate(&act, &name) {
                Ok(dec) => {
                    tracing::info!("已启用 Windows H.264 解码器: {}", dec.backend);
                    return Ok(dec);
                }
                Err(e) => {
                    tracing::debug!("跳过 MFT 解码器 [{name}]: {e:#}");
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }

    fn try_activate(act: &IMFActivate, friendly_name: &str) -> Result<Self> {
        unsafe {
            let transform: IMFTransform = act.ActivateObject()?;

            // 开启极速低延迟解码 + 单工作线程零流水线排队（不囤帧，收到一帧立解一帧）
            if let Ok(api) = transform.cast::<ICodecAPI>() {
                let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
                let _ = api.SetValue(&CODECAPI_AVDecNumWorkerThreads, &VARIANT::from(1u32));
            }
            if let Ok(attrs) = transform.GetAttributes() {
                let _ = attrs.SetUINT32(&CODECAPI_AVLowLatencyMode, 1);
            }

            let in_type = MFCreateMediaType()?;
            in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
            transform
                .SetInputType(0, &in_type, 0)
                .context("解码器 SetInputType(H264) 失败")?;

            let mut this = Self {
                transform,
                backend: format!("{friendly_name} [MF]"),
                provides_samples: false,
                output_buf_min_size: 4 * 1024 * 1024,
                coded_w: 0,
                coded_h: 0,
                visible_w: 0,
                visible_h: 0,
                target_w: 0,
                target_h: 0,
                stride: 0,
                has_decoded_any: false,
            };
            this.configure_nv12_output()?;
            this.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            this.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(this)
        }
    }

    fn configure_nv12_output(&mut self) -> Result<()> {
        unsafe {
            for idx in 0..32 {
                let Ok(avail) = self.transform.GetOutputAvailableType(0, idx) else {
                    break;
                };
                if avail.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    self.transform.SetOutputType(0, &avail, 0)?;
                    let current = self.transform.GetOutputCurrentType(0).unwrap_or(avail);
                    if let Ok(packed) = current.GetUINT64(&MF_MT_FRAME_SIZE) {
                        let (cw, ch) = unpack_u64(packed);
                        self.coded_w = cw;
                        self.coded_h = ch;
                        self.visible_w = cw;
                        self.visible_h = ch;
                    }
                    // 检查可见裁切窗口（如 3420×2214 宏块对齐为 3424×2224、1920×1080 宏块对齐为 1920×1088）：
                    // VideoToolbox / FFmpeg SPS frame_cropping_flag 在 Windows MFT 中优先体现为 MF_MT_GEOMETRIC_APERTURE。
                    for key in [
                        &MF_MT_GEOMETRIC_APERTURE,
                        &MF_MT_MINIMUM_DISPLAY_APERTURE,
                        &MF_MT_PAN_SCAN_APERTURE,
                    ] {
                        let mut area = MFVideoArea::default();
                        let area_bytes = std::slice::from_raw_parts_mut(
                            (&mut area as *mut MFVideoArea).cast::<u8>(),
                            std::mem::size_of::<MFVideoArea>(),
                        );
                        if current.GetBlob(key, area_bytes, None).is_ok()
                            && area.Area.cx > 0
                            && area.Area.cy > 0
                        {
                            self.visible_w = (area.Area.cx as u32).min(self.coded_w.max(2));
                            self.visible_h = (area.Area.cy as u32).min(self.coded_h.max(2));
                            break;
                        }
                    }
                    let stride_raw = current.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(self.coded_w);
                    self.stride = (stride_raw as i32).unsigned_abs().max(self.coded_w);

                    let info = self.transform.GetOutputStreamInfo(0)?;
                    self.provides_samples =
                        (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0
                            || (info.dwFlags & MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32) != 0;
                    let min_nv12 = self
                        .stride
                        .saturating_mul(self.coded_h)
                        .saturating_mul(3)
                        / 2;
                    self.output_buf_min_size = info.cbSize.max(min_nv12).max(256 * 1024);
                    return Ok(());
                }
            }
        }
        anyhow::bail!("解码器不支持 NV12 输出格式")
    }

    fn extract_nv12_from_sample(&self, sample: &IMFSample) -> Result<Nv12Frame> {
        unsafe {
            let contig = sample.ConvertToContiguousBuffer()?;
            let mut ptr = std::ptr::null_mut();
            let mut cur_len = 0u32;
            contig.Lock(&mut ptr, None, Some(&mut cur_len))?;
            let result = (|| -> Result<Nv12Frame> {
                let mut w = self.visible_w.max(2);
                let mut h = self.visible_h.max(2);
                // 强制按发送端精确编码宽高裁切掉 H.264 16×16 宏块右/底填充边（例如 3424×2224 -> 3420×2214），
                // 确保 NV12 视频层与 4:4:4 无损瓦片层 100% 逐像素严丝合缝，杜绝混合渲染割裂错位！
                if self.target_w >= 2
                    && self.target_h >= 2
                    && self.target_w <= self.coded_w.max(w)
                    && self.target_h <= self.coded_h.max(h)
                {
                    w = w.min(self.target_w);
                    h = h.min(self.target_h);
                }
                w &= !1;
                h &= !1;
                let stride = self.stride.max(w) as usize;
                let coded_h = self.coded_h.max(h) as usize;
                let needed = stride * coded_h + stride * (h as usize / 2);
                let slice = std::slice::from_raw_parts(ptr, cur_len as usize);
                if slice.len() < needed {
                    anyhow::bail!(
                        "NV12 解码缓冲长度不足: got {}, need {} ({}x{}, stride={}, coded_h={})",
                        slice.len(),
                        needed,
                        w,
                        h,
                        stride,
                        coded_h
                    );
                }

                let uw = w as usize;
                let uh = h as usize;
                let mut y_plane = vec![0u8; uw * uh];
                for row in 0..uh {
                    let src_off = row * stride;
                    let dst_off = row * uw;
                    y_plane[dst_off..dst_off + uw]
                        .copy_from_slice(&slice[src_off..src_off + uw]);
                }

                let uv_base = stride * coded_h;
                let uv_rows = uh / 2;
                let mut uv_plane = vec![0u8; uw * uv_rows];
                for row in 0..uv_rows {
                    let src_off = uv_base + row * stride;
                    let dst_off = row * uw;
                    uv_plane[dst_off..dst_off + uw]
                        .copy_from_slice(&slice[src_off..src_off + uw]);
                }

                Ok(Nv12Frame {
                    width: w,
                    height: h,
                    y_stride: w,
                    uv_stride: w,
                    y_plane,
                    uv_plane,
                })
            })();
            let _ = contig.Unlock();
            result
        }
    }

    fn pull_decoded_frame(&mut self) -> Result<Option<Nv12Frame>> {
        unsafe {
            loop {
                let alloc_sample = if self.provides_samples {
                    None
                } else {
                    let s = MFCreateSample()?;
                    let b = MFCreateMemoryBuffer(self.output_buf_min_size)?;
                    s.AddBuffer(&b)?;
                    Some(s)
                };
                let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(alloc_sample),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let res = self.transform.ProcessOutput(0, &mut out_buf, &mut status);
                let sample = ManuallyDrop::into_inner(std::ptr::read(&out_buf[0].pSample));
                let _events = ManuallyDrop::into_inner(std::ptr::read(&out_buf[0].pEvents));

                match res {
                    Ok(()) => {
                        if let Some(s) = sample {
                            let frame = self.extract_nv12_from_sample(&s)?;
                            // 合法 BT.709 Limited Range 亮度 Y 位于 16..=235，整帧全 0x00 必为解码器未初始化空帧，直接丢弃防闪黑/闪绿
                            let (p, w, sfx) = frame.y_plane.align_to::<u64>();
                            if p.iter().all(|&b| b == 0)
                                && w.iter().all(|&v| v == 0)
                                && sfx.iter().all(|&b| b == 0)
                            {
                                tracing::debug!("已拦截 Windows MF 解码器未初始化全零 NV12 帧");
                                return Ok(None);
                            }
                            return Ok(Some(frame));
                        }
                        return Ok(None);
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.configure_nv12_output()?;
                        continue;
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
}

impl VideoDecoder for MfH264Decoder {
    fn backend_name(&self) -> String {
        self.backend.clone()
    }

    fn configure_dimensions(&mut self, width: u32, height: u32) -> Result<()> {
        if width >= 2 && height >= 2 {
            self.target_w = width & !1;
            self.target_h = height & !1;
        }
        Ok(())
    }

    fn decode(&mut self, annex_b: &[u8], timestamp_us: u64) -> Result<Option<Nv12Frame>> {
        if annex_b.is_empty() {
            return Ok(None);
        }
        // WebRTC SpsVuiRewriter 同款兜底：无论发送端是新版还是旧版 macOS VideoToolbox / FFmpeg，
        // 均在送入 CMSH264DecoderMFT 前确保 SPS 带有 max_num_reorder_frames=0，彻底杜绝 DPB 扣留旧帧导致闪回！
        let rewritten = super::sps_vui::rewrite_annex_b_sps_zero_latency(annex_b);
        let payload = rewritten.as_deref().unwrap_or(annex_b);
        let is_idr = annex_b_contains_idr(payload);

        unsafe {
            // 新一轮 IDR 关键帧独立成组：送入前先清空解码器内部 DPB 残留历史帧，双重杜绝跨段旧画面闪出
            if self.has_decoded_any && is_idr {
                let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }

            let buf = MFCreateMemoryBuffer(payload.len() as u32)?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None)?;
            std::ptr::copy_nonoverlapping(payload.as_ptr(), ptr, payload.len());
            buf.Unlock()?;
            buf.SetCurrentLength(payload.len() as u32)?;

            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime((timestamp_us as i64).saturating_mul(10))?;

            match self.transform.ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    let _ = self.pull_decoded_frame()?;
                    self.transform.ProcessInput(0, &sample, 0)?;
                }
                Err(e) => return Err(e.into()),
            }
        }

        let mut latest = None;
        while let Some(frame) = self.pull_decoded_frame()? {
            latest = Some(frame);
        }
        if latest.is_some() {
            self.has_decoded_any = true;
        }
        Ok(latest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn windows_mf_h264_hardware_roundtrip_benchmark() -> Result<()> {
        let (w, h) = (2560u32, 1440u32);
        // 构造高对比度模拟文字+细线条图案，实测硬件 H.264 真实 Y 亮度 PSNR 与帧大小
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                let is_text = (y % 20) >= 6
                    && (y % 20) <= 15
                    && x > 120
                    && x < w - 120
                    && (((x / 3) + (y / 20)) % 3 == 0)
                    && ((x + y) % 2 == 0);
                let (r, g, b) = if is_text {
                    (235, 235, 240)
                } else {
                    (24, 28, 34)
                };
                bgra[off] = b;
                bgra[off + 1] = g;
                bgra[off + 2] = r;
                bgra[off + 3] = 255;
            }
        }
        let mut ref_nv12 = Vec::new();
        bgra_to_nv12(&bgra, w, h, w, h, &mut ref_nv12);
        let ref_y = &ref_nv12[..(w * h) as usize];

        let cfg = VideoEncoderConfig::for_display(w, h);
        let mut enc = MfH264Encoder::new(cfg)?;
        let mut dec = MfH264Decoder::new()?;

        let mut encoded_packets = 0usize;
        let mut decoded_frames = 0usize;
        let mut total_bytes = 0usize;
        let mut static_p_bytes = 0usize;
        let mut static_p_frames = 0usize;
        let mut idr_count = 0usize;
        let mut first_psnr_db = 0.0f64;
        let t0 = Instant::now();

        for i in 0..25u64 {
            if i > 0 && i < 15 {
                // 模拟局部区域动态变化
                for y in 100..220 {
                    let x = ((i as u32) * 32) % (w - 128);
                    let off = ((y * w + x) * 4) as usize;
                    bgra[off..off + 128].fill(220);
                }
            } else if i >= 15 {
                // 仅 16×16 像素加载图标变化
                let v = if i % 2 == 0 { 240 } else { 80 };
                for y in 40..56 {
                    let off = ((y * w + 40) * 4) as usize;
                    bgra[off..off + 64].fill(v);
                }
            }
            if let Some(pkt) = enc.encode_bgra(&bgra, w, h, i * 16_667, i == 0)? {
                encoded_packets += 1;
                total_bytes += pkt.annex_b.len();
                if pkt.is_keyframe {
                    idr_count += 1;
                }
                if i >= 16 && !pkt.is_keyframe {
                    static_p_bytes += pkt.annex_b.len();
                    static_p_frames += 1;
                }
                if let Some(nv12) = dec.decode(&pkt.annex_b, i * 16_667)? {
                    assert_eq!((nv12.width, nv12.height), (w, h));
                    if decoded_frames == 0 {
                        let mut mse_sum = 0.0f64;
                        for y in 0..h as usize {
                            let rs = &ref_y[y * w as usize..(y + 1) * w as usize];
                            let ds = &nv12.y_plane[y * nv12.y_stride as usize..y * nv12.y_stride as usize + w as usize];
                            for (&a, &b) in rs.iter().zip(ds.iter()) {
                                let d = a as f64 - b as f64;
                                mse_sum += d * d;
                            }
                        }
                        let mse = mse_sum / (w as f64 * h as f64);
                        first_psnr_db = if mse > 0.0 {
                            10.0 * (255.0 * 255.0 / mse).log10()
                        } else {
                            99.0
                        };
                    }
                    decoded_frames += 1;
                }
            }
        }
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let avg_static_kb = if static_p_frames > 0 {
            (static_p_bytes as f64 / static_p_frames as f64) / 1024.0
        } else {
            0.0
        };
        println!(
            "[Win MF H.264 Verified] enc={} | dec={} | 25 frames 2K in {:.1}ms ({:.1}ms/frame) | encoded={} decoded={} idrs={} avg={:.1} KB/frame | mostly-static P={:.2} KB/frame | text Y-PSNR={:.2} dB",
            enc.backend_name(),
            dec.backend_name(),
            elapsed_ms,
            elapsed_ms / 25.0,
            encoded_packets,
            decoded_frames,
            idr_count,
            if encoded_packets > 0 {
                (total_bytes as f64 / encoded_packets as f64) / 1024.0
            } else {
                0.0
            },
            avg_static_kb,
            first_psnr_db
        );
        assert!(encoded_packets >= 20, "硬件 MFT 编码产出帧数过少: {encoded_packets}");
        assert!(decoded_frames >= 16, "硬件 MFT 解码产出帧数过少: {decoded_frames}");
        assert!(idr_count <= 2, "长 GOP 下 25 帧内不应频繁发 IDR，实测 {idr_count}");
        assert!(
            first_psnr_db >= 30.0,
            "硬件 H.264 文本清晰度 Y-PSNR 过低: {first_psnr_db:.2} dB"
        );
        Ok(())
    }

    #[test]
    fn windows_mf_large_scene_change_stays_high_psnr_without_macroblock_collapse() -> Result<()> {
        let (w, h) = (2560u32, 1440u32);
        let make_ui_screen = |light_theme: bool, scroll_y: u32| -> Vec<u8> {
            let mut buf = vec![0u8; (w * h * 4) as usize];
            for y in 0..h {
                let sy = y + scroll_y;
                let in_line = (sy % 26) >= 6 && (sy % 26) <= 19;
                for x in 0..w {
                    let off = ((y * w + x) * 4) as usize;
                    let glyph = x > 200
                        && x < w - 200
                        && in_line
                        && (((x * 13 + (sy / 26) * 37) % 19) < 8)
                        && (x % 8 < 5);
                    let v = if light_theme {
                        if glyph { 32 } else { 234 }
                    } else if glyph {
                        216
                    } else {
                        24
                    };
                    buf[off] = v;
                    buf[off + 1] = v;
                    buf[off + 2] = v;
                    buf[off + 3] = 255;
                }
            }
            buf
        };

        let mut enc = MfH264Encoder::new(VideoEncoderConfig::for_display(w, h))?;
        let mut dec = MfH264Decoder::new()?;
        dec.configure_dimensions(w, h)?;

        let dark_0 = make_ui_screen(false, 0);
        let light_0 = make_ui_screen(true, 0);
        let light_scroll = make_ui_screen(true, 48);

        // Windows 异步硬件 MFT 首帧可能缓冲 1 帧后吐包，因此依次送入暗色基线、整屏亮色突变与大幅滚屏并校验最后两帧质量
        let inputs = [
            (&dark_0, 0u64, true),
            (&light_0, 16_667u64, false),
            (&light_scroll, 33_333u64, false),
            (&light_scroll, 50_000u64, false),
        ];
        let mut decoded_seq = Vec::new();
        for (src, ts, idr) in inputs {
            if let Some(pkt) = enc.encode_bgra(src, w, h, ts, idr)? {
                if let Some(nv12) = dec.decode(&pkt.annex_b, ts)? {
                    decoded_seq.push(nv12);
                }
            }
        }
        assert!(
            decoded_seq.len() >= 2,
            "Windows MF 大场景切换测试解码产出帧数不足: {}",
            decoded_seq.len()
        );

        let mut ref_nv12 = Vec::new();
        bgra_to_nv12(&light_scroll, w, h, w, h, &mut ref_nv12);
        let last = decoded_seq.last().unwrap();
        let mut sse = 0.0f64;
        for y in 0..h as usize {
            let rs = &ref_nv12[y * w as usize..(y + 1) * w as usize];
            let ds = &last.y_plane[y * last.y_stride as usize..y * last.y_stride as usize + w as usize];
            for (&a, &b) in rs.iter().zip(ds.iter()) {
                let d = (a as f64) - (b as f64);
                sse += d * d;
            }
        }
        let mse = sse / (w as f64 * h as f64);
        let psnr = if mse <= 1e-9 {
            99.0
        } else {
            10.0 * (255.0f64 * 255.0 / mse).log10()
        };
        assert!(
            psnr >= 33.0,
            "Windows MF 大范围深浅色切换+滚屏后 Y-PSNR 过低会出现 16×16 宏块方框: {psnr:.2} dB"
        );
        Ok(())
    }

    #[test]
    fn windows_mf_decoder_never_flashes_back_old_frame_across_paused_episodes() -> Result<()> {
        let (w, h) = (1280u32, 720u32);
        let solid = |v: u8| -> Vec<u8> {
            let mut b = vec![v; (w * h * 4) as usize];
            for px in b.chunks_exact_mut(4) {
                px[3] = 255;
            }
            b
        };
        let dark = solid(20); // Y ≈ 33
        let bright = solid(232); // Y ≈ 215
        let mid = solid(128); // Y ≈ 126

        let mut enc = MfH264Encoder::new(VideoEncoderConfig::for_display(w, h))?;
        let mut dec = MfH264Decoder::new()?;
        dec.configure_dimensions(w, h)?;

        // 采集 4 个确定性编码包：F0(IDR 暗色)、F1(P 暗色)、F2(P 亮色突变，模拟暂停数秒后恢复大运动)、F3(IDR 中灰)
        let mut raw_pkts = Vec::new();
        for (src, ts, idr) in [
            (&dark, 0u64, true),
            (&dark, 16_667u64, false),
            (&bright, 5_000_000u64, false),
            (&mid, 6_000_000u64, true),
            (&mid, 6_016_667u64, false),
        ] {
            if let Some(pkt) = enc.encode_bgra(src, w, h, ts, idr)? {
                raw_pkts.push((ts, pkt));
            }
        }
        assert!(raw_pkts.len() >= 4, "编码测试包不足: {}", raw_pkts.len());

        // 将首帧 SPS 的 VUI restriction 剥离，模拟外部未打补丁硬件编码器（如旧版裸 VideoToolbox）发来的码流，
        // 验证 MfH264Decoder 内置 SpsVuiRewriter 兜底后每一帧均严格 1-in-1-out 当场输出，绝不吐出上一轮囤积的旧暗色帧！
        for (idx, (ts, pkt)) in raw_pkts.iter().enumerate() {
            let stream_bytes = if idx == 0 {
                crate::video_codec::sps_vui::tests::strip_annex_b_sps_vui_for_test(&pkt.annex_b)
            } else {
                pkt.annex_b.clone()
            };
            let decoded = dec
                .decode(&stream_bytes, *ts)?
                .unwrap_or_else(|| panic!("第 {idx} 帧送入后应立即 1-in-1-out 解码输出，不得滞留在 DPB"));
            let avg_y: f64 = decoded.y_plane.iter().take(4096).map(|&y| y as f64).sum::<f64>() / 4096.0;
            if *ts == 5_000_000 {
                assert!(
                    avg_y > 185.0,
                    "暂停后大范围切亮色 P 帧不得闪回旧暗色帧！实测 avg_y={avg_y:.1}"
                );
            } else if *ts == 6_000_000 {
                assert!(
                    (105.0..=145.0).contains(&avg_y),
                    "新 IDR 帧前必须清空 DPB，直接呈现中灰新画面！实测 avg_y={avg_y:.1}"
                );
            }
        }
        Ok(())
    }
}
