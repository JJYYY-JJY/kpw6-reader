//! Compressed image → 8-bit grayscale. JPEG via zune-jpeg (Luma output skips chroma IDCT and
//! upsampling), WebP via image-webp (lossy files: Y plane straight from the VP8 frame).

use std::io::Cursor;

use image_webp::vp8::Vp8Decoder;
use image_webp::WebPDecoder;
use zune_jpeg::zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
use zune_jpeg::JpegDecoder;

use super::pipeline::Gray;

const MAX_DIM: usize = 16384;
/// ~40 Mpx: a 40 MB Luma buffer plus crop/resample copies stays well inside the ~370 MB that is
/// free on a 1 GB, swapless PW6 with the framework still running.
const MAX_PIXELS: u64 = 40 << 20;

fn check_size(kind: &str, w: u64, h: u64) -> Result<(), String> {
    if w == 0 || h == 0 || w * h > MAX_PIXELS {
        return Err(format!("{kind}: {w}x{h} is empty or larger than {} Mpx", MAX_PIXELS >> 20));
    }
    Ok(())
}

pub fn decode_gray(data: &[u8]) -> Result<Gray, String> {
    if data.starts_with(&[0xFF, 0xD8]) {
        decode_jpeg(data)
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        match decode_webp_lossy_luma(data)? {
            Some(g) => Ok(g),
            None => decode_webp_generic(data),
        }
    } else {
        Err("unsupported image format (expected JPEG or WebP)".into())
    }
}

fn decode_jpeg(data: &[u8]) -> Result<Gray, String> {
    let opts = DecoderOptions::default()
        .jpeg_set_out_colorspace(ColorSpace::Luma)
        .set_max_width(MAX_DIM)
        .set_max_height(MAX_DIM);
    let mut dec = JpegDecoder::new_with_options(ZCursor::new(data), opts);
    dec.decode_headers().map_err(|e| format!("jpeg headers: {e:?}"))?;
    let (w, h) = dec.dimensions().ok_or("jpeg: no dimensions")?;
    check_size("jpeg", w as u64, h as u64)?;
    let n = dec.output_colorspace().ok_or("jpeg: no colorspace")?.num_components();
    let mut buf = vec![0u8; dec.output_buffer_size().ok_or("jpeg: no buffer size")?];
    dec.decode_into(&mut buf).map_err(|e| format!("jpeg decode: {e:?}"))?;
    let px = if n == 1 {
        buf
    } else {
        // CMYK/YCCK files may not map to Luma; collapse whatever we got (wrong luminance for
        // CMYK, but such files are rare in manga sources).
        buf.chunks_exact(n).map(|p| ((77 * p[0] as u32 + 150 * p[1] as u32 + 29 * p[2] as u32 + 128) >> 8) as u8).collect()
    };
    Ok(Gray { w, h, px })
}

fn decode_webp_generic(data: &[u8]) -> Result<Gray, String> {
    let mut dec = WebPDecoder::new(Cursor::new(data)).map_err(|e| format!("webp: {e:?}"))?;
    let (w, h) = dec.dimensions();
    check_size("webp", w as u64, h as u64)?;
    let bpp = if dec.has_alpha() { 4 } else { 3 };
    let mut rgb = vec![0u8; dec.output_buffer_size().ok_or("webp: too large")?];
    dec.read_image(&mut rgb).map_err(|e| format!("webp decode: {e:?}"))?;
    let px = rgb
        .chunks_exact(bpp)
        .map(|p| {
            let y = (77 * p[0] as u32 + 150 * p[1] as u32 + 29 * p[2] as u32 + 128) >> 8;
            if bpp == 4 {
                let a = p[3] as u32; // composite over white paper
                ((y * a + 255 * (255 - a) + 127) / 255) as u8
            } else {
                y as u8
            }
        })
        .collect();
    Ok(Gray { w: w as usize, h: h as usize, px })
}

/// Plain still lossy WebP: decode only the VP8 frame and map its limited-range Y plane to gray
/// (same fixed-point constants image-webp uses for RGB, with neutral chroma).
fn decode_webp_lossy_luma(data: &[u8]) -> Result<Option<Gray>, String> {
    let Some(vp8) = find_plain_vp8_chunk(data) else { return Ok(None) };
    // Key-frame header: 3-byte frame tag, start code 9d 01 2a, then 14-bit width/height.
    if vp8.len() < 10 || vp8[3..6] != [0x9d, 0x01, 0x2a] {
        return Ok(None);
    }
    let fw = u16::from_le_bytes([vp8[6], vp8[7]]) & 0x3fff;
    let fh = u16::from_le_bytes([vp8[8], vp8[9]]) & 0x3fff;
    check_size("webp", fw as u64, fh as u64)?;
    let frame = Vp8Decoder::decode_frame(vp8).map_err(|e| format!("vp8: {e:?}"))?;
    let (w, h) = (frame.width as usize, frame.height as usize);
    let stride = w.div_ceil(16) * 16;
    let mut lut = [0u8; 256];
    for (y, o) in lut.iter_mut().enumerate() {
        let v = ((y as i32 * 19077) >> 8) + ((128 * 26149) >> 8) - 14234;
        *o = (v >> 6).clamp(0, 255) as u8;
    }
    let mut px = Vec::with_capacity(w * h);
    for row in frame.ybuf.chunks_exact(stride).take(h) {
        px.extend(row[..w].iter().map(|&y| lut[y as usize]));
    }
    Ok(Some(Gray { w, h, px }))
}

fn find_plain_vp8_chunk(d: &[u8]) -> Option<&[u8]> {
    let mut off = 12usize;
    let mut vp8 = None;
    while off + 8 <= d.len() {
        let fourcc = &d[off..off + 4];
        let len = u32::from_le_bytes(d[off + 4..off + 8].try_into().ok()?) as usize;
        let start = off + 8;
        let end = start.checked_add(len)?;
        if end > d.len() {
            return None;
        }
        match fourcc {
            b"ANIM" | b"ANMF" | b"ALPH" | b"VP8L" => return None,
            b"VP8 " => vp8 = Some(&d[start..end]),
            _ => {}
        }
        off = end + (len & 1);
    }
    vp8
}
