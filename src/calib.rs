//! Test patterns for the 灰阶测试页 (gray-scale test page of `pica ui`): what the panel does with
//! its 16 levels, the dithers, the gamma choices, the ends of the range and fine detail. The
//! patterns are plain 8-bit images; the page puts them through the reader's own tone curve and
//! quantizer, so it shows what a comic page gets.

use crate::img::pipeline::{self, Dither, Filter, Gray, Rect};

/// Left-to-right ramp from `lo` to `hi`.
pub fn ramp(w: usize, h: usize, lo: u8, hi: u8) -> Gray {
    let row: Vec<u8> = (0..w)
        .map(|x| {
            let t = if w > 1 { x as f32 / (w - 1) as f32 } else { 0.0 };
            (lo as f32 + t * (hi as f32 - lo as f32)).round() as u8
        })
        .collect();
    Gray { w, h, px: row.repeat(h) }
}

/// Concentric rings whose frequency grows from the centre to 0.5 cycle/pixel at the edge
/// (`w / 2` away): where the rings break up or show false circles, the resolution or the dither
/// gives out.
pub fn zone_plate(w: usize, h: usize) -> Gray {
    let k = std::f32::consts::PI / w as f32; // phase k·r², frequency k·r/π: 0.5 at r = w/2
    let (cx, cy) = (w as f32 / 2.0, h as f32 / 2.0);
    let px = (0..w * h)
        .map(|i| {
            let (x, y) = ((i % w) as f32 + 0.5 - cx, (i / w) as f32 + 0.5 - cy);
            (127.5 + 127.5 * (k * (x * x + y * y)).cos()).round() as u8
        })
        .collect();
    Gray { w, h, px }
}

/// Black and white stripes `period / 2` pixels wide, vertical or horizontal.
pub fn stripes(w: usize, h: usize, period: usize, vertical: bool) -> Gray {
    let half = (period / 2).max(1);
    let px = (0..w * h)
        .map(|i| {
            let c = if vertical { i % w } else { i / w };
            if (c / half).is_multiple_of(2) {
                0
            } else {
                255
            }
        })
        .collect();
    Gray { w, h, px }
}

/// One-pixel checkerboard.
pub fn checker(w: usize, h: usize) -> Gray {
    let px = (0..w * h).map(|i| if (i % w + i / w).is_multiple_of(2) { 0 } else { 255 }).collect();
    Gray { w, h, px }
}

/// Manga screentone as a scan sees it: black dots on a 45° grid (`period` pixels apart,
/// covering about `cover` of the area), drawn at twice the size and scaled down like a page.
pub fn screentone(w: usize, h: usize, period: f32, cover: f32) -> Gray {
    let (bw, bh) = (w * 2, h * 2);
    let p = period * 2.0;
    let r2 = cover / std::f32::consts::PI * p * p / 2.0; // dot area cover·p²/2 on the 45° lattice
    let px = (0..bw * bh)
        .map(|i| {
            let (x, y) = ((i % bw) as f32 + 0.5, (i / bw) as f32 + 0.5);
            // 45° grid: lattice points at (a + b, a - b)·p/2 for integers a, b.
            let (u, v) = ((x + y) / p, (x - y) / p);
            let (du, dv) = (u - u.round(), v - v.round());
            let d2 = (du * du + dv * dv) * p * p / 2.0;
            if d2 <= r2 {
                0
            } else {
                255
            }
        })
        .collect();
    pipeline::resample_rect(&Gray { w: bw, h: bh, px }, Rect { x: 0, y: 0, w: bw, h: bh }, w, h, Filter::Tent)
}

/// What the reader does after scaling: the tone curve (`gamma`), then the 16 levels.
pub fn finish(mut g: Gray, gamma: f32, dither: Dither) -> Gray {
    pipeline::apply_tone(&mut g, 0, 255, gamma);
    pipeline::quantize16(&mut g, dither);
    g
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mean(g: &Gray) -> f32 {
        g.px.iter().map(|&v| v as f32).sum::<f32>() / g.px.len() as f32
    }

    #[test]
    fn patterns_have_the_right_shape_and_tone() {
        let r = ramp(256, 3, 0, 255);
        assert_eq!((r.px[0], r.px[255], r.px[128], r.px[256 + 255]), (0, 255, 128, 255));
        let z = zone_plate(200, 200);
        assert!(z.px[100 * 200 + 100] > 250, "centre is white");
        assert!((mean(&z) - 127.5).abs() < 12.0);
        let s = stripes(8, 2, 2, true);
        assert_eq!(&s.px[..8], &[0, 255, 0, 255, 0, 255, 0, 255]);
        let s = stripes(2, 4, 4, false);
        assert_eq!(s.px, [0, 0, 0, 0, 255, 255, 255, 255]);
        assert!((mean(&checker(10, 10)) - 127.5).abs() < 1.0);
        for cover in [0.2f32, 0.4] {
            let t = screentone(240, 240, 12.0, cover);
            let ink = 1.0 - mean(&t) / 255.0;
            assert!((ink - cover).abs() < 0.04, "cover {cover}: {ink}");
        }
        let f = finish(ramp(300, 20, 0, 255), 1.25, Dither::Fs);
        assert!(f.px.iter().all(|v| v % 17 == 0));
        assert!(mean(&f) < mean(&ramp(300, 20, 0, 255)) - 5.0, "gamma > 1 darkens");
    }
}
