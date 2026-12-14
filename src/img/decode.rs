//! Compressed image → 8-bit grayscale. JPEG via zune-jpeg (Luma output skips chroma IDCT and
//! upsampling). Still WebP via libwebp (see webp.rs): plain lossy files go straight to the Y
//! plane, everything else through RGB(A). image-webp (pure Rust) still handles animations and
//! files libwebp rejects, and serves as the `--webp-ref` reference. Both routes give
//! bit-identical gray: VP8 and VP8L decoding are exact, image-webp converts YUV to RGB the way
//! libwebp does, and the post-processing is shared (checked by the tests below).

use std::io::Cursor;

use image_webp::vp8::Vp8Decoder;
use image_webp::WebPDecoder;
use zune_jpeg::zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
use zune_jpeg::JpegDecoder;

use super::pipeline::Gray;
use super::webp;

/// Which WebP decoder to use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebpDecoder {
    /// libwebp for still images, image-webp for the rest.
    Libwebp,
    /// image-webp only: the pure-Rust reference, for A/B checks on the device.
    ImageWebp,
}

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

pub fn decode_gray(data: &[u8], webp: WebpDecoder) -> Result<Gray, String> {
    if data.starts_with(&[0xFF, 0xD8]) {
        decode_jpeg(data)
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        if webp == WebpDecoder::ImageWebp {
            return decode_webp_image_webp(data);
        }
        match decode_webp_libwebp(data)? {
            Fast::Done(g) => Ok(g),
            Fast::Skip => decode_webp_image_webp(data),
            Fast::Failed(e) => decode_webp_image_webp(data).map_err(|e2| format!("{e}; image-webp: {e2}")),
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

enum Fast {
    Done(Gray),
    /// Animation, or headers libwebp cannot parse: image-webp handles it.
    Skip,
    /// libwebp gave up mid-stream: image-webp gets one more chance.
    Failed(String),
}

/// Still WebP through libwebp. The routes mirror the image-webp ones exactly (plain lossy → Y
/// plane, everything else → RGB(A) → luma), so the gray output is identical. Err only for
/// images over the pixel cap, which is checked before anything is allocated.
fn decode_webp_libwebp(data: &[u8]) -> Result<Fast, String> {
    let Some(info) = webp::probe(data) else { return Ok(Fast::Skip) };
    if info.format == webp::Format::Other {
        return Ok(Fast::Skip);
    }
    check_size("webp", info.w as u64, info.h as u64)?;
    let px = if info.format == webp::Format::Lossy && find_plain_vp8_chunk(data).is_some() {
        webp::decode_luma(data, &info).map(|mut y| {
            y_plane_to_gray(&mut y);
            y
        })
    } else {
        let alpha = vp8x_alpha_flag(data).unwrap_or(info.has_alpha);
        webp::decode_rgb(data, &info, alpha).map(|rgb| rgb_to_gray(&rgb, if alpha { 4 } else { 3 }))
    };
    Ok(match px {
        Ok(px) => Fast::Done(Gray { w: info.w, h: info.h, px }),
        Err(e) => Fast::Failed(e),
    })
}

fn decode_webp_image_webp(data: &[u8]) -> Result<Gray, String> {
    match decode_webp_lossy_luma(data)? {
        Some(g) => Ok(g),
        None => decode_webp_generic(data),
    }
}

/// image-webp takes "has alpha" from the VP8X flags whenever there is a VP8X chunk (libwebp
/// uses the VP8L header bit for VP8X+VP8L); mirror it so both pick the same RGB/RGBA route.
fn vp8x_alpha_flag(d: &[u8]) -> Option<bool> {
    (d.len() >= 21 && &d[12..16] == b"VP8X").then(|| d[20] & 0x10 != 0)
}

/// BT.601 luma of RGB, or of RGBA composited over white paper.
fn rgb_to_gray(px: &[u8], bpp: usize) -> Vec<u8> {
    px.chunks_exact(bpp)
        .map(|p| {
            let y = (77 * p[0] as u32 + 150 * p[1] as u32 + 29 * p[2] as u32 + 128) >> 8;
            if bpp == 4 {
                let a = p[3] as u32;
                ((y * a + 255 * (255 - a) + 127) / 255) as u8
            } else {
                y as u8
            }
        })
        .collect()
}

fn decode_webp_generic(data: &[u8]) -> Result<Gray, String> {
    let mut dec = WebPDecoder::new(Cursor::new(data)).map_err(|e| format!("webp: {e:?}"))?;
    let (w, h) = dec.dimensions();
    check_size("webp", w as u64, h as u64)?;
    let bpp = if dec.has_alpha() { 4 } else { 3 };
    let mut rgb = vec![0u8; dec.output_buffer_size().ok_or("webp: too large")?];
    dec.read_image(&mut rgb).map_err(|e| format!("webp decode: {e:?}"))?;
    Ok(Gray { w: w as usize, h: h as usize, px: rgb_to_gray(&rgb, bpp) })
}

/// VP8 Y is limited range; map it to gray with the same fixed-point constants image-webp and
/// libwebp use for RGB, chroma taken as neutral:
///   clamp(((y * 19077) >> 8) + ((128 * 26149) >> 8) - 14234) >> 6, 0, 255)
/// Rewritten in u16 so LLVM vectorizes it (19077 = 74 * 256 + 133, and 13074 - 14234 = -1160);
/// a 256-entry table lookup cannot be vectorized (one scalar load per pixel).
#[inline]
fn y_to_gray(y: u8) -> u8 {
    let y = y as u16;
    let v = y * 74 + ((y * 133) >> 8);
    (v.saturating_sub(1160) >> 6).min(255) as u8
}

/// `y_to_gray` over a whole plane, in place. On the PW6 a plain loop, which LLVM vectorizes only
/// 8 pixels per iteration, took ~7 ms for a 4.6 Mpx page. 16-pixel chunks fill whole NEON
/// registers, and big planes are split across both cores (both idle once libwebp is done),
/// which measured ~3 ms faster than one core.
fn y_plane_to_gray(px: &mut [u8]) {
    fn run(px: &mut [u8]) {
        let mut chunks = px.chunks_exact_mut(16);
        for c in &mut chunks {
            c.iter_mut().for_each(|v| *v = y_to_gray(*v));
        }
        chunks.into_remainder().iter_mut().for_each(|v| *v = y_to_gray(*v));
    }
    if px.len() < 1 << 20 {
        return run(px);
    }
    let mid = px.len() / 2;
    let (top, bottom) = px.split_at_mut(mid);
    let helped = std::thread::scope(|s| {
        let helper = std::thread::Builder::new().spawn_scoped(s, || run(top));
        run(bottom);
        helper.is_ok()
    });
    if !helped {
        // No thread could be started: do the top half here too.
        run(&mut px[..mid]);
    }
}

/// Plain still lossy WebP: decode only the VP8 frame and map its Y plane to gray.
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
    let mut px = Vec::with_capacity(w * h);
    for row in frame.ybuf.chunks_exact(stride).take(h) {
        px.extend(row[..w].iter().map(|&y| y_to_gray(y)));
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

#[cfg(test)]
mod tests {
    use super::*;
    use core::ffi::c_int;
    use libwebp_sys as ffi;

    /// Encode with libwebp's own encoder (test builds only): `quality` None = lossless.
    fn encode(px: &[u8], w: usize, h: usize, alpha: bool, quality: Option<f32>) -> Vec<u8> {
        let bpp = if alpha { 4 } else { 3 };
        assert_eq!(px.len(), w * h * bpp);
        let (wi, hi, stride) = (w as c_int, h as c_int, (w * bpp) as c_int);
        let mut out: *mut u8 = core::ptr::null_mut();
        // SAFETY: px holds h rows of `stride` bytes; libwebp allocates `out`, freed below.
        let n = unsafe {
            match (alpha, quality) {
                (false, Some(q)) => ffi::WebPEncodeRGB(px.as_ptr(), wi, hi, stride, q, &mut out),
                (true, Some(q)) => ffi::WebPEncodeRGBA(px.as_ptr(), wi, hi, stride, q, &mut out),
                (false, None) => ffi::WebPEncodeLosslessRGB(px.as_ptr(), wi, hi, stride, &mut out),
                (true, None) => ffi::WebPEncodeLosslessRGBA(px.as_ptr(), wi, hi, stride, &mut out),
            }
        };
        assert!(n > 0 && !out.is_null(), "encoding {w}x{h} failed");
        // SAFETY: libwebp returned n valid bytes at out.
        let v = unsafe { core::slice::from_raw_parts(out, n) }.to_vec();
        // SAFETY: out came from the libwebp encoder.
        unsafe { ffi::WebPFree(out.cast()) };
        v
    }

    /// Page-like test content: flat paper, hard-edged ink, gradients, colour, and noise
    /// (deterministic LCG), so the encoder exercises every block type. With `alpha`, the alpha
    /// channel has opaque, fully transparent and partially transparent regions.
    fn synth(w: usize, h: usize, alpha: bool, seed: u32) -> Vec<u8> {
        let mut st = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
        let mut px = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                st = st.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = (st >> 24) as u8;
                let (fx, fy) = (x * 4 / w.max(1), y * 3 / h.max(1));
                let rgb = match (fx + fy) % 4 {
                    0 => [255, 255, 255],
                    1 => if (x / 3 + y / 5) % 2 == 0 { [0, 0, 0] } else { [250, 250, 250] },
                    2 => [(x * 255 / w.max(1)) as u8, (y * 255 / h.max(1)) as u8, 128],
                    _ => [noise, noise / 2 + 64, 255 - noise],
                };
                px.extend_from_slice(&rgb);
                if alpha {
                    px.push(match (x + 2 * y) % 7 {
                        0 => 0,
                        1 | 2 => 255,
                        _ => (x * 255 / w.max(1)) as u8,
                    });
                }
            }
        }
        px
    }

    /// libwebp must decode the file itself (not hand it to image-webp) and produce exactly the
    /// gray image of the image-webp reference route.
    fn assert_same(data: &[u8], what: &str) {
        let reference = decode_gray(data, WebpDecoder::ImageWebp).unwrap_or_else(|e| panic!("{what}: image-webp: {e}"));
        let fast = match decode_webp_libwebp(data) {
            Ok(Fast::Done(g)) => g,
            Ok(Fast::Skip) => panic!("{what}: libwebp skipped the file"),
            Ok(Fast::Failed(e)) | Err(e) => panic!("{what}: libwebp: {e}"),
        };
        assert_eq!((fast.w, fast.h), (reference.w, reference.h), "{what}: size");
        if let Some(i) = fast.px.iter().zip(&reference.px).position(|(a, b)| a != b) {
            panic!("{what}: first difference at ({}, {}): libwebp {} vs image-webp {}", i % fast.w, i / fast.w, fast.px[i], reference.px[i]);
        }
        let routed = decode_gray(data, WebpDecoder::Libwebp).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert!(routed.px == reference.px, "{what}: decode_gray differs");
    }

    // Odd sizes (not multiples of 16, 1-pixel edges) plus one wider than libwebp's 512-pixel
    // threshold for its two-thread lossy decoder.
    const SIZES: [(usize, usize); 9] = [(1, 1), (1, 17), (17, 1), (15, 15), (16, 16), (33, 65), (101, 77), (257, 130), (640, 361)];

    #[test]
    fn lossy_matches_image_webp() {
        for (i, &(w, h)) in SIZES.iter().enumerate() {
            for q in [50.0, 80.0, 95.0] {
                let data = encode(&synth(w, h, false, i as u32), w, h, false, Some(q));
                assert!(find_plain_vp8_chunk(&data).is_some(), "{w}x{h} q{q}: expected a plain VP8 file");
                assert_same(&data, &format!("lossy {w}x{h} q{q}"));
            }
        }
    }

    #[test]
    fn lossy_alpha_matches_image_webp() {
        for (i, &(w, h)) in SIZES.iter().enumerate() {
            for q in [50.0, 80.0, 95.0] {
                let data = encode(&synth(w, h, true, i as u32), w, h, true, Some(q));
                assert!(vp8x_alpha_flag(&data) == Some(true), "{w}x{h} q{q}: expected VP8X + ALPH");
                assert_same(&data, &format!("lossy+alpha {w}x{h} q{q}"));
            }
        }
    }

    #[test]
    fn lossless_matches_image_webp() {
        for (i, &(w, h)) in SIZES.iter().enumerate() {
            for alpha in [false, true] {
                let data = encode(&synth(w, h, alpha, i as u32), w, h, alpha, None);
                assert_same(&data, &format!("lossless alpha={alpha} {w}x{h}"));
            }
        }
    }

    /// Extra files: every *.webp in $KPW6_WEBP_DIR (e.g. ones made with PIL), else the generated
    /// test pages if tools/gen_testpages.py has been run in this checkout.
    #[test]
    fn files_match_image_webp() {
        let dir = std::env::var_os("KPW6_WEBP_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/generated"));
        let Ok(entries) = std::fs::read_dir(&dir) else {
            eprintln!("no {} - skipped", dir.display());
            return;
        };
        let mut files: Vec<_> = entries.filter_map(|e| Some(e.ok()?.path())).filter(|p| p.extension().is_some_and(|x| x == "webp")).collect();
        files.sort();
        for f in &files {
            assert_same(&std::fs::read(f).unwrap(), &f.display().to_string());
        }
        eprintln!("{} files in {} match", files.len(), dir.display());
    }

    /// libwebp refuses a cut-short file; it then gets exactly the image-webp treatment (which
    /// may still produce a picture: its bit reader pads the missing tail with zeros).
    #[test]
    fn truncated_files_fall_back_to_image_webp() {
        let data = encode(&synth(640, 361, false, 7), 640, 361, false, Some(80.0));
        for cut in [20, 40, data.len() / 3, data.len() - 1] {
            let mut d = data[..cut].to_vec();
            // Make the RIFF size match what is left, so only the VP8 data is short.
            let riff = (d.len() - 8) as u32;
            d[4..8].copy_from_slice(&riff.to_le_bytes());
            assert!(matches!(decode_webp_libwebp(&d), Ok(Fast::Failed(_) | Fast::Skip)), "cut at {cut}");
            let got = decode_gray(&d, WebpDecoder::Libwebp).map(|g| g.px);
            let want = decode_gray(&d, WebpDecoder::ImageWebp).map(|g| g.px);
            assert_eq!(got.is_ok(), want.is_ok(), "cut at {cut}");
            assert!(got.ok() == want.ok(), "cut at {cut}");
        }
    }

    /// Random byte flips (headers hit more often) must decode or fail, never panic or crash.
    #[test]
    fn mutated_files_never_panic() {
        let files = [
            encode(&synth(640, 361, false, 3), 640, 361, false, Some(80.0)),
            encode(&synth(57, 41, true, 4), 57, 41, true, Some(60.0)),
            encode(&synth(57, 41, true, 5), 57, 41, true, None),
        ];
        let mut st = 0x9E37_79B9u32;
        let mut rnd = |n: usize| {
            st ^= st << 13;
            st ^= st >> 17;
            st ^= st << 5;
            st as usize % n.max(1)
        };
        for orig in &files {
            for _ in 0..300 {
                let mut m = orig.clone();
                for _ in 0..1 + rnd(4) {
                    let at = if rnd(2) == 0 { rnd(m.len().min(64)) } else { rnd(m.len()) };
                    m[at] = rnd(256) as u8;
                }
                let _ = decode_gray(&m, WebpDecoder::Libwebp);
            }
        }
    }

    #[test]
    fn oversized_header_is_rejected_before_decoding() {
        let mut data = encode(&synth(16, 16, false, 1), 16, 16, false, Some(80.0));
        // VP8 frame size lives at bytes 6..10 of the VP8 payload (after the 20-byte RIFF+chunk
        // headers): claim 16383x16383 (268 Mpx).
        let off = 12 + 8 + 6;
        data[off..off + 4].copy_from_slice(&[0xff, 0x3f, 0xff, 0x3f]);
        let e = decode_gray(&data, WebpDecoder::Libwebp).err().expect("must fail");
        assert!(e.contains("larger than"), "{e}");
        let e = decode_gray(&data, WebpDecoder::ImageWebp).err().expect("must fail");
        assert!(e.contains("larger than"), "{e}");
    }

    #[test]
    fn y_to_gray_matches_reference_formula() {
        for y in 0..=255u8 {
            let v = ((y as i32 * 19077) >> 8) + ((128 * 26149) >> 8) - 14234;
            assert_eq!(y_to_gray(y), (v >> 6).clamp(0, 255) as u8, "y={y}");
        }
    }
}
