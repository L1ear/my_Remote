//! Fast BT.709 Limited-Range YUV_420_888 -> ARGB_8888 conversion for Android MediaCodec output.
//!
//! Supports arbitrary Android `Image.Plane` row strides & pixel strides (both I420 pixelStride=1
//! and NV12/NV21 pixelStride=2), optional 2x/arbitrary upscaling (e.g. 5K->2K encoded streams),
//! and selective dirty-rect blitting so static 4:4:4 lossless regions stay untouched.

#[inline(always)]
fn yuv709_to_argb(y_raw: u8, u_raw: u8, v_raw: u8) -> i32 {
    // Inverse of my_remote_media::video_codec BT.709 limited-range matrix
    let c = (y_raw as i32 - 16).max(0);
    let d = u_raw as i32 - 128;
    let e = v_raw as i32 - 128;

    let y_term = 298 * c + 128;
    let r = ((y_term + 459 * e) >> 8).clamp(0, 255);
    let g = ((y_term - 55 * d - 136 * e) >> 8).clamp(0, 255);
    let b = ((y_term + 541 * d) >> 8).clamp(0, 255);

    // Android Bitmap.Config.ARGB_8888 int[] packs 0xAARRGGBB
    (0xFF << 24) | (r << 16) | (g << 8) | b
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn blit_yuv420_to_argb(
    y_plane: &[u8],
    y_row_stride: usize,
    u_plane: &[u8],
    v_plane: &[u8],
    uv_row_stride: usize,
    uv_pixel_stride: usize,
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    dirty_rects: &[i32],
    out_argb: &mut [i32],
) -> bool {
    if src_w == 0
        || src_h == 0
        || dst_w == 0
        || dst_h == 0
        || uv_pixel_stride == 0
        || out_argb.len() < dst_w.saturating_mul(dst_h)
    {
        return false;
    }

    let uv_w = src_w.div_ceil(2);
    let uv_h = src_h.div_ceil(2);
    let min_y_len = (src_h - 1).saturating_mul(y_row_stride) + src_w;
    let min_uv_len = (uv_h - 1).saturating_mul(uv_row_stride)
        + (uv_w - 1).saturating_mul(uv_pixel_stride)
        + 1;
    if y_plane.len() < min_y_len || u_plane.len() < min_uv_len || v_plane.len() < min_uv_len {
        return false;
    }

    let blit_rect = |rx: usize, ry: usize, rw: usize, rh: usize, dst: &mut [i32]| {
        let x_end = rx.saturating_add(rw).min(dst_w);
        let y_end = ry.saturating_add(rh).min(dst_h);
        if rx >= x_end || ry >= y_end {
            return;
        }
        let exact_1x = src_w == dst_w && src_h == dst_h;
        for dy in ry..y_end {
            let sy = if exact_1x {
                dy
            } else {
                (dy * src_h / dst_h).min(src_h - 1)
            };
            let y_row = sy * y_row_stride;
            let uv_row = (sy >> 1) * uv_row_stride;
            let dst_row = dy * dst_w;

            if exact_1x {
                for dx in rx..x_end {
                    let y_val = y_plane[y_row + dx];
                    let uv_idx = uv_row + (dx >> 1) * uv_pixel_stride;
                    dst[dst_row + dx] = yuv709_to_argb(y_val, u_plane[uv_idx], v_plane[uv_idx]);
                }
            } else {
                for dx in rx..x_end {
                    let sx = (dx * src_w / dst_w).min(src_w - 1);
                    let y_val = y_plane[y_row + sx];
                    let uv_idx = uv_row + (sx >> 1) * uv_pixel_stride;
                    dst[dst_row + dx] = yuv709_to_argb(y_val, u_plane[uv_idx], v_plane[uv_idx]);
                }
            }
        }
    };

    if dirty_rects.len() >= 4 && dirty_rects.len() % 4 == 0 {
        for rect in dirty_rects.chunks_exact(4) {
            if rect[0] >= 0 && rect[1] >= 0 && rect[2] > 0 && rect[3] > 0 {
                blit_rect(
                    rect[0] as usize,
                    rect[1] as usize,
                    rect[2] as usize,
                    rect[3] as usize,
                    out_argb,
                );
            }
        }
    } else {
        blit_rect(0, 0, dst_w, dst_h, out_argb);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_neutral_gray_and_respects_dirty_rects() {
        let w = 4;
        let h = 4;
        let y_plane = vec![126u8; w * h];
        // Interleaved NV12 (pixelStride=2)
        let uv_interleaved = vec![128u8; w * (h / 2)];
        let mut out = vec![0x11223344i32; w * h];

        assert!(blit_yuv420_to_argb(
            &y_plane,
            w,
            &uv_interleaved,
            &uv_interleaved[1..],
            w,
            2,
            w,
            h,
            w,
            h,
            &[0, 0, 2, 2],
            &mut out,
        ));
        // Top-left 2x2 updated to neutral gray (~128)
        let px = out[0] as u32;
        assert_eq!(px >> 24, 0xFF);
        let r = (px >> 16) & 0xFF;
        let g = (px >> 8) & 0xFF;
        let b = px & 0xFF;
        assert!((126..=130).contains(&r));
        assert!((126..=130).contains(&g));
        assert!((126..=130).contains(&b));
        // Outside dirty rect preserved untouched
        assert_eq!(out[w * 3 + 3], 0x11223344i32);
    }
}
