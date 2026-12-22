//! Compressed image → 8-bit grayscale. JPEG via libjpeg-turbo (csrc/jpeg_gray.c: only the Y
//! component is entropy-decoded into pixels, Neon IDCT on the Kindle, big pages on both cores).
//! Still WebP via libwebp (see webp.rs): plain lossy files go straight to the Y plane,
//! everything else through RGB(A). image-webp (pure Rust) still handles animations and files
//! libwebp rejects, and serves as the `--webp-ref` reference. Both WebP routes give
//! bit-identical gray: VP8 and VP8L decoding are exact, image-webp converts YUV to RGB the way
//! libwebp does, and the post-processing is shared (checked by the tests below).

use std::io::Cursor;
use std::sync::atomic::{AtomicUsize, Ordering};

use image_webp::vp8::Vp8Decoder;
use image_webp::WebPDecoder;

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

/// Longest side: JPEG's own limit in libjpeg. Long strips (webtoons) come tens of thousands of
/// pixels tall and only a few hundred wide, well under `MAX_PIXELS`; the reader makes their
/// screens a chunk at a time (main.rs `STRIP_CHUNK`).
const MAX_DIM: usize = 65500;
/// ~40 Mpx: a 40 MB Luma buffer plus crop/resample copies stays well inside the ~370 MB that is
/// free on a 1 GB, swapless PW6 with the framework still running. That is one byte a pixel;
/// colour routes hold more and are capped by `MAX_BYTES` as well.
const MAX_PIXELS: u64 = 40 << 20;
/// Cap on what one decode holds at once on a colour route (PNG, libwebp's RGB(A), image-webp):
/// the full-size RGB(A) buffer at 3–4 bytes a pixel, the decoder's own frame and animation
/// canvas where it keeps them, and the gray result. Up to three decodes run together (two
/// prefetches, main.rs `MAX_JOBS`, and the page on screen), and 3 × 100 MB still fits in the
/// ~370 MB free. A 1800×2560 page needs about 18–60 MB, depending on the route.
const MAX_BYTES: u64 = 100 << 20;
/// Cap on libjpeg's whole-image buffers. Only progressive (and multi-scan) files need one: every
/// coefficient of every component at 2 bytes, e.g. 72 MB for a 24 Mpx 4:2:0 page. Larger files
/// fail with an error instead of pushing the swapless Kindle into the OOM killer.
const JPEG_MAX_MEMORY: usize = 160 << 20;

/// Every format's size check, before anything image-sized is allocated: at most `MAX_DIM` per
/// side (a few pixels can still declare a huge side, which later size maths must not see) and
/// `MAX_PIXELS` in all.
fn check_size(kind: &str, w: u64, h: u64) -> Result<(), String> {
    if w > MAX_DIM as u64 || h > MAX_DIM as u64 {
        return Err(format!("{kind}: {w}x{h} exceeds {MAX_DIM} px per side"));
    }
    if w == 0 || h == 0 || w * h > MAX_PIXELS {
        return Err(format!("{kind}: {w}x{h} is empty or larger than {} Mpx", MAX_PIXELS >> 20));
    }
    Ok(())
}

/// `bytes`: what decoding a `w`x`h` image this way holds at its peak (see `MAX_BYTES`).
fn check_bytes(kind: &str, w: usize, h: usize, bytes: u64) -> Result<(), String> {
    if bytes > MAX_BYTES {
        return Err(format!(
            "{kind}: {w}x{h} needs about {} MB to decode in colour, over the {} MB cap",
            bytes.div_ceil(1 << 20),
            MAX_BYTES >> 20
        ));
    }
    Ok(())
}

/// Decodes in flight (all threads). A JPEG is only split across both cores when it is the only
/// one: the split costs ~37% more CPU (the lower thread entropy-decodes the top rows to skip
/// them), so with two decodes running at once one thread each is faster (PW6, page_big and
/// page_tall together: 242 / 112 ms split, 177 / 82 ms not).
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

struct InFlight;
impl Drop for InFlight {
    fn drop(&mut self) {
        IN_FLIGHT.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Tests' shorthand for the reader's default decoders.
#[cfg(test)]
pub fn decode_gray(data: &[u8]) -> Result<Gray, String> {
    decode_gray_with(data, WebpDecoder::Libwebp, false)
}

/// `color`: turn a colour JPEG into gray with per-page weights that keep colour contrast
/// (img::color) instead of plain luma.
pub fn decode_gray_with(data: &[u8], webp: WebpDecoder, color: bool) -> Result<Gray, String> {
    let (mut g, chroma) = decode_page(data, webp, color)?;
    if !chroma.is_empty() {
        super::color::decolor(&mut g, &chroma);
    }
    Ok(g)
}

/// `decode_gray_with`, also saying whether the data ended early (`Decoded::short`).
pub fn decode_gray_noting(data: &[u8], webp: WebpDecoder, color: bool) -> Result<(Gray, bool), String> {
    let Decoded { gray: mut g, chroma, short } = decode_page_noting(data, webp, color)?;
    if !chroma.is_empty() {
        super::color::decolor(&mut g, &chroma);
    }
    Ok((g, short))
}

/// Luma, and with `color` the chroma of a colour JPEG for img::color (Cb,Cr pairs at half size,
/// see there; empty for anything else). The caller turns them into gray with
/// `color::decolor`, or ignores the chroma for plain luma.
pub fn decode_page(data: &[u8], webp: WebpDecoder, color: bool) -> Result<(Gray, Vec<u8>), String> {
    decode_page_noting(data, webp, color).map(|d| (d.gray, d.chroma))
}

/// What `decode_page_noting` gives.
pub struct Decoded {
    pub gray: Gray,
    pub chroma: Vec<u8>,
    /// The data ended before the image did: a JPEG cut short or missing a piece, whose rows from
    /// there on are gray fill (libjpeg goes on rather than failing).
    pub short: bool,
}

/// `decode_page`, also saying whether the data was short.
pub fn decode_page_noting(data: &[u8], webp: WebpDecoder, color: bool) -> Result<Decoded, String> {
    let alone = IN_FLIGHT.fetch_add(1, Ordering::Relaxed) == 0;
    let _guard = InFlight;
    if data.starts_with(&[0xFF, 0xD8]) {
        let d = decode_jpeg_page(
            data,
            |_, _| 8,
            JPEG_MAX_MEMORY,
            if alone { SPLIT_MIN_PIXELS } else { usize::MAX },
            color,
        )?;
        return Ok(match jpeg_orientation(data) {
            1 => d,
            o => Decoded { gray: orient(&d.gray, o), chroma: orient_chroma(&d.chroma, d.gray.w, d.gray.h, o), ..d },
        });
    }
    decode_other(data, webp, color).map(|(gray, chroma)| Decoded { gray, chroma, short: false })
}

/// WebP and PNG; with `color` also their chroma when they have any (libwebp and PNG routes;
/// image-webp's fallback stays plain luma).
fn decode_other(data: &[u8], webp: WebpDecoder, color: bool) -> Result<(Gray, Vec<u8>), String> {
    if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        if webp == WebpDecoder::ImageWebp {
            return decode_webp_image_webp(data).map(|g| (g, vec![]));
        }
        let mut chroma = Vec::new();
        match decode_webp_libwebp(data, color.then_some(&mut chroma))? {
            Fast::Done(g) => Ok((g, chroma)),
            Fast::Skip => decode_webp_image_webp(data).map(|g| (g, vec![])),
            Fast::Failed(e) => {
                decode_webp_image_webp(data).map(|g| (g, vec![])).map_err(|e2| format!("{e}; image-webp: {e2}"))
            }
        }
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        decode_png(data, color)
    } else if data.starts_with(b"GIF8") {
        let check = |w: usize, h: usize, bytes: u64| {
            check_size("gif", w as u64, h as u64)?;
            check_bytes("gif", w, h, bytes)
        };
        super::gif::decode(data, check).map(|g| (g, vec![]))
    } else {
        Err("unsupported image format (expected JPEG, WebP, PNG or GIF)".into())
    }
}

/// One line about a JPEG's encoding, for `kpw6 jpeginfo` (headers only, nothing decoded).
pub fn jpeg_info(data: &[u8]) -> Result<String, String> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return Err("not a JPEG".into());
    }
    let (_, h) = turbo::Decoder::new(data, JPEG_MAX_MEMORY)?;
    Ok(format!(
        "{}x{} comps={} cs={} prec={} prog={} arith={} lossless={} chroma_syms dc={} ac={} q={}",
        h.width,
        h.height,
        h.components,
        h.color_space,
        h.precision,
        h.progressive,
        h.arith,
        h.lossless,
        h.chroma_dc_syms,
        h.chroma_ac_syms,
        jpeg_quality(data).map_or("?".into(), |q| q.to_string())
    ))
}

/// The EXIF Orientation (tag 0x0112) of a JPEG, 1..=8, as cameras and phones write it in an
/// APP1 Exif segment before the image data: how the stored picture has to be turned (or
/// mirrored) to be upright. 1 (as stored) when there is none or it cannot be read.
pub fn jpeg_orientation(data: &[u8]) -> u8 {
    let mut at = 2;
    // Markers up to the first scan; the Exif segment comes right after SOI or APP0.
    while let Some(&[0xFF, m, hi, lo]) = data.get(at..at + 4) {
        if m == 0xDA || m == 0xD9 {
            break;
        }
        let len = u16::from_be_bytes([hi, lo]) as usize;
        if len < 2 {
            break;
        }
        let seg = data.get(at + 4..at + 2 + len).unwrap_or(&[]);
        if m == 0xE1 && seg.starts_with(b"Exif\0\0") {
            return exif_orientation(&seg[6..]).unwrap_or(1);
        }
        at += 2 + len;
    }
    1
}

/// Orientation from the TIFF structure of an Exif segment: IFD0's 0x0112 entry, a SHORT.
fn exif_orientation(t: &[u8]) -> Option<u8> {
    let be = match t.get(..4)? {
        [b'I', b'I', 42, 0] => false,
        [b'M', b'M', 0, 42] => true,
        _ => return None,
    };
    let u16at = |o: usize| -> Option<u16> {
        let b = [*t.get(o)?, *t.get(o + 1)?];
        Some(if be { u16::from_be_bytes(b) } else { u16::from_le_bytes(b) })
    };
    let u32at = |o: usize| -> Option<u32> {
        let b = [*t.get(o)?, *t.get(o + 1)?, *t.get(o + 2)?, *t.get(o + 3)?];
        Some(if be { u32::from_be_bytes(b) } else { u32::from_le_bytes(b) })
    };
    let ifd = u32at(4)? as usize;
    let n = u16at(ifd)? as usize;
    (0..n)
        .find_map(|i| {
            let e = ifd.checked_add(2 + 12 * i)?;
            (u16at(e)? == 0x0112 && u16at(e + 2)? == 3).then(|| u16at(e + 8))?
        })
        .and_then(|o| u8::try_from(o).ok())
        .filter(|o| (1..=8).contains(o))
}

/// Where pixel (x, y) of a picture turned by EXIF orientation `o` comes from in the stored
/// `w`×`h` picture; the turned size is (w, h), or (h, w) for 5 to 8.
fn oriented_from(o: u8, x: usize, y: usize, w: usize, h: usize) -> (usize, usize) {
    match o {
        2 => (w - 1 - x, y),
        3 => (w - 1 - x, h - 1 - y),
        4 => (x, h - 1 - y),
        5 => (y, x),
        6 => (y, h - 1 - x),
        7 => (w - 1 - y, h - 1 - x),
        8 => (w - 1 - y, x),
        _ => (x, y),
    }
}

/// `g` turned (or mirrored) upright as EXIF orientation `o` says.
fn orient(g: &Gray, o: u8) -> Gray {
    let (w, h) = (g.w, g.h);
    let (ow, oh) = if o >= 5 { (h, w) } else { (w, h) };
    let mut px = Vec::with_capacity(w * h);
    for y in 0..oh {
        px.extend((0..ow).map(|x| {
            let (sx, sy) = oriented_from(o, x, y, w, h);
            g.px[sy * w + sx]
        }));
    }
    Gray { w: ow, h: oh, px }
}

/// The chroma (Cb,Cr pairs at half size, see img::color) of a `w`×`h` picture, turned as
/// `orient` turns the picture: each pair is the one under the stored pixel that the turned
/// pair's first pixel comes from (with an odd side mirrored, the 2×2 blocks do not line up).
/// Empty stays empty.
fn orient_chroma(c: &[u8], w: usize, h: usize, o: u8) -> Vec<u8> {
    let cw = w.div_ceil(2);
    if c.len() < cw * h.div_ceil(2) * 2 {
        return Vec::new();
    }
    let (ow, oh) = if o >= 5 { (h, w) } else { (w, h) };
    let mut out = Vec::with_capacity(ow.div_ceil(2) * oh.div_ceil(2) * 2);
    for y in (0..oh).step_by(2) {
        for x in (0..ow).step_by(2) {
            let (sx, sy) = oriented_from(o, x, y, w, h);
            let at = (sy / 2 * cw + sx / 2) * 2;
            out.extend_from_slice(&c[at..at + 2]);
        }
    }
    out
}

/// Rows `y0..y1` of a JPEG as `decode_page_noting` gives them (luma, and with `color` the chroma
/// of a colour file), without the work for the other rows: libjpeg only entropy-decodes the rows
/// above and stops after `y1`. Decoding starts at row `top` <= `y0` (a row libjpeg can start at,
/// even when there is chroma), so the rows given are `top..y1`. None for a file that cannot start
/// part-way (progressive, arithmetic coded) or that is not a JPEG.
pub fn decode_jpeg_rows(data: &[u8], color: bool, y0: usize, y1: usize) -> Result<Option<(Decoded, usize)>, String> {
    // A turned photo's rows are not the page's rows.
    if !data.starts_with(&[0xFF, 0xD8]) || jpeg_orientation(data) != 1 {
        return Ok(None);
    }
    let (mut dec, hdr) = turbo::Decoder::new(data, JPEG_MAX_MEMORY)?;
    check_size("jpeg", hdr.width as u64, hdr.height as u64)?;
    // As decode_jpeg_page: no chroma for a file whose tables show it was gray.
    let color = color && !(hdr.chroma_dc_syms == 1 && hdr.chroma_ac_syms == 1);
    let (ow, oh, has_chroma) = dec.start(8, color)?;
    if y0 >= y1 || y1 > oh {
        return Err(format!("jpeg: rows {y0}..{y1} of {oh}"));
    }
    let unit = dec.split_rows();
    if unit == 0 || hdr.arith != 0 {
        return Ok(None);
    }
    let step = if has_chroma && unit % 2 == 1 { unit * 2 } else { unit };
    let top = y0 / step * step;
    let rows = y1 - top;
    let mut px = vec![0u8; ow * rows];
    let mut chroma = if has_chroma { vec![128u8; ow.div_ceil(2) * 2 * rows.div_ceil(2)] } else { vec![] };
    dec.decode_rows(&mut px, &mut chroma, top, y1)?;
    let short = dec.short_data();
    Ok(Some((Decoded { gray: Gray { w: ow, h: rows, px }, chroma, short }, top)))
}

/// Whether a JPEG's data ends before its image does (`Decoded::short`), checked cheaply at an
/// eighth of the size: the entropy-coded data is all read, but little else is done. False for
/// anything that is not a JPEG, or one that does not decode at all (reading it says so).
pub fn jpeg_short(data: &[u8]) -> bool {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return false;
    }
    let check = || -> Result<bool, String> {
        let (mut dec, hdr) = turbo::Decoder::new(data, JPEG_MAX_MEMORY)?;
        check_size("jpeg", hdr.width as u64, hdr.height as u64)?;
        let (w, h, _) = dec.start(1, false)?;
        let mut px = vec![0u8; w * h];
        dec.decode_rows(&mut px, &mut [], 0, h)?;
        Ok(dec.short_data())
    };
    check().unwrap_or(false)
}

/// The IJG quality (1..100) the first quantisation table matches best: its sum against the
/// standard luminance table's, scaled the way libjpeg scales it. None without a DQT.
pub fn jpeg_quality(data: &[u8]) -> Option<u32> {
    const STD: [u32; 64] = [
        16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56, 14, 17, 22, 29,
        51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92, 49, 64, 78, 87, 103, 121,
        120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
    ];
    let mut i = 2;
    while i + 4 <= data.len() && data[i] == 0xFF {
        let (m, len) = (data[i + 1], u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize);
        if m == 0xDA || len < 2 {
            return None;
        }
        let seg = data.get(i + 4..i + 2 + len)?;
        if m == 0xDB && !seg.is_empty() {
            let wide = seg[0] >> 4 != 0;
            let vals: Vec<u32> = if wide {
                seg.get(1..129)?.chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]]) as u32).collect()
            } else {
                seg.get(1..65)?.iter().map(|&v| v as u32).collect()
            };
            // The quality whose table (built as libjpeg builds it, rounded and clamped to 1..255,
            // or 1..32767 for 16-bit tables) has the closest sum: exact for IJG/Pillow files,
            // q100 (all ones) and q1..19 (clamped at 255) included.
            let sum: i64 = vals.iter().map(|&v| v as i64).sum();
            let max = if wide { 32767 } else { 255 };
            let table_sum = |q: i64| -> i64 {
                let scale = if q < 50 { 5000 / q } else { 200 - 2 * q };
                STD.iter().map(|&b| ((b as i64 * scale + 50) / 100).clamp(1, max)).sum()
            };
            return (1..=100).min_by_key(|&q| ((table_sum(q) - sum).abs(), -q)).map(|q| q as u32);
        }
        i += 2 + len;
    }
    None
}

/// Pages from this size up are decoded on both cores (see csrc/jpeg_gray.c).
const SPLIT_MIN_PIXELS: usize = 1 << 20;
/// Share of the rows decoded by the thread that starts at the top. The other thread first has to
/// entropy-decode those rows without producing them, which costs ~57% of decoding them (PW6:
/// 47 of 81 ms for page_tall.jpg, 99 of 177 ms for page_big.jpg), so in theory both finish
/// together at 1 / (2 - 0.57) ≈ 70%. Measured on the PW6 (0.55..0.80 in steps of 0.05), 0.65 is
/// fastest: the top thread also pays for the thread start and most first-touch page faults.
const SPLIT_TOP: f64 = 0.65;

/// `scale(w, h)` picks M (decode at M/8) from the header size (tests only; the reader always
/// decodes at 8/8); Huffman-coded outputs of at least `split_min` pixels are decoded by two
/// threads when the file allows it. Arithmetic-coded ones never are: entropy decoding is nearly
/// all their work, so skipping the top rows saves almost nothing.
#[cfg(test)]
fn decode_jpeg_with(
    data: &[u8],
    scale: impl FnOnce(usize, usize) -> u32,
    max_memory: usize,
    split_min: usize,
    color: bool,
) -> Result<Gray, String> {
    let Decoded { gray: mut g, chroma, .. } = decode_jpeg_page(data, scale, max_memory, split_min, color)?;
    if !chroma.is_empty() {
        super::color::decolor(&mut g, &chroma);
    }
    Ok(g)
}

fn decode_jpeg_page(
    data: &[u8],
    scale: impl FnOnce(usize, usize) -> u32,
    max_memory: usize,
    split_min: usize,
    color: bool,
) -> Result<Decoded, String> {
    let (mut dec, hdr) = turbo::Decoder::new(data, max_memory)?;
    let (w, h) = (hdr.width as usize, hdr.height as usize);
    // Before anything image-sized is allocated, here or inside libjpeg.
    check_size("jpeg", w as u64, h as u64)?;
    let m = scale(w, h);
    // Optimised Huffman tables with a single chroma DC and AC symbol: the encoder saw a gray
    // image, so there is no colour to find (and decoding chroma would cost ~30% more).
    let gray_tables = hdr.chroma_dc_syms == 1 && hdr.chroma_ac_syms == 1;
    let color = color && !gray_tables;
    let (ow, oh, has_chroma) = dec.start(m, color)?;
    let mut px = vec![0u8; ow * oh];
    let cw = ow.div_ceil(2) * 2;
    let mut chroma = if has_chroma { vec![128u8; cw * oh.div_ceil(2)] } else { vec![] };
    let finish = |px: Vec<u8>, chroma: Vec<u8>, short: bool| Decoded { gray: Gray { w: ow, h: oh, px }, chroma, short };
    let unit = dec.split_rows();
    // With chroma, the lower decoder also starts on an even row (the chroma plane is at half
    // height); a 4:4:4 file decoded at an odd M/8 has an odd row unit.
    let step = if has_chroma && unit % 2 == 1 { unit * 2 } else { unit };
    let split = (oh as f64 * SPLIT_TOP) as usize / step.max(1) * step;
    if unit == 0 || hdr.arith != 0 || ow * oh < split_min || split == 0 || split >= oh {
        dec.decode_rows(&mut px, &mut chroma, 0, oh)?;
        return Ok(finish(px, chroma, dec.short_data()));
    }
    let (top, bottom) = px.split_at_mut(split * ow);
    let (ctop, cbottom) = chroma.split_at_mut(if has_chroma { split / 2 * cw } else { 0 });
    let two = std::thread::scope(|s| {
        // A second, independent decompressor over the same bytes (libjpeg objects are not
        // shared between threads).
        let lower = std::thread::Builder::new().name("jpeg-lower".into()).spawn_scoped(s, move || {
            let (mut dec2, _) = turbo::Decoder::new(data, max_memory)?;
            if dec2.start(m, color)? != (ow, oh, has_chroma) {
                return Err("jpeg: second decoder disagrees on the size".to_string());
            }
            dec2.decode_rows(bottom, cbottom, split, oh).map(|()| dec2.short_data())
        });
        // If no thread can be created (s.spawn() would panic, i.e. abort the reader), this
        // decoder has not started yet and does the whole image below.
        let lower = lower.ok()?;
        let upper = dec.decode_rows(top, ctop, 0, split);
        let lower = lower.join().unwrap_or_else(|_| Err("jpeg: decoder thread panicked".into()));
        // The lower decoder has read all the data the upper one did, and the rest.
        Some(upper.and(lower))
    });
    let short = match two {
        Some(r) => r? || dec.short_data(),
        None => {
            dec.decode_rows(&mut px, &mut chroma, 0, oh)?;
            dec.short_data()
        }
    };
    Ok(finish(px, chroma, short))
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
        pub chroma_dc_syms: i32,
        pub chroma_ac_syms: i32,
    }

    extern "C" {
        fn kj_new() -> *mut KjDec;
        fn kj_free(d: *mut KjDec);
        fn kj_message(d: *const KjDec) -> *const c_char;
        fn kj_read_header(d: *mut KjDec, data: *const u8, len: usize, max_memory: c_long, h: *mut Header) -> c_int;
        fn kj_start(
            d: *mut KjDec,
            scale_num: c_uint,
            want_chroma: c_int,
            out_w: *mut u32,
            out_h: *mut u32,
            has_chroma: *mut c_int,
        ) -> c_int;
        fn kj_split_rows(d: *mut KjDec) -> c_int;
        fn kj_short_data(d: *const KjDec) -> c_int;
        fn kj_decode_rows(
            d: *mut KjDec,
            out: *mut u8,
            out_len: usize,
            chroma: *mut u8,
            chroma_len: usize,
            y0: u32,
            y1: u32,
        ) -> c_int;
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

        /// Pick the output color space and decode at `scale`/8; returns the output size and
        /// whether `decode_rows` will also deliver chroma (asked for, and a colour file).
        pub fn start(&mut self, scale: u32, want_chroma: bool) -> Result<(usize, usize, bool), String> {
            let (mut w, mut h, mut c) = (0u32, 0u32, 0 as c_int);
            // SAFETY: valid decoder and out-pointers.
            self.check("setup", unsafe {
                kj_start(self.d.as_ptr(), scale, want_chroma as c_int, &mut w, &mut h, &mut c)
            })?;
            Ok((w as usize, h as usize, c != 0))
        }

        /// After `start`: the row multiple at which `decode_rows` may begin, or 0 if only at 0.
        pub fn split_rows(&mut self) -> usize {
            // SAFETY: valid decoder.
            unsafe { kj_split_rows(self.d.as_ptr()) }.max(0) as usize
        }

        /// Decode output rows `y0..y1` into `out` (stride = width, first row = `y0`), and their
        /// chroma (if `start` said so) into `chroma`: Cb,Cr pairs of the even rows and columns,
        /// row stride (width + 1) / 2 * 2. Can only be called once per decoder.
        pub fn decode_rows(&mut self, out: &mut [u8], chroma: &mut [u8], y0: usize, y1: usize) -> Result<(), String> {
            let (a, b) =
                (u32::try_from(y0).map_err(|_| "jpeg: bad row")?, u32::try_from(y1).map_err(|_| "jpeg: bad row")?);
            // SAFETY: the C side checks (y1 - y0) * width against `out.len()`, and the chroma rows
            // against `chroma.len()`, before writing.
            self.check("decode", unsafe {
                kj_decode_rows(self.d.as_ptr(), out.as_mut_ptr(), out.len(), chroma.as_mut_ptr(), chroma.len(), a, b)
            })
        }

        /// After `decode_rows`: whether the data ran out before those rows were done (the rest is
        /// gray fill).
        pub fn short_data(&self) -> bool {
            // SAFETY: valid decoder.
            unsafe { kj_short_data(self.d.as_ptr()) != 0 }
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
/// `chroma`: also fill this with the image's chroma (see `decode_page`).
fn decode_webp_libwebp(data: &[u8], chroma: Option<&mut Vec<u8>>) -> Result<Fast, String> {
    let Some(info) = webp::probe(data) else { return Ok(Fast::Skip) };
    if info.format == webp::Format::Other {
        return Ok(Fast::Skip);
    }
    check_size("webp", info.w as u64, info.h as u64)?;
    let px = if info.format == webp::Format::Lossy && find_plain_vp8_chunk(data).is_some() {
        webp::decode_yuv(data, &info, chroma.is_some()).map(|(mut y, uv)| {
            y_plane_to_gray(&mut y);
            if let (Some(c), Some((u, v))) = (chroma, uv) {
                *c = uv_to_chroma(&u, &v);
            }
            y
        })
    } else {
        let alpha = vp8x_alpha_flag(data).unwrap_or(info.has_alpha);
        let bpp = if alpha { 4 } else { 3 };
        // RGB(A), the gray result, and the chroma at a quarter size, two bytes each.
        let n = (info.w * info.h) as u64;
        check_bytes("webp", info.w, info.h, n * bpp as u64 + n + if chroma.is_some() { n / 2 } else { 0 })?;
        webp::decode_rgb(data, &info, alpha).map(|rgb| {
            if let Some(c) = chroma {
                *c = rgb_chroma(&rgb, info.w * bpp, info.w, info.h, bpp);
            }
            rgb_to_gray(&rgb, bpp)
        })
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

/// VP8's U and V planes (limited range, already at half size) as `decode_page`'s chroma: Cb,Cr
/// pairs, stretched to full range like a JPEG's.
fn uv_to_chroma(u: &[u8], v: &[u8]) -> Vec<u8> {
    let full = |c: u8| (128 + ((c as i32 - 128) * 255 + 112) / 224).clamp(0, 255) as u8;
    u.iter().zip(v).flat_map(|(&u, &v)| [full(u), full(v)]).collect()
}

/// Whether RGB(A) rows hold colour worth keeping: on a sample grid, at least 0.5% of pixels
/// whose channels differ by more than 12 (less cannot reach img::color's "coloured" chroma of
/// 20). Black-and-white pages saved as RGB then cost nothing extra, like a JPEG with gray tables.
fn has_colour(px: &[u8], stride: usize, w: usize, h: usize, bpp: usize) -> bool {
    let st = ((w * h) as f64 / 16000.0).sqrt().max(1.0) as usize;
    let (mut n, mut coloured) = (0usize, 0usize);
    for y in (0..h).step_by(st) {
        let row = &px[y * stride..];
        for x in (0..w).step_by(st) {
            let p = &row[x * bpp..x * bpp + 3];
            let (lo, hi) = (p[0].min(p[1]).min(p[2]), p[0].max(p[1]).max(p[2]));
            coloured += (hi - lo > 12 && (bpp == 3 || row[x * bpp + 3] > 32)) as usize;
            n += 1;
        }
    }
    coloured * 200 >= n.max(1)
}

/// BT.601 full-range chroma of 8-bit RGB(A) rows (`stride` bytes apart; alpha composited over
/// white), averaged over each 2x2 block: Cb,Cr pairs at half size as `decode_page` returns them.
/// Empty when the image has (nearly) no colour.
fn rgb_chroma(px: &[u8], stride: usize, w: usize, h: usize, bpp: usize) -> Vec<u8> {
    if !has_colour(px, stride, w, h, bpp) {
        return Vec::new();
    }
    rgb_chroma_of(px, stride, w, h, bpp)
}

/// `rgb_chroma`, whether or not the rows have colour.
fn rgb_chroma_of(px: &[u8], stride: usize, w: usize, h: usize, bpp: usize) -> Vec<u8> {
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let mut out = vec![0u8; cw * ch * 2];
    for (cy, o) in out.chunks_exact_mut(cw * 2).enumerate() {
        let r0 = &px[2 * cy * stride..];
        let r1 = if 2 * cy + 1 < h { &px[(2 * cy + 1) * stride..] } else { r0 };
        for (cx, o) in o.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let x0 = 2 * cx * bpp;
            let x1 = if 2 * cx + 1 < w { x0 + bpp } else { x0 };
            let (mut r, mut g, mut b) = (0i32, 0i32, 0i32);
            for p in [&r0[x0..x0 + bpp], &r0[x1..x1 + bpp], &r1[x0..x0 + bpp], &r1[x1..x1 + bpp]] {
                let (pr, pg, pb) = (p[0] as i32, p[1] as i32, p[2] as i32);
                if bpp == 4 && p[3] < 255 {
                    let a = p[3] as i32;
                    let c = |v: i32| (v * a + 255 * (255 - a) + 127) / 255;
                    (r, g, b) = (r + c(pr), g + c(pg), b + c(pb));
                } else {
                    (r, g, b) = (r + pr, g + pg, b + pb);
                }
            }
            // Sums of four: the >> 10 is the 2x2 average and the 1/256 of the coefficients.
            o[0] = (128 + ((-43 * r - 85 * g + 128 * b) >> 10)).clamp(0, 255) as u8;
            o[1] = (128 + ((128 * r - 107 * g - 21 * b) >> 10)).clamp(0, 255) as u8;
        }
    }
    out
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

/// PNG (some PicACG pages are PNG): any bit depth or colour type, expanded to 8-bit, then to
/// gray like WebP (BT.601 luma, alpha composited over white). Only the first frame of an APNG.
fn decode_png(data: &[u8], color: bool) -> Result<(Gray, Vec<u8>), String> {
    let limits = png::Limits { bytes: (MAX_PIXELS as usize) * 4 + (16 << 20) };
    let mut dec = png::Decoder::new_with_limits(Cursor::new(data), limits);
    dec.set_transformations(png::Transformations::normalize_to_color8());
    let mut r = dec.read_info().map_err(|e| format!("png: {e}"))?;
    let (w, h) = (r.info().width as usize, r.info().height as usize);
    check_size("png", w as u64, h as u64)?;
    let size = r.output_buffer_size().ok_or("png: too large")?;
    // The 8-bit rows, the gray result, and for colour the chroma (see `rgb_chroma`). A gray PNG
    // stays within the pixel cap's budget; RGB(A) holds up to four times as much.
    let n = (w * h) as u64;
    check_bytes("png", w, h, size as u64 + n + if color { n / 2 } else { 0 })?;
    let mut buf = vec![0u8; size];
    let fi = r.next_frame(&mut buf).map_err(|e| format!("png decode: {e}"))?;
    let bpp = match fi.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        c => return Err(format!("png: unexpected {c:?} output")),
    };
    if fi.bit_depth != png::BitDepth::Eight || fi.line_size < w * bpp || buf.len() < fi.line_size * h {
        return Err("png: unexpected output layout".into());
    }
    let chroma = if color && bpp >= 3 { rgb_chroma(&buf, fi.line_size, w, h, bpp) } else { Vec::new() };
    let px = png_gray(&buf, fi.line_size, w, h, bpp);
    Ok((Gray { w, h, px }, chroma))
}

/// 8-bit PNG rows (`stride` bytes apart, `bpp` samples a pixel) as gray: alpha composited over
/// white, colour as BT.601 luma.
fn png_gray(buf: &[u8], stride: usize, w: usize, h: usize, bpp: usize) -> Vec<u8> {
    let mut px = Vec::with_capacity(w * h);
    for row in buf.chunks_exact(stride).take(h) {
        let row = &row[..w * bpp];
        match bpp {
            1 => px.extend_from_slice(row),
            2 => px.extend(
                row.as_chunks::<2>()
                    .0
                    .iter()
                    .map(|p| ((p[0] as u32 * p[1] as u32 + 255 * (255 - p[1] as u32) + 127) / 255) as u8),
            ),
            _ => px.extend(rgb_to_gray(row, bpp)),
        }
    }
    px
}

/// Rows `y0..y1` of a PNG as `decode_page_noting` gives them (luma, and with `color` the chroma
/// of a colour file, given whether or not these rows have colour: the caller has the page's own
/// colour weights), holding only those rows: the rows above are inflated and passed over, the
/// rows below not read. The rows given start at the even row `top` <= `y0` (chroma averages
/// pairs of rows) and end at `y1`, or one row after it to finish a pair. None for an interlaced
/// or animated PNG, one whose data fails part-way (`decode_page` says how), or not a PNG.
pub fn decode_png_rows(data: &[u8], color: bool, y0: usize, y1: usize) -> Result<Option<(Decoded, usize)>, String> {
    if !data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Ok(None);
    }
    let limits = png::Limits { bytes: (MAX_PIXELS as usize) * 4 + (16 << 20) };
    let mut dec = png::Decoder::new_with_limits(Cursor::new(data), limits);
    dec.set_transformations(png::Transformations::normalize_to_color8());
    let Ok(mut r) = dec.read_info() else { return Ok(None) };
    if r.info().interlaced || r.info().animation_control.is_some() {
        return Ok(None);
    }
    let (w, h) = (r.info().width as usize, r.info().height as usize);
    check_size("png", w as u64, h as u64)?;
    if y0 >= y1 || y1 > h {
        return Err(format!("png: rows {y0}..{y1} of {h}"));
    }
    let (ct, depth) = r.output_color_type();
    let bpp = ct.samples();
    if depth != png::BitDepth::Eight || !(1..=4).contains(&bpp) {
        return Ok(None);
    }
    let top = y0 / 2 * 2;
    let end = (y1 + (y1 - top) % 2).min(h);
    let (line, rows) = (w * bpp, end - top);
    check_bytes("png", w, rows, (line * rows + w * rows + if color { w * rows / 2 } else { 0 }) as u64)?;
    let mut buf = Vec::with_capacity(line * rows);
    for y in 0..end {
        match r.next_row() {
            Ok(Some(row)) if row.data().len() >= line => {
                if y >= top {
                    buf.extend_from_slice(&row.data()[..line]);
                }
            }
            _ => return Ok(None),
        }
    }
    let chroma = if color && bpp >= 3 { rgb_chroma_of(&buf, line, w, rows, bpp) } else { Vec::new() };
    let px = png_gray(&buf, line, w, rows, bpp);
    Ok(Some((Decoded { gray: Gray { w, h: rows, px }, chroma, short: false }, top)))
}

/// Rows `y0..y1` of a JPEG, a PNG or a still WebP of `size` (width, height):
/// `decode_jpeg_rows`, `decode_png_rows` or `decode_webp_rows` (`webp` is the decoder the
/// whole page is decoded with; with image-webp, None). None for a picture of another size
/// (rows planned on the page turned, or on another version of the file).
pub fn decode_rows(
    data: &[u8],
    webp: WebpDecoder,
    color: bool,
    y0: usize,
    y1: usize,
    size: (usize, usize),
) -> Result<Option<(Decoded, usize)>, String> {
    if image_size(data) != Some(size) {
        return Ok(None);
    }
    if data.starts_with(b"\x89PNG") {
        decode_png_rows(data, color, y0, y1)
    } else if is_webp(data) {
        if webp != WebpDecoder::Libwebp {
            return Ok(None);
        }
        Ok(decode_webp_rows(data, color, y0, y1))
    } else {
        decode_jpeg_rows(data, color, y0, y1)
    }
}

fn is_webp(data: &[u8]) -> bool {
    data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP"
}

/// Rows `y0..y1` of a still WebP as `decode_page_noting` gives them through libwebp (the same
/// routes as `decode_webp_libwebp`; with `color` the chroma, given whether or not these rows
/// have colour, as for PNG), with libwebp asked for only those rows: it stops after the last of
/// them and holds no more. The rows given start at the even row `top` <= `y0` (chroma pairs
/// rows) and end at `y1`, or one row after it to finish a pair. None for an animation, a file
/// libwebp cannot read part-way, or one that fails (`decode_page` says how).
fn decode_webp_rows(data: &[u8], color: bool, y0: usize, y1: usize) -> Option<(Decoded, usize)> {
    let info = webp::probe(data).filter(|i| i.format != webp::Format::Other)?;
    if y0 >= y1 || y1 > info.h || check_size("webp", info.w as u64, info.h as u64).is_err() {
        return None;
    }
    let top = y0 / 2 * 2;
    let end = (y1 + (y1 - top) % 2).min(info.h);
    let (rows, crop) = (end - top, Some((top, end - top)));
    let (px, chroma) = if info.format == webp::Format::Lossy && find_plain_vp8_chunk(data).is_some() {
        let (mut y, uv) = webp::decode_yuv_rows(data, &info, color, crop).ok()?;
        y_plane_to_gray(&mut y);
        (y, uv.map_or_else(Vec::new, |(u, v)| uv_to_chroma(&u, &v)))
    } else {
        let alpha = vp8x_alpha_flag(data).unwrap_or(info.has_alpha);
        let bpp = if alpha { 4 } else { 3 };
        let n = (info.w * rows) as u64;
        check_bytes("webp", info.w, rows, n * bpp as u64 + n + if color { n / 2 } else { 0 }).ok()?;
        // Lossy to RGB(A): libwebp upsamples the chroma from the rows either side, which the
        // edge of a crop does not have; asked for two more rows each way, its rows are the
        // whole decode's.
        let rgb = if info.format == webp::Format::Lossy {
            let (a, b) = (top.saturating_sub(2), (end + 2).min(info.h));
            let line = info.w * bpp;
            let more = webp::decode_rgb_rows(data, &info, alpha, Some((a, b - a))).ok()?;
            more[(top - a) * line..(end - a) * line].to_vec()
        } else {
            webp::decode_rgb_rows(data, &info, alpha, crop).ok()?
        };
        let chroma = if color { rgb_chroma_of(&rgb, info.w * bpp, info.w, rows, bpp) } else { Vec::new() };
        (rgb_to_gray(&rgb, bpp), chroma)
    };
    Some((Decoded { gray: Gray { w: info.w, h: rows, px }, chroma, short: false }, top))
}

/// A JPEG's or PNG's width and height from its header, as decoded (a JPEG turned by its Exif
/// orientation is not; `decode_jpeg_rows` declines it anyway).
fn image_size(data: &[u8]) -> Option<(usize, usize)> {
    if is_webp(data) {
        return webp::probe(data).map(|i| (i.w, i.h));
    }
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        let w = u32::from_be_bytes(data.get(16..20)?.try_into().ok()?);
        let h = u32::from_be_bytes(data.get(20..24)?.try_into().ok()?);
        return Some((w as usize, h as usize));
    }
    let (_, hdr) = turbo::Decoder::new(data, JPEG_MAX_MEMORY).ok()?;
    Some((hdr.width as usize, hdr.height as usize))
}

fn decode_webp_generic(data: &[u8]) -> Result<Gray, String> {
    let mut dec = WebPDecoder::new(Cursor::new(data)).map_err(|e| format!("webp: {e:?}"))?;
    let (w, h) = dec.dimensions();
    check_size("webp", w as u64, h as u64)?;
    let bpp = if dec.has_alpha() { 4 } else { 3 };
    let size = dec.output_buffer_size().ok_or("webp: too large")?;
    // Our RGB(A) buffer and the gray result, plus image-webp's own frame (up to RGBA) and, for an
    // animation, its RGBA canvas.
    let n = w as u64 * h as u64;
    check_bytes("webp", w as usize, h as usize, size as u64 + n + 4 * n + if dec.is_animated() { 4 * n } else { 0 })?;
    let mut rgb = vec![0u8; size];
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
        let (chunks, rest) = px.as_chunks_mut::<16>();
        for c in chunks {
            c.iter_mut().for_each(|v| *v = y_to_gray(*v));
        }
        rest.iter_mut().for_each(|v| *v = y_to_gray(*v));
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
    use crate::img::pipeline::{resample, Filter};

    /// `data` (a JPEG) with an APP1 Exif segment saying Orientation `o`, in either byte order,
    /// after a JFIF APP0 and before the rest, as cameras write it.
    fn with_orientation(data: &[u8], o: u16, big_endian: bool) -> Vec<u8> {
        let u16b = |v: u16| if big_endian { v.to_be_bytes() } else { v.to_le_bytes() };
        let u32b = |v: u32| if big_endian { v.to_be_bytes() } else { v.to_le_bytes() };
        let mut tiff = Vec::new();
        tiff.extend_from_slice(if big_endian { b"MM" } else { b"II" });
        tiff.extend_from_slice(&u16b(42));
        tiff.extend_from_slice(&u32b(8));
        // Two entries: an image description first, so the tag is not always the first.
        tiff.extend_from_slice(&u16b(2));
        tiff.extend_from_slice(&u16b(0x010E));
        tiff.extend_from_slice(&u16b(2));
        tiff.extend_from_slice(&u32b(4));
        tiff.extend_from_slice(b"abc\0");
        tiff.extend_from_slice(&u16b(0x0112));
        tiff.extend_from_slice(&u16b(3));
        tiff.extend_from_slice(&u32b(1));
        tiff.extend_from_slice(&u16b(o));
        tiff.extend_from_slice(&[0, 0]);
        tiff.extend_from_slice(&u32b(0));
        let mut out = data[..2].to_vec();
        out.extend_from_slice(&[0xFF, 0xE0, 0, 16]);
        out.extend_from_slice(b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        out.extend_from_slice(&[0xFF, 0xE1]);
        out.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
        out.extend_from_slice(b"Exif\0\0");
        out.extend_from_slice(&tiff);
        out.extend_from_slice(&data[2..]);
        out
    }

    /// A photo's EXIF Orientation turns the page as the standard says: as PIL's exif_transpose,
    /// composed here of transposes and flips, gray and colour alike; values outside 1..=8 and
    /// damaged segments are taken as upright.
    #[test]
    fn exif_orientation_turns_the_page() {
        let t = |g: &Gray| Gray {
            w: g.h,
            h: g.w,
            px: (0..g.w).flat_map(|x| (0..g.h).map(move |y| (x, y))).map(|(x, y)| g.px[y * g.w + x]).collect(),
        };
        let fh = |g: &Gray| Gray {
            w: g.w,
            h: g.h,
            px: (0..g.h).flat_map(|y| (0..g.w).rev().map(move |x| (x, y))).map(|(x, y)| g.px[y * g.w + x]).collect(),
        };
        let fv = |g: &Gray| Gray { w: g.w, h: g.h, px: (0..g.h).rev().flat_map(|y| g.row(y).to_vec()).collect() };
        for name in ["huff.jpg", "gray.jpg", "prog420.jpg", "rgb444.jpg"] {
            let data = fixture(name);
            let plain = decode_gray(&data).unwrap();
            let want = |o: u16| match o {
                2 => fh(&plain),
                3 => fv(&fh(&plain)),
                4 => fv(&plain),
                5 => t(&plain),
                6 => fh(&t(&plain)),
                7 => fv(&fh(&t(&plain))),
                8 => fv(&t(&plain)),
                _ => plain.clone(),
            };
            for o in 0..=9 {
                for be in [false, true] {
                    let got = decode_gray(&with_orientation(&data, o, be)).unwrap();
                    let w = want(o);
                    assert_eq!((got.w, got.h), (w.w, w.h), "{name} orientation {o}");
                    assert!(got.px == w.px, "{name} orientation {o} big-endian {be}");
                }
            }
            // Colour: the chroma keeps its size for the turned page.
            for o in 1..=8 {
                let (g, c) = decode_page(&with_orientation(&data, o, false), WebpDecoder::Libwebp, true).unwrap();
                assert!(c.is_empty() || c.len() == g.w.div_ceil(2) * g.h.div_ceil(2) * 2, "{name} {o}");
            }
            // Rows alone are not decoded from a turned file (the caller decodes it whole).
            assert!(decode_jpeg_rows(&with_orientation(&data, 6, false), false, 0, 4).unwrap().is_none());
            if name != "prog420.jpg" {
                assert!(decode_jpeg_rows(&with_orientation(&data, 1, false), false, 0, 4).unwrap().is_some());
            }
        }
        // The chroma turns with the luma: on an even-sized page, each half-size plane turns
        // exactly as the page does.
        let data = fixture("strip420.jpg");
        let planes = |c: &[u8], w: usize, h: usize| -> [Gray; 2] {
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            [0, 1].map(|k| Gray { w: cw, h: ch, px: c.as_chunks::<2>().0.iter().map(|p| p[k]).collect() })
        };
        let (g, c) = decode_page(&data, WebpDecoder::Libwebp, true).unwrap();
        assert!(g.w % 2 == 0 && g.h % 2 == 0 && !c.is_empty());
        let upright = planes(&c, g.w, g.h);
        for o in 2..=8 {
            let (tg, tc) = decode_page(&with_orientation(&data, o, true), WebpDecoder::Libwebp, true).unwrap();
            for (k, p) in planes(&tc, tg.w, tg.h).iter().enumerate() {
                let u = &upright[k];
                let w = match o {
                    2 => fh(u),
                    3 => fv(&fh(u)),
                    4 => fv(u),
                    5 => t(u),
                    6 => fh(&t(u)),
                    7 => fv(&fh(&t(u))),
                    _ => fv(&t(u)),
                };
                assert!((p.w, p.h) == (w.w, w.h) && p.px == w.px, "strip420 orientation {o}, plane {k}");
            }
        }

        // A segment cut short or pointing past its end: upright, and no panic.
        let data = fixture("huff.jpg");
        let plain = decode_gray(&data).unwrap();
        let good = with_orientation(&data, 6, false);
        let app1 = good.windows(2).position(|w| w == [0xFF, 0xE1]).unwrap();
        for cut in 0..40 {
            let mut bad = good.clone();
            // Shorten what the segment says it holds: the rest is then read as markers or data.
            let len = (cut as u16 + 2).to_be_bytes();
            bad[app1 + 2..app1 + 4].copy_from_slice(&len);
            let _ = decode_gray(&bad);
            let mut odd = good.clone();
            odd[app1 + 4 + 6 + 4..app1 + 4 + 6 + 8].copy_from_slice(&(cut as u32 * 1000).to_le_bytes());
            let g = decode_gray(&odd).unwrap();
            if cut != 0 {
                assert_eq!((g.w, g.h), (plain.w, plain.h), "IFD offset {}", cut * 1000);
            }
        }
    }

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
        rgb.as_chunks::<3>()
            .0
            .iter()
            .map(|p| ((19595 * p[0] as u32 + 38470 * p[1] as u32 + 7471 * p[2] as u32 + 32768) >> 16) as u8)
            .collect()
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
        decode_gray(data).unwrap()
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
    fn jpeg_quality_of_ijg_tables() {
        // The fixtures (Pillow, quality 90 and 95), and hand-made DQT segments.
        for (name, q) in [("rgb420.jpg", 90), ("gray.jpg", 90), ("smooth.jpg", 95)] {
            assert_eq!(jpeg_quality(&fixture(name)), Some(q), "{name}");
        }
        assert_eq!(jpeg_quality(&[0xFF, 0xD8, 0xFF, 0xD9]), None);
        let dqt = |vals: &[u8]| {
            let mut d = vec![0xFF, 0xD8, 0xFF, 0xDB, 0, 67, 0];
            d.extend_from_slice(vals);
            d
        };
        // All ones is quality 100 (not 99); all 255 is one of the lowest.
        assert_eq!(jpeg_quality(&dqt(&[1; 64])), Some(100));
        assert!(jpeg_quality(&dqt(&[255; 64])).unwrap() <= 2);
    }

    #[test]
    fn chroma_mode_keeps_luma_and_splits_alike() {
        // Gray content in colour files: the chroma route must give exactly the luma route's
        // pixels (no weights are chosen), whole or split across two decoders.
        for name in ["huff.jpg", "prog420.jpg", "restart.jpg", "rgb.jpg", "gray.jpg", "cmyk.jpg", "optgray.jpg"] {
            let data = fixture(name);
            let luma = decode_jpeg_with(&data, |_, _| 8, JPEG_MAX_MEMORY, usize::MAX, false).unwrap();
            for split in [usize::MAX, 0] {
                let c = decode_jpeg_with(&data, |_, _| 8, JPEG_MAX_MEMORY, split, true).unwrap();
                assert_eq!((c.w, c.h), (luma.w, luma.h), "{name}");
                if !is_colourful(&data) {
                    assert!(c.px == luma.px, "{name} split={split}");
                }
            }
        }
        // A colour page: whole and split decodes agree.
        // (testdata/generated is made by tools/gen_testpages.py and not checked in.)
        let Ok(data) = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/generated/color.jpg")) else {
            return;
        };
        let one = decode_jpeg_with(&data, |_, _| 8, JPEG_MAX_MEMORY, usize::MAX, true).unwrap();
        let two = decode_jpeg_with(&data, |_, _| 8, JPEG_MAX_MEMORY, 0, true).unwrap();
        assert!(one.px == two.px);
        let luma = decode_jpeg_with(&data, |_, _| 8, JPEG_MAX_MEMORY, usize::MAX, false).unwrap();
        assert!(one.px != luma.px, "colour page should get colour-aware gray");
    }

    fn png_bytes(w: usize, h: usize, ct: png::ColorType, px: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut e = png::Encoder::new(&mut out, w as u32, h as u32);
        e.set_color(ct);
        e.set_depth(png::BitDepth::Eight);
        e.write_header().unwrap().write_image_data(px).unwrap();
        out
    }

    #[test]
    fn png_and_webp_pages_get_colour_aware_gray() {
        // Isoluminant red/green squares: plain luma flattens them, the colour route keeps them
        // apart; with alpha too; a gray PNG has no chroma at all.
        let (w, h) = (200, 120);
        let rgb: Vec<u8> = (0..w * h)
            .flat_map(|i| if (i % w / 25 + i / w / 25) % 2 == 0 { [230, 40, 40] } else { [0, 150, 60] })
            .collect();
        let rgba: Vec<u8> = rgb.chunks(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect();
        for (ct, px) in [(png::ColorType::Rgb, &rgb), (png::ColorType::Rgba, &rgba)] {
            let data = png_bytes(w, h, ct, px);
            let luma = decode_gray_with(&data, WebpDecoder::Libwebp, false).unwrap();
            let col = decode_gray_with(&data, WebpDecoder::Libwebp, true).unwrap();
            assert!((luma.px[0] as i32 - luma.px[30] as i32).abs() <= 3);
            assert!((col.px[0] as i32 - col.px[30] as i32).abs() >= 40, "{ct:?}: {} {}", col.px[0], col.px[30]);
        }
        let gray: Vec<u8> = (0..w * h).map(|i| (i % 251) as u8).collect();
        let (_, chroma) =
            decode_page(&png_bytes(w, h, png::ColorType::Grayscale, &gray), WebpDecoder::Libwebp, true).unwrap();
        assert!(chroma.is_empty());
        // The generated colour page as JPEG, lossy WebP (U/V planes) and lossless WebP (RGB)
        // comes out nearly the same, and unlike its plain luma.
        let gen = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/generated/");
        let Ok(jpg) = std::fs::read(format!("{gen}color.jpg")) else { return };
        let reference = decode_gray_with(&jpg, WebpDecoder::Libwebp, true).unwrap();
        for name in ["color.webp", "color_lossless.webp", "color.png"] {
            let Ok(data) = std::fs::read(format!("{gen}{name}")) else { continue };
            let (_, chroma) = decode_page(&data, WebpDecoder::Libwebp, true).unwrap();
            assert_eq!(chroma.len(), reference.w.div_ceil(2) * reference.h.div_ceil(2) * 2, "{name}");
            let col = decode_gray_with(&data, WebpDecoder::Libwebp, true).unwrap();
            let luma = decode_gray_with(&data, WebpDecoder::Libwebp, false).unwrap();
            let mad = |a: &Gray, b: &Gray| {
                a.px.iter().zip(&b.px).map(|(&x, &y)| (x as i64 - y as i64).abs()).sum::<i64>() as f64
                    / a.px.len() as f64
            };
            assert!(mad(&col, &reference) < 6.0, "{name}: {}", mad(&col, &reference));
            assert!(mad(&col, &luma) > 2.0, "{name}: {}", mad(&col, &luma));
        }
    }

    /// Whether the fixture has real colour (the fixtures are photos of colour scenes).
    fn is_colourful(data: &[u8]) -> bool {
        let g = decode_jpeg_with(data, |_, _| 8, JPEG_MAX_MEMORY, usize::MAX, true).unwrap();
        let l = decode_jpeg_with(data, |_, _| 8, JPEG_MAX_MEMORY, usize::MAX, false).unwrap();
        g.px != l.px
    }

    #[test]
    fn matches_previous_decoder() {
        for f in [
            "rgb420.jpg",
            "rgb422.jpg",
            "rgb444.jpg",
            "prog420.jpg",
            "gray.jpg",
            "proggray.jpg",
            "huff.jpg",
            "restart.jpg",
        ] {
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
                let g = decode_jpeg_with(&data, |_, _| m, JPEG_MAX_MEMORY, usize::MAX, false).unwrap();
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
        let g = decode_jpeg_with(&fixture("lossless_gray.jpg"), |_, _| 2, JPEG_MAX_MEMORY, usize::MAX, false).unwrap();
        assert_eq!((g.w, g.h), (45, 37));
    }

    #[test]
    fn two_thread_decode_is_bit_identical() {
        for f in [
            "rgb420.jpg",
            "rgb422.jpg",
            "rgb444.jpg",
            "gray.jpg",
            "huff.jpg",
            "restart.jpg",
            "arith.jpg",
            "rgb.jpg",
            "smooth.jpg",
        ] {
            let data = fixture(f);
            for m in [8, 4, 3, 1] {
                let one = decode_jpeg_with(&data, |_, _| m, JPEG_MAX_MEMORY, usize::MAX, false).unwrap();
                let two = decode_jpeg_with(&data, |_, _| m, JPEG_MAX_MEMORY, 0, false).unwrap();
                assert_eq!((one.w, one.h), (two.w, two.h), "{f} at {m}/8");
                assert!(one.px == two.px, "{f} at {m}/8");
            }
        }
        // The split really happens for baseline files, and not where skipping is not cheap.
        for (f, unit) in [
            ("huff.jpg", 16),
            ("gray.jpg", 8),
            ("rgb444.jpg", 8),
            ("prog420.jpg", 0),
            ("cmyk.jpg", 0),
            ("p12.jpg", 0),
            ("lossless_gray.jpg", 0),
        ] {
            let data = fixture(f);
            let (mut dec, _) = turbo::Decoder::new(&data, JPEG_MAX_MEMORY).unwrap();
            dec.start(8, false).unwrap();
            assert_eq!(dec.split_rows(), unit, "{f}");
            // With chroma wanted, an 8-bit lossy YCbCr file still splits at the same rows.
            let (mut dec, _) = turbo::Decoder::new(&data, JPEG_MAX_MEMORY).unwrap();
            let (_, _, c) = dec.start(8, true).unwrap();
            assert_eq!(dec.split_rows(), unit, "{f} with chroma");
            assert_eq!(c, matches!(f, "huff.jpg" | "rgb444.jpg" | "prog420.jpg"), "{f}");
        }
        // Damaged data takes the same recovery path in both decoders.
        let mut d = fixture("huff.jpg");
        let n = d.len();
        d[n / 2] ^= 0x5A;
        d[n * 3 / 4] = 0xFF;
        let one = decode_jpeg_with(&d, |_, _| 8, JPEG_MAX_MEMORY, usize::MAX, false).unwrap();
        let two = decode_jpeg_with(&d, |_, _| 8, JPEG_MAX_MEMORY, 0, false).unwrap();
        assert!(one.px == two.px);
        let cut = &fixture("huff.jpg")[..n * 2 / 3];
        assert!(
            decode_jpeg_with(cut, |_, _| 8, JPEG_MAX_MEMORY, usize::MAX, false).unwrap().px
                == decode_jpeg_with(cut, |_, _| 8, JPEG_MAX_MEMORY, 0, false).unwrap().px
        );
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
        let e = err(decode_gray(&with_size(fixture("huff.jpg"), 65000, 65000)));
        assert!(e.contains("Mpx"), "{e}");
        assert!(check_size("png", MAX_DIM as u64 + 1, 8).unwrap_err().contains("exceeds"));
        assert!(check_size("png", 8, MAX_DIM as u64).is_ok());
        let e = err(decode_gray(&with_size(fixture("huff.jpg"), 9000, 5000)));
        assert!(e.contains("Mpx"), "{e}");
        // Progressive files buffer every coefficient; that buffer is capped too.
        let big = with_size(fixture("prog420.jpg"), 1000, 1000);
        let e = err(decode_jpeg_with(&big, |_, _| 8, 1 << 20, usize::MAX, false));
        assert!(e.starts_with("jpeg decode:"), "{e}");
        assert!(
            decode_jpeg_with(&big, |_, _| 8, JPEG_MAX_MEMORY, usize::MAX, false).is_ok(),
            "truncated data still decodes"
        );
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
        let e = err(decode_gray(&evil));
        assert!(e.contains("scans"), "{e}");
    }

    #[test]
    fn many_scans_of_a_big_image_are_cut_off() {
        // 480 repeats stay under the plain scan limit, but on a 16384x2560 frame each one walks
        // ~655k blocks: over a second of work on the host (several on the Kindle) from 80 KB.
        let data = with_size(fixture("proggray.jpg"), 16384, 2560);
        let sos = (2..data.len() - 1).rev().find(|&i| data[i] == 0xFF && data[i + 1] == 0xDA).unwrap();
        let eoi = data.len() - 2;
        let mut evil = data[..eoi].to_vec();
        for _ in 0..480 {
            evil.extend_from_slice(&data[sos..eoi]);
        }
        evil.extend_from_slice(&[0xFF, 0xD9]);
        // A normal progressive file of the same size still decodes; its time is the yardstick.
        let t = std::time::Instant::now();
        assert!(decode_gray(&data).is_ok());
        let normal = t.elapsed();
        let t = std::time::Instant::now();
        let e = err(decode_gray(&evil));
        let cut = t.elapsed();
        assert!(e.contains("scans"), "{e}");
        // Relative, so a slow or busy machine slows both alike: the cut-off costs about 2x a
        // normal decode, while without it the repeats cost 12x or more. On the host only:
        // under qemu (the armv7 CI job) time means nothing.
        if cfg!(not(target_arch = "arm")) {
            assert!(cut < normal * 5, "cut off after {cut:?}, a normal decode takes {normal:?}");
        }
    }

    #[test]
    fn odd_row_units_split_on_even_rows_with_chroma() {
        // 4:4:4 decoded at M/8 for odd M has an odd iMCU row height; the chroma plane is at half
        // height, so the lower decoder must start on an even row.
        let data = fixture("rgb444.jpg");
        for m in [1, 3, 5, 7] {
            let one = decode_jpeg_with(&data, |_, _| m, JPEG_MAX_MEMORY, usize::MAX, true).unwrap();
            let two = decode_jpeg_with(&data, |_, _| m, JPEG_MAX_MEMORY, 0, true).unwrap();
            assert!(one.px == two.px, "m={m}");
        }
    }

    #[test]
    fn truncated_and_corrupt_files_never_crash() {
        let names = [
            "rgb420.jpg",
            "prog420.jpg",
            "gray.jpg",
            "proggray.jpg",
            "arith.jpg",
            "arith_prog.jpg",
            "restart.jpg",
            "cmyk.jpg",
            "p12.jpg",
            "lossless16.jpg",
            "lossless_rgb.jpg",
        ];
        let check = |d: &[u8], what: &str| {
            if let Ok(g) = decode_gray(d) {
                assert_eq!(g.px.len(), g.w * g.h, "{what}");
            }
            // And scaled, as libjpeg's reduced IDCTs take other code paths.
            if let Ok(g) = decode_jpeg_with(d, |_, _| 2, JPEG_MAX_MEMORY, usize::MAX, false) {
                assert_eq!(g.px.len(), g.w * g.h, "{what}");
            }
            // Also through the two-thread path (skip_scanlines over damaged data).
            if let Ok(g) = decode_jpeg_with(d, |_, _| 8, JPEG_MAX_MEMORY, 0, false) {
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
            assert!(decode_gray(junk).is_err());
        }
    }

    /// Whether a JPEG decodes with data that ended early: in one piece, and split over two
    /// decoders (the lower one reads all the data, so it alone sees damage near the end).
    fn short(data: &[u8]) -> (bool, bool) {
        let one = decode_jpeg_page(data, |_, _| 8, JPEG_MAX_MEMORY, usize::MAX, true).unwrap();
        let two = decode_jpeg_page(data, |_, _| 8, JPEG_MAX_MEMORY, 0, true).unwrap();
        (one.short, two.short)
    }

    /// Only data that stops before the image does counts as short: a file cut off (with or
    /// without an end marker put back), or with a piece missing inside, which the end-marker
    /// check of cached pages cannot see. Whole files of every kind here, and whole files with
    /// junk after the end marker (which libjpeg never reads), are not short.
    #[test]
    fn short_data_is_only_data_that_ends_early() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/jpeg");
        let mut n = 0;
        for e in std::fs::read_dir(dir).unwrap() {
            let p = e.unwrap().path();
            if p.extension().is_some_and(|x| x == "jpg") {
                assert_eq!(short(&std::fs::read(&p).unwrap()), (false, false), "{}", p.display());
                n += 1;
            }
        }
        assert!(n >= 15, "only {n} fixtures");
        for name in ["huff.jpg", "rgb420.jpg", "restart.jpg", "prog420.jpg", "optgray.jpg"] {
            let b = fixture(name);
            // The biggest scan's entropy-coded data: after its SOS header, up to the next marker
            // (not a stuffed 0xFF or a restart marker). Damage stays inside it, so progressive
            // files keep the other scans' headers and tables whole.
            let (start, end) = (0..b.len() - 1)
                .filter(|&i| b[i..].starts_with(&[0xFF, 0xDA]))
                .map(|sos| {
                    let start = sos + 2 + u16::from_be_bytes([b[sos + 2], b[sos + 3]]) as usize;
                    let end = (start..b.len() - 1)
                        .find(|&i| b[i] == 0xFF && !matches!(b[i + 1], 0x00 | 0xD0..=0xD7))
                        .unwrap();
                    (start, end)
                })
                .max_by_key(|(s, e)| e - s)
                .unwrap();
            assert!(end - start > 200, "{name}: a scan of {} bytes", end - start);
            let at = |f: f64| start + ((end - start) as f64 * f) as usize;
            let eoi = |mut v: Vec<u8>| {
                v.extend_from_slice(&[0xFF, 0xD9]);
                v
            };
            let cut = b[..at(0.8)].to_vec();
            let hole = [&b[..at(0.5)], &b[at(0.7)..]].concat();
            let mut junk = b.clone();
            junk.extend((0..300u32).map(|i| (i * 37 % 251) as u8));
            assert_eq!(short(&cut), (true, true), "{name} cut off");
            assert_eq!(short(&eoi(cut)), (true, true), "{name} cut off, end marker put back");
            assert_eq!(short(&hole), (true, true), "{name} with a piece missing");
            assert_eq!(short(&junk), (false, false), "{name} with junk after the end");
        }
    }

    /// Rows of a JPEG decoded alone are those rows of the whole decode, luma and chroma, for any
    /// subsampling, restart markers and rows starting anywhere; files that cannot start part-way
    /// say so.
    #[test]
    fn rows_decoded_alone_are_those_of_the_whole_page() {
        for name in [
            "rgb420.jpg",
            "rgb422.jpg",
            "rgb444.jpg",
            "gray.jpg",
            "huff.jpg",
            "restart.jpg",
            "optgray.jpg",
            "strip420.jpg",
        ] {
            let data = fixture(name);
            for color in [true, false] {
                let whole = decode_page_noting(&data, WebpDecoder::Libwebp, color).unwrap();
                let (w, h) = (whole.gray.w, whole.gray.h);
                let cw = w.div_ceil(2) * 2;
                for (y0, y1) in [(0, h), (1, h / 2), (h / 3, h / 3 + 5), (h / 2 + 1, h), (h - 1, h)] {
                    let (d, top) = decode_jpeg_rows(&data, color, y0, y1).unwrap().unwrap_or_else(|| panic!("{name}"));
                    assert!(top <= y0 && d.gray.w == w && d.gray.h == y1 - top, "{name} {y0}..{y1}: from {top}");
                    assert!(d.gray.px[..] == whole.gray.px[top * w..y1 * w], "{name} {color} {y0}..{y1}");
                    assert_eq!(d.chroma.is_empty(), whole.chroma.is_empty(), "{name} {color}");
                    if !d.chroma.is_empty() {
                        assert_eq!(top % 2, 0);
                        let rows = (y1 - top).div_ceil(2);
                        assert!(
                            d.chroma[..] == whole.chroma[top / 2 * cw..(top / 2 + rows) * cw],
                            "{name} {y0}..{y1} chroma"
                        );
                    }
                    assert!(!d.short);
                }
            }
        }
        for name in ["prog420.jpg", "proggray.jpg", "arith.jpg", "arith_prog.jpg"] {
            assert!(decode_jpeg_rows(&fixture(name), true, 2, 6).unwrap().is_none(), "{name}");
        }
        assert!(decode_jpeg_rows(b"\x89PNG\r\n\x1a\n", true, 0, 1).unwrap().is_none());
        assert!(decode_jpeg_rows(&fixture("huff.jpg"), true, 5, 5).is_err());
    }

    /// Every .jpg under $KPW6_JPEG_CORPUS, subfolders too: none decodes as short, in a full
    /// decode or in the download check (`jpeg_short`), whose time it reports. For a corpus of
    /// good files from many encoders (none should be short), e.g.
    /// `KPW6_JPEG_CORPUS=testdata/generated cargo test --release corpus_is -- --ignored`.
    #[test]
    #[ignore]
    fn corpus_is_never_short() {
        let mut dirs = vec![std::path::PathBuf::from(std::env::var("KPW6_JPEG_CORPUS").expect("set KPW6_JPEG_CORPUS"))];
        let mut n = 0;
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    dirs.push(p);
                } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("jpg") || x.eq_ignore_ascii_case("jpeg"))
                {
                    let data = std::fs::read(&p).unwrap();
                    let t = std::time::Instant::now();
                    if let Ok(d) = decode_jpeg_page(&data, |_, _| 8, JPEG_MAX_MEMORY, 0, true) {
                        let full = t.elapsed();
                        let t = std::time::Instant::now();
                        assert!(!jpeg_short(&data), "{}: short at an eighth", p.display());
                        let (eighth, ratio) = (t.elapsed(), t.elapsed().as_secs_f64() / full.as_secs_f64());
                        outln!("{}: full {full:.1?}, check {eighth:.1?} ({:.0}%)", p.display(), ratio * 100.0);
                        assert!(!d.short, "{}", p.display());
                        n += 1;
                    }
                }
            }
        }
        outln!("{n} files, none short");
        assert!(n > 0);
    }

    /// Every .jpg in $KPW6_JPEG_CORPUS (the test pages plus `tools/gen_jpeg_fixtures.py --corpus`):
    /// decoder vs zune-jpeg, and two threads vs one.
    /// `KPW6_JPEG_CORPUS=testdata/generated cargo test --release corpus -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn corpus() {
        let dir = std::env::var("KPW6_JPEG_CORPUS").expect("set KPW6_JPEG_CORPUS");
        let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
        files.retain(|p| p.extension().is_some_and(|e| e == "jpg"));
        files.sort();
        for p in files {
            let data = std::fs::read(&p).unwrap();
            let name = p.file_name().unwrap().to_string_lossy();
            let a = decode_jpeg_with(&data, |_, _| 8, JPEG_MAX_MEMORY, 0, false).unwrap();
            let b = zune(&data);
            let (d, ps) = (max_diff(&a.px, &b.px), psnr(&a.px, &b.px));
            outln!("{name}: {}x{} vs zune: max diff {d}, PSNR {ps:.2} dB", a.w, a.h);
            assert!(d <= 2 && ps >= 45.0, "{name}");
            let one = decode_jpeg_with(&data, |_, _| 8, JPEG_MAX_MEMORY, usize::MAX, false).unwrap();
            assert!(one.px == a.px, "{name}: two-thread decode differs from one-thread");
        }
    }
}

#[cfg(test)]
pub(crate) mod webp_tests {
    use super::*;
    use core::ffi::c_int;
    use libwebp_sys as ffi;

    /// Encode with libwebp's own encoder (test builds only): `quality` None = lossless.
    pub(crate) fn encode(px: &[u8], w: usize, h: usize, alpha: bool, quality: Option<f32>) -> Vec<u8> {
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

    /// Rows of a still WebP through libwebp's cropping are the same rows of the whole decode,
    /// gray and chroma, lossy (plain, with alpha) and lossless (with and without alpha), from
    /// odd and even rows, at the top, in the middle and at the end.
    #[test]
    fn webp_rows_are_the_whole_decodes_rows() {
        let (w, h) = (300, 4001);
        for (alpha, quality) in [(false, Some(80.0)), (true, Some(80.0)), (false, None), (true, None)] {
            let data = encode(&synth(w, h, alpha, 7), w, h, alpha, quality);
            let whole = decode_page_noting(&data, WebpDecoder::Libwebp, true).unwrap();
            let cw = w.div_ceil(2) * 2;
            for (y0, y1) in [(0, 900), (1, 5), (1777, 2333), (3000, h), (h - 1, h)] {
                let what = format!("alpha {alpha} quality {quality:?} rows {y0}..{y1}");
                let (d, top) = decode_webp_rows(&data, true, y0, y1).unwrap_or_else(|| panic!("{what}: none"));
                assert!(top <= y0 && top % 2 == 0 && top + d.gray.h >= y1, "{what}: {top} + {}", d.gray.h);
                assert!(d.gray.px == whole.gray.px[top * w..(top + d.gray.h) * w], "{what}: gray");
                if !whole.chroma.is_empty() {
                    let c = &whole.chroma[top / 2 * cw..(top + d.gray.h).div_ceil(2) * cw];
                    assert!(d.chroma == c, "{what}: chroma");
                }
            }
        }
    }

    /// Page-like test content: flat paper, hard-edged ink, gradients, colour, and noise
    /// (deterministic LCG), so the encoder exercises every block type. With `alpha`, the alpha
    /// channel has opaque, fully transparent and partially transparent regions.
    pub(crate) fn synth(w: usize, h: usize, alpha: bool, seed: u32) -> Vec<u8> {
        let mut st = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
        let mut px = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                st = st.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = (st >> 24) as u8;
                let (fx, fy) = (x * 4 / w.max(1), y * 3 / h.max(1));
                let rgb = match (fx + fy) % 4 {
                    0 => [255, 255, 255],
                    1 => {
                        if (x / 3 + y / 5) % 2 == 0 {
                            [0, 0, 0]
                        } else {
                            [250, 250, 250]
                        }
                    }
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
        let reference =
            decode_gray_with(data, WebpDecoder::ImageWebp, false).unwrap_or_else(|e| panic!("{what}: image-webp: {e}"));
        let fast = match decode_webp_libwebp(data, None) {
            Ok(Fast::Done(g)) => g,
            Ok(Fast::Skip) => panic!("{what}: libwebp skipped the file"),
            Ok(Fast::Failed(e)) | Err(e) => panic!("{what}: libwebp: {e}"),
        };
        assert_eq!((fast.w, fast.h), (reference.w, reference.h), "{what}: size");
        if let Some(i) = fast.px.iter().zip(&reference.px).position(|(a, b)| a != b) {
            panic!(
                "{what}: first difference at ({}, {}): libwebp {} vs image-webp {}",
                i % fast.w,
                i / fast.w,
                fast.px[i],
                reference.px[i]
            );
        }
        let routed = decode_gray_with(data, WebpDecoder::Libwebp, false).unwrap_or_else(|e| panic!("{what}: {e}"));
        assert!(routed.px == reference.px, "{what}: decode_gray differs");
    }

    // Odd sizes (not multiples of 16, 1-pixel edges) plus one wider than libwebp's 512-pixel
    // threshold for its two-thread lossy decoder.
    const SIZES: [(usize, usize); 9] =
        [(1, 1), (1, 17), (17, 1), (15, 15), (16, 16), (33, 65), (101, 77), (257, 130), (640, 361)];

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

    /// The colour route (U/V planes for lossy, RGB(A) chroma otherwise) on files made here, so it
    /// runs without testdata/generated: isoluminant red and green squares, which plain luma
    /// flattens, at page size and at the smallest and thinnest sizes.
    #[test]
    fn colour_route_on_made_files() {
        let squares = |w: usize, h: usize, alpha: bool| -> Vec<u8> {
            (0..w * h)
                .flat_map(|i| {
                    let [r, g, b] =
                        if (i % w / 8 + i / w / 8).is_multiple_of(2) { [230, 40, 40] } else { [0, 150, 60] };
                    if alpha {
                        vec![r, g, b, 255]
                    } else {
                        vec![r, g, b]
                    }
                })
                .collect()
        };
        for (w, h) in [(64, 48), (1, 1), (1, 7), (7, 1), (9, 5)] {
            for (kind, alpha, q) in
                [("lossy", false, Some(95.0)), ("lossy+alpha", true, Some(95.0)), ("lossless", false, None)]
            {
                let mut px = squares(w, h, alpha);
                if alpha {
                    px[3] = 254; // keep an ALPH chunk
                }
                let data = encode(&px, w, h, alpha, q);
                let name = format!("{kind} {w}x{h}");
                let (g, chroma) = decode_page(&data, WebpDecoder::Libwebp, true).expect(&name);
                assert_eq!((g.w, g.h), (w, h), "{name}");
                let luma = decode_gray_with(&data, WebpDecoder::Libwebp, false).expect(&name);
                let col = decode_gray_with(&data, WebpDecoder::Libwebp, true).expect(&name);
                // Plain luma is the same on both decoders and on the colour route's luma plane.
                assert!(g.px == luma.px, "{name}");
                assert!(decode_gray_with(&data, WebpDecoder::ImageWebp, false).unwrap().px == luma.px, "{name}");
                if !chroma.is_empty() {
                    assert_eq!(chroma.len(), w.div_ceil(2) * h.div_ceil(2) * 2, "{name}");
                }
                if (w, h) == (64, 48) {
                    assert!(!chroma.is_empty(), "{name}: no chroma");
                    let (a, b) = (luma.px[0] as i32, luma.px[8] as i32);
                    assert!((a - b).abs() <= 6, "{name}: luma {a} {b}");
                    let (a, b) = (col.px[0] as i32, col.px[8] as i32);
                    assert!((a - b).abs() >= 40, "{name}: colour {a} {b}");
                }
            }
        }
    }

    /// An animated WebP: each frame is a still WebP placed at (x, y) on a `w`x`h` canvas.
    fn animation(w: u32, h: u32, frames: &[(u32, u32, Vec<u8>)]) -> Vec<u8> {
        let chunk = |tag: &[u8], body: &[u8]| {
            let mut c = tag.to_vec();
            c.extend_from_slice(&(body.len() as u32).to_le_bytes());
            c.extend_from_slice(body);
            if body.len() % 2 == 1 {
                c.push(0);
            }
            c
        };
        let u24 = |v: u32| v.to_le_bytes()[..3].to_vec();
        let mut body = b"WEBP".to_vec();
        body.extend(chunk(b"VP8X", &[[0x12, 0, 0, 0].to_vec(), u24(w - 1), u24(h - 1)].concat()));
        body.extend(chunk(b"ANIM", &[255, 255, 255, 255, 0, 0]));
        for (x, y, still) in frames {
            // The frame's own chunks (ALPH, VP8 / VP8L), without its VP8X.
            let mut at = 12;
            let mut inner = Vec::new();
            while at + 8 <= still.len() {
                let len = u32::from_le_bytes(still[at + 4..at + 8].try_into().unwrap()) as usize;
                let end = (at + 8 + len + len % 2).min(still.len());
                if &still[at..at + 4] != b"VP8X" {
                    inner.extend_from_slice(&still[at..end]);
                }
                at = end;
            }
            let (fw, fh) = WebPDecoder::new(Cursor::new(still)).unwrap().dimensions();
            let mut anmf = [u24(x / 2), u24(y / 2), u24(fw - 1), u24(fh - 1), u24(80), vec![0]].concat();
            anmf.extend(inner);
            body.extend(chunk(b"ANMF", &anmf));
        }
        [b"RIFF".to_vec(), (body.len() as u32).to_le_bytes().to_vec(), body].concat()
    }

    /// A quick fuzz run that is not ignored, so CI does it (the big one, fuzz_tests.rs, needs
    /// testdata/generated): mutated animations and still files never make a decoder panic.
    #[test]
    fn mutated_webp_never_panics() {
        let (w, h) = (24, 18);
        let frames = vec![
            (0, 0, encode(&synth(w, h, false, 1), w, h, false, Some(70.0))),
            (8, 6, encode(&synth(w, h, true, 2), w, h, true, Some(70.0))),
            (16, 0, encode(&synth(w, h, true, 3), w, h, true, None)),
        ];
        let anim = animation(48, 32, &frames);
        let g = decode_gray_with(&anim, WebpDecoder::Libwebp, false).unwrap();
        assert_eq!((g.w, g.h), (48, 32));
        let mut files = vec![anim];
        files.extend(frames.into_iter().map(|f| f.2));
        let mut st = 0x2545_F491u32;
        let mut rnd = |n: usize| {
            st ^= st << 13;
            st ^= st >> 17;
            st ^= st << 5;
            st as usize % n.max(1)
        };
        for (fi, orig) in files.iter().enumerate() {
            for i in 0..1500 {
                let mut m = orig.clone();
                if i % 10 == 0 {
                    m.truncate(rnd(m.len()));
                } else {
                    for _ in 0..1 + rnd(4) {
                        let at = if rnd(2) == 0 { rnd(m.len().min(96)) } else { rnd(m.len()) };
                        m[at] = rnd(256) as u8;
                    }
                }
                for (dec, color) in [(WebpDecoder::Libwebp, i % 2 == 1), (WebpDecoder::ImageWebp, false)] {
                    let r = std::panic::catch_unwind(|| decode_gray_with(&m, dec, color));
                    assert!(r.is_ok(), "file {fi} mutation {i} {dec:?}: panicked");
                }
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
            elog!("no {} - skipped", dir.display());
            return;
        };
        let mut files: Vec<_> = entries
            .filter_map(|e| Some(e.ok()?.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "webp"))
            .collect();
        files.sort();
        for f in &files {
            assert_same(&std::fs::read(f).unwrap(), &f.display().to_string());
        }
        elog!("{} files in {} match", files.len(), dir.display());
    }

    /// libwebp refuses a cut-short file; it then gets exactly the image-webp treatment (which
    /// may still produce a picture: its bit reader pads the missing tail with zeros).
    /// An animated WebP whose canvas is `w`x`h`, with one 1x1 lossless frame.
    fn animated(w: u32, h: u32) -> Vec<u8> {
        let still = encode(&[0, 0, 0], 1, 1, false, None);
        let at = still.windows(4).position(|c| c == b"VP8L").unwrap();
        let vp8l = &still[at..];
        let chunk = |tag: &[u8], body: &[u8]| {
            let mut c = tag.to_vec();
            c.extend_from_slice(&(body.len() as u32).to_le_bytes());
            c.extend_from_slice(body);
            if body.len() % 2 == 1 {
                c.push(0);
            }
            c
        };
        let u24 = |v: u32| v.to_le_bytes()[..3].to_vec();
        let mut vp8x = vec![0x02, 0, 0, 0];
        vp8x.extend(u24(w - 1));
        vp8x.extend(u24(h - 1));
        let mut anmf = [u24(0), u24(0), u24(0), u24(0), u24(100), vec![0]].concat();
        anmf.extend_from_slice(vp8l);
        let body = [b"WEBP".to_vec(), chunk(b"VP8X", &vp8x), chunk(b"ANIM", &[0; 6]), chunk(b"ANMF", &anmf)].concat();
        [b"RIFF".to_vec(), (body.len() as u32).to_le_bytes().to_vec(), body].concat()
    }

    #[test]
    fn webp_sides_are_capped_like_jpeg_and_png() {
        // Few pixels, but one side over MAX_DIM: refused by both decoders before decoding.
        for (w, h) in [(MAX_DIM as u32 + 1, 8), (8, MAX_DIM as u32 + 1), (5_113_058, 8)] {
            let data = animated(w, h);
            for dec in [WebpDecoder::Libwebp, WebpDecoder::ImageWebp] {
                let e = decode_gray_with(&data, dec, false).err().unwrap_or_default();
                assert!(e.contains("exceeds"), "{w}x{h} {dec:?}: {e}");
            }
        }
        // At the cap it is still a picture.
        let data = animated(MAX_DIM as u32, 8);
        for dec in [WebpDecoder::Libwebp, WebpDecoder::ImageWebp] {
            let g = decode_gray_with(&data, dec, false).unwrap();
            assert_eq!((g.w, g.h), (MAX_DIM, 8), "{dec:?}");
        }
    }

    #[test]
    fn truncated_files_fall_back_to_image_webp() {
        let data = encode(&synth(640, 361, false, 7), 640, 361, false, Some(80.0));
        for cut in [20, 40, data.len() / 3, data.len() - 1] {
            let mut d = data[..cut].to_vec();
            // Make the RIFF size match what is left, so only the VP8 data is short.
            let riff = (d.len() - 8) as u32;
            d[4..8].copy_from_slice(&riff.to_le_bytes());
            assert!(matches!(decode_webp_libwebp(&d, None), Ok(Fast::Failed(_) | Fast::Skip)), "cut at {cut}");
            let got = decode_gray_with(&d, WebpDecoder::Libwebp, false).map(|g| g.px);
            let want = decode_gray_with(&d, WebpDecoder::ImageWebp, false).map(|g| g.px);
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
                let _ = decode_gray_with(&m, WebpDecoder::Libwebp, false);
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
        let e = decode_gray_with(&data, WebpDecoder::Libwebp, false).err().expect("must fail");
        assert!(e.contains("larger than"), "{e}");
        let e = decode_gray_with(&data, WebpDecoder::ImageWebp, false).err().expect("must fail");
        assert!(e.contains("larger than"), "{e}");
    }

    /// A 1x1 lossless WebP whose VP8L header claims `w`x`h` (with alpha).
    fn lossless_claiming(w: u32, h: u32) -> Vec<u8> {
        let mut data = encode(&[0, 0, 0, 255], 1, 1, true, None);
        let at = data.windows(4).position(|c| c == b"VP8L").unwrap() + 8;
        assert_eq!(data[at], 0x2f);
        // 14 bits width-1, 14 bits height-1, alpha bit, 3 version bits (0), little-endian.
        let bits = (w - 1) | (h - 1) << 14 | 1 << 28;
        data[at + 1..at + 5].copy_from_slice(&bits.to_le_bytes());
        data
    }

    #[test]
    fn colour_buffers_are_capped_in_bytes() {
        // Under the pixel cap (28 Mpx), but several bytes per pixel in colour: refused before
        // any image-sized buffer, by both decoders, still and animated.
        for data in [lossless_claiming(6400, 4400), animated(6400, 4400)] {
            for dec in [WebpDecoder::Libwebp, WebpDecoder::ImageWebp] {
                let e = decode_gray_with(&data, dec, true).err().unwrap_or_default();
                assert!(e.contains("MB cap"), "{dec:?}: {e}");
            }
        }
        // A page of ordinary size still decodes on every route.
        let data = animated(1800, 2560);
        for dec in [WebpDecoder::Libwebp, WebpDecoder::ImageWebp] {
            let g = decode_gray_with(&data, dec, true).unwrap();
            assert_eq!((g.w, g.h), (1800, 2560), "{dec:?}");
        }
        let px = synth(1800, 2560, true, 3);
        let data = encode(&px, 1800, 2560, true, None);
        for dec in [WebpDecoder::Libwebp, WebpDecoder::ImageWebp] {
            assert!(decode_gray_with(&data, dec, true).is_ok(), "{dec:?}");
        }
    }

    #[test]
    fn y_to_gray_matches_reference_formula() {
        for y in 0..=255u8 {
            let v = ((y as i32 * 19077) >> 8) + ((128 * 26149) >> 8) - 14234;
            assert_eq!(y_to_gray(y), (v >> 6).clamp(0, 255) as u8, "y={y}");
        }
    }
}

#[cfg(test)]
mod png_tests {
    use super::*;

    fn encode(px: &[u8], w: u32, h: u32, ct: png::ColorType, depth: png::BitDepth) -> Vec<u8> {
        let mut out = Vec::new();
        let mut e = png::Encoder::new(&mut out, w, h);
        e.set_color(ct);
        e.set_depth(depth);
        e.write_header().unwrap().write_image_data(px).unwrap();
        out
    }

    #[test]
    fn png_color_types_decode_to_gray() {
        use png::{BitDepth::*, ColorType::*};
        let g = decode_gray(&encode(&[0, 128, 255, 7], 2, 2, Grayscale, Eight)).unwrap();
        assert_eq!((g.w, g.h, g.px), (2, 2, vec![0, 128, 255, 7]));
        // RGB: same luma formula as WebP.
        let g = decode_gray(&encode(&[255, 0, 0, 0, 255, 0], 2, 1, Rgb, Eight)).unwrap();
        assert_eq!(g.px, rgb_to_gray(&[255, 0, 0, 0, 255, 0], 3));
        // Alpha composites over white: transparent black is white paper.
        let g = decode_gray(&encode(&[0, 0, 0, 0, 0, 0, 0, 255], 2, 1, Rgba, Eight)).unwrap();
        assert_eq!(g.px, [255, 0]);
        let g = decode_gray(&encode(&[0, 0, 0, 255], 2, 1, GrayscaleAlpha, Eight)).unwrap();
        assert_eq!(g.px, [255, 0]);
        // 16-bit is stripped to 8 (high byte).
        let g = decode_gray(&encode(&[0x12, 0x34, 0xAB, 0xCD], 2, 1, Grayscale, Sixteen)).unwrap();
        assert_eq!(g.px, [0x12, 0xAB]);
        // Truncated files are errors.
        let d = encode(&[1; 64 * 64], 64, 64, Grayscale, Eight);
        for cut in [8, 20, 40, d.len() - 5] {
            let _ = decode_gray(&d[..cut]);
        }
        assert!(decode_gray(&d[..30]).is_err());
    }

    /// The CRC of a PNG chunk's type and data.
    fn crc(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &b in bytes {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 { 0xEDB8_8320 ^ (crc >> 1) } else { crc >> 1 };
            }
        }
        !crc
    }

    /// Quick, not ignored, so CI runs it: mutated PNGs whose chunk CRCs are fixed up again (so
    /// the damage reaches the decoder, not just the CRC check) never make it panic.
    #[test]
    fn mutated_png_never_panics() {
        use png::{BitDepth::*, ColorType::*};
        let px: Vec<u8> = (0..40 * 30 * 8).map(|i| (i * 37 % 253) as u8).collect();
        let files = [
            encode(&px[..40 * 30 * 3], 40, 30, Rgb, Eight),
            encode(&px[..40 * 30 * 4], 40, 30, Rgba, Eight),
            encode(&px[..40 * 30 * 2], 40, 30, Grayscale, Sixteen),
            encode(&px[..40 * 30 * 2], 40, 30, GrayscaleAlpha, Eight),
            encode(&px[..40 * 30 / 2], 40, 30, Grayscale, Four),
        ];
        let mut st = 0x9E37_79B9u32;
        let mut rnd = |n: usize| {
            st ^= st << 13;
            st ^= st >> 17;
            st ^= st << 5;
            st as usize % n.max(1)
        };
        for (fi, orig) in files.iter().enumerate() {
            // Chunks: (start of the type, data length).
            let mut chunks = Vec::new();
            let mut at = 8;
            while at + 12 <= orig.len() {
                let len = u32::from_be_bytes(orig[at..at + 4].try_into().unwrap()) as usize;
                chunks.push((at + 4, len));
                at += 12 + len;
            }
            for i in 0..3000 {
                let mut m = orig.clone();
                if i % 10 == 0 {
                    m.truncate(rnd(m.len()));
                } else {
                    let (t, len) = chunks[rnd(chunks.len())];
                    for _ in 0..1 + rnd(4) {
                        // Mostly the data; now and then the type itself.
                        let k = if rnd(8) == 0 { rnd(4) } else { 4 + rnd(len) };
                        if len > 0 || k < 4 {
                            m[t + k] = rnd(256) as u8;
                        }
                    }
                    let c = crc(&m[t..t + 4 + len]);
                    m[t + 4 + len..t + 8 + len].copy_from_slice(&c.to_be_bytes());
                }
                for color in [false, true] {
                    let r = std::panic::catch_unwind(|| decode_gray_with(&m, WebpDecoder::Libwebp, color));
                    assert!(r.is_ok(), "file {fi} mutation {i} color={color}: panicked");
                }
            }
        }
    }

    /// `data` with its IHDR claiming `w`x`h` (CRC fixed up; the pixel data stays as it was).
    fn claiming(mut data: Vec<u8>, w: u32, h: u32) -> Vec<u8> {
        assert_eq!(&data[12..16], b"IHDR");
        data[16..20].copy_from_slice(&w.to_be_bytes());
        data[20..24].copy_from_slice(&h.to_be_bytes());
        let c = crc(&data[12..29]);
        data[29..33].copy_from_slice(&c.to_be_bytes());
        data
    }

    #[test]
    fn colour_buffers_are_capped_in_bytes() {
        use png::{BitDepth::*, ColorType::*};
        // 28 Mpx is under the pixel cap, but RGBA is 4 bytes a pixel before it is gray: refused
        // before the buffer is allocated. Gray at that size is still read (and here fails on the
        // short data, not the cap).
        let rgba = claiming(encode(&[0; 4], 1, 1, Rgba, Eight), 6400, 4400);
        for color in [false, true] {
            let e = decode_gray_with(&rgba, WebpDecoder::Libwebp, color).err().unwrap_or_default();
            assert!(e.contains("MB cap"), "{e}");
        }
        let gray = claiming(encode(&[0], 1, 1, Grayscale, Eight), 6400, 4400);
        let e = decode_gray(&gray).err().unwrap_or_default();
        assert!(!e.contains("MB cap") && !e.is_empty(), "{e}");
        // An ordinary colour page decodes.
        let (w, h) = (1800, 2560);
        let px: Vec<u8> = (0..w * h * 4).map(|i| (i * 7 % 251) as u8).collect();
        let g = decode_gray_with(&encode(&px, w as u32, h as u32, Rgba, Eight), WebpDecoder::Libwebp, true).unwrap();
        assert_eq!((g.w, g.h), (w, h));
    }
}
