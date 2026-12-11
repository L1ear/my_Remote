//! 纯 Rust Windows `CF_DIB` / `CF_DIBV5` 编解码器（支持跨平台单元测试）。

use anyhow::{anyhow, ensure, Result};
use my_remote_proto::MAX_CLIPBOARD_IMAGE_RAW_BYTES;

/// 纯 Rust 解码 Windows `CF_DIB` / `CF_DIBV5` 内存块为紧凑 RGBA8（`width × height × 4`）。
pub(crate) fn decode_windows_dib_to_rgba(dib: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;
    const BI_ALPHABITFIELDS: u32 = 6;

    #[inline]
    fn read_u16_le(buf: &[u8], off: usize) -> u16 {
        u16::from_le_bytes([buf[off], buf[off + 1]])
    }
    #[inline]
    fn read_u32_le(buf: &[u8], off: usize) -> u32 {
        u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
    }
    #[inline]
    fn read_i32_le(buf: &[u8], off: usize) -> i32 {
        i32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
    }
    #[inline]
    fn extract_masked_u8(pixel: u32, mask: u32) -> u8 {
        if mask == 0 {
            return 0;
        }
        let shift = mask.trailing_zeros();
        let shifted = (pixel & mask) >> shift;
        let max_val = mask >> shift;
        if max_val == 0 {
            return 0;
        }
        if max_val == 0xFF {
            return shifted as u8;
        }
        ((shifted as u64 * 255 + (max_val as u64 / 2)) / (max_val as u64)) as u8
    }

    ensure!(dib.len() >= 40, "DIB 数据长度不足 ({} < 40)", dib.len());
    let header_size = read_u32_le(dib, 0) as usize;
    ensure!(
        header_size >= 40 && header_size <= dib.len(),
        "非法 DIB 头长度: {header_size} (总长 {})",
        dib.len()
    );
    let raw_width = read_i32_le(dib, 4);
    let raw_height = read_i32_le(dib, 8);
    ensure!(
        raw_width > 0 && raw_height != 0 && raw_height != i32::MIN,
        "非法 DIB 图像尺寸: {raw_width}×{raw_height}"
    );
    let width = raw_width as u32;
    let top_down = raw_height < 0;
    let height = raw_height.unsigned_abs();
    let out_bytes = (width as u64)
        .checked_mul(height as u64)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| anyhow!("DIB 图像尺寸溢出: {width}×{height}"))?;
    ensure!(
        out_bytes <= MAX_CLIPBOARD_IMAGE_RAW_BYTES,
        "DIB 图像超出大小上限 ({width}×{height}, {} MiB)",
        out_bytes / (1024 * 1024)
    );

    let bit_count = read_u16_le(dib, 14);
    let compression = read_u32_le(dib, 16);
    let clr_used = read_u32_le(dib, 32) as usize;
    ensure!(
        matches!(compression, BI_RGB | BI_BITFIELDS | BI_ALPHABITFIELDS),
        "暂不支持压缩 DIB 格式 (compression={compression}, bpp={bit_count})"
    );

    let (extra_mask_bytes, mut r_mask, mut g_mask, mut b_mask, mut a_mask) = if header_size == 40 {
        match compression {
            BI_BITFIELDS if matches!(bit_count, 16 | 32) => {
                ensure!(
                    dib.len() >= 52,
                    "BITMAPINFOHEADER BI_BITFIELDS 缺少 12 字节位掩码"
                );
                (
                    12usize,
                    read_u32_le(dib, 40),
                    read_u32_le(dib, 44),
                    read_u32_le(dib, 48),
                    0u32,
                )
            }
            BI_ALPHABITFIELDS if matches!(bit_count, 16 | 32) => {
                ensure!(
                    dib.len() >= 56,
                    "BITMAPINFOHEADER BI_ALPHABITFIELDS 缺少 16 字节位掩码"
                );
                (
                    16usize,
                    read_u32_le(dib, 40),
                    read_u32_le(dib, 44),
                    read_u32_le(dib, 48),
                    read_u32_le(dib, 52),
                )
            }
            _ => (0usize, 0u32, 0u32, 0u32, 0u32),
        }
    } else if header_size >= 52 {
        let rm = read_u32_le(dib, 40);
        let gm = read_u32_le(dib, 44);
        let bm = read_u32_le(dib, 48);
        let am = if header_size >= 56 {
            read_u32_le(dib, 52)
        } else {
            0
        };
        (0usize, rm, gm, bm, am)
    } else {
        (0usize, 0u32, 0u32, 0u32, 0u32)
    };

    let palette_entries = if bit_count <= 8 {
        if clr_used == 0 {
            1usize << bit_count
        } else {
            clr_used
        }
    } else {
        clr_used
    };
    let palette_offset = header_size
        .checked_add(extra_mask_bytes)
        .ok_or_else(|| anyhow!("DIB 调色板偏移溢出"))?;
    let palette_bytes = palette_entries
        .checked_mul(4)
        .ok_or_else(|| anyhow!("DIB 调色板长度溢出"))?;
    let pixel_offset = palette_offset
        .checked_add(palette_bytes)
        .ok_or_else(|| anyhow!("DIB 像素偏移溢出"))?;

    let bits_per_row = (width as usize)
        .checked_mul(bit_count as usize)
        .ok_or_else(|| anyhow!("DIB 行宽溢出"))?;
    let row_stride = bits_per_row
        .checked_add(31)
        .ok_or_else(|| anyhow!("DIB 行步长溢出"))?
        / 32
        * 4;
    let pixel_bytes = row_stride
        .checked_mul(height as usize)
        .ok_or_else(|| anyhow!("DIB 像素总长度溢出"))?;
    let pixel_end = pixel_offset
        .checked_add(pixel_bytes)
        .ok_or_else(|| anyhow!("DIB 像素结束偏移溢出"))?;
    ensure!(
        pixel_end <= dib.len(),
        "DIB 像素区越界 (offset={pixel_offset}, need={pixel_bytes}, total={}, hdr={header_size}, comp={compression}, bpp={bit_count})",
        dib.len()
    );

    let pixels = &dib[pixel_offset..pixel_end];
    let mut rgba = vec![0u8; out_bytes as usize];
    let w_usize = width as usize;
    let h_usize = height as usize;

    match bit_count {
        32 => {
            if compression == BI_RGB {
                let read_alpha = if header_size >= 56 { a_mask != 0 } else { true };
                let mut any_alpha_nonzero = false;
                let mut any_rgb_nonzero = false;
                for src_y in 0..h_usize {
                    let dst_y = if top_down { src_y } else { h_usize - 1 - src_y };
                    let src_row = &pixels[src_y * row_stride..src_y * row_stride + w_usize * 4];
                    let dst_row = &mut rgba[dst_y * w_usize * 4..(dst_y + 1) * w_usize * 4];
                    for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                        let r = s[2];
                        let g = s[1];
                        let b = s[0];
                        let a = if read_alpha { s[3] } else { 255 };
                        if a != 0 {
                            any_alpha_nonzero = true;
                        }
                        if (r | g | b) != 0 {
                            any_rgb_nonzero = true;
                        }
                        d[0] = r;
                        d[1] = g;
                        d[2] = b;
                        d[3] = a;
                    }
                }
                if read_alpha && !any_alpha_nonzero && (header_size < 56 || any_rgb_nonzero) {
                    for px in rgba.chunks_exact_mut(4) {
                        px[3] = 255;
                    }
                }
            } else {
                if r_mask == 0 && g_mask == 0 && b_mask == 0 {
                    r_mask = 0x00FF_0000;
                    g_mask = 0x0000_FF00;
                    b_mask = 0x0000_00FF;
                }
                let standard_bgra =
                    r_mask == 0x00FF_0000 && g_mask == 0x0000_FF00 && b_mask == 0x0000_00FF;
                let standard_alpha = a_mask == 0xFF00_0000;
                let has_alpha = a_mask != 0;
                let mut any_alpha_nonzero = false;
                let mut any_rgb_nonzero = false;

                for src_y in 0..h_usize {
                    let dst_y = if top_down { src_y } else { h_usize - 1 - src_y };
                    let src_row = &pixels[src_y * row_stride..src_y * row_stride + w_usize * 4];
                    let dst_row = &mut rgba[dst_y * w_usize * 4..(dst_y + 1) * w_usize * 4];
                    if standard_bgra && (a_mask == 0 || standard_alpha) {
                        for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                            let r = s[2];
                            let g = s[1];
                            let b = s[0];
                            let a = if has_alpha { s[3] } else { 255 };
                            if a != 0 {
                                any_alpha_nonzero = true;
                            }
                            if (r | g | b) != 0 {
                                any_rgb_nonzero = true;
                            }
                            d[0] = r;
                            d[1] = g;
                            d[2] = b;
                            d[3] = a;
                        }
                    } else {
                        for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                            let px = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                            let r = extract_masked_u8(px, r_mask);
                            let g = extract_masked_u8(px, g_mask);
                            let b = extract_masked_u8(px, b_mask);
                            let a = if has_alpha {
                                extract_masked_u8(px, a_mask)
                            } else {
                                255
                            };
                            if a != 0 {
                                any_alpha_nonzero = true;
                            }
                            if (r | g | b) != 0 {
                                any_rgb_nonzero = true;
                            }
                            d[0] = r;
                            d[1] = g;
                            d[2] = b;
                            d[3] = a;
                        }
                    }
                }
                if has_alpha && !any_alpha_nonzero && any_rgb_nonzero {
                    for px in rgba.chunks_exact_mut(4) {
                        px[3] = 255;
                    }
                }
            }
        }
        24 => {
            ensure!(compression == BI_RGB, "24bpp DIB 仅支持 BI_RGB");
            for src_y in 0..h_usize {
                let dst_y = if top_down { src_y } else { h_usize - 1 - src_y };
                let src_row = &pixels[src_y * row_stride..src_y * row_stride + w_usize * 3];
                let dst_row = &mut rgba[dst_y * w_usize * 4..(dst_y + 1) * w_usize * 4];
                for (s, d) in src_row.chunks_exact(3).zip(dst_row.chunks_exact_mut(4)) {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
        }
        16 => {
            if compression == BI_RGB || (r_mask == 0 && g_mask == 0 && b_mask == 0) {
                r_mask = 0x7C00;
                g_mask = 0x03E0;
                b_mask = 0x001F;
                a_mask = 0;
            }
            let has_alpha = a_mask != 0;
            let mut any_alpha_nonzero = false;
            let mut any_rgb_nonzero = false;
            for src_y in 0..h_usize {
                let dst_y = if top_down { src_y } else { h_usize - 1 - src_y };
                let src_row = &pixels[src_y * row_stride..src_y * row_stride + w_usize * 2];
                let dst_row = &mut rgba[dst_y * w_usize * 4..(dst_y + 1) * w_usize * 4];
                for (s, d) in src_row.chunks_exact(2).zip(dst_row.chunks_exact_mut(4)) {
                    let px = u16::from_le_bytes([s[0], s[1]]) as u32;
                    let r = extract_masked_u8(px, r_mask);
                    let g = extract_masked_u8(px, g_mask);
                    let b = extract_masked_u8(px, b_mask);
                    let a = if has_alpha {
                        extract_masked_u8(px, a_mask)
                    } else {
                        255
                    };
                    if a != 0 {
                        any_alpha_nonzero = true;
                    }
                    if (r | g | b) != 0 {
                        any_rgb_nonzero = true;
                    }
                    d[0] = r;
                    d[1] = g;
                    d[2] = b;
                    d[3] = a;
                }
            }
            if has_alpha && !any_alpha_nonzero && any_rgb_nonzero {
                for px in rgba.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }
        }
        8 => {
            ensure!(compression == BI_RGB, "8bpp DIB 仅支持 BI_RGB");
            let palette = &dib[palette_offset..palette_offset + palette_bytes];
            for src_y in 0..h_usize {
                let dst_y = if top_down { src_y } else { h_usize - 1 - src_y };
                let src_row = &pixels[src_y * row_stride..src_y * row_stride + w_usize];
                let dst_row = &mut rgba[dst_y * w_usize * 4..(dst_y + 1) * w_usize * 4];
                for (&idx, d) in src_row.iter().zip(dst_row.chunks_exact_mut(4)) {
                    let off = (idx as usize) * 4;
                    if off + 3 < palette.len() {
                        d[0] = palette[off + 2];
                        d[1] = palette[off + 1];
                        d[2] = palette[off];
                        d[3] = 255;
                    } else {
                        d[0] = 0;
                        d[1] = 0;
                        d[2] = 0;
                        d[3] = 255;
                    }
                }
            }
        }
        other => {
            return Err(anyhow!("暂不支持直接解码 {other}bpp DIB，需回退 GDI"));
        }
    }

    Ok((width, height, rgba))
}

/// 构造标准 124 字节 `BITMAPV5HEADER` (`BI_BITFIELDS` 32bpp 自底向上 BGRA) 内存块，用于写入 Windows `CF_DIBV5`
pub(crate) fn build_windows_dibv5_bytes(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| anyhow!("构建 DIBV5 尺寸溢出"))?;
    ensure!(
        width > 0 && height > 0 && rgba.len() == expected,
        "构建 DIBV5 参数非法: {width}×{height}, len={}",
        rgba.len()
    );
    let mut out = vec![0u8; 124 + expected];
    out[0..4].copy_from_slice(&124u32.to_le_bytes()); // bV5Size
    out[4..8].copy_from_slice(&(width as i32).to_le_bytes()); // bV5Width
    out[8..12].copy_from_slice(&(height as i32).to_le_bytes()); // bV5Height (bottom-up)
    out[12..14].copy_from_slice(&1u16.to_le_bytes()); // bV5Planes
    out[14..16].copy_from_slice(&32u16.to_le_bytes()); // bV5BitCount
    out[16..20].copy_from_slice(&3u32.to_le_bytes()); // bV5Compression = BI_BITFIELDS
    out[20..24].copy_from_slice(&(expected as u32).to_le_bytes()); // bV5SizeImage
    out[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // bV5RedMask
    out[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // bV5GreenMask
    out[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // bV5BlueMask
    out[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes()); // bV5AlphaMask
    out[56..60].copy_from_slice(&0x7352_4742u32.to_le_bytes()); // bV5CSType = LCS_sRGB
    out[108..112].copy_from_slice(&4u32.to_le_bytes()); // bV5Intent = LCS_GM_IMAGES

    let row_bytes = (width as usize) * 4;
    let h = height as usize;
    for y in 0..h {
        let src_row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        let dst_off = 124 + (h - 1 - y) * row_bytes;
        let dst_row = &mut out[dst_off..dst_off + row_bytes];
        for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            d[0] = s[2]; // B
            d[1] = s[1]; // G
            d[2] = s[0]; // R
            d[3] = s[3]; // A
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_dib_decoder_handles_32bpp_dibv5_bi_rgb_bitfields_24bpp_and_orientations() {
        let mut dibv5_bi_rgb = vec![0u8; 124 + 2 * 2 * 4];
        dibv5_bi_rgb[0..4].copy_from_slice(&124u32.to_le_bytes());
        dibv5_bi_rgb[4..8].copy_from_slice(&2i32.to_le_bytes());
        dibv5_bi_rgb[8..12].copy_from_slice(&2i32.to_le_bytes());
        dibv5_bi_rgb[12..14].copy_from_slice(&1u16.to_le_bytes());
        dibv5_bi_rgb[14..16].copy_from_slice(&32u16.to_le_bytes());
        dibv5_bi_rgb[16..20].copy_from_slice(&0u32.to_le_bytes());
        dibv5_bi_rgb[52..56].copy_from_slice(&0xFF00_0000u32.to_le_bytes());
        dibv5_bi_rgb[124..140].copy_from_slice(&[
            30, 20, 10, 128, 60, 50, 40, 255, 90, 80, 70, 255, 120, 110, 100, 0,
        ]);
        let (w, h, rgba) = decode_windows_dib_to_rgba(&dibv5_bi_rgb).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(
            rgba,
            vec![
                70, 80, 90, 255, 100, 110, 120, 0, 10, 20, 30, 128, 40, 50, 60, 255,
            ]
        );

        let mut dibv5_bgrx_topdown = dibv5_bi_rgb.clone();
        dibv5_bgrx_topdown[8..12].copy_from_slice(&(-2i32).to_le_bytes());
        dibv5_bgrx_topdown[124..140].copy_from_slice(&[
            3, 2, 1, 0, 6, 5, 4, 0, 9, 8, 7, 0, 12, 11, 10, 0,
        ]);
        let (w, h, rgba) = decode_windows_dib_to_rgba(&dibv5_bgrx_topdown).unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(
            rgba,
            vec![1, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255]
        );

        let orig = vec![
            255, 0, 128, 255, 10, 20, 30, 64, 40, 50, 60, 200, 70, 80, 90, 0,
        ];
        let built = build_windows_dibv5_bytes(2, 2, &orig).unwrap();
        assert_eq!(built.len(), 124 + 16);
        let (bw, bh, decoded) = decode_windows_dib_to_rgba(&built).unwrap();
        assert_eq!((bw, bh), (2, 2));
        assert_eq!(decoded, orig);

        let mut dib40_bf = vec![0u8; 40 + 12 + 2 * 4];
        dib40_bf[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib40_bf[4..8].copy_from_slice(&2i32.to_le_bytes());
        dib40_bf[8..12].copy_from_slice(&(-1i32).to_le_bytes());
        dib40_bf[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib40_bf[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib40_bf[16..20].copy_from_slice(&3u32.to_le_bytes());
        dib40_bf[40..44].copy_from_slice(&0x0000_00FFu32.to_le_bytes());
        dib40_bf[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes());
        dib40_bf[48..52].copy_from_slice(&0x00FF_0000u32.to_le_bytes());
        dib40_bf[52..60].copy_from_slice(&[11, 22, 33, 0, 44, 55, 66, 0]);
        let (w40, h40, rgba40) = decode_windows_dib_to_rgba(&dib40_bf).unwrap();
        assert_eq!((w40, h40), (2, 1));
        assert_eq!(rgba40, vec![11, 22, 33, 255, 44, 55, 66, 255]);

        let mut dib24 = vec![0u8; 40 + 12 * 2];
        dib24[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib24[4..8].copy_from_slice(&3i32.to_le_bytes());
        dib24[8..12].copy_from_slice(&2i32.to_le_bytes());
        dib24[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib24[14..16].copy_from_slice(&24u16.to_le_bytes());
        dib24[16..20].copy_from_slice(&0u32.to_le_bytes());
        dib24[40..52].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 0xAA, 0xBB, 0xCC]);
        dib24[52..64].copy_from_slice(&[10, 20, 30, 40, 50, 60, 70, 80, 90, 0xDD, 0xEE, 0xFF]);
        let (w24, h24, rgba24) = decode_windows_dib_to_rgba(&dib24).unwrap();
        assert_eq!((w24, h24), (3, 2));
        assert_eq!(
            rgba24,
            vec![
                30, 20, 10, 255, 60, 50, 40, 255, 90, 80, 70, 255, 3, 2, 1, 255, 6, 5, 4, 255, 9,
                8, 7, 255,
            ]
        );
    }
}
