//! Compressed image → 8-bit grayscale. JPEG via libjpeg-turbo (csrc/jpeg_gray.c: only the Y
//! component is entropy-decoded into pixels, Neon IDCT on the Kindle, optional DCT-domain
//! downscaling), WebP via image-webp (lossy files: Y plane straight from the VP8 frame).

use std::io::Cursor;

use image_webp::vp8::Vp8Decoder;
use image_webp::WebPDecoder;

use super::pipeline::Gray;

const MAX_DIM: usize = 16384;
/// ~40 Mpx: a 40 MB Luma buffer plus crop/resample copies stays well inside the ~370 MB that is
/// free on a 1 GB, swapless PW6 with the framework still running.
const MAX_PIXELS: u64 = 40 << 20;
/// Cap on libjpeg's whole-image buffers. Only progressive (and multi-scan) files need one: every
/// coefficient of every component at 2 bytes, e.g. 72 MB for a 24 Mpx 4:2:0 page. Larger files
/// fail with an error instead of pushing the swapless Kindle into the OOM killer.
const JPEG_MAX_MEMORY: usize = 160 << 20;

fn check_size(kind: &str, w: u64, h: u64) -> Result<(), String> {
    if w == 0 || h == 0 || w * h > MAX_PIXELS {
        return Err(format!("{kind}: {w}x{h} is empty or larger than {} Mpx", MAX_PIXELS >> 20));
    }
    Ok(())
}

/// The screen box a page will be fitted into, for decoders that can cheaply produce a smaller
/// image than the file holds.
#[derive(Clone, Copy, Debug)]
pub struct Target {
    pub w: usize,
    pub h: usize,
    /// Most the autocrop may trim from each side, in percent (0 when cropping is off).
    pub max_trim_pct: usize,
}

/// `target`: decode no larger than needed to fill it (JPEG only); `None` = full resolution.
pub fn decode_gray(data: &[u8], target: Option<Target>) -> Result<Gray, String> {
    if data.starts_with(&[0xFF, 0xD8]) {
        decode_jpeg(data, target)
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        match decode_webp_lossy_luma(data)? {
            Some(g) => Ok(g),
            None => decode_webp_generic(data),
        }
    } else {
        Err("unsupported image format (expected JPEG or WebP)".into())
    }
}

/// Largest reduced DCT scale worth using. Huffman decoding is the same work at every scale, so
/// only the IDCT gets cheaper, and libjpeg-turbo has Neon IDCTs just for 8/8, 4/8 and 2/8 (1/8 is
/// DC only). On the PW6 (two cores, page_big.jpg) 7/8 and 6/8 decode in 190 and 150 ms against
/// 135 ms at 8/8, 5/8 breaks even and 4/8 takes 116 ms.
const MAX_REDUCED_SCALE: usize = 5;

/// DCT scale M (decode at M/8) for a `w`×`h` JPEG: the smallest one whose output, even after the
/// autocrop has trimmed the maximum from every side, still fills `t` in its limiting dimension,
/// so the resampler only ever reduces. fit() downscales exactly when the cropped image is at
/// least as wide or as tall as the box, and cropping less only makes the image bigger.
pub fn jpeg_scale(w: usize, h: usize, t: Target) -> u32 {
    let covers = |m: usize| {
        let (sw, sh) = ((w * m).div_ceil(8), (h * m).div_ceil(8));
        let cw = sw - 2 * (sw * t.max_trim_pct / 100);
        let ch = sh - 2 * (sh * t.max_trim_pct / 100);
        cw >= t.w || ch >= t.h
    };
    (1..=MAX_REDUCED_SCALE).find(|&m| covers(m)).unwrap_or(8) as u32
}

/// Pages from this size up are decoded on both cores (see csrc/jpeg_gray.c).
const SPLIT_MIN_PIXELS: usize = 1 << 20;
/// Share of the rows decoded by the thread that starts at the top. The other thread first has to
/// entropy-decode those rows without producing them, which costs ~57% of decoding them (PW6:
/// 47 of 81 ms for page_tall.jpg, 99 of 177 ms for page_big.jpg), so in theory both finish
/// together at 1 / (2 - 0.57) ≈ 70%. Measured on the PW6 (0.55..0.80 in steps of 0.05), 0.65 is
/// fastest: the top thread also pays for the thread start and most first-touch page faults.
const SPLIT_TOP: f64 = 0.65;

fn decode_jpeg(data: &[u8], target: Option<Target>) -> Result<Gray, String> {
    decode_jpeg_with(data, |w, h| target.map_or(8, |t| jpeg_scale(w, h, t)), JPEG_MAX_MEMORY, SPLIT_MIN_PIXELS)
}

/// `scale(w, h)` picks M (decode at M/8) from the header size; outputs of at least `split_min`
/// pixels are decoded by two threads when the file allows it.
fn decode_jpeg_with(
    data: &[u8],
    scale: impl FnOnce(usize, usize) -> u32,
    max_memory: usize,
    split_min: usize,
) -> Result<Gray, String> {
    let (mut dec, hdr) = turbo::Decoder::new(data, max_memory)?;
    let (w, h) = (hdr.width as usize, hdr.height as usize);
    if w > MAX_DIM || h > MAX_DIM {
        return Err(format!("jpeg: {w}x{h} exceeds {MAX_DIM} px per side"));
    }
    // Before anything image-sized is allocated, here or inside libjpeg.
    check_size("jpeg", w as u64, h as u64)?;
    let m = scale(w, h);
    let (ow, oh) = dec.start(m)?;
    let mut px = vec![0u8; ow * oh];
    let unit = dec.split_rows();
    let split = (oh as f64 * SPLIT_TOP) as usize / unit.max(1) * unit;
    if unit == 0 || ow * oh < split_min || split == 0 || split >= oh {
        dec.decode_rows(&mut px, 0, oh)?;
        return Ok(Gray { w: ow, h: oh, px });
    }
    let (top, bottom) = px.split_at_mut(split * ow);
    let two = std::thread::scope(|s| {
        // A second, independent decompressor over the same bytes (libjpeg objects are not
        // shared between threads).
        let lower = std::thread::Builder::new().name("jpeg-lower".into()).spawn_scoped(s, move || {
            let (mut dec2, _) = turbo::Decoder::new(data, max_memory)?;
            if dec2.start(m)? != (ow, oh) {
                return Err("jpeg: second decoder disagrees on the size".to_string());
            }
            dec2.decode_rows(bottom, split, oh)
        });
        // If no thread can be created (s.spawn() would panic, i.e. abort the reader), this
        // decoder has not started yet and does the whole image below.
        let lower = lower.ok()?;
        let upper = dec.decode_rows(top, 0, split);
        let lower = lower.join().unwrap_or_else(|_| Err("jpeg: decoder thread panicked".into()));
        Some(upper.and(lower))
    });
    match two {
        Some(r) => r?,
        None => dec.decode_rows(&mut px, 0, oh)?,
    }
    Ok(Gray { w: ow, h: oh, px })
}

/// Safe wrapper over csrc/jpeg_gray.c. libjpeg errors come back as Err (the C side catches them
/// with setjmp/longjmp entirely inside C frames), never as exit() or unwinding.
mod turbo {
    use std::ffi::{c_char, c_int, c_long, c_uint, CStr};
    use std::marker::PhantomData;
    use std::ptr::NonNull;

    #[repr(C)]
    struct KjDec {
        _opaque: [u8; 0],
    }

    /// Mirrors kj_header in csrc/jpeg_gray.c.
    #[repr(C)]
    #[derive(Default, Debug)]
    pub struct Header {
        pub width: u32,
        pub height: u32,
        pub components: i32,
        pub color_space: i32,
        pub precision: i32,
        pub progressive: i32,
        pub arith: i32,
        pub lossless: i32,
    }

    extern "C" {
        fn kj_new() -> *mut KjDec;
        fn kj_free(d: *mut KjDec);
        fn kj_message(d: *const KjDec) -> *const c_char;
        fn kj_read_header(d: *mut KjDec, data: *const u8, len: usize, max_memory: c_long, h: *mut Header) -> c_int;
        fn kj_start(d: *mut KjDec, scale_num: c_uint, out_w: *mut u32, out_h: *mut u32) -> c_int;
        fn kj_split_rows(d: *mut KjDec) -> c_int;
        fn kj_decode_rows(d: *mut KjDec, out: *mut u8, out_len: usize, y0: u32, y1: u32) -> c_int;
    }

    /// One libjpeg decompressor reading from a borrowed buffer (libjpeg keeps the pointer).
    pub struct Decoder<'a> {
        d: NonNull<KjDec>,
        _data: PhantomData<&'a [u8]>,
    }

    impl Drop for Decoder<'_> {
        fn drop(&mut self) {
            // SAFETY: `d` came from kj_new and is freed exactly once.
            unsafe { kj_free(self.d.as_ptr()) }
        }
    }

    impl<'a> Decoder<'a> {
        pub fn new(data: &'a [u8], max_memory: usize) -> Result<(Self, Header), String> {
            // SAFETY: plain allocation; NULL is handled.
            let d = NonNull::new(unsafe { kj_new() }).ok_or("jpeg: out of memory")?;
            let dec = Decoder { d, _data: PhantomData };
            let mut h = Header::default();
            let max = c_long::try_from(max_memory).unwrap_or(c_long::MAX);
            // SAFETY: `data` outlives the decoder (lifetime 'a); `h` is a valid out-pointer.
            dec.check("header", unsafe { kj_read_header(d.as_ptr(), data.as_ptr(), data.len(), max, &mut h) })?;
            Ok((dec, h))
        }

        /// Pick the output color space and decode at `scale`/8; returns the output size.
        pub fn start(&mut self, scale: u32) -> Result<(usize, usize), String> {
            let (mut w, mut h) = (0u32, 0u32);
            // SAFETY: valid decoder and out-pointers.
            self.check("setup", unsafe { kj_start(self.d.as_ptr(), scale, &mut w, &mut h) })?;
            Ok((w as usize, h as usize))
        }

        /// After `start`: the row multiple at which `decode_rows` may begin, or 0 if only at 0.
        pub fn split_rows(&mut self) -> usize {
            // SAFETY: valid decoder.
            unsafe { kj_split_rows(self.d.as_ptr()) }.max(0) as usize
        }

        /// Decode output rows `y0..y1` into `out` (stride = width, first row = `y0`). Can only
        /// be called once per decoder.
        pub fn decode_rows(&mut self, out: &mut [u8], y0: usize, y1: usize) -> Result<(), String> {
            let (a, b) = (u32::try_from(y0).map_err(|_| "jpeg: bad row")?, u32::try_from(y1).map_err(|_| "jpeg: bad row")?);
            // SAFETY: the C side checks (y1 - y0) * width against `out.len()` before writing.
            self.check("decode", unsafe { kj_decode_rows(self.d.as_ptr(), out.as_mut_ptr(), out.len(), a, b) })
        }

        fn check(&self, what: &str, rc: c_int) -> Result<(), String> {
            if rc == 0 {
                return Ok(());
            }
            // SAFETY: kj_message returns a NUL-terminated buffer inside the decoder.
            let msg = unsafe { CStr::from_ptr(kj_message(self.d.as_ptr())) };
            Err(format!("jpeg {what}: {}", msg.to_string_lossy()))
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::img::pipeline::{autocrop, crop, fit, resample, Filter};

    fn fixture(name: &str) -> Vec<u8> {
        let p = format!("{}/testdata/jpeg/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e} (run tools/gen_jpeg_fixtures.py)"))
    }

    /// Binary 8-bit PGM (P5) or PPM (P6) → (w, h, channels, samples).
    fn pnm(data: &[u8]) -> (usize, usize, usize, Vec<u8>) {
        let mut fields = Vec::new();
        let mut i = 0;
        while fields.len() < 4 {
            while data[i].is_ascii_whitespace() {
                i += 1;
            }
            let s = i;
            while !data[i].is_ascii_whitespace() {
                i += 1;
            }
            fields.push(std::str::from_utf8(&data[s..i]).unwrap().to_string());
        }
        let ch = if fields[0] == "P6" { 3 } else { 1 };
        let (w, h): (usize, usize) = (fields[1].parse().unwrap(), fields[2].parse().unwrap());
        (w, h, ch, data[i + 1..i + 1 + w * h * ch].to_vec())
    }

    /// The same fixed-point Rec.601 luma as csrc/jpeg_gray.c (and libjpeg's rgb_gray_convert).
    fn luma(rgb: &[u8]) -> Vec<u8> {
        rgb.chunks_exact(3).map(|p| ((19595 * p[0] as u32 + 38470 * p[1] as u32 + 7471 * p[2] as u32 + 32768) >> 16) as u8).collect()
    }

    /// The previous decoder (zune-jpeg, Luma output), as the reference.
    fn zune(data: &[u8]) -> Gray {
        use zune_jpeg::zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
        let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::Luma);
        let mut dec = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(data), opts);
        let px = dec.decode().unwrap();
        let (w, h) = dec.dimensions().unwrap();
        assert_eq!(px.len(), w * h, "zune did not return Luma");
        Gray { w, h, px }
    }

    fn err(r: Result<Gray, String>) -> String {
        r.err().expect("expected an error")
    }

    fn full(data: &[u8]) -> Gray {
        decode_gray(data, None).unwrap()
    }

    fn max_diff(a: &[u8], b: &[u8]) -> u8 {
        a.iter().zip(b).map(|(&x, &y)| x.abs_diff(y)).max().unwrap_or(0)
    }

    fn psnr(a: &[u8], b: &[u8]) -> f64 {
        assert_eq!(a.len(), b.len());
        let se: f64 = a.iter().zip(b).map(|(&x, &y)| (x as f64 - y as f64).powi(2)).sum();
        if se == 0.0 {
            return f64::INFINITY;
        }
        10.0 * (255.0f64.powi(2) / (se / a.len() as f64)).log10()
    }

    #[test]
    fn matches_previous_decoder() {
        for f in ["rgb420.jpg", "rgb422.jpg", "rgb444.jpg", "prog420.jpg", "gray.jpg", "proggray.jpg", "huff.jpg", "restart.jpg"] {
            let data = fixture(f);
            let (a, b) = (full(&data), zune(&data));
            assert_eq!((a.w, a.h), (b.w, b.h), "{f}");
            assert_eq!((a.w, a.h), (45, 37), "{f}");
            let (d, p) = (max_diff(&a.px, &b.px), psnr(&a.px, &b.px));
            assert!(d <= 2 && p >= 45.0, "{f}: max diff {d}, PSNR {p:.1} dB");
        }
    }

    #[test]
    fn entropy_coding_and_scan_layout_do_not_change_pixels() {
        let base = full(&fixture("huff.jpg"));
        for f in ["arith.jpg", "arith_prog.jpg", "restart.jpg"] {
            assert_eq!(full(&fixture(f)).px, base.px, "{f}");
        }
    }

    #[test]
    fn lossless_files_decode_exactly() {
        let (_, _, _, gray) = pnm(&fixture("src_gray.pgm"));
        let (_, _, _, rgb) = pnm(&fixture("src.ppm"));
        assert_eq!(full(&fixture("lossless_gray.jpg")).px, gray);
        assert_eq!(full(&fixture("lossless16.jpg")).px, gray, "16-bit samples scale back to 8 bits");
        assert_eq!(full(&fixture("lossless_rgb.jpg")).px, luma(&rgb));
    }

    #[test]
    fn other_color_spaces_and_precisions_decode() {
        let (_, _, _, rgb) = pnm(&fixture("src.ppm"));
        let y = luma(&rgb);
        let huff = full(&fixture("huff.jpg"));
        assert!(psnr(&huff.px, &y) > 30.0, "sanity: q90 vs source");
        // 12-bit lossy: same picture as the 8-bit encode, not a shifted or truncated one.
        let p12 = full(&fixture("p12.jpg"));
        assert!(psnr(&p12.px, &y) > 30.0, "12-bit: {:.1} dB", psnr(&p12.px, &y));
        // Adobe CMYK is stored inverted; decoding it the wrong way round gives a negative.
        let cmyk = full(&fixture("cmyk.jpg"));
        assert!(psnr(&cmyk.px, &y) > 30.0, "cmyk: {:.1} dB", psnr(&cmyk.px, &y));
        let rgbj = full(&fixture("rgb.jpg"));
        assert!(psnr(&rgbj.px, &y) > 30.0, "RGB JPEG: {:.1} dB", psnr(&rgbj.px, &y));
    }

    #[test]
    fn dct_scaling_gives_the_libjpeg_sizes_and_the_same_picture() {
        let mean = |g: &Gray| g.px.iter().map(|&v| v as f64).sum::<f64>() / g.px.len() as f64;
        for f in ["smooth.jpg", "rgb420.jpg", "prog420.jpg", "gray.jpg", "arith.jpg", "p12.jpg", "cmyk.jpg"] {
            let data = fixture(f);
            let base = full(&data);
            for m in 1..=8u32 {
                let g = decode_jpeg_with(&data, |_, _| m, JPEG_MAX_MEMORY, usize::MAX).unwrap();
                let (ew, eh) = ((base.w * m as usize).div_ceil(8), (base.h * m as usize).div_ceil(8));
                assert_eq!((g.w, g.h, g.px.len()), (ew, eh, ew * eh), "{f} at {m}/8");
                let r = resample(&base, ew, eh, Filter::Box);
                // The last column/row of a reduced image stands for a whole partly padded
                // block, which weighs a lot in a 45x37 picture.
                assert!((mean(&g) - mean(&r)).abs() < 6.0, "{f} at {m}/8: mean {} vs {}", mean(&g), mean(&r));
                // A reduced IDCT is an area average too, but only smooth content makes the two
                // agree pixel for pixel (the halftone fixtures alias differently in each).
                if f == "smooth.jpg" {
                    let p = psnr(&g.px, &r.px);
                    assert!(p > 32.0, "{f} at {m}/8: {p:.1} dB vs box-downscaled full decode");
                }
            }
        }
        // Lossless files ignore the scale (libjpeg cannot scale them).
        let g = decode_jpeg_with(&fixture("lossless_gray.jpg"), |_, _| 2, JPEG_MAX_MEMORY, usize::MAX).unwrap();
        assert_eq!((g.w, g.h), (45, 37));
    }

    #[test]
    fn two_thread_decode_is_bit_identical() {
        for f in ["rgb420.jpg", "rgb422.jpg", "rgb444.jpg", "gray.jpg", "huff.jpg", "restart.jpg", "arith.jpg", "rgb.jpg", "smooth.jpg"] {
            let data = fixture(f);
            for m in [8, 4, 3, 1] {
                let one = decode_jpeg_with(&data, |_, _| m, JPEG_MAX_MEMORY, usize::MAX).unwrap();
                let two = decode_jpeg_with(&data, |_, _| m, JPEG_MAX_MEMORY, 0).unwrap();
                assert_eq!((one.w, one.h), (two.w, two.h), "{f} at {m}/8");
                assert!(one.px == two.px, "{f} at {m}/8");
            }
        }
        // The split really happens for baseline files, and not where skipping is not cheap.
        for (f, unit) in [("huff.jpg", 16), ("gray.jpg", 8), ("rgb444.jpg", 8), ("prog420.jpg", 0), ("cmyk.jpg", 0), ("p12.jpg", 0), ("lossless_gray.jpg", 0)] {
            let data = fixture(f);
            let (mut dec, _) = turbo::Decoder::new(&data, JPEG_MAX_MEMORY).unwrap();
            dec.start(8).unwrap();
            assert_eq!(dec.split_rows(), unit, "{f}");
        }
        // Damaged data takes the same recovery path in both decoders.
        let mut d = fixture("huff.jpg");
        let n = d.len();
        d[n / 2] ^= 0x5A;
        d[n * 3 / 4] = 0xFF;
        let one = decode_jpeg_with(&d, |_, _| 8, JPEG_MAX_MEMORY, usize::MAX).unwrap();
        let two = decode_jpeg_with(&d, |_, _| 8, JPEG_MAX_MEMORY, 0).unwrap();
        assert!(one.px == two.px);
        let cut = &fixture("huff.jpg")[..n * 2 / 3];
        assert!(decode_jpeg_with(cut, |_, _| 8, JPEG_MAX_MEMORY, usize::MAX).unwrap().px == decode_jpeg_with(cut, |_, _| 8, JPEG_MAX_MEMORY, 0).unwrap().px);
    }

    #[test]
    fn jpeg_scale_keeps_the_cropped_page_at_least_screen_sized() {
        let t = Target { w: 1272, h: 1696, max_trim_pct: 12 };
        assert_eq!(jpeg_scale(1800, 2560, t), 8); // page_tall: 7/8 would do, but decodes slower
        assert_eq!(jpeg_scale(2700, 3840, t), 5); // page_big
        assert_eq!(jpeg_scale(3600, 2560, t), 4); // spread (width-limited)
        assert_eq!(jpeg_scale(4100, 5831, t), 4);
        assert_eq!(jpeg_scale(4100, 5831, Target { max_trim_pct: 0, ..t }), 3);
        assert_eq!(jpeg_scale(1200, 1700, t), 8); // already about screen size
        assert_eq!(jpeg_scale(400, 300, t), 8);
        assert_eq!(jpeg_scale(1800, 2560, Target { max_trim_pct: 0, ..t }), 8);
        // Property: worst-case crop of the chosen size still downscales; one step less would not,
        // and full size is only kept when no reduced scale worth using would do.
        let worst = |w: usize, h: usize, m: usize| {
            let (sw, sh) = ((w * m).div_ceil(8), (h * m).div_ceil(8));
            let (cw, ch) = (sw - 2 * (sw * 12 / 100), sh - 2 * (sh * 12 / 100));
            let (fw, fh) = fit(cw, ch, t.w, t.h);
            fw <= cw && fh <= ch
        };
        let mut seed = 12345u32;
        for _ in 0..20000 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let w = 1 + (seed >> 8) as usize % 12000;
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let h = 1 + (seed >> 8) as usize % 12000;
            let m = jpeg_scale(w, h, t) as usize;
            if m == 8 {
                assert!(!worst(w, h, MAX_REDUCED_SCALE), "{w}x{h}: {MAX_REDUCED_SCALE}/8 would do");
                continue;
            }
            assert!(m <= MAX_REDUCED_SCALE && worst(w, h, m), "{w}x{h} at {m}/8 would be upscaled");
            assert!(m == 1 || !worst(w, h, m - 1), "{w}x{h}: {}/8 would do", m - 1);
        }
    }

    /// Patch the SOF frame size of a baseline/progressive fixture.
    fn with_size(mut data: Vec<u8>, w: u16, h: u16) -> Vec<u8> {
        let mut i = 2;
        loop {
            let m = data[i + 1];
            let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
            if matches!(m, 0xC0..=0xC3 | 0xC9..=0xCB) {
                data[i + 5..i + 7].copy_from_slice(&h.to_be_bytes());
                data[i + 7..i + 9].copy_from_slice(&w.to_be_bytes());
                return data;
            }
            i += 2 + len;
        }
    }

    #[test]
    fn size_limits_apply_before_allocating() {
        let e = err(decode_gray(&with_size(fixture("huff.jpg"), 65000, 65000), None));
        assert!(e.contains("exceeds"), "{e}");
        let e = err(decode_gray(&with_size(fixture("huff.jpg"), 9000, 5000), None));
        assert!(e.contains("Mpx"), "{e}");
        // Progressive files buffer every coefficient; that buffer is capped too.
        let big = with_size(fixture("prog420.jpg"), 1000, 1000);
        let e = err(decode_jpeg_with(&big, |_, _| 8, 1 << 20, usize::MAX));
        assert!(e.starts_with("jpeg decode:"), "{e}");
        assert!(decode_jpeg_with(&big, |_, _| 8, JPEG_MAX_MEMORY, usize::MAX).is_ok(), "truncated data still decodes");
    }

    #[test]
    fn endless_progressive_scans_are_cut_off() {
        // Repeat the last scan of a progressive file: libjpeg only warns about each repeat.
        let data = fixture("proggray.jpg");
        let sos = (2..data.len() - 1).rev().find(|&i| data[i] == 0xFF && data[i + 1] == 0xDA).unwrap();
        let eoi = data.len() - 2;
        assert_eq!(&data[eoi..], &[0xFF, 0xD9]);
        let mut evil = data[..eoi].to_vec();
        for _ in 0..600 {
            evil.extend_from_slice(&data[sos..eoi]);
        }
        evil.extend_from_slice(&[0xFF, 0xD9]);
        let e = err(decode_gray(&evil, None));
        assert!(e.contains("scans"), "{e}");
    }

    #[test]
    fn truncated_and_corrupt_files_never_crash() {
        let names = ["rgb420.jpg", "prog420.jpg", "gray.jpg", "proggray.jpg", "arith.jpg", "arith_prog.jpg", "restart.jpg", "cmyk.jpg", "p12.jpg", "lossless16.jpg", "lossless_rgb.jpg"];
        let check = |d: &[u8], what: &str| {
            for target in [None, Some(Target { w: 20, h: 20, max_trim_pct: 12 })] {
                if let Ok(g) = decode_gray(d, target) {
                    assert_eq!(g.px.len(), g.w * g.h, "{what}");
                }
            }
            // Also through the two-thread path (skip_scanlines over damaged data).
            if let Ok(g) = decode_jpeg_with(d, |_, _| 8, JPEG_MAX_MEMORY, 0) {
                assert_eq!(g.px.len(), g.w * g.h, "{what}");
            }
        };
        let mut seed = 7u32;
        for f in names {
            let data = fixture(f);
            for n in 0..data.len() {
                check(&data[..n], &format!("{f} cut at {n}"));
            }
            for i in 2..data.len() {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let mut d = data.clone();
                d[i] = match seed >> 30 {
                    0 => 0x00,
                    1 => 0xFF,
                    _ => d[i] ^ (seed >> 8) as u8 | 1,
                };
                check(&d, &format!("{f} byte {i}"));
            }
        }
        for junk in [&[0xFF, 0xD8][..], &[0xFF, 0xD8, 0xFF], &[0xFF, 0xD8, 0xFF, 0xD9], &[0xFF, 0xD8, 0, 0, 0, 0]] {
            assert!(decode_gray(junk, None).is_err());
        }
    }

    /// Every .jpg in $KPW6_JPEG_CORPUS (the test pages plus `tools/gen_jpeg_fixtures.py --corpus`):
    /// decoder vs zune-jpeg at full scale (asserted), and the opt-in DCT-scaled pipeline vs the
    /// full-scale one at the screen size (only reported: screentone makes it differ, see
    /// --dct-scale in main.rs). As a control, the same comparison for an exact area-average (box)
    /// reduction of the full decode to the DCT-scaled size: any two-step reduction moves the
    /// moiré, not just the reduced IDCT.
    /// `KPW6_JPEG_CORPUS=testdata/generated cargo test --release corpus -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn corpus() {
        let dir = std::env::var("KPW6_JPEG_CORPUS").expect("set KPW6_JPEG_CORPUS");
        let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
        files.retain(|p| p.extension().is_some_and(|e| e == "jpg"));
        files.sort();
        let t = Target { w: 1272, h: 1696, max_trim_pct: 12 };
        // prepare() in main.rs without the tone/quantize steps. `size` overrides fit(), whose
        // rounding can differ by a pixel between a reduced and a full-size page.
        let page = |g: &Gray, crop_on: bool, size: Option<(usize, usize)>| {
            let c;
            let g = if crop_on {
                c = crop(g, autocrop(g, 235, 5, 12));
                &c
            } else {
                g
            };
            let (w, h) = size.unwrap_or_else(|| fit(g.w, g.h, t.w, t.h));
            resample(g, w, h, Filter::Tent)
        };
        for p in files {
            let data = std::fs::read(&p).unwrap();
            let name = p.file_name().unwrap().to_string_lossy();
            let a = full(&data);
            let b = zune(&data);
            let (d, ps) = (max_diff(&a.px, &b.px), psnr(&a.px, &b.px));
            println!("{name}: {}x{} vs zune: max diff {d}, PSNR {ps:.2} dB", a.w, a.h);
            assert!(d <= 2 && ps >= 45.0, "{name}");
            let one = decode_jpeg_with(&data, |_, _| 8, JPEG_MAX_MEMORY, usize::MAX).unwrap();
            assert!(one.px == a.px, "{name}: two-thread decode differs from one-thread");
            for crop_on in [false, true] {
                let tc = Target { max_trim_pct: if crop_on { 12 } else { 0 }, ..t };
                let m = jpeg_scale(a.w, a.h, tc);
                if m == 8 {
                    println!("  crop={crop_on}: full size");
                    continue;
                }
                let s = decode_gray(&data, Some(tc)).unwrap();
                let fa = page(&a, crop_on, None);
                let size = Some((fa.w, fa.h));
                let fs = page(&s, crop_on, size);
                let fb = page(&resample(&a, s.w, s.h, Filter::Box), crop_on, size);
                println!(
                    "  crop={crop_on}: scale {m}/8 ({}x{}) -> {}x{}: PSNR {:.2} dB, max diff {}; box control {:.2} dB",
                    s.w, s.h, fs.w, fs.h, psnr(&fa.px, &fs.px), max_diff(&fa.px, &fs.px), psnr(&fa.px, &fb.px)
                );
            }
        }
    }
}
