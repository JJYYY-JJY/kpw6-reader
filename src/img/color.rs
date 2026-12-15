//! Colour pages on a gray panel. Plain luma maps colours of equal brightness (red on green, pink
//! hair on a sky-blue background) to the same gray, and they vanish. Per page we pick
//! gray = Y + a·(Cb − 128) + b·(Cr − 128) from a small grid of weights: the one that keeps the
//! most of the page's colour contrast as gray contrast (a fast variant of Lu, Xu & Jia,
//! "Real-time contrast preserving decolorization", 2012), minus a pull towards plain luma, so
//! ordinary pages keep their look. Pages without colour are left exactly as they are.
//!
//! Chroma comes as Cb,Cr pairs at half size in both directions (what a 4:2:0 JPEG stores):
//! pair (cx, cy) at `chroma[(cy * cw + cx) * 2]`, cw = (w + 1) / 2.

use super::pipeline::Gray;

/// Weights are in 1/16: a, b ∈ −8..=8 (−0.5..0.5).
const STEP: i32 = 2;
const MAX: i32 = 8;
/// About this many sample points per page (each joins up to three pairs).
const SAMPLES: usize = 8_000;

fn sizes(img: &Gray) -> (usize, usize) {
    (img.w.div_ceil(2), img.h.div_ceil(2))
}

/// What `choose` found out about a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    /// At least 1% of the page is clearly coloured.
    pub colourful: bool,
    /// (a, b) in 1/16, or None for plain luma.
    pub weights: Option<(i32, i32)>,
}

const LUMA: Choice = Choice { colourful: false, weights: None };

/// Pick (a, b) for this page. Gray values are scored as the panel will get them, clipped to
/// 0..255, so weights that push saturated colours off the scale (red, blue and purple all to
/// black) lose the contrast they flatten.
pub fn choose(img: &Gray, chroma: &[u8]) -> Choice {
    let (cw, ch) = sizes(img);
    if chroma.len() < cw * ch * 2 || cw == 0 || ch == 0 {
        return LUMA;
    }
    let st = ((cw * ch) as f64 / SAMPLES as f64).sqrt().max(1.0) as usize;
    let (gw, gh) = (cw.div_ceil(st), ch.div_ceil(st));
    let mut s = Vec::with_capacity(gw * gh);
    let mut colourful = 0;
    for cy in (0..ch).step_by(st) {
        for cx in (0..cw).step_by(st) {
            let y = img.px[(2 * cy).min(img.h - 1) * img.w + (2 * cx).min(img.w - 1)] as i32;
            let cb = chroma[(cy * cw + cx) * 2] as i32 - 128;
            let cr = chroma[(cy * cw + cx) * 2 + 1] as i32 - 128;
            colourful += (cb.abs() + cr.abs() >= 20) as usize;
            s.push((y, cb, cr));
        }
    }
    // Under 1% coloured: a black-and-white page (or a coloured logo on one). Leave it alone.
    if colourful * 100 < s.len() {
        return LUMA;
    }
    // Pairs (i, j, 16·ΔY, 16·colour distance): neighbours (local contrast) and pseudo-random far
    // pairs (global contrast).
    let mut pairs: Vec<(u32, u32, i32, i32)> = Vec::with_capacity(3 * s.len());
    let mut push = |i: usize, j: usize| {
        let (p, q) = (s[i], s[j]);
        let (dy, db, dr) = (p.0 - q.0, p.1 - q.1, p.2 - q.2);
        let d = (((dy * dy + db * db + dr * dr) as f64).sqrt() * 16.0) as i32;
        // Pairs of (nearly) the same chroma score alike under every weight, unless clipped:
        // only those of differing colour can tell candidates apart.
        if d >= 4 * 16 && db.abs() + dr.abs() >= 6 {
            pairs.push((i as u32, j as u32, 16 * dy, d));
        }
    };
    for i in 0..s.len() {
        if (i + 1) % gw != 0 && i + 1 < s.len() {
            push(i, i + 1);
        }
        if i + gw < s.len() {
            push(i, i + gw);
        }
    }
    let mut r = 0x9E37_79B9u32;
    for i in 0..s.len() {
        r ^= r << 13;
        r ^= r >> 17;
        r ^= r << 5;
        push(i, r as usize % s.len());
    }
    let some = Choice { colourful: true, weights: None };
    if pairs.is_empty() {
        return some;
    }
    let n = pairs.len() as i64;
    let mut g = vec![0i32; s.len()];
    let mut score = |a: i32, b: i32| -> i64 {
        for (v, &(y, cb, cr)) in g.iter_mut().zip(&s) {
            *v = (16 * y + a * cb + b * cr).clamp(0, 16 * 255);
        }
        let mut sc = 0i64;
        for &(i, j, dy, d) in &pairs {
            let dg = g[i as usize] - g[j as usize];
            let m = dg.abs().min(d) as i64;
            // A pair that luma alone tells apart must not swap order.
            if dy * dg < 0 && 2 * dy.abs() > d {
                sc -= m;
            } else {
                sc += m;
            }
        }
        // The pull towards luma: one gray level per pair for each whole unit of weight.
        sc - n * (a.abs() + b.abs()) as i64
    };
    // Coarse to fine: a 5×5 grid in steps of 4, then the 8 neighbours of the best in steps of 2.
    let mut best = (score(0, 0), 0, 0);
    for a in (-MAX..=MAX).step_by(2 * STEP as usize) {
        for b in (-MAX..=MAX).step_by(2 * STEP as usize) {
            let v = score(a, b);
            if v > best.0 {
                best = (v, a, b);
            }
        }
    }
    let (_, a0, b0) = best;
    for a in [a0 - STEP, a0, a0 + STEP] {
        for b in [b0 - STEP, b0, b0 + STEP] {
            if (a, b) != (a0, b0) && a.abs() <= MAX && b.abs() <= MAX {
                let v = score(a, b);
                if v > best.0 {
                    best = (v, a, b);
                }
            }
        }
    }
    Choice { weights: (best.1, best.2).ne(&(0, 0)).then_some((best.1, best.2)), ..some }
}

/// gray += (a·(Cb − 128) + b·(Cr − 128)) / 16, chroma replicated 2×2.
pub fn apply(img: &mut Gray, chroma: &[u8], a: i32, b: i32) {
    let (cw, ch) = sizes(img);
    let w = img.w;
    let mut off = vec![0i16; cw];
    for cy in 0..ch {
        for (o, c) in off.iter_mut().zip(chroma[cy * cw * 2..(cy + 1) * cw * 2].chunks_exact(2)) {
            *o = ((a * (c[0] as i32 - 128) + b * (c[1] as i32 - 128) + 8) >> 4) as i16;
        }
        for y in 2 * cy..(2 * cy + 2).min(img.h) {
            let row = &mut img.px[y * w..(y + 1) * w];
            let mut pairs = row.chunks_exact_mut(2);
            for (p, &o) in (&mut pairs).zip(&off) {
                p[0] = (p[0] as i16 + o).clamp(0, 255) as u8;
                p[1] = (p[1] as i16 + o).clamp(0, 255) as u8;
            }
            if let Some(last) = pairs.into_remainder().first_mut() {
                *last = (*last as i16 + off[cw - 1]).clamp(0, 255) as u8;
            }
        }
    }
}

/// Choose and apply.
pub fn decolor(img: &mut Gray, chroma: &[u8]) -> Choice {
    let c = choose(img, chroma);
    if let Some((a, b)) = c.weights {
        apply(img, chroma, a, b);
    }
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Image + chroma from an RGB function (BT.601, like JPEG).
    fn page(w: usize, h: usize, f: impl Fn(usize, usize) -> (u8, u8, u8)) -> (Gray, Vec<u8>) {
        let mut g = Gray::new(w, h, 0);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let mut c = vec![128u8; cw * ch * 2];
        for y in 0..h {
            for x in 0..w {
                let (r, gg, b) = f(x, y);
                let (r, gg, b) = (r as f32, gg as f32, b as f32);
                g.px[y * w + x] = (0.299 * r + 0.587 * gg + 0.114 * b).round() as u8;
                if x % 2 == 0 && y % 2 == 0 {
                    let i = ((y / 2) * cw + x / 2) * 2;
                    c[i] = (128.0 - 0.168_736 * r - 0.331_264 * gg + 0.5 * b).round().clamp(0.0, 255.0) as u8;
                    c[i + 1] = (128.0 + 0.5 * r - 0.418_688 * gg - 0.081_312 * b).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        (g, c)
    }

    #[test]
    fn red_on_green_becomes_visible() {
        // Red (230,40,40) and green (0,150,60) both have luma ≈ 96.
        let (mut g, c) = page(400, 300, |x, y| if (x / 50 + y / 50) % 2 == 0 { (230, 40, 40) } else { (0, 150, 60) });
        let before = (g.px[0] as i32 - g.px[60] as i32).abs();
        assert!(before <= 3, "{before}");
        let w = decolor(&mut g, &c);
        assert!(w.colourful && w.weights.is_some());
        let after = (g.px[0] as i32 - g.px[60] as i32).abs();
        assert!(after >= 40, "{w:?}: {after}");
    }

    #[test]
    fn gray_pages_stay_untouched() {
        let (mut g, c) = page(300, 200, |x, y| {
            let v = ((x * 7 + y * 3) % 256) as u8;
            (v, v, v)
        });
        let before = g.px.clone();
        assert_eq!(decolor(&mut g, &c), LUMA);
        assert_eq!(g.px, before);
    }

    #[test]
    fn luma_order_is_kept() {
        // Dark blue text on light yellow: luma already separates them and must keep its order.
        let (mut g, c) = page(300, 200, |x, _| if x % 20 < 4 { (20, 30, 140) } else { (250, 240, 170) });
        decolor(&mut g, &c);
        assert!(g.px[0] + 100 < g.px[10], "{} {}", g.px[0], g.px[10]);
    }

    #[test]
    fn saturated_colours_stay_apart() {
        // Stripes of red, blue and purple on white: they must not all end up black.
        let cols = [(255, 0, 0), (40, 40, 255), (200, 0, 200), (255, 255, 255)];
        let (mut g, c) = page(400, 100, |x, _| cols[(x / 25) % 4]);
        decolor(&mut g, &c);
        let v: Vec<i32> = (0..3).map(|k| g.px[k * 25 + 12] as i32).collect();
        assert!((v[0] - v[1]).abs() >= 12 && (v[1] - v[2]).abs() >= 8 && (v[0] - v[2]).abs() >= 8, "{v:?}");
    }

    #[test]
    fn odd_sizes() {
        let (mut g, c) = page(7, 5, |x, _| if x < 3 { (230, 40, 40) } else { (0, 150, 60) });
        apply(&mut g, &c, 8, -8);
        assert_eq!(g.px.len(), 35);
    }
}
