//! Safe wrapper over the minimal FBInk build: mmap'd 8bpp framebuffer + MTK refresh/wait.
//!
//! FBInk keeps one process-global mapping (fbink_close unmaps it whatever fd it is given), so at
//! most one `Display` may exist at a time; `open` enforces that.

use std::ffi::CStr;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use super::fbink_sys::*;
use crate::img::pipeline::Gray;

static OPEN: AtomicBool = AtomicBool::new(false);

pub struct Display {
    fd: core::ffi::c_int,
    st: FBInkState,
    fb: *mut u8,
    fb_len: usize,
    // Drawable area inside the framebuffer; private so safe code cannot break the bounds proof.
    ox: usize,
    oy: usize,
    w: usize,
    h: usize,
    stride: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct RefreshTiming {
    pub submit_ms: f64,
    pub complete_ms: f64,
}

fn cstr(buf: &[core::ffi::c_char]) -> String {
    // to_ne_bytes is the same byte whether c_char is i8 (x86_64) or u8 (ARM), with no cast to
    // be wrong or redundant on one of them.
    let bytes: Vec<u8> = buf.iter().map(|c| c.to_ne_bytes()[0]).take_while(|&c| c != 0).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

pub fn wfm_by_name(name: &str) -> Option<u8> {
    Some(match name.to_ascii_uppercase().as_str() {
        "AUTO" => WFM_AUTO,
        "DU" => WFM_DU,
        "GC16" => WFM_GC16,
        "GL16" => WFM_GL16,
        "REAGL" | "GLR16" => WFM_REAGL,
        "REAGLD" | "GLD16" => WFM_REAGLD,
        "A2" => WFM_A2,
        "DU4" => WFM_DU4,
        "GCK16" => WFM_GCK16,
        "GLKW16" => WFM_GLKW16,
        "DUNM" => WFM_DUNM,
        _ => return None,
    })
}

/// FBInk returns -1 (not -errno) and leaves errno set; read it right after the failing call.
fn os_err() -> io::Error {
    io::Error::last_os_error()
}

impl Display {
    pub fn open(verbose: bool) -> Result<Self, String> {
        if OPEN.swap(true, Ordering::AcqRel) {
            return Err("Display already open (FBInk's mapping is process-global)".into());
        }
        let r = Self::open_inner(verbose);
        if r.is_err() {
            OPEN.store(false, Ordering::Release);
        }
        r
    }

    fn open_inner(verbose: bool) -> Result<Self, String> {
        // SAFETY: plain FFI calls; FBInkState/FBInkConfig are zero-initialized as FBInk requires.
        unsafe {
            let fd = fbink_open();
            if fd < 0 {
                return Err(format!("fbink_open: {}", os_err()));
            }
            let fail = |m: String| {
                fbink_close(fd);
                Err(m)
            };
            let cfg = FBInkConfig { is_verbose: verbose, is_quiet: !verbose, ..Default::default() };
            let rv = fbink_init(fd, &cfg);
            if rv < 0 {
                return fail(format!("fbink_init: {rv} ({})", os_err()));
            }
            let mut st = FBInkState::default();
            fbink_get_state(&cfg, &mut st);
            if !st.is_mtk {
                return fail(format!("not an MTK Kindle (device id {:#x}); refusing to send refreshes", st.device_id));
            }
            if st.bpp != 8 {
                return fail(format!("expected an 8bpp framebuffer, got {}bpp", st.bpp));
            }
            // MTK night mode = GRAYSCALE_8BIT_INVERTED fb state (eink/mtk-kindle.h): the HW would
            // show every page as a negative. We cannot restore it on SIGTERM, so refuse instead.
            if st.inverted_grayscale {
                return fail("framebuffer is inverted (Dark Mode on): turn Dark Mode off first".into());
            }
            if st.view_width > st.view_height {
                return fail(format!("framebuffer is landscape (rota {}): rotate to portrait first", st.current_rota));
            }
            let mut fb_len = 0usize;
            let fb = fbink_get_fb_pointer(fd, &mut fb_len);
            if fb.is_null() {
                return fail(format!("fbink_get_fb_pointer: {}", os_err()));
            }
            let stride = st.scanline_stride as usize;
            // view_vert_origin already includes FBInk's text-row centring offset; pixels want the
            // real hardware viewport, so take the offset back out.
            let ox = st.view_hori_origin as usize;
            let oy = st.view_vert_origin.saturating_sub(st.view_vert_offset) as usize;
            let (w, h) = (st.view_width as usize, st.view_height as usize);
            if w < 2 || h < 2 || stride * (oy + h) > fb_len || ox + w > stride {
                return fail(format!("view {w}x{h}+{ox}+{oy} does not fit fb (stride {stride}, len {fb_len})"));
            }
            Ok(Display { fd, st, fb, fb_len, ox, oy, w, h, stride })
        }
    }

    pub fn w(&self) -> usize {
        self.w
    }
    pub fn h(&self) -> usize {
        self.h
    }
    pub fn state(&self) -> &FBInkState {
        &self.st
    }

    pub fn describe(&self) -> String {
        let s = &self.st;
        // SAFETY: fbink_version returns a static NUL-terminated string.
        let ver = unsafe { CStr::from_ptr(fbink_version()) }.to_string_lossy().into_owned();
        format!(
            "FBInk {ver} features={:#x}\n{} / {} / {} id={:#x} dpi={}\nscreen={}x{} view={}x{} origin=({},{}) vert_offset={} stride={} bpp={} fb_len={}\nmtk={} rota={} inverted={} eclipse_wfm={} color={} can_wait_submission={} touch swap/mirx/miry={}/{}/{}",
            unsafe { fbink_features() },
            cstr(&s.device_name), cstr(&s.device_codename), cstr(&s.device_platform), s.device_id, s.screen_dpi,
            s.screen_width, s.screen_height, s.view_width, s.view_height,
            self.ox, self.oy, s.view_vert_offset, s.scanline_stride, s.bpp, self.fb_len,
            s.is_mtk, s.current_rota, s.inverted_grayscale, s.has_eclipse_wfm, s.has_color_panel, s.can_wait_for_submission,
            s.touch_swap_axes, s.touch_mirror_x, s.touch_mirror_y,
        )
    }

    fn row_mut(&mut self, y: usize) -> &mut [u8] {
        assert!(y < self.h);
        let start = (self.oy + y) * self.stride + self.ox;
        // SAFETY: open() proved stride*(oy+h) <= fb_len and ox+w <= stride; y < h; fields are private.
        unsafe { std::slice::from_raw_parts_mut(self.fb.add(start), self.w) }
    }

    /// A copy of what the view holds right now.
    pub fn snapshot(&self) -> Gray {
        let mut g = Gray::new(self.w, self.h, 0xFF);
        for y in 0..self.h {
            let start = (self.oy + y) * self.stride + self.ox;
            // SAFETY: same bounds as row_mut (checked in open()); read-only.
            let row = unsafe { std::slice::from_raw_parts(self.fb.add(start), self.w) };
            g.px[y * self.w..(y + 1) * self.w].copy_from_slice(row);
        }
        g
    }

    pub fn fill(&mut self, v: u8) {
        for y in 0..self.h {
            self.row_mut(y).fill(v);
        }
    }

    /// Copy `img` with its top-left at (x, y) in view coordinates, clipped to the view.
    pub fn blit(&mut self, img: &Gray, x: usize, y: usize) {
        let cw = img.w.min(self.w.saturating_sub(x));
        for r in 0..img.h.min(self.h.saturating_sub(y)) {
            self.row_mut(y + r)[x..x + cw].copy_from_slice(&img.row(r)[..cw]);
        }
    }

    /// Paint `img` centred on a white page.
    pub fn show_centered(&mut self, img: &Gray) {
        self.fill(0xFF);
        let x = self.w.saturating_sub(img.w) / 2;
        let y = self.h.saturating_sub(img.h) / 2;
        self.blit(img, x, y);
    }

    pub fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, v: u8) {
        let x1 = (x + w).min(self.w);
        for r in y..(y + h).min(self.h) {
            if x < x1 {
                self.row_mut(r)[x..x1].fill(v);
            }
        }
    }

    /// Refresh a view-relative rectangle (w or h = 0 → whole view) and wait for completion.
    /// The rectangle is clamped to the view: bogus regions can wedge some e-ink drivers.
    /// REAGL/REAGLD are always sent as FULL updates (they do not flash; FBInk: "REAGL should
    /// always be paired with FULL"). NB: in day mode the MTK kernel itself upgrades large
    /// (> 1/3 width × 1/4 height) PARTIAL DU/GL16/GC16 updates to REAGL.
    #[allow(clippy::too_many_arguments)] // one argument per FBInk refresh parameter
    pub fn refresh(
        &self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        wfm: u8,
        flash: bool,
        hw_dither: bool,
    ) -> Result<RefreshTiming, String> {
        let (x, y, w, h) = if w == 0 || h == 0 { (0, 0, self.w, self.h) } else { (x, y, w, h) };
        if x >= self.w || y >= self.h {
            return Err(format!("refresh rect origin ({x},{y}) outside view {}x{}", self.w, self.h));
        }
        let (w, h) = (w.min(self.w - x), h.min(self.h - y));
        if w < 2 || h < 2 {
            return Err(format!("refresh rect {w}x{h} too small"));
        }
        let cfg = FBInkConfig {
            wfm_mode: wfm,
            is_flashing: flash || wfm == WFM_REAGL || wfm == WFM_REAGLD,
            is_quiet: true,
            dithering_mode: if hw_dither { HWD_ORDERED } else { HWD_PASSTHROUGH },
            ..Default::default()
        };
        let t0 = Instant::now();
        // SAFETY: plain FFI; fd is open for the lifetime of self.
        unsafe {
            let rv = fbink_refresh(self.fd, (self.oy + y) as u32, (self.ox + x) as u32, w as u32, h as u32, &cfg);
            if rv < 0 {
                return Err(format!("fbink_refresh: {rv} ({})", os_err()));
            }
            let marker = fbink_get_last_marker();
            let rv = fbink_wait_for_submission(self.fd, marker);
            let submit_ms = t0.elapsed().as_secs_f64() * 1000.0;
            if rv < 0 && rv != -libc::ENOSYS {
                return Err(format!("wait_for_submission: {rv} ({})", os_err()));
            }
            let rv = fbink_wait_for_complete(self.fd, marker);
            let complete_ms = t0.elapsed().as_secs_f64() * 1000.0;
            if rv < 0 {
                return Err(format!("wait_for_complete: {rv} ({})", os_err()));
            }
            Ok(RefreshTiming { submit_ms, complete_ms })
        }
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        // SAFETY: closes the fd and unmaps the framebuffer; `fb` is never used afterwards.
        unsafe {
            fbink_close(self.fd);
        }
        OPEN.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::ffi::c_char;

    fn chars(bytes: &[u8]) -> Vec<c_char> {
        bytes.iter().map(|&b| c_char::from_ne_bytes([b])).collect()
    }

    #[test]
    fn cstr_stops_at_nul_and_keeps_high_bytes() {
        // c_char is signed on x86_64 and unsigned on ARM; a byte >= 0x80 must come through as
        // the same byte on both.
        assert_eq!(cstr(&chars(b"mxc_epdc_fb\0junk")), "mxc_epdc_fb");
        assert_eq!(cstr(&chars("Kindle \u{e9}\0".as_bytes())), "Kindle \u{e9}");
        assert_eq!(cstr(&chars(b"\xff\0")), "\u{fffd}");
        assert_eq!(cstr(&chars(b"no nul")), "no nul");
        assert_eq!(cstr(&[]), "");
    }
}
