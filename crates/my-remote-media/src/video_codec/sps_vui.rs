//! H.264 SPS VUI 零重排延迟重写器（对标 Google WebRTC `SpsVuiRewriter` 与 Moonlight `gs_sps_fix`）
//!
//! 解决跨平台硬编硬解（尤其是 macOS `VideoToolbox` High Profile -> Windows `CMSH264DecoderMFT`）中，
//! 因硬件编码器产出的 SPS 缺少 `bitstream_restriction_flag = 1` / `max_num_reorder_frames = 0`，
//! 导致硬件解码器在内部 DPB（Decoded Picture Buffer）中扣留上一轮动态期的旧帧，并在数秒后新运动开始时
//! 将囤积的旧画面吐出到当前 `dirty_hints` 区域造成“局部闪回旧内容”的问题。
//!
//! 符合 ITU-T Rec. H.264 Section 7.3.2.1.1 & Annex E.1.1 / E.2.1：
//! - 完整保留原 SPS 的 Profile/Level、Chroma/ScalingMatrix、POC 类型、帧裁剪及 BT.709 色彩矩阵信息；
//! - 强制写入 `bitstream_restriction_flag = 1`、`max_num_reorder_frames = 0`、
//!   `max_dec_frame_buffering = max(max_num_ref_frames, 1)`，令硬件解码器严格 `1-in-1-out` 当帧即出。

use super::split_annex_b_nals;

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
    total_bits: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8], total_bits: usize) -> Self {
        Self {
            data,
            bit_pos: 0,
            total_bits,
        }
    }

    #[inline]
    fn read_bit(&mut self) -> Option<u32> {
        if self.bit_pos >= self.total_bits {
            return None;
        }
        let byte = self.data[self.bit_pos >> 3];
        let shift = 7 - (self.bit_pos & 7);
        self.bit_pos += 1;
        Some(((byte >> shift) & 1) as u32)
    }

    fn read_bits(&mut self, n: usize) -> Option<u32> {
        if n > 32 || self.bit_pos + n > self.total_bits {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..n {
            val = (val << 1) | self.read_bit()?;
        }
        Some(val)
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0usize;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        ((1u64 << leading_zeros) - 1 + u64::from(suffix))
            .try_into()
            .ok()
    }

    fn read_se(&mut self) -> Option<i32> {
        let code_num = self.read_ue()?;
        let abs = ((code_num as i64) + 1) / 2;
        let val = if (code_num & 1) != 0 { abs } else { -abs };
        val.try_into().ok()
    }

    fn copy_bits(&mut self, w: &mut BitWriter, n: usize) -> Option<u32> {
        let v = self.read_bits(n)?;
        w.write_bits(v, n);
        Some(v)
    }

    fn copy_ue(&mut self, w: &mut BitWriter) -> Option<u32> {
        let v = self.read_ue()?;
        w.write_ue(v);
        Some(v)
    }

    fn copy_se(&mut self, w: &mut BitWriter) -> Option<i32> {
        let v = self.read_se()?;
        w.write_se(v);
        Some(v)
    }
}

struct BitWriter {
    bytes: Vec<u8>,
    cur_byte: u8,
    used_bits: u8,
}

impl BitWriter {
    fn with_capacity(cap: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(cap),
            cur_byte: 0,
            used_bits: 0,
        }
    }

    #[inline]
    fn write_bit(&mut self, bit: u32) {
        self.cur_byte = (self.cur_byte << 1) | ((bit & 1) as u8);
        self.used_bits += 1;
        if self.used_bits == 8 {
            self.bytes.push(self.cur_byte);
            self.cur_byte = 0;
            self.used_bits = 0;
        }
    }

    fn write_bits(&mut self, val: u32, n: usize) {
        for i in (0..n).rev() {
            self.write_bit((val >> i) & 1);
        }
    }

    fn write_ue(&mut self, val: u32) {
        let code = u64::from(val) + 1;
        let bits = 64 - code.leading_zeros() as usize;
        let zeros = bits - 1;
        for _ in 0..zeros {
            self.write_bit(0);
        }
        for i in (0..bits).rev() {
            self.write_bit(((code >> i) & 1) as u32);
        }
    }

    fn write_se(&mut self, val: i32) {
        let abs = i64::from(val).unsigned_abs() as u32;
        let code_num = if val <= 0 {
            abs.saturating_mul(2)
        } else {
            abs.saturating_mul(2) - 1
        };
        self.write_ue(code_num);
    }

    fn finalize_rbsp(mut self) -> Vec<u8> {
        // rbsp_trailing_bits(): stop_one_bit (1) + alignment zero bits
        self.write_bit(1);
        while self.used_bits != 0 {
            self.write_bit(0);
        }
        self.bytes
    }
}

fn ebsp_to_rbsp_payload(ebsp: &[u8]) -> Option<(Vec<u8>, usize)> {
    let mut rbsp = Vec::with_capacity(ebsp.len());
    let mut zeros = 0usize;
    for &b in ebsp {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        if b == 0x00 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    // 定位 rbsp_stop_one_bit 计算精确有效载荷比特数
    for (idx, &b) in rbsp.iter().enumerate().rev() {
        if b != 0 {
            let tz = b.trailing_zeros() as usize; // 0..=7
            let bit_in_byte = 7 - tz;
            return Some((rbsp.clone(), idx * 8 + bit_in_byte));
        }
    }
    None
}

fn rbsp_to_ebsp_nal(nal_header: u8, rbsp_payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + rbsp_payload.len() + 8);
    out.push(nal_header);
    let mut zeros = 0usize;
    for &b in rbsp_payload {
        if zeros == 2 && b <= 0x03 {
            out.push(0x03);
            zeros = 0;
        }
        out.push(b);
        if b == 0x00 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    out
}

fn copy_hrd_parameters(r: &mut BitReader<'_>, w: &mut BitWriter) -> Option<()> {
    let cpb_cnt_minus1 = r.copy_ue(w)?;
    if cpb_cnt_minus1 > 31 {
        return None;
    }
    r.copy_bits(w, 8)?; // bit_rate_scale(4) + cpb_size_scale(4)
    for _ in 0..=cpb_cnt_minus1 {
        r.copy_ue(w)?; // bit_rate_value_minus1
        r.copy_ue(w)?; // cpb_size_value_minus1
        r.copy_bits(w, 1)?; // cbr_flag
    }
    r.copy_bits(w, 20)?; // initial_cpb_removal(5) + cpb_removal(5) + dpb_output(5) + time_offset(5)
    Some(())
}

/// 解析单个 H.264 SPS NAL 单元（首字节 `nal_unit_type == 7`），写入或覆写 VUI
/// `bitstream_restriction_flag = 1` + `max_num_reorder_frames = 0` + `max_dec_frame_buffering = max(max_num_ref_frames, 1)`。
pub fn rewrite_sps_nal_zero_latency(sps_nal: &[u8]) -> Option<Vec<u8>> {
    if sps_nal.len() < 4 || (sps_nal[0] & 0x1F) != 7 {
        return None;
    }
    let nal_header = sps_nal[0];
    let (rbsp, total_bits) = ebsp_to_rbsp_payload(&sps_nal[1..])?;
    let mut r = BitReader::new(&rbsp, total_bits);
    let mut w = BitWriter::with_capacity(rbsp.len() + 8);

    let profile_idc = r.copy_bits(&mut w, 8)?;
    r.copy_bits(&mut w, 8)?; // constraint_set0..5_flag + reserved_zero_2bits
    r.copy_bits(&mut w, 8)?; // level_idc
    r.copy_ue(&mut w)?; // seq_parameter_set_id

    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format_idc = r.copy_ue(&mut w)?;
        if chroma_format_idc == 3 {
            r.copy_bits(&mut w, 1)?; // separate_colour_plane_flag
        }
        r.copy_ue(&mut w)?; // bit_depth_luma_minus8
        r.copy_ue(&mut w)?; // bit_depth_chroma_minus8
        r.copy_bits(&mut w, 1)?; // qpprime_y_zero_transform_bypass_flag
        let seq_scaling_matrix_present = r.copy_bits(&mut w, 1)?;
        if seq_scaling_matrix_present == 1 {
            let list_count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..list_count {
                let list_present = r.copy_bits(&mut w, 1)?;
                if list_present == 1 {
                    let size_of_list = if i < 6 { 16 } else { 64 };
                    let mut last_scale: i64 = 8;
                    let mut next_scale: i64 = 8;
                    for _ in 0..size_of_list {
                        if next_scale != 0 {
                            let delta_scale = i64::from(r.copy_se(&mut w)?);
                            next_scale = (last_scale + delta_scale + 256).rem_euclid(256);
                        }
                        last_scale = if next_scale == 0 { last_scale } else { next_scale };
                    }
                }
            }
        }
    }

    r.copy_ue(&mut w)?; // log2_max_frame_num_minus4
    let pic_order_cnt_type = r.copy_ue(&mut w)?;
    if pic_order_cnt_type == 0 {
        r.copy_ue(&mut w)?; // log2_max_pic_order_cnt_lsb_minus4
    } else if pic_order_cnt_type == 1 {
        r.copy_bits(&mut w, 1)?; // delta_pic_order_always_zero_flag
        r.copy_se(&mut w)?; // offset_for_non_ref_pic
        r.copy_se(&mut w)?; // offset_for_top_to_bottom_field
        let num_ref_in_cycle = r.copy_ue(&mut w)?;
        if num_ref_in_cycle > 255 {
            return None;
        }
        for _ in 0..num_ref_in_cycle {
            r.copy_se(&mut w)?;
        }
    } else if pic_order_cnt_type != 2 {
        return None;
    }

    let max_num_ref_frames = r.copy_ue(&mut w)?;
    r.copy_bits(&mut w, 1)?; // gaps_in_frame_num_value_allowed_flag
    r.copy_ue(&mut w)?; // pic_width_in_mbs_minus1
    r.copy_ue(&mut w)?; // pic_height_in_map_units_minus1
    let frame_mbs_only_flag = r.copy_bits(&mut w, 1)?;
    if frame_mbs_only_flag == 0 {
        r.copy_bits(&mut w, 1)?; // mb_adaptive_frame_field_flag
    }
    r.copy_bits(&mut w, 1)?; // direct_8x8_inference_flag
    let frame_cropping_flag = r.copy_bits(&mut w, 1)?;
    if frame_cropping_flag == 1 {
        r.copy_ue(&mut w)?;
        r.copy_ue(&mut w)?;
        r.copy_ue(&mut w)?;
        r.copy_ue(&mut w)?;
    }

    let vui_present = r.read_bits(1)?;
    w.write_bits(1, 1); // vui_parameters_present_flag = 1

    let mut mv_over_pic_boundaries = 1u32;
    let mut max_bytes_per_pic_denom = 0u32;
    let mut max_bits_per_mb_denom = 0u32;
    let mut log2_max_mv_h = 16u32;
    let mut log2_max_mv_v = 16u32;

    if vui_present == 0 {
        // 8 个前置可选标志全部置 0（aspect_ratio, overscan, video_signal, chroma_loc, timing, nal_hrd, vcl_hrd, pic_struct）
        w.write_bits(0, 8);
    } else {
        if r.copy_bits(&mut w, 1)? == 1 {
            let aspect_idc = r.copy_bits(&mut w, 8)?;
            if aspect_idc == 255 {
                r.copy_bits(&mut w, 16)?;
                r.copy_bits(&mut w, 16)?;
            }
        }
        if r.copy_bits(&mut w, 1)? == 1 {
            r.copy_bits(&mut w, 1)?;
        }
        if r.copy_bits(&mut w, 1)? == 1 {
            r.copy_bits(&mut w, 4)?; // video_format(3) + video_full_range_flag(1)
            if r.copy_bits(&mut w, 1)? == 1 {
                r.copy_bits(&mut w, 24)?; // colour_primaries + transfer + matrix_coefficients
            }
        }
        if r.copy_bits(&mut w, 1)? == 1 {
            r.copy_ue(&mut w)?;
            r.copy_ue(&mut w)?;
        }
        if r.copy_bits(&mut w, 1)? == 1 {
            r.copy_bits(&mut w, 32)?;
            r.copy_bits(&mut w, 32)?;
            r.copy_bits(&mut w, 1)?;
        }
        let nal_hrd = r.copy_bits(&mut w, 1)?;
        if nal_hrd == 1 {
            copy_hrd_parameters(&mut r, &mut w)?;
        }
        let vcl_hrd = r.copy_bits(&mut w, 1)?;
        if vcl_hrd == 1 {
            copy_hrd_parameters(&mut r, &mut w)?;
        }
        if nal_hrd == 1 || vcl_hrd == 1 {
            r.copy_bits(&mut w, 1)?; // low_delay_hrd_flag
        }
        r.copy_bits(&mut w, 1)?; // pic_struct_present_flag

        let orig_restriction = r.read_bits(1)?;
        if orig_restriction == 1 {
            mv_over_pic_boundaries = r.read_bits(1)?;
            max_bytes_per_pic_denom = r.read_ue()?;
            max_bits_per_mb_denom = r.read_ue()?;
            log2_max_mv_h = r.read_ue()?;
            log2_max_mv_v = r.read_ue()?;
            let _orig_reorder = r.read_ue()?;
            let _orig_dec_buf = r.read_ue()?;
        }
    }

    // 写入零重排 DPB 约束（ITU-T H.264 E.2.1 要求 max_dec_frame_buffering >= max_num_ref_frames）
    w.write_bits(1, 1); // bitstream_restriction_flag = 1
    w.write_bits(mv_over_pic_boundaries, 1);
    w.write_ue(max_bytes_per_pic_denom);
    w.write_ue(max_bits_per_mb_denom);
    w.write_ue(log2_max_mv_h);
    w.write_ue(log2_max_mv_v);
    w.write_ue(0); // max_num_reorder_frames = 0（0 帧重排延迟，解码器立即吐帧）
    w.write_ue(max_num_ref_frames.max(1));

    Some(rbsp_to_ebsp_nal(nal_header, &w.finalize_rbsp()))
}

/// 若 Annex-B 访问单元包含 SPS（`nal_unit_type == 7`），将其重写为零延迟 VUI 码流；
/// 纯 P 帧（不含 SPS）O(1) 扫描起始码后零拷贝直接返回 `None`（调用方无需重分配）。
pub fn rewrite_annex_b_sps_zero_latency(annex_b: &[u8]) -> Option<Vec<u8>> {
    let nals = split_annex_b_nals(annex_b);
    if !nals.iter().any(|n| !n.is_empty() && (n[0] & 0x1F) == 7) {
        return None;
    }
    let mut out = Vec::with_capacity(annex_b.len() + 16);
    let mut modified = false;
    for nal in nals {
        if nal.is_empty() {
            continue;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        if (nal[0] & 0x1F) == 7 {
            if let Some(rewritten) = rewrite_sps_nal_zero_latency(nal) {
                if rewritten != nal {
                    modified = true;
                }
                out.extend_from_slice(&rewritten);
                continue;
            }
        }
        out.extend_from_slice(nal);
    }
    if modified {
        Some(out)
    } else {
        None
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// 将真实编码器产出的 Annex-B 码流中 SPS 的 `vui_parameters_present_flag` 置为 `0`，
    /// 模拟未附带 `bitstream_restriction_flag` / `max_num_reorder_frames=0` 的第三方硬件编码器（如裸 VideoToolbox）
    #[cfg(any(windows, target_os = "macos"))]
    pub(crate) fn strip_annex_b_sps_vui_for_test(annex_b: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(annex_b.len());
        for nal in split_annex_b_nals(annex_b) {
            if nal.is_empty() {
                continue;
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            if (nal[0] & 0x1F) == 7 {
                if let Some(stripped) = strip_sps_vui(nal) {
                    out.extend_from_slice(&stripped);
                    continue;
                }
            }
            out.extend_from_slice(nal);
        }
        out
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn strip_sps_vui(sps_nal: &[u8]) -> Option<Vec<u8>> {
        let nal_header = sps_nal[0];
        let (rbsp, total_bits) = ebsp_to_rbsp_payload(&sps_nal[1..])?;
        let mut r = BitReader::new(&rbsp, total_bits);
        let mut w = BitWriter::with_capacity(rbsp.len());

        let profile_idc = r.copy_bits(&mut w, 8)?;
        r.copy_bits(&mut w, 16)?;
        r.copy_ue(&mut w)?;
        if matches!(
            profile_idc,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
        ) {
            let chroma = r.copy_ue(&mut w)?;
            if chroma == 3 {
                r.copy_bits(&mut w, 1)?;
            }
            r.copy_ue(&mut w)?;
            r.copy_ue(&mut w)?;
            r.copy_bits(&mut w, 1)?;
            if r.copy_bits(&mut w, 1)? == 1 {
                let cnt = if chroma != 3 { 8 } else { 12 };
                for i in 0..cnt {
                    if r.copy_bits(&mut w, 1)? == 1 {
                        let sz = if i < 6 { 16 } else { 64 };
                        let mut last_s: i64 = 8;
                        let mut next_s: i64 = 8;
                        for _ in 0..sz {
                            if next_s != 0 {
                                let ds = i64::from(r.copy_se(&mut w)?);
                                next_s = (last_s + ds + 256).rem_euclid(256);
                            }
                            last_s = if next_s == 0 { last_s } else { next_s };
                        }
                    }
                }
            }
        }
        r.copy_ue(&mut w)?;
        let poc = r.copy_ue(&mut w)?;
        if poc == 0 {
            r.copy_ue(&mut w)?;
        } else if poc == 1 {
            r.copy_bits(&mut w, 1)?;
            r.copy_se(&mut w)?;
            r.copy_se(&mut w)?;
            let n = r.copy_ue(&mut w)?;
            for _ in 0..n {
                r.copy_se(&mut w)?;
            }
        }
        r.copy_ue(&mut w)?;
        r.copy_bits(&mut w, 1)?;
        r.copy_ue(&mut w)?;
        r.copy_ue(&mut w)?;
        if r.copy_bits(&mut w, 1)? == 0 {
            r.copy_bits(&mut w, 1)?;
        }
        r.copy_bits(&mut w, 1)?;
        if r.copy_bits(&mut w, 1)? == 1 {
            for _ in 0..4 {
                r.copy_ue(&mut w)?;
            }
        }
        let _ = r.read_bits(1)?;
        w.write_bits(0, 1); // 剥离全部 VUI，模拟无 bitstream_restriction_flag 约束的 SPS
        Some(rbsp_to_ebsp_nal(nal_header, &w.finalize_rbsp()))
    }

    /// 构造模拟 Apple VideoToolbox High Profile (profile_idc=100, level 5.1, pic_order_cnt_type=0,
    /// 含 BT.709 色彩矩阵但无 bitstream_restriction_flag) 的原始 SPS NAL
    pub(crate) fn build_mock_videotoolbox_high_profile_sps_without_restriction(
        max_num_ref_frames: u32,
    ) -> Vec<u8> {
        let mut w = BitWriter::with_capacity(32);
        w.write_bits(100, 8); // profile_idc = 100 (High)
        w.write_bits(0, 8); // constraint flags
        w.write_bits(51, 8); // level_idc = 5.1
        w.write_ue(0); // seq_parameter_set_id
        w.write_ue(1); // chroma_format_idc = 4:2:0
        w.write_ue(0); // bit_depth_luma_minus8
        w.write_ue(0); // bit_depth_chroma_minus8
        w.write_bits(0, 1); // qpprime_y_zero_transform_bypass_flag
        w.write_bits(0, 1); // seq_scaling_matrix_present_flag
        w.write_ue(4); // log2_max_frame_num_minus4
        w.write_ue(0); // pic_order_cnt_type = 0
        w.write_ue(4); // log2_max_pic_order_cnt_lsb_minus4
        w.write_ue(max_num_ref_frames); // max_num_ref_frames
        w.write_bits(0, 1); // gaps_in_frame_num_value_allowed_flag
        w.write_ue(159); // 2560px (160 MBs)
        w.write_ue(89); // 1440px (90 MBs)
        w.write_bits(1, 1); // frame_mbs_only_flag
        w.write_bits(1, 1); // direct_8x8_inference_flag
        w.write_bits(0, 1); // frame_cropping_flag
        w.write_bits(1, 1); // vui_parameters_present_flag = 1
        w.write_bits(0, 1); // aspect_ratio_info_present_flag
        w.write_bits(0, 1); // overscan_info_present_flag
        w.write_bits(1, 1); // video_signal_type_present_flag = 1
        w.write_bits(5, 3); // unspecified video_format
        w.write_bits(0, 1); // limited range
        w.write_bits(1, 1); // colour_description_present_flag = 1
        w.write_bits(1, 8); // BT.709 primaries
        w.write_bits(1, 8); // BT.709 transfer
        w.write_bits(1, 8); // BT.709 matrix
        w.write_bits(0, 1); // chroma_loc_info_present_flag
        w.write_bits(0, 1); // timing_info_present_flag
        w.write_bits(0, 1); // nal_hrd_parameters_present_flag
        w.write_bits(0, 1); // vcl_hrd_parameters_present_flag
        w.write_bits(0, 1); // pic_struct_present_flag
        w.write_bits(0, 1); // bitstream_restriction_flag = 0 (Apple VT 典型缺失!)
        rbsp_to_ebsp_nal(0x67, &w.finalize_rbsp())
    }

    #[test]
    fn rewrites_videotoolbox_high_profile_sps_with_zero_reorder_frames_idempotently() {
        let raw_sps = build_mock_videotoolbox_high_profile_sps_without_restriction(2);
        let rewritten = rewrite_sps_nal_zero_latency(&raw_sps).expect("SPS rewrite should succeed");
        assert_ne!(rewritten, raw_sps);

        // 二次重写必须完全幂等（已满足 max_num_reorder_frames=0, max_dec_frame_buffering=2）
        let mut annex_b = vec![0, 0, 0, 1];
        annex_b.extend_from_slice(&rewritten);
        annex_b.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]);
        assert!(
            rewrite_annex_b_sps_zero_latency(&annex_b).is_none(),
            "已是零延迟约束的 SPS 重写应幂等返回 None"
        );
    }

    #[test]
    fn ebsp_emulation_prevention_roundtrips_cleanly() {
        let payload = [0x64, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x03, 0x80];
        let ebsp = rbsp_to_ebsp_nal(0x67, &payload);
        assert!(ebsp.len() > payload.len() + 1);
        let (decoded, _bits) = ebsp_to_rbsp_payload(&ebsp[1..]).unwrap();
        assert_eq!(decoded, payload);
    }
}
