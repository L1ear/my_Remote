//! macOS 原生 Apple VideoToolbox 硬件 H.264 编解码器（Apple Silicon 媒体引擎 + Intel QSV）
//!
//! 直接链接 macOS 系统框架 `VideoToolbox` / `CoreMedia` / `CoreVideo` / `CoreFoundation`，
//! 零第三方 C 依赖、免安装 FFmpeg，输出与 Windows MF / Linux 完全互通的标准 Annex-B H.264。

use super::{
    annex_b_contains_idr, bgra_to_nv12, compute_encode_dimensions, split_annex_b_nals,
    EncodedH264Frame, Nv12Frame, VideoDecoder, VideoEncoder, VideoEncoderConfig,
};
use anyhow::{ensure, Result};
use std::ffi::{c_char, c_void};
use std::ptr;
use std::sync::Mutex;

type OSStatus = i32;
type CFTypeRef = *const c_void;
type CFAllocatorRef = *const c_void;
type CFStringRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;
type CFArrayRef = *const c_void;
type CFNumberRef = *const c_void;
type CFBooleanRef = *const c_void;
type VTCompressionSessionRef = *mut c_void;
type VTDecompressionSessionRef = *mut c_void;
type CVPixelBufferPoolRef = *mut c_void;
type CVPixelBufferRef = *mut c_void;
type CVImageBufferRef = *mut c_void;
type CMSampleBufferRef = *mut c_void;
type CMBlockBufferRef = *mut c_void;
type CMFormatDescriptionRef = *const c_void;
type CMVideoFormatDescriptionRef = *const c_void;

const K_CV_PIXEL_FORMAT_420_NV12: u32 = 0x3432_3076; // '420v' (NV12 BT.709 Video Range)
const K_CM_VIDEO_CODEC_H264: u32 = 0x6176_6331; // 'avc1'
const K_CF_NUMBER_SINT32_TYPE: i32 = 3;
const K_CF_NUMBER_FLOAT32_TYPE: i32 = 5;
const K_CF_NUMBER_FLOAT64_TYPE: i32 = 6;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
/// 硬件 H.264 帧级最高允许量化参数上限（严禁大面积突变/缩放帧退化为 QP 42~51 粗糙 16×16 马赛克方框）
const MAX_ALLOWED_FRAME_QP: i32 = 30;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

impl CMTime {
    fn from_us(us: u64) -> Self {
        Self {
            value: us as i64,
            timescale: 1_000_000,
            flags: 1, // kCMTimeFlags_Valid
            epoch: 0,
        }
    }

    fn invalid() -> Self {
        Self {
            value: 0,
            timescale: 0,
            flags: 0,
            epoch: 0,
        }
    }
}

#[repr(C)]
struct VTDecompressionOutputCallbackRecord {
    decompression_output_callback: extern "C" fn(
        *mut c_void,
        *mut c_void,
        OSStatus,
        u32,
        CVImageBufferRef,
        CMTime,
        CMTime,
    ),
    decompression_output_ref_con: *mut c_void,
}

#[repr(C)]
struct CFDictionaryKeyCallBacks {
    _opaque: [usize; 6],
}

#[repr(C)]
struct CFDictionaryValueCallBacks {
    _opaque: [usize; 5],
}

#[repr(C)]
struct CFArrayCallBacks {
    _opaque: [usize; 5],
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFAllocatorNull: CFAllocatorRef;
    static kCFBooleanTrue: CFBooleanRef;
    static kCFBooleanFalse: CFBooleanRef;
    static kCFTypeDictionaryKeyCallBacks: CFDictionaryKeyCallBacks;
    static kCFTypeDictionaryValueCallBacks: CFDictionaryValueCallBacks;
    static kCFTypeArrayCallBacks: CFArrayCallBacks;

    fn CFRelease(cf: CFTypeRef);
    fn CFArrayCreate(
        allocator: CFAllocatorRef,
        values: *const *const c_void,
        num_values: isize,
        call_backs: *const CFArrayCallBacks,
    ) -> CFArrayRef;
    fn CFDictionaryCreateMutable(
        allocator: CFAllocatorRef,
        capacity: isize,
        key_callbacks: *const CFDictionaryKeyCallBacks,
        value_callbacks: *const CFDictionaryValueCallBacks,
    ) -> CFMutableDictionaryRef;
    fn CFDictionarySetValue(
        the_dict: CFMutableDictionaryRef,
        key: *const c_void,
        value: *const c_void,
    );
    fn CFNumberCreate(
        allocator: CFAllocatorRef,
        the_type: i32,
        value_ptr: *const c_void,
    ) -> CFNumberRef;
    fn CFStringCreateWithCString(
        allocator: CFAllocatorRef,
        c_str: *const c_char,
        encoding: u32,
    ) -> CFStringRef;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CFStringRef;
    static kCVImageBufferYCbCrMatrix_ITU_R_709_2: CFStringRef;

    fn CVPixelBufferPoolCreatePixelBuffer(
        allocator: CFAllocatorRef,
        pool: CVPixelBufferPoolRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> i32;
    fn CVPixelBufferCreate(
        allocator: CFAllocatorRef,
        width: usize,
        height: usize,
        pixel_format_type: u32,
        pixel_buffer_attributes: CFDictionaryRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> i32;
    fn CVPixelBufferLockBaseAddress(pixel_buffer: CVPixelBufferRef, lock_flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pixel_buffer: CVPixelBufferRef, unlock_flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddressOfPlane(
        pixel_buffer: CVPixelBufferRef,
        plane_index: usize,
    ) -> *mut u8;
    fn CVPixelBufferGetBytesPerRowOfPlane(
        pixel_buffer: CVPixelBufferRef,
        plane_index: usize,
    ) -> usize;
    fn CVPixelBufferGetWidth(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferGetHeight(pixel_buffer: CVPixelBufferRef) -> usize;
    fn CVPixelBufferRelease(texture: CVPixelBufferRef);
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMSampleBufferGetFormatDescription(sbuf: CMSampleBufferRef) -> CMFormatDescriptionRef;
    fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
    fn CMBlockBufferGetDataPointer(
        the_buffer: CMBlockBufferRef,
        offset: usize,
        length_at_offset_out: *mut usize,
        total_length_out: *mut usize,
        data_pointer_out: *mut *mut u8,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        video_desc: CMFormatDescriptionRef,
        parameter_set_index: usize,
        parameter_set_pointer_out: *mut *const u8,
        parameter_set_size_out: *mut usize,
        parameter_set_count_out: *mut usize,
        nal_unit_header_length_out: *mut i32,
    ) -> OSStatus;
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        format_description_out: *mut CMVideoFormatDescriptionRef,
    ) -> OSStatus;
    fn CMBlockBufferCreateWithMemoryBlock(
        structure_allocator: CFAllocatorRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CFAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CMBlockBufferRef,
    ) -> OSStatus;
    fn CMSampleBufferCreateReady(
        allocator: CFAllocatorRef,
        data_buffer: CMBlockBufferRef,
        format_description: CMFormatDescriptionRef,
        num_samples: isize,
        num_sample_timing_entries: isize,
        sample_timing_array: *const c_void,
        num_sample_size_entries: isize,
        sample_size_array: *const usize,
        sample_buffer_out: *mut CMSampleBufferRef,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_DataRateLimits: CFStringRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: CFStringRef;
    static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
    static kVTCompressionPropertyKey_YCbCrMatrix: CFStringRef;
    static kVTProfileLevel_H264_High_AutoLevel: CFStringRef;
    static kVTProfileLevel_H264_Main_AutoLevel: CFStringRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;

    fn VTCompressionSessionCreate(
        allocator: CFAllocatorRef,
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_specification: CFDictionaryRef,
        source_image_buffer_attributes: CFDictionaryRef,
        compressed_data_allocator: CFAllocatorRef,
        output_callback: extern "C" fn(*mut c_void, *mut c_void, OSStatus, u32, CMSampleBufferRef),
        output_callback_ref_con: *mut c_void,
        compression_session_out: *mut VTCompressionSessionRef,
    ) -> OSStatus;
    fn VTCompressionSessionGetPixelBufferPool(
        session: VTCompressionSessionRef,
    ) -> CVPixelBufferPoolRef;
    fn VTSessionSetProperty(
        session: *mut c_void,
        property_key: CFStringRef,
        property_value: CFTypeRef,
    ) -> OSStatus;
    fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> OSStatus;
    fn VTCompressionSessionEncodeFrame(
        session: VTCompressionSessionRef,
        image_buffer: CVImageBufferRef,
        presentation_time_stamp: CMTime,
        duration: CMTime,
        frame_properties: CFDictionaryRef,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTCompressionSessionCompleteFrames(
        session: VTCompressionSessionRef,
        complete_until_pts: CMTime,
    ) -> OSStatus;
    fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);

    fn VTDecompressionSessionCreate(
        allocator: CFAllocatorRef,
        video_format_description: CMVideoFormatDescriptionRef,
        video_decoder_specification: CFDictionaryRef,
        destination_image_buffer_attributes: CFDictionaryRef,
        output_callback: *const VTDecompressionOutputCallbackRecord,
        decompression_session_out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;
    fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample_buffer: CMSampleBufferRef,
        decode_flags: u32,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTDecompressionSessionWaitForAsynchronousFrames(
        session: VTDecompressionSessionRef,
    ) -> OSStatus;
    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
}

struct EncCallbackSlot {
    last_packet: Mutex<Option<Vec<u8>>>,
}

extern "C" fn vt_encode_callback(
    output_ref_con: *mut c_void,
    _source_frame_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    sample_buffer: CMSampleBufferRef,
) {
    if status != 0 || sample_buffer.is_null() || output_ref_con.is_null() {
        return;
    }
    unsafe {
        let slot = &*(output_ref_con as *const EncCallbackSlot);
        let mut annex_b = Vec::new();

        // 若关键帧，先写入 SPS / PPS 到 Annex-B 头部
        let fmt_desc = CMSampleBufferGetFormatDescription(sample_buffer);
        let mut nal_len_size = 4i32;
        if !fmt_desc.is_null() {
            let mut param_count = 0usize;
            let _ = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                fmt_desc,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut param_count,
                &mut nal_len_size,
            );
            for i in 0..param_count {
                let mut ptr_ps = ptr::null();
                let mut sz_ps = 0usize;
                if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                    fmt_desc,
                    i,
                    &mut ptr_ps,
                    &mut sz_ps,
                    ptr::null_mut(),
                    ptr::null_mut(),
                ) == 0
                    && !ptr_ps.is_null()
                    && sz_ps > 0
                {
                    let ps_slice = std::slice::from_raw_parts(ptr_ps, sz_ps);
                    annex_b.extend_from_slice(&[0, 0, 0, 1]);
                    if (ps_slice[0] & 0x1F) == 7 {
                        if let Some(rewritten) =
                            super::sps_vui::rewrite_sps_nal_zero_latency(ps_slice)
                        {
                            annex_b.extend_from_slice(&rewritten);
                        } else {
                            annex_b.extend_from_slice(ps_slice);
                        }
                    } else {
                        annex_b.extend_from_slice(ps_slice);
                    }
                }
            }
        }

        // 将 AVCC 长度前缀 NAL 转为标准 Annex-B
        let data_buf = CMSampleBufferGetDataBuffer(sample_buffer);
        if data_buf.is_null() {
            return;
        }
        let mut total_len = 0usize;
        let mut data_ptr = ptr::null_mut();
        if CMBlockBufferGetDataPointer(data_buf, 0, ptr::null_mut(), &mut total_len, &mut data_ptr)
            != 0
            || data_ptr.is_null()
        {
            return;
        }
        let avcc = std::slice::from_raw_parts(data_ptr, total_len);
        let hdr_len = (nal_len_size as usize).clamp(1, 4);
        let mut off = 0usize;
        while off + hdr_len <= avcc.len() {
            let mut nal_len = 0usize;
            for b in &avcc[off..off + hdr_len] {
                nal_len = (nal_len << 8) | (*b as usize);
            }
            off += hdr_len;
            if nal_len == 0 || off + nal_len > avcc.len() {
                break;
            }
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(&avcc[off..off + nal_len]);
            off += nal_len;
        }

        if !annex_b.is_empty() {
            *slot.last_packet.lock().unwrap() = Some(annex_b);
        }
    }
}

pub struct VtH264Encoder {
    session: VTCompressionSessionRef,
    slot: Box<EncCallbackSlot>,
    enc_w: u32,
    enc_h: u32,
    nv12_scratch: Vec<u8>,
    frame_index: u64,
}

unsafe impl Send for VtH264Encoder {}

impl VtH264Encoder {
    pub fn new(cfg: VideoEncoderConfig) -> Result<Self> {
        let (enc_w, enc_h) = compute_encode_dimensions(cfg.src_width, cfg.src_height);
        let mut slot = Box::new(EncCallbackSlot {
            last_packet: Mutex::new(None),
        });
        let slot_ptr = (&mut *slot as *mut EncCallbackSlot) as *mut c_void;
        let mut session: VTCompressionSessionRef = ptr::null_mut();

        unsafe {
            let src_attrs = CFDictionaryCreateMutable(
                ptr::null(),
                2,
                ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
                ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
            );
            let pix_fmt = K_CV_PIXEL_FORMAT_420_NV12 as i32;
            let pix_num = CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                (&pix_fmt as *const i32).cast(),
            );
            if !src_attrs.is_null() && !pix_num.is_null() {
                CFDictionarySetValue(src_attrs, kCVPixelBufferPixelFormatTypeKey, pix_num);
            }

            // 优先在创建会话时启用 Apple Silicon 专用低延迟硬件码控规范（EnableLowLatencyRateControl），
            // 若旧款机型不支持则平滑回退到默认硬件会话创建。
            let enc_spec = CFDictionaryCreateMutable(
                ptr::null(),
                1,
                ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
                ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
            );
            let ll_rc_key = CFStringCreateWithCString(
                ptr::null(),
                c"EnableLowLatencyRateControl".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            if !enc_spec.is_null() && !ll_rc_key.is_null() {
                CFDictionarySetValue(enc_spec, ll_rc_key, kCFBooleanTrue);
            }
            let mut status = VTCompressionSessionCreate(
                ptr::null(),
                enc_w as i32,
                enc_h as i32,
                K_CM_VIDEO_CODEC_H264,
                enc_spec as CFDictionaryRef,
                src_attrs as CFDictionaryRef,
                ptr::null(),
                vt_encode_callback,
                slot_ptr,
                &mut session,
            );
            if status != 0 || session.is_null() {
                session = ptr::null_mut();
                status = VTCompressionSessionCreate(
                    ptr::null(),
                    enc_w as i32,
                    enc_h as i32,
                    K_CM_VIDEO_CODEC_H264,
                    ptr::null(),
                    src_attrs as CFDictionaryRef,
                    ptr::null(),
                    vt_encode_callback,
                    slot_ptr,
                    &mut session,
                );
            }
            if !ll_rc_key.is_null() {
                CFRelease(ll_rc_key);
            }
            if !enc_spec.is_null() {
                CFRelease(enc_spec as CFTypeRef);
            }
            if !pix_num.is_null() {
                CFRelease(pix_num);
            }
            if !src_attrs.is_null() {
                CFRelease(src_attrs as CFTypeRef);
            }
            ensure!(
                status == 0 && !session.is_null(),
                "VideoToolbox VTCompressionSessionCreate 失败 (OSStatus={status})"
            );

            let _ = VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
            let _ = VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_AllowFrameReordering,
                kCFBooleanFalse,
            );
            // 强制锁死内部最大在途帧数为 1（Apple 文档规定 >= 1，1 代表 0 预读缓冲、1 进 1 出），彻底禁止编码器内部囤帧
            let delay_key = CFStringCreateWithCString(
                ptr::null(),
                c"MaxFrameDelayCount".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            if !delay_key.is_null() {
                let one_delay: i32 = 1;
                let one_num = CFNumberCreate(
                    ptr::null(),
                    K_CF_NUMBER_SINT32_TYPE,
                    (&one_delay as *const i32).cast(),
                );
                if !one_num.is_null() {
                    let _ = VTSessionSetProperty(session, delay_key, one_num);
                    CFRelease(one_num);
                }
                CFRelease(delay_key);
            }
            if VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_ProfileLevel,
                kVTProfileLevel_H264_High_AutoLevel,
            ) != 0
            {
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_ProfileLevel,
                    kVTProfileLevel_H264_Main_AutoLevel,
                );
            }
            let _ = VTSessionSetProperty(
                session,
                kVTCompressionPropertyKey_YCbCrMatrix,
                kCVImageBufferYCbCrMatrix_ITU_R_709_2,
            );

            let fps_i32 = cfg.max_fps.max(30) as i32;
            let fps_num = CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                (&fps_i32 as *const i32).cast(),
            );
            if !fps_num.is_null() {
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_ExpectedFrameRate,
                    fps_num,
                );
                CFRelease(fps_num);
            }

            // 桌面大面积切换 / Mission Control 缩放码控调优：
            // 1) AverageBitRate 给足高分屏动态码率预算（3.4K/4K 为 36 Mbps），静止时本就不调用硬编（0 bps）；
            // 2) DataRateLimits 放宽为 0.5s 滑动窗口 2.0× 突发上限（Float64 秒），避免 IDR 或整屏切页耗尽短窗额度后把后续 P 帧压碎；
            // 3) 动态设置 MaxAllowedFrameQP=30（macOS 12+ 原生支持，兼容 11.0 部署目标），严禁任何帧退化为 QP 42+ 的 16×16 马赛克方框。
            let br = cfg.bitrate_bps as i32;
            let br_num = CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                (&br as *const i32).cast(),
            );
            if !br_num.is_null() {
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_AverageBitRate,
                    br_num,
                );
                CFRelease(br_num);
            }
            let peak_bytes_in_win = (cfg.bitrate_bps / 8).max(512 * 1024) as i32;
            let win_sec: f64 = 0.5;
            let n_bytes = CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                (&peak_bytes_in_win as *const i32).cast(),
            );
            let n_sec = CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_FLOAT64_TYPE,
                (&win_sec as *const f64).cast(),
            );
            if !n_bytes.is_null() && !n_sec.is_null() {
                let vals = [n_bytes, n_sec];
                let arr = CFArrayCreate(
                    ptr::null(),
                    vals.as_ptr(),
                    2,
                    ptr::addr_of!(kCFTypeArrayCallBacks),
                );
                if !arr.is_null() {
                    let _ = VTSessionSetProperty(
                        session,
                        kVTCompressionPropertyKey_DataRateLimits,
                        arr,
                    );
                    CFRelease(arr);
                }
            }
            if !n_bytes.is_null() {
                CFRelease(n_bytes);
            }
            if !n_sec.is_null() {
                CFRelease(n_sec);
            }

            let max_qp_key = CFStringCreateWithCString(
                ptr::null(),
                c"MaxAllowedFrameQP".as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            );
            let max_qp_num = CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                (&MAX_ALLOWED_FRAME_QP as *const i32).cast(),
            );
            if !max_qp_key.is_null() && !max_qp_num.is_null() {
                let _ = VTSessionSetProperty(session, max_qp_key, max_qp_num);
            }
            if !max_qp_key.is_null() {
                CFRelease(max_qp_key);
            }
            if !max_qp_num.is_null() {
                CFRelease(max_qp_num);
            }

            let gop = cfg.gop_frames.max(60) as i32;
            let gop_num = CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT32_TYPE, (&gop as *const i32).cast());
            if !gop_num.is_null() {
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_MaxKeyFrameInterval,
                    gop_num,
                );
                CFRelease(gop_num);
            }
            let gop_dur = (gop as f32 / cfg.max_fps.max(1) as f32).max(10.0);
            let dur_num = CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_FLOAT32_TYPE,
                (&gop_dur as *const f32).cast(),
            );
            if !dur_num.is_null() {
                let _ = VTSessionSetProperty(
                    session,
                    kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration,
                    dur_num,
                );
                CFRelease(dur_num);
            }
            let _ = VTCompressionSessionPrepareToEncodeFrames(session);
        }

        tracing::info!(
            "已启用 macOS VideoToolbox 硬件 H.264 编码器 ({}×{}, quality={}, cap={:.1} Mbps, gop={})",
            enc_w,
            enc_h,
            cfg.quality,
            cfg.bitrate_bps as f64 / 1e6,
            cfg.gop_frames
        );

        Ok(Self {
            session,
            slot,
            enc_w,
            enc_h,
            nv12_scratch: Vec::new(),
            frame_index: 0,
        })
    }
}

impl Drop for VtH264Encoder {
    fn drop(&mut self) {
        unsafe {
            if !self.session.is_null() {
                VTCompressionSessionInvalidate(self.session);
                CFRelease(self.session as CFTypeRef);
            }
        }
    }
}

impl VideoEncoder for VtH264Encoder {
    fn backend_name(&self) -> String {
        "Apple VideoToolbox H.264 [HW]".to_string()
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
        self.frame_index += 1;

        unsafe {
            let mut pb: CVPixelBufferRef = ptr::null_mut();
            let pool = VTCompressionSessionGetPixelBufferPool(self.session);
            let mut rc = if !pool.is_null() {
                CVPixelBufferPoolCreatePixelBuffer(ptr::null(), pool, &mut pb)
            } else {
                -1
            };
            if rc != 0 || pb.is_null() {
                rc = CVPixelBufferCreate(
                    ptr::null(),
                    self.enc_w as usize,
                    self.enc_h as usize,
                    K_CV_PIXEL_FORMAT_420_NV12,
                    ptr::null(),
                    &mut pb,
                );
            }
            ensure!(rc == 0 && !pb.is_null(), "获取 CVPixelBuffer 失败 ({rc})");

            CVPixelBufferLockBaseAddress(pb, 0);
            let y_ptr = CVPixelBufferGetBaseAddressOfPlane(pb, 0);
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
            let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(pb, 1);
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
            let w = self.enc_w as usize;
            let h = self.enc_h as usize;

            for row in 0..h {
                ptr::copy_nonoverlapping(
                    self.nv12_scratch.as_ptr().add(row * w),
                    y_ptr.add(row * y_stride),
                    w,
                );
            }
            let uv_base = w * h;
            for row in 0..(h / 2) {
                ptr::copy_nonoverlapping(
                    self.nv12_scratch.as_ptr().add(uv_base + row * w),
                    uv_ptr.add(row * uv_stride),
                    w,
                );
            }
            CVPixelBufferUnlockBaseAddress(pb, 0);

            let props = if want_idr {
                let d = CFDictionaryCreateMutable(
                    ptr::null(),
                    1,
                    ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
                    ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
                );
                if !d.is_null() {
                    CFDictionarySetValue(
                        d,
                        kVTEncodeFrameOptionKey_ForceKeyFrame,
                        kCFBooleanTrue,
                    );
                }
                d
            } else {
                ptr::null_mut()
            };

            *self.slot.last_packet.lock().unwrap() = None;
            let pts = CMTime::from_us(timestamp_us);
            let status = VTCompressionSessionEncodeFrame(
                self.session,
                pb,
                pts,
                CMTime::invalid(),
                props as CFDictionaryRef,
                ptr::null_mut(),
                ptr::null_mut(),
            );
            if !props.is_null() {
                CFRelease(props as CFTypeRef);
            }
            CVPixelBufferRelease(pb);
            ensure!(status == 0, "VTCompressionSessionEncodeFrame 失败 ({status})");
            // 传入 CMTime::invalid() 强制同步排空全部在途帧，确保暂停前绝无尾帧残留于编码器内部
            let _ = VTCompressionSessionCompleteFrames(self.session, CMTime::invalid());
        }

        if let Some(annex_b) = self.slot.last_packet.lock().unwrap().take() {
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

struct DecCallbackSlot {
    last_frame: Mutex<Option<Nv12Frame>>,
}

extern "C" fn vt_decode_callback(
    ref_con: *mut c_void,
    _src_ref: *mut c_void,
    status: OSStatus,
    _flags: u32,
    image_buffer: CVImageBufferRef,
    _pts: CMTime,
    _dur: CMTime,
) {
    if status != 0 || image_buffer.is_null() || ref_con.is_null() {
        return;
    }
    unsafe {
        let slot = &*(ref_con as *const DecCallbackSlot);
        CVPixelBufferLockBaseAddress(image_buffer, 1); // read-only
        let w = CVPixelBufferGetWidth(image_buffer);
        let h = CVPixelBufferGetHeight(image_buffer);
        let y_ptr = CVPixelBufferGetBaseAddressOfPlane(image_buffer, 0);
        let y_stride = CVPixelBufferGetBytesPerRowOfPlane(image_buffer, 0);
        let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(image_buffer, 1);
        let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(image_buffer, 1);

        if w > 0 && h > 0 && !y_ptr.is_null() && !uv_ptr.is_null() {
            let mut y_plane = vec![0u8; w * h];
            for row in 0..h {
                ptr::copy_nonoverlapping(
                    y_ptr.add(row * y_stride),
                    y_plane.as_mut_ptr().add(row * w),
                    w,
                );
            }
            let uv_h = h / 2;
            let mut uv_plane = vec![0u8; w * uv_h];
            for row in 0..uv_h {
                ptr::copy_nonoverlapping(
                    uv_ptr.add(row * uv_stride),
                    uv_plane.as_mut_ptr().add(row * w),
                    w,
                );
            }
            *slot.last_frame.lock().unwrap() = Some(Nv12Frame {
                width: w as u32,
                height: h as u32,
                y_stride: w as u32,
                uv_stride: w as u32,
                y_plane,
                uv_plane,
            });
        }
        CVPixelBufferUnlockBaseAddress(image_buffer, 1);
    }
}

pub struct VtH264Decoder {
    session: VTDecompressionSessionRef,
    fmt_desc: CMVideoFormatDescriptionRef,
    sps: Vec<u8>,
    pps: Vec<u8>,
    target_w: u32,
    target_h: u32,
    slot: Box<DecCallbackSlot>,
}

unsafe impl Send for VtH264Decoder {}

impl VtH264Decoder {
    pub fn new() -> Result<Self> {
        Ok(Self {
            session: ptr::null_mut(),
            fmt_desc: ptr::null(),
            sps: Vec::new(),
            pps: Vec::new(),
            target_w: 0,
            target_h: 0,
            slot: Box::new(DecCallbackSlot {
                last_frame: Mutex::new(None),
            }),
        })
    }

    fn rebuild_session(&mut self) -> Result<()> {
        unsafe {
            if !self.session.is_null() {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session as CFTypeRef);
                self.session = ptr::null_mut();
            }
            if !self.fmt_desc.is_null() {
                CFRelease(self.fmt_desc);
                self.fmt_desc = ptr::null();
            }

            let ptrs = [self.sps.as_ptr(), self.pps.as_ptr()];
            let sizes = [self.sps.len(), self.pps.len()];
            let st = CMVideoFormatDescriptionCreateFromH264ParameterSets(
                ptr::null(),
                2,
                ptrs.as_ptr(),
                sizes.as_ptr(),
                4,
                &mut self.fmt_desc,
            );
            ensure!(
                st == 0 && !self.fmt_desc.is_null(),
                "CMVideoFormatDescriptionCreateFromH264ParameterSets 失败 ({st})"
            );

            let dst_attrs = CFDictionaryCreateMutable(
                ptr::null(),
                1,
                ptr::addr_of!(kCFTypeDictionaryKeyCallBacks),
                ptr::addr_of!(kCFTypeDictionaryValueCallBacks),
            );
            let pix_fmt = K_CV_PIXEL_FORMAT_420_NV12 as i32;
            let num = CFNumberCreate(
                ptr::null(),
                K_CF_NUMBER_SINT32_TYPE,
                (&pix_fmt as *const i32).cast(),
            );
            if !dst_attrs.is_null() && !num.is_null() {
                CFDictionarySetValue(dst_attrs, kCVPixelBufferPixelFormatTypeKey, num);
            }

            let cb = VTDecompressionOutputCallbackRecord {
                decompression_output_callback: vt_decode_callback,
                decompression_output_ref_con: (&mut *self.slot as *mut DecCallbackSlot) as *mut c_void,
            };
            let st2 = VTDecompressionSessionCreate(
                ptr::null(),
                self.fmt_desc,
                ptr::null(),
                dst_attrs as CFDictionaryRef,
                &cb,
                &mut self.session,
            );
            if !num.is_null() {
                CFRelease(num);
            }
            if !dst_attrs.is_null() {
                CFRelease(dst_attrs as CFTypeRef);
            }
            ensure!(
                st2 == 0 && !self.session.is_null(),
                "VTDecompressionSessionCreate 失败 ({st2})"
            );
        }
        Ok(())
    }
}

impl Drop for VtH264Decoder {
    fn drop(&mut self) {
        unsafe {
            if !self.session.is_null() {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session as CFTypeRef);
            }
            if !self.fmt_desc.is_null() {
                CFRelease(self.fmt_desc);
            }
        }
    }
}

impl VideoDecoder for VtH264Decoder {
    fn backend_name(&self) -> String {
        "Apple VideoToolbox H.264 [HW]".to_string()
    }

    fn configure_dimensions(&mut self, width: u32, height: u32) -> Result<()> {
        if width >= 2 && height >= 2 {
            self.target_w = width & !1;
            self.target_h = height & !1;
        }
        Ok(())
    }

    fn decode(&mut self, annex_b: &[u8], _timestamp_us: u64) -> Result<Option<Nv12Frame>> {
        let nals = split_annex_b_nals(annex_b);
        let mut sps_changed = false;
        let mut avcc = Vec::with_capacity(annex_b.len() + 16);

        for nal in nals {
            if nal.is_empty() {
                continue;
            }
            match nal[0] & 0x1F {
                7 => {
                    let normalized = super::sps_vui::rewrite_sps_nal_zero_latency(nal)
                        .unwrap_or_else(|| nal.to_vec());
                    if self.sps != normalized {
                        self.sps = normalized;
                        sps_changed = true;
                    }
                }
                8 => {
                    if self.pps != nal {
                        self.pps = nal.to_vec();
                        sps_changed = true;
                    }
                }
                1 | 5 => {
                    avcc.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                    avcc.extend_from_slice(nal);
                }
                _ => {}
            }
        }

        if (sps_changed || self.session.is_null()) && !self.sps.is_empty() && !self.pps.is_empty() {
            self.rebuild_session()?;
        }
        if self.session.is_null() || avcc.is_empty() {
            return Ok(None);
        }

        unsafe {
            let mut block_buf: CMBlockBufferRef = ptr::null_mut();
            let st1 = CMBlockBufferCreateWithMemoryBlock(
                ptr::null(),
                avcc.as_mut_ptr().cast(),
                avcc.len(),
                kCFAllocatorNull,
                ptr::null(),
                0,
                avcc.len(),
                0,
                &mut block_buf,
            );
            ensure!(st1 == 0 && !block_buf.is_null(), "CMBlockBufferCreate 失败 ({st1})");
            let sample_size = avcc.len();
            let mut sbuf: CMSampleBufferRef = ptr::null_mut();
            let st2 = CMSampleBufferCreateReady(
                ptr::null(),
                block_buf,
                self.fmt_desc,
                1,
                0,
                ptr::null(),
                1,
                &sample_size,
                &mut sbuf,
            );
            ensure!(st2 == 0 && !sbuf.is_null(), "CMSampleBufferCreateReady 失败 ({st2})");

            *self.slot.last_frame.lock().unwrap() = None;
            let st3 = VTDecompressionSessionDecodeFrame(
                self.session,
                sbuf,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
            );
            let _ = VTDecompressionSessionWaitForAsynchronousFrames(self.session);
            CFRelease(sbuf as CFTypeRef);
            CFRelease(block_buf as CFTypeRef);
            ensure!(st3 == 0, "VTDecompressionSessionDecodeFrame 失败 ({st3})");
        }

        let mut decoded = self.slot.last_frame.lock().unwrap().take();
        if let Some(frame) = &mut decoded {
            if self.target_w >= 2
                && self.target_h >= 2
                && (frame.width > self.target_w || frame.height > self.target_h)
            {
                let cw = frame.width.min(self.target_w) as usize;
                let ch = frame.height.min(self.target_h) as usize;
                let old_stride = frame.y_stride as usize;
                let mut new_y = vec![0u8; cw * ch];
                for r in 0..ch {
                    new_y[r * cw..(r + 1) * cw]
                        .copy_from_slice(&frame.y_plane[r * old_stride..r * old_stride + cw]);
                }
                let uv_rows = ch / 2;
                let old_uv_stride = frame.uv_stride as usize;
                let mut new_uv = vec![0u8; cw * uv_rows];
                for r in 0..uv_rows {
                    new_uv[r * cw..(r + 1) * cw]
                        .copy_from_slice(&frame.uv_plane[r * old_uv_stride..r * old_uv_stride + cw]);
                }
                frame.width = cw as u32;
                frame.height = ch as u32;
                frame.y_stride = cw as u32;
                frame.uv_stride = cw as u32;
                frame.y_plane = new_y;
                frame.uv_plane = new_uv;
            }
        }
        Ok(decoded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 串行化 3.4K Retina VideoToolbox 测试会话，避免在 GitHub Actions 3-vCPU 虚拟化 Runner
    /// Debug 模式下多路 RealTime 编码会话并发抢占导致码控偶发降阶抖动。
    static VT_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn macos_vt_retina_3420x2214_roundtrip_aligns_exact_dimensions() -> Result<()> {
        let _guard = VT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (w, h) = (3420u32, 2214u32);
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            let is_line = (y % 20) >= 6 && (y % 20) <= 14;
            for x in 0..w {
                let off = ((y * w + x) * 4) as usize;
                let v = if is_line && (x % 6) < 3 { 232 } else { 28 };
                bgra[off] = v;
                bgra[off + 1] = v;
                bgra[off + 2] = v;
                bgra[off + 3] = 255;
            }
        }
        let cfg = VideoEncoderConfig::for_display(w, h);
        let mut enc = VtH264Encoder::new(cfg)?;
        assert_eq!(enc.encode_dimensions(), (w, h));
        let mut dec = VtH264Decoder::new()?;
        dec.configure_dimensions(w, h)?;

        let pkt = enc
            .encode_bgra(&bgra, w, h, 0, true)?
            .expect("VideoToolbox IDR packet");
        assert!(pkt.is_keyframe);
        // 有滑动窗口 DataRateLimits 约束后，全屏满幅细密条纹极限图案单帧 IDR 也受控不失控（对比未受控前 ~1.9MB+）
        assert!(
            pkt.annex_b.len() < 1500 * 1024,
            "IDR 过大可能造成 QUIC 突发阻塞: {} KB",
            pkt.annex_b.len() / 1024
        );
        let nv12 = dec
            .decode(&pkt.annex_b, 0)?
            .expect("VideoToolbox decoded NV12 frame");
        assert_eq!((nv12.width, nv12.height), (w, h));

        // 紧跟编码静态/微动 P 帧：第 1 帧允许硬编利用富余码率进一步收敛首帧极限条纹残差，第 2 帧即降至轻量体积
        let pkt_p = enc
            .encode_bgra(&bgra, w, h, 16_667, false)?
            .expect("VideoToolbox P packet");
        assert!(!pkt_p.is_keyframe);
        assert!(
            pkt_p.annex_b.len() < 320 * 1024,
            "P1 size={} KB",
            pkt_p.annex_b.len() / 1024
        );
        let nv12_p = dec
            .decode(&pkt_p.annex_b, 16_667)?
            .expect("VideoToolbox decoded P frame");
        assert_eq!((nv12_p.width, nv12_p.height), (w, h));

        let pkt_p2 = enc
            .encode_bgra(&bgra, w, h, 33_333, false)?
            .expect("VideoToolbox P2 packet");
        assert!(
            pkt_p2.annex_b.len() < 96 * 1024,
            "P2 converged size={} KB",
            pkt_p2.annex_b.len() / 1024
        );
        Ok(())
    }

    #[test]
    fn macos_vt_retina_large_scene_change_stays_high_psnr_without_macroblock_collapse() -> Result<()> {
        let _guard = VT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (w, h) = (3420u32, 2214u32);
        let make_ui_screen = |light_theme: bool, scroll_y: u32| -> Vec<u8> {
            let mut buf = vec![0u8; (w * h * 4) as usize];
            for y in 0..h {
                let sy = y + scroll_y;
                let in_line = (sy % 26) >= 6 && (sy % 26) <= 19;
                for x in 0..w {
                    let off = ((y * w + x) * 4) as usize;
                    let glyph = x > 280
                        && x < 3100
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

        // 先在会话创建前完成 3 帧 7.57MP 测试缓冲合成，避免 Debug 模式下耗时合成触发 RealTime 编码器饥饿降质
        let dark_0 = make_ui_screen(false, 0);
        let light_0 = make_ui_screen(true, 0);
        let light_scroll = make_ui_screen(true, 48);

        let mut enc = VtH264Encoder::new(VideoEncoderConfig::for_display(w, h))?;
        let mut dec = VtH264Decoder::new()?;
        dec.configure_dimensions(w, h)?;

        let f0 = enc.encode_bgra(&dark_0, w, h, 0, true)?.expect("F0 IDR");
        let _ = dec.decode(&f0.annex_b, 0)?.expect("F0 decode");

        // 紧随 IDR 之后发生整屏深色->浅色大幅切换（P 帧极限压力测试）
        let f1 = enc
            .encode_bgra(&light_0, w, h, 33_333, false)?
            .expect("F1 scene switch P-frame must not drop");
        let dec_f1 = dec.decode(&f1.annex_b, 33_333)?.expect("F1 decode");

        let f2 = enc
            .encode_bgra(&light_scroll, w, h, 66_667, false)?
            .expect("F2 scroll P-frame must not drop");
        let dec_f2 = dec.decode(&f2.annex_b, 66_667)?.expect("F2 decode");

        let mut ref_nv12 = Vec::new();
        for (src_bgra, decoded, label) in [(&light_0, &dec_f1, "scene_switch"), (&light_scroll, &dec_f2, "scroll")] {
            bgra_to_nv12(src_bgra, w, h, w, h, &mut ref_nv12);
            let y_len = (w * h) as usize;
            let sse: f64 = ref_nv12[..y_len]
                .iter()
                .zip(&decoded.y_plane[..y_len])
                .map(|(&a, &b)| {
                    let d = (a as f64) - (b as f64);
                    d * d
                })
                .sum();
            let mse = sse / (y_len as f64);
            let psnr = if mse <= 1e-9 {
                99.0
            } else {
                10.0 * (255.0f64 * 255.0 / mse).log10()
            };
            assert!(
                psnr >= 30.0,
                "Retina 大范围变化 ({label}) Y-PSNR 过低会出现 16×16 宏块方框: {psnr:.2} dB"
            );
        }
        Ok(())
    }

    #[test]
    fn macos_vt_decoder_never_flashes_back_old_frame_across_paused_episodes() -> Result<()> {
        let _guard = VT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (w, h) = (640u32, 360u32);
        let solid_bgra = |luma: u8| -> Vec<u8> {
            let mut b = vec![0u8; (w * h * 4) as usize];
            for px in b.chunks_exact_mut(4) {
                px[0] = luma;
                px[1] = luma;
                px[2] = luma;
                px[3] = 255;
            }
            b
        };
        let dark = solid_bgra(24);
        let mid = solid_bgra(112);
        let bright = solid_bgra(232);

        let mut enc = VtH264Encoder::new(VideoEncoderConfig::for_display(w, h))?;
        let mut dec = VtH264Decoder::new()?;
        dec.configure_dimensions(w, h)?;

        let p0 = enc.encode_bgra(&dark, w, h, 0, true)?.expect("P0 IDR");
        let p1 = enc.encode_bgra(&mid, w, h, 16_667, false)?.expect("P1 P-frame");
        let _ = dec.decode(&p0.annex_b, 0)?.expect("decode P0");
        let d1 = dec.decode(&p1.annex_b, 16_667)?.expect("decode P1");
        let avg_y1: f64 =
            d1.y_plane.iter().map(|&v| v as f64).sum::<f64>() / (d1.y_plane.len() as f64);
        assert!(avg_y1 > 85.0 && avg_y1 < 140.0, "unexpected mid Y={avg_y1:.1}");

        // 模拟静止暂停后唤醒切至全新高亮画面并剥离原始 VUI，验证解码侧零重排重写依然 1 进 1 出绝不闪回旧帧
        let p2_raw = enc.encode_bgra(&bright, w, h, 800_000, true)?.expect("P2 wake IDR");
        let stripped = crate::video_codec::sps_vui::tests::strip_annex_b_sps_vui_for_test(&p2_raw.annex_b);
        let d2 = dec.decode(&stripped, 800_000)?.expect("decode P2 immediately");
        let avg_y2: f64 =
            d2.y_plane.iter().map(|&v| v as f64).sum::<f64>() / (d2.y_plane.len() as f64);
        assert!(
            avg_y2 > 195.0,
            "唤醒后首包必须直接输出新帧 (expected >195, got {avg_y2:.1})，严禁闪回旧帧！"
        );
        Ok(())
    }
}
