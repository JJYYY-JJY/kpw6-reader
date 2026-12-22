//! Still WebP through libwebp (C, BSD-3-Clause; built from source by libwebp-sys, MIT bindings).
//!
//! Why C here: on the PW6's Cortex-A53 the pure-Rust image-webp VP8 decoder is scalar, while
//! libwebp has hand-written NEON for the hot VP8 parts (IDCT, intra prediction, loop filter) and
//! for VP8L/RGB(A) output. cargo-zigbuild compiles it with `-mcpu=cortex_a53` (from our
//! target-cpu rustflag), which defines `__ARM_NEON__`; libwebp then sets WEBP_USE_NEON and
//! WEBP_NEON_OMIT_C_CODE, i.e. the NEON functions are the only ones compiled and are always used.
//!
//! Memory: libwebp decodes into buffers we allocate (`is_external_memory`), sized from the
//! header only after the caller has applied its pixel cap. libwebp re-validates those sizes
//! against the bitstream (CheckDecBuffer) before writing. Everything libwebp allocates itself
//! belongs to `Decoder` and is released by its Drop on every path.

use core::ffi::c_int;
use core::marker::PhantomData;
use core::mem::{offset_of, size_of};
use core::ptr::{self, NonNull};

use libwebp_sys::{self as ffi, VP8StatusCode, WEBP_CSP_MODE};

/// Lossy VP8 work is split across two threads (bitstream parsing | reconstruction, loop filter
/// and output); the PW6 has two cores. Output is identical either way. The parse is serial by
/// design and is what remains: ~200 ms of the ~240 ms single-threaded total for the 2 bpp,
/// 1800x2560 test page, with the second thread mostly idle.
const USE_THREADS: bool = true;

// The bindings were generated once by bindgen on LP64; check the layouts we hand to C against
// offsets measured from libwebp 1.6.0's decode.h with zig cc for both targets we build
// (x86_64-linux and arm-linux-musleabihf).
#[cfg(target_pointer_width = "32")]
const _: () = {
    assert!(size_of::<ffi::WebPBitstreamFeatures>() == 40);
    assert!(size_of::<ffi::WebPYUVABuffer>() == 48);
    assert!(offset_of!(ffi::WebPYUVABuffer, y_stride) == 16);
    assert!(offset_of!(ffi::WebPYUVABuffer, y_size) == 32);
    assert!(size_of::<ffi::WebPRGBABuffer>() == 12);
    assert!(size_of::<ffi::WebPDecBuffer>() == 84);
    assert!(offset_of!(ffi::WebPDecBuffer, u) == 16);
    assert!(offset_of!(ffi::WebPDecBuffer, private_memory) == 80);
    assert!(size_of::<ffi::WebPDecoderOptions>() == 76);
    assert!(offset_of!(ffi::WebPDecoderOptions, use_threads) == 40);
    assert!(size_of::<ffi::WebPDecoderConfig>() == 200);
    assert!(offset_of!(ffi::WebPDecoderConfig, output) == 40);
    assert!(offset_of!(ffi::WebPDecoderConfig, options) == 124);
    assert!(size_of::<WEBP_CSP_MODE>() == 4 && size_of::<VP8StatusCode>() == 4);
};
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<ffi::WebPBitstreamFeatures>() == 40);
    assert!(size_of::<ffi::WebPYUVABuffer>() == 80);
    assert!(offset_of!(ffi::WebPYUVABuffer, y_stride) == 32);
    assert!(offset_of!(ffi::WebPYUVABuffer, y_size) == 48);
    assert!(size_of::<ffi::WebPRGBABuffer>() == 24);
    assert!(size_of::<ffi::WebPDecBuffer>() == 120);
    assert!(offset_of!(ffi::WebPDecBuffer, u) == 16);
    assert!(offset_of!(ffi::WebPDecBuffer, private_memory) == 112);
    assert!(size_of::<ffi::WebPDecoderOptions>() == 76);
    assert!(offset_of!(ffi::WebPDecoderOptions, use_threads) == 40);
    assert!(size_of::<ffi::WebPDecoderConfig>() == 240);
    assert!(offset_of!(ffi::WebPDecoderConfig, output) == 40);
    assert!(offset_of!(ffi::WebPDecoderConfig, options) == 160);
    assert!(size_of::<WEBP_CSP_MODE>() == 4 && size_of::<VP8StatusCode>() == 4);
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Lossy,
    Lossless,
    /// Animation, or a container libwebp could only partly parse.
    Other,
}

#[derive(Clone, Copy, Debug)]
pub struct Info {
    pub w: usize,
    pub h: usize,
    /// libwebp's notion (VP8L header bit for VP8X+VP8L; VP8X flag or ALPH chunk for lossy).
    pub has_alpha: bool,
    pub format: Format,
}

/// Header-only parse (no allocation). None if libwebp cannot read the headers.
pub fn probe(data: &[u8]) -> Option<Info> {
    let mut f =
        ffi::WebPBitstreamFeatures { width: 0, height: 0, has_alpha: 0, has_animation: 0, format: 0, pad: [0; 5] };
    // SAFETY: libwebp reads at most data.len() bytes of `data` and writes only `f`.
    let st = unsafe { ffi::WebPGetFeatures(data.as_ptr(), data.len(), &mut f) };
    if st != VP8StatusCode::VP8_STATUS_OK || f.width <= 0 || f.height <= 0 {
        return None;
    }
    let format = match (f.has_animation, f.format) {
        (0, 1) => Format::Lossy,
        (0, 2) => Format::Lossless,
        _ => Format::Other,
    };
    Some(Info { w: f.width as usize, h: f.height as usize, has_alpha: f.has_alpha != 0, format })
}

fn int(v: usize) -> Result<c_int, String> {
    c_int::try_from(v).map_err(|_| format!("libwebp: {v} does not fit a C int"))
}

/// Room for libwebp to write `n` bytes into, deliberately not zero-filled: on the PW6 zeroing a
/// 4.6 MB plane costs ~10 ms of page faults and memset on the decoding thread, while untouched
/// pages fault in where libwebp first writes them (for lossy, on its mostly idle worker thread).
/// The length stays 0 until `decode_into` has confirmed that every byte was written.
fn spare(n: usize) -> Result<Vec<u8>, String> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| format!("libwebp: cannot allocate {n} bytes"))?;
    Ok(v)
}

/// libwebp's incremental decoder and the config it keeps pointers into (hence the raw, never
/// moving allocation). Drop deletes the decoder, which joins libwebp's worker thread and frees
/// its private state, then frees anything libwebp attached to the output descriptor; the
/// output planes themselves are ours (external memory). libwebp reads the input in place, so
/// the decoder must not outlive it ('d).
struct Decoder<'d> {
    cfg: *mut ffi::WebPDecoderConfig,
    idec: NonNull<ffi::WebPIDecoder>,
    input: PhantomData<&'d [u8]>,
}

impl<'d> Decoder<'d> {
    fn new(cfg: ffi::WebPDecoderConfig) -> Result<Self, String> {
        let cfg = Box::into_raw(Box::new(cfg));
        // SAFETY: cfg is a valid config that stays at this address until Drop, which deletes
        // the decoder before freeing it. No input yet (null, 0): it is fed by `update`.
        match NonNull::new(unsafe { ffi::WebPIDecode(ptr::null(), 0, cfg) }) {
            Some(idec) => Ok(Decoder { cfg, idec, input: PhantomData }),
            None => {
                // SAFETY: cfg came from Box::into_raw above and nothing else refers to it.
                drop(unsafe { Box::from_raw(cfg) });
                Err("libwebp: cannot create a decoder".into())
            }
        }
    }

    /// Decode all of `data` (the whole file at once).
    fn update(&mut self, data: &'d [u8]) -> VP8StatusCode {
        // SAFETY: libwebp keeps pointers into data, which outlives the decoder ('d).
        unsafe { ffi::WebPIUpdate(self.idec.as_ptr(), data.as_ptr(), data.len()) }
    }

    /// Width of the output and the number of rows libwebp has written to it so far.
    fn written(&self) -> Option<(c_int, c_int)> {
        let (mut w, mut rows) = (0, 0);
        // SAFETY: read-only getter on a live decoder; the null out-params are optional.
        let buf =
            unsafe { ffi::WebPIDecodedArea(self.idec.as_ptr(), ptr::null_mut(), ptr::null_mut(), &mut w, &mut rows) };
        (!buf.is_null()).then_some((w, rows))
    }
}

impl Drop for Decoder<'_> {
    fn drop(&mut self) {
        // SAFETY: idec and cfg come from `new` and are released exactly once, decoder first
        // because it points into cfg. With external memory WebPFreeDecBuffer leaves our planes
        // alone and only frees what libwebp may have attached to the descriptor.
        unsafe {
            ffi::WebPIDelete(self.idec.as_ptr());
            ffi::WebPFreeDecBuffer(&mut (*self.cfg).output);
            drop(Box::from_raw(self.cfg));
        }
    }
}

/// Rows `top..top + rows` of an image, all its width (`None`: the whole image).
pub type Rows = Option<(usize, usize)>;

/// The rows `crop` gives of `info`'s image.
fn height(info: &Info, crop: Rows) -> usize {
    crop.map_or(info.h, |(_, rows)| rows)
}

/// Decode `data` into the external planes described by `colorspace` + `buf`, only rows `crop`
/// of it when given (libwebp then stops after the last of them). Ok means libwebp finished and
/// reports all those rows of `info.w` pixels written, so with rows packed at their minimum
/// stride every byte of each plane in `buf` (except U/V) is initialized.
///
/// SAFETY: every pointer in `buf` must point to a live, writable allocation of at least the
/// size stated next to it, not otherwise accessed until this returns.
unsafe fn decode_into(
    data: &[u8],
    info: &Info,
    colorspace: WEBP_CSP_MODE,
    buf: ffi::WebPDecBuffer__bindgen_ty_1,
    crop: Rows,
) -> Result<(), String> {
    let mut cfg = ffi::WebPDecoderConfig::new().map_err(|()| "libwebp: decoder ABI mismatch".to_string())?;
    cfg.options.use_threads = USE_THREADS as c_int;
    if let Some((top, rows)) = crop {
        if rows == 0 || top + rows > info.h {
            return Err(format!("libwebp: rows {top}..{} of {}", top + rows, info.h));
        }
        cfg.options.use_cropping = 1;
        cfg.options.crop_left = 0;
        cfg.options.crop_top = int(top)?;
        cfg.options.crop_width = int(info.w)?;
        cfg.options.crop_height = int(rows)?;
    }
    cfg.output.colorspace = colorspace;
    cfg.output.is_external_memory = 1;
    cfg.output.u = buf;
    let mut dec = Decoder::new(cfg)?;
    match dec.update(data) {
        VP8StatusCode::VP8_STATUS_OK => {}
        // All the data was there, so libwebp waiting for more means the file is cut short.
        VP8StatusCode::VP8_STATUS_SUSPENDED => return Err("libwebp: truncated file".into()),
        st => return Err(format!("libwebp: {st:?}")),
    }
    let want = height(info, crop);
    match dec.written() {
        Some((w, rows)) if (w as usize, rows as usize) == (info.w, want) => Ok(()),
        Some((w, rows)) => Err(format!("libwebp: wrote {rows} rows of {w}, asked for {want} of {}", info.w)),
        None => Err("libwebp: no output".into()),
    }
}

/// Lossy still image → its Y plane, and with `want_uv` its U and V planes too (limited range,
/// tightly packed, ceil(w/2) x ceil(h/2) each). No RGB conversion.
/// The Y plane, and the U and V planes when asked for.
pub type YuvPlanes = (Vec<u8>, Option<(Vec<u8>, Vec<u8>)>);

pub fn decode_yuv(data: &[u8], info: &Info, want_uv: bool) -> Result<YuvPlanes, String> {
    decode_yuv_rows(data, info, want_uv, None)
}

/// `decode_yuv` of rows `crop` only (an even first row, so the U and V planes start with it).
pub fn decode_yuv_rows(data: &[u8], info: &Info, want_uv: bool, crop: Rows) -> Result<YuvPlanes, String> {
    if crop.is_some_and(|(top, _)| top % 2 == 1) {
        return Err("libwebp: rows from an odd row".into());
    }
    let h = height(info, crop);
    let n = info.w.checked_mul(h).ok_or("libwebp: image too large")?;
    let mut y = spare(n)?;
    // libwebp always emits U and V. Unwanted, both go to one scratch plane that stays
    // uninitialized as far as Rust is concerned (the MODE_YUV writer only ever stores into the
    // output planes, row by row from one thread).
    let (uv_w, uv_h) = (info.w.div_ceil(2), h.div_ceil(2));
    let mut u = spare(uv_w * uv_h)?;
    let mut v = if want_uv { spare(uv_w * uv_h)? } else { Vec::new() };
    let v_ptr = if want_uv { v.as_mut_ptr() } else { u.as_mut_ptr() };
    let yuva = ffi::WebPYUVABuffer {
        y: y.as_mut_ptr(),
        u: u.as_mut_ptr(),
        v: v_ptr,
        a: ptr::null_mut(),
        y_stride: int(info.w)?,
        u_stride: int(uv_w)?,
        v_stride: int(uv_w)?,
        a_stride: 0,
        y_size: n,
        u_size: u.capacity(),
        v_size: if want_uv { v.capacity() } else { u.capacity() },
        a_size: 0,
    };
    // SAFETY: y, u and v (or u twice) own at least the stated sizes and are not touched until
    // decode_into returns; writing U and V through the same pointer is harmless.
    unsafe { decode_into(data, info, WEBP_CSP_MODE::MODE_YUV, ffi::WebPDecBuffer__bindgen_ty_1 { YUVA: yuva }, crop)? };
    // SAFETY: decode_into confirmed all h rows of w bytes written at stride w, i.e. y[..n], and
    // with them all ceil(h/2) rows of the U and V planes at stride uv_w.
    unsafe { y.set_len(n) };
    if !want_uv {
        return Ok((y, None));
    }
    unsafe {
        u.set_len(uv_w * uv_h);
        v.set_len(uv_w * uv_h);
    }
    Ok((y, Some((u, v))))
}

/// Any still image → tightly packed RGB (alpha = false) or non-premultiplied RGBA.
pub fn decode_rgb(data: &[u8], info: &Info, alpha: bool) -> Result<Vec<u8>, String> {
    decode_rgb_rows(data, info, alpha, None)
}

/// `decode_rgb` of rows `crop` only.
pub fn decode_rgb_rows(data: &[u8], info: &Info, alpha: bool, crop: Rows) -> Result<Vec<u8>, String> {
    let bpp = if alpha { 4 } else { 3 };
    let h = height(info, crop);
    let n = info.w.checked_mul(h).and_then(|n| n.checked_mul(bpp)).ok_or("libwebp: image too large")?;
    let mut px = spare(n)?;
    let rgba = ffi::WebPRGBABuffer { rgba: px.as_mut_ptr(), stride: int(info.w * bpp)?, size: n };
    let mode = if alpha { WEBP_CSP_MODE::MODE_RGBA } else { WEBP_CSP_MODE::MODE_RGB };
    // SAFETY: px owns at least n bytes and is not touched until decode_into returns.
    unsafe { decode_into(data, info, mode, ffi::WebPDecBuffer__bindgen_ty_1 { RGBA: rgba }, crop)? };
    // SAFETY: decode_into confirmed all h rows of w*bpp bytes written at that stride.
    unsafe { px.set_len(n) };
    Ok(px)
}
