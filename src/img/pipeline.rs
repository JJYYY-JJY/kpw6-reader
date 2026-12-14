//! Y8 (8-bit grayscale) page pipeline: auto-crop → resample to screen → tone curve → 16-level quantize.
//!
//! Everything stays 8-bit grayscale; no RGBA buffers are ever allocated.

use std::time::Instant;

/// 8-bit grayscale image, tightly packed (stride == width).
#[derive(Clone)]
pub struct Gray {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
}

impl Gray {
    pub fn new(w: usize, h: usize, fill: u8) -> Self {
        Gray { w, h, px: vec![fill; w * h] }
    }
    #[inline]
    pub fn row(&self, y: usize) -> &[u8] {
        &self.px[y * self.w..(y + 1) * self.w]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

/// Find the content box by trimming near-white margins.
///
/// A row/column counts as content when more than `min_ink_permille`‰ of its pixels are darker
/// than `white`. Never trims more than `max_trim_pct`% from any side, so a mostly-white page
/// cannot collapse to a sliver.
pub fn autocrop(img: &Gray, white: u8, min_ink_permille: usize, max_trim_pct: usize) -> Rect {
    let ink_row = |y: usize| img.row(y).iter().filter(|&&v| v < white).count() * 1000 > img.w * min_ink_permille;
    let ink_col = |x: usize| (0..img.h).filter(|&y| img.px[y * img.w + x] < white).count() * 1000 > img.h * min_ink_permille;
    let max_y = img.h * max_trim_pct / 100;
    let max_x = img.w * max_trim_pct / 100;
    let top = (0..max_y).find(|&y| ink_row(y)).unwrap_or(max_y);
    let bottom = (0..max_y).find(|&d| ink_row(img.h - 1 - d)).unwrap_or(max_y);
    let left = (0..max_x).find(|&x| ink_col(x)).unwrap_or(max_x);
    let right = (0..max_x).find(|&d| ink_col(img.w - 1 - d)).unwrap_or(max_x);
    Rect { x: left, y: top, w: img.w - left - right, h: img.h - top - bottom }
}

pub fn crop(img: &Gray, r: Rect) -> Gray {
    let mut out = Vec::with_capacity(r.w * r.h);
    for y in r.y..r.y + r.h {
        out.extend_from_slice(&img.px[y * img.w + r.x..y * img.w + r.x + r.w]);
    }
    Gray { w: r.w, h: r.h, px: out }
}

/// Largest size with the source aspect ratio that fits in (max_w, max_h).
/// Never returns a zero dimension (extreme aspect ratios round up to 1).
pub fn fit(src_w: usize, src_h: usize, max_w: usize, max_h: usize) -> (usize, usize) {
    let (src_w, src_h) = (src_w.max(1), src_h.max(1));
    let (w, h) = if src_w * max_h > src_h * max_w {
        (max_w, (src_h * max_w + src_w / 2) / src_w)
    } else {
        ((src_w * max_h + src_h / 2) / src_h, max_h)
    };
    (w.max(1), h.max(1))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    /// Exact area averaging (box filter of width = scale). Sharpest; can still alias on screentone.
    Box,
    /// Tent filter of width 2×scale. Softer, suppresses screentone moiré better.
    Tent,
}

const WSHIFT: u32 = 14;
const WONE: i32 = 1 << WSHIFT;

/// Per-output-pixel source span and fixed-point weights (summing to WONE).
struct Taps {
    start: Vec<u32>,
    len: Vec<u16>,
    w: Vec<i32>,
    off: Vec<u32>,
}

fn taps(src: usize, dst: usize, filter: Filter) -> Taps {
    let scale = src as f64 / dst as f64;
    let support = match filter {
        Filter::Box => 0.5 * scale.max(1.0),
        Filter::Tent => scale.max(1.0),
    };
    let fscale = scale.max(1.0);
    let mut t = Taps { start: vec![], len: vec![], w: vec![], off: vec![] };
    let mut tmp = Vec::new();
    for i in 0..dst {
        let center = (i as f64 + 0.5) * scale;
        let lo = ((center - support).floor().max(0.0)) as usize;
        let hi = ((center + support).ceil() as usize).min(src);
        tmp.clear();
        let mut sum = 0.0;
        for s in lo..hi {
            let v = match filter {
                // Overlap of source pixel [s, s+1) with [center-support, center+support).
                Filter::Box => ((s as f64 + 1.0).min(center + support) - (s as f64).max(center - support)).max(0.0),
                Filter::Tent => (1.0 - ((s as f64 + 0.5 - center) / fscale).abs()).max(0.0),
            };
            tmp.push(v);
            sum += v;
        }
        // Integer weights that sum exactly to WONE (push rounding error into the largest tap).
        let mut ws: Vec<i32> = tmp.iter().map(|v| (v / sum * WONE as f64).round() as i32).collect();
        let err = WONE - ws.iter().sum::<i32>();
        if let Some(m) = (0..ws.len()).max_by(|&a, &b| ws[a].cmp(&ws[b])) {
            ws[m] += err;
        }
        t.start.push(lo as u32);
        t.len.push(ws.len() as u16);
        t.off.push(t.w.len() as u32);
        t.w.extend_from_slice(&ws);
    }
    t
}

/// Separable resample with fixed-point weights. Works for both down- and up-scaling.
pub fn resample(img: &Gray, dw: usize, dh: usize, filter: Filter) -> Gray {
    let tx = taps(img.w, dw, filter);
    let ty = taps(img.h, dh, filter);
    // Horizontal pass → u16 intermediate holding value << 6 (keeps 6 fractional bits).
    let mut mid = vec![0u16; dw * img.h];
    for y in 0..img.h {
        let row = img.row(y);
        let out = &mut mid[y * dw..(y + 1) * dw];
        for x in 0..dw {
            let s = tx.start[x] as usize;
            let o = tx.off[x] as usize;
            let n = tx.len[x] as usize;
            let mut acc: i32 = 0;
            for k in 0..n {
                acc += row[s + k] as i32 * tx.w[o + k];
            }
            out[x] = ((acc + (1 << (WSHIFT - 7))) >> (WSHIFT - 6)).clamp(0, 255 << 6) as u16;
        }
    }
    // Vertical pass, row-oriented so the inner loop runs over contiguous memory (vectorizable).
    let mut out = Gray::new(dw, dh, 255);
    let mut acc = vec![0i32; dw];
    for y in 0..dh {
        let s = ty.start[y] as usize;
        let o = ty.off[y] as usize;
        acc.iter_mut().for_each(|a| *a = 0);
        for k in 0..ty.len[y] as usize {
            let w = ty.w[o + k];
            let src = &mid[(s + k) * dw..(s + k + 1) * dw];
            for (a, &v) in acc.iter_mut().zip(src) {
                *a += v as i32 * w;
            }
        }
        let dst = &mut out.px[y * dw..(y + 1) * dw];
        let shift = WSHIFT + 6;
        for (d, &a) in dst.iter_mut().zip(&acc) {
            *d = ((a + (1 << (shift - 1))) >> shift).clamp(0, 255) as u8;
        }
    }
    out
}

/// Gamma tone curve as a LUT (gamma > 1 darkens midtones; e-ink usually wants ~1.2–1.6 for manga).
pub fn gamma_lut(gamma: f32) -> [u8; 256] {
    let mut lut = [0u8; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        *v = ((i as f32 / 255.0).powf(gamma) * 255.0).round() as u8;
    }
    lut
}

pub fn apply_lut(img: &mut Gray, lut: &[u8; 256]) {
    img.px.iter_mut().for_each(|v| *v = lut[*v as usize]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dither {
    /// Round to the nearest of the 16 levels (banding on gradients).
    None,
    /// 8×8 ordered (Bayer) dithering.
    Bayer,
    /// 64×64 blue-noise threshold matrix (void-and-cluster, see tools/gen_bluenoise.py).
    BlueNoise,
}

static BLUE_NOISE: &[u8; 4096] = include_bytes!("../../assets/bluenoise64.bin");

const BAYER8: [u8; 64] = {
    let mut m = [0u8; 64];
    let mut y = 0;
    while y < 8 {
        let mut x = 0;
        while x < 8 {
            // Standard recursive Bayer index via bit interleave of (x ^ y, y), reversed.
            let xy = x ^ y;
            let v = ((xy & 1) << 5) | ((y & 1) << 4) | ((xy & 2) << 2) | ((y & 2) << 1) | ((xy & 4) >> 1) | ((y & 4) >> 2);
            m[y * 8 + x] = (v * 4 + 2) as u8; // 0..63 → 2..254, centred
            x += 1;
        }
        y += 1;
    }
    m
};

/// Quantize to the panel's 16 gray levels (0x00, 0x11, … 0xFF), in place.
///
/// level = floor((v·15 + t) / 255), t ∈ [0, 254] from the threshold matrix
/// (t = 127 for plain rounding). t must stay below 255, or exact panel levels (v = 17n) would be
/// pushed up a step. Output value = level·17.
pub fn quantize16(img: &mut Gray, dither: Dither) {
    let w = img.w;
    for (y, row) in img.px.chunks_exact_mut(w).enumerate() {
        match dither {
            Dither::None => row.iter_mut().for_each(|v| *v = q(*v, 127)),
            Dither::Bayer => {
                let m = &BAYER8[(y & 7) * 8..(y & 7) * 8 + 8];
                row.iter_mut().enumerate().for_each(|(x, v)| *v = q(*v, m[x & 7]));
            }
            Dither::BlueNoise => {
                let m = &BLUE_NOISE[(y & 63) * 64..(y & 63) * 64 + 64];
                row.iter_mut().enumerate().for_each(|(x, v)| *v = q(*v, m[x & 63]));
            }
        }
    }
}

#[inline(always)]
fn q(v: u8, t: u8) -> u8 {
    let level = ((v as u32 * 15 + t.min(254) as u32) / 255).min(15);
    (level * 17) as u8
}

/// Fraction (per mille) of "heavy black" pixels (< 32), used by the flash heuristic.
pub fn dark_permille(img: &Gray) -> u32 {
    let n = img.px.iter().filter(|&&v| v < 32).count();
    (n * 1000 / img.px.len().max(1)) as u32
}

#[derive(Default, Debug)]
pub struct Timings {
    pub steps: Vec<(&'static str, f64)>,
}

impl Timings {
    pub fn lap(&mut self, name: &'static str, since: &mut Instant) {
        let now = Instant::now();
        self.steps.push((name, (now - *since).as_secs_f64() * 1000.0));
        *since = now;
    }
    pub fn report(&self) -> String {
        let total: f64 = self.steps.iter().map(|s| s.1).sum();
        let mut s: String = self.steps.iter().map(|(n, ms)| format!("{n}={ms:.1}ms ")).collect();
        s.push_str(&format!("total={total:.1}ms"));
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantize_levels_are_multiples_of_17() {
        let mut g = Gray { w: 256, h: 64, px: (0..256 * 64).map(|i| (i % 256) as u8).collect() };
        for d in [Dither::None, Dither::Bayer, Dither::BlueNoise] {
            let mut h = g.clone();
            quantize16(&mut h, d);
            assert!(h.px.iter().all(|v| v % 17 == 0), "{d:?}");
        }
        quantize16(&mut g, Dither::None);
        assert_eq!(g.px[0], 0);
        assert_eq!(g.px[255], 255);
    }

    #[test]
    fn exact_levels_stay_exact() {
        for d in [Dither::None, Dither::Bayer, Dither::BlueNoise] {
            for n in 0..=15u8 {
                let mut g = Gray::new(128, 128, n * 17);
                quantize16(&mut g, d);
                assert!(g.px.iter().all(|&v| v == n * 17), "{d:?} level {n}");
            }
        }
    }

    #[test]
    fn dither_preserves_mean() {
        for d in [Dither::Bayer, Dither::BlueNoise] {
            for v in [10u8, 77, 128, 200, 250] {
                let mut g = Gray::new(128, 128, v);
                quantize16(&mut g, d);
                let mean = g.px.iter().map(|&x| x as f64).sum::<f64>() / g.px.len() as f64;
                assert!((mean - v as f64).abs() < 2.5, "{d:?} v={v} mean={mean}");
            }
        }
    }

    #[test]
    fn bayer_is_a_permutation() {
        let mut seen = [false; 64];
        for v in BAYER8 {
            seen[((v - 2) / 4) as usize] = true;
        }
        assert!(seen.iter().all(|&s| s));
    }

    #[test]
    fn resample_flat_stays_flat_and_sizes_match() {
        let g = Gray::new(1800, 2560, 100);
        for f in [Filter::Box, Filter::Tent] {
            let (w, h) = fit(g.w, g.h, 1264, 1680);
            let r = resample(&g, w, h, f);
            assert_eq!((r.w, r.h), (w, h));
            assert!(r.px.iter().all(|&v| v == 100), "{f:?}");
        }
        let up = resample(&Gray::new(600, 800, 7), 1264, 1680, Filter::Tent);
        assert!(up.px.iter().all(|&v| v == 7));
    }

    #[test]
    fn fit_keeps_aspect() {
        assert_eq!(fit(1800, 2560, 1264, 1680), (1181, 1680));
        assert_eq!(fit(3600, 2560, 1264, 1680), (1264, 899));
        assert_eq!(fit(4, 16384, 1272, 1696), (1, 1696));
    }

    #[test]
    fn autocrop_finds_box() {
        let mut g = Gray::new(200, 300, 255);
        for y in 40..260 {
            for x in 30..170 {
                g.px[y * 200 + x] = 0;
            }
        }
        assert_eq!(autocrop(&g, 240, 5, 25), Rect { x: 30, y: 40, w: 140, h: 220 });
        // Blank page: trimming is capped.
        let blank = Gray::new(200, 300, 255);
        let r = autocrop(&blank, 240, 5, 10);
        assert_eq!((r.w, r.h), (160, 240));
    }
}
