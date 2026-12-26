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
#[cfg(test)]
pub fn autocrop(img: &Gray, white: u8, min_ink_permille: usize, max_trim_pct: usize) -> Rect {
    autocrop_in(img, Rect { x: 0, y: 0, w: img.w, h: img.h }, white, min_ink_permille, max_trim_pct)
}

/// `autocrop` restricted to the window `r` of `img` (result in image coordinates).
pub fn autocrop_in(img: &Gray, r: Rect, white: u8, min_ink_permille: usize, max_trim_pct: usize) -> Rect {
    assert!(r.x + r.w <= img.w && r.y + r.h <= img.h);
    let (w, h) = (r.w, r.h);
    let row = |y: usize| &img.px[(r.y + y) * img.w + r.x..(r.y + y) * img.w + r.x + w];
    // Products in u64: a 32-bit usize (the Kindle) overflows on a long side.
    let over = |count: u64, len: usize| count * 1000 > len as u64 * min_ink_permille as u64;
    let ink_row = |y: usize| over(row(y).iter().filter(|&&v| v < white).count() as u64, w);
    let max_y = h * max_trim_pct / 100;
    let max_x = w * max_trim_pct / 100;
    let top = (0..max_y).find(|&y| ink_row(y)).unwrap_or(max_y);
    let bottom = (0..max_y).find(|&d| ink_row(h - 1 - d)).unwrap_or(max_y);
    // Column ink counts for the two trimmable bands, gathered row-major (a column-wise walk over
    // every row thrashes the cache on a 2560-row page), in strips of rows. Counts only grow, so
    // once a column passes the threshold no column beyond it can be the first ink column: those
    // stop being counted. A page with ink at its edges is done after one strip.
    let ink_col = |c: u32| over(c as u64, h);
    let (mut lc, mut rc) = (vec![0u32; max_x], vec![0u32; max_x]);
    let (mut lmax, mut rmax) = (max_x, max_x);
    for y0 in (0..h).step_by(64) {
        for y in y0..(y0 + 64).min(h) {
            let px = row(y);
            for (c, &v) in lc[..lmax].iter_mut().zip(&px[..lmax]) {
                *c += (v < white) as u32;
            }
            for (c, &v) in rc[..rmax].iter_mut().zip(px[w - rmax..].iter().rev()) {
                *c += (v < white) as u32;
            }
        }
        if let Some(p) = lc[..lmax].iter().position(|&c| ink_col(c)) {
            lmax = p + 1;
        }
        if let Some(p) = rc[..rmax].iter().position(|&c| ink_col(c)) {
            rmax = p + 1;
        }
    }
    let left = lc[..lmax].iter().position(|&c| ink_col(c)).unwrap_or(max_x);
    let right = rc[..rmax].iter().position(|&c| ink_col(c)).unwrap_or(max_x);
    Rect { x: r.x + left, y: r.y + top, w: w - left - right, h: h - top - bottom }
}

/// `r` without a dark strip left at its outer edges by scanning (the scanner's lid or bed
/// around the paper). Strict, as many pages are dark at their edge on purpose: a side is cut
/// only where its strip is flat dark (almost no light pixels in it) along the whole side, is
/// at most a tenth of the page deep, and has blank white paper right inside it (as deep as a
/// page's margin, not a gutter between panels). The ends of each side (a tenth each) are not
/// looked at, so a strip along the next side does not hide this one. A skewed strip ends along
/// a slope: the cut is past it, into the paper. Anything else: the side is left as it is.
pub fn dark_edges(img: &Gray, r: Rect) -> Rect {
    const DARK: u8 = 110;
    const BRIGHT: u8 = 200;
    let (w, h) = (r.w, r.h);
    if w < 50 || h < 50 {
        return r;
    }
    // How deep the strip at one side is: `along` pixels per line, `len` lines inward, the
    // count of dark and of bright pixels of line i (its middle part) from `count`.
    let side = |len: usize, along: usize, count: &dyn Fn(usize) -> (usize, usize)| -> usize {
        let span = along - 2 * (along / 10);
        let core_max = len / 10;
        let slope = (along * 25 / 1000).max(8);
        let paper = (len * 25 / 1000).max(8);
        let is_dark = |i: usize| count(i).0 * 100 >= span * 85;
        let is_paper = |i: usize| {
            let (d, b) = count(i);
            d * 100 < span && b * 100 >= span * 95
        };
        if !is_dark(0) {
            return 0;
        }
        let core = (0..=core_max).find(|&i| !is_dark(i)).unwrap_or(core_max + 1);
        if core < 3 || core > core_max {
            return 0;
        }
        // Flat: scan edges have (almost) no light in them; art in a black panel does.
        let light: usize = (0..core).map(|i| count(i).1).sum();
        if light * 100 > core * span * 3 {
            return 0;
        }
        let Some(start) = (core..=core + slope).find(|&i| (i..i + paper).all(is_paper)) else { return 0 };
        // Past the slope's ends too (they were not looked at), into the paper.
        start + (start - core) / 4 + 2
    };
    let rows =
        |y0: usize, y1: usize| (y0..y1).map(move |y| &img.px[(r.y + y) * img.w + r.x..(r.y + y) * img.w + r.x + w]);
    let tally = |px: &mut dyn Iterator<Item = u8>| {
        px.fold((0, 0), |(d, b), v| (d + (v < DARK) as usize, b + (v > BRIGHT) as usize))
    };
    let deep_x = (w / 10 + (h * 25 / 1000).max(8) + (w * 25 / 1000).max(8) + 2).min(w / 2);
    let deep_y = (h / 10 + (w * 25 / 1000).max(8) + (h * 25 / 1000).max(8) + 2).min(h / 2);
    // Columns near the left and right edges, counted row by row (cache-friendly), and only
    // when the outermost column is dark at all.
    let mid_rows = (h / 10, h - h / 10);
    let first_dark = |x: usize| {
        let (d, _) = tally(&mut rows(mid_rows.0, mid_rows.1).map(|row| row[x]));
        d * 100 >= (mid_rows.1 - mid_rows.0) * 85
    };
    let columns = |from_right: bool| -> Vec<(usize, usize)> {
        let mut c = vec![(0, 0); deep_x];
        for row in rows(mid_rows.0, mid_rows.1) {
            for (i, c) in c.iter_mut().enumerate() {
                let v = row[if from_right { w - 1 - i } else { i }];
                c.0 += (v < DARK) as usize;
                c.1 += (v > BRIGHT) as usize;
            }
        }
        c
    };
    let cut_x = |from_right: bool| {
        if !first_dark(if from_right { w - 1 } else { 0 }) {
            return 0;
        }
        let c = columns(from_right);
        side(w, h, &|i| c.get(i).copied().unwrap_or((0, 0)))
    };
    let (left, right) = (cut_x(false), cut_x(true));
    let (x0, x1) = (w / 10, w - w / 10);
    let cut_y = |from_bottom: bool| {
        let row = |i: usize| {
            let y = if from_bottom { h - 1 - i } else { i };
            tally(&mut rows(y, y + 1).flat_map(|row| row[x0..x1].iter().copied()))
        };
        side(h, w, &|i| if i < deep_y { row(i) } else { (0, 0) })
    };
    let (top, bottom) = (cut_y(false), cut_y(true));
    if left + right >= w / 2 || top + bottom >= h / 2 {
        return r;
    }
    Rect { x: r.x + left, y: r.y + top, w: w - left - right, h: h - top - bottom }
}

/// A two-page spread: a landscape image (manga pages are portrait).
pub fn is_spread(w: usize, h: usize) -> bool {
    w > h && w >= 2
}

/// `g` turned a quarter turn counter-clockwise: its top at the left, to be read with the
/// Kindle turned to the right. Copied in blocks so both images are walked cache-friendly.
pub fn rotate_ccw(g: &Gray) -> Gray {
    let (w, h) = (g.w, g.h);
    let mut out = Gray::new(h, w, 0);
    const B: usize = 32;
    for by in (0..h).step_by(B) {
        for bx in (0..w).step_by(B) {
            for y in by..(by + B).min(h) {
                let row = &g.px[y * w..(y + 1) * w];
                for (x, &p) in (bx..).zip(&row[bx..(bx + B).min(w)]) {
                    // (x, y) goes to (y, w - 1 - x).
                    out.px[(w - 1 - x) * h + y] = p;
                }
            }
        }
    }
    out
}

/// Split a spread at the fold into (left, right) halves.
#[cfg(test)]
pub fn split_spread(r: Rect) -> (Rect, Rect) {
    split_spread_at(r, r.x + r.w / 2)
}

/// Split a spread at column `x` (image coordinates, inside it) into (left, right) halves.
pub fn split_spread_at(r: Rect, x: usize) -> (Rect, Rect) {
    let lw = x.clamp(r.x + 1, r.x + r.w - 1) - r.x;
    (Rect { w: lw, ..r }, Rect { x: r.x + lw, w: r.w - lw, ..r })
}

/// Where spread `r` of `img` folds (an image column): within 4% of its middle, at a white gap
/// between the pages (blank down their whole height) or at the shadow of the binding (seen in
/// the white margins above and below the art, as a valley at least 40 levels deep that rises
/// to paper on both sides). The middle when neither is clear, as for art drawn across both
/// pages. A function of the picture alone, so the halves are the same each time.
pub fn spread_fold(img: &Gray, r: Rect) -> usize {
    const BRIGHT: u8 = 225;
    let mid = r.x + r.w / 2;
    if r.w < 100 || r.h < 50 {
        return mid;
    }
    let band = (r.w * 4 / 100).max(8);
    // Looked at a band further out each side, so a gap or shadow wider than the band is whole.
    let (lo, hi) = (mid - 2 * band, mid + 2 * band);
    let rows: Vec<&[u8]> = (r.y..r.y + r.h).step_by(2).map(|y| &img.px[y * img.w..(y + 1) * img.w]).collect();
    let n = rows.len();
    // A white gap: columns blank (97.5% bright) down the whole height.
    let mut bright = vec![0usize; hi - lo];
    for row in &rows {
        for (c, &v) in bright.iter_mut().zip(&row[lo..hi]) {
            *c += (v > BRIGHT) as usize;
        }
    }
    let blank: Vec<bool> = bright.iter().map(|&b| b * 1000 >= n * 975).collect();
    let mut best: Option<(usize, usize)> = None;
    let mut i = 0;
    while i < blank.len() {
        if !blank[i] {
            i += 1;
            continue;
        }
        let j = (i..blank.len()).find(|&j| !blank[j]).unwrap_or(blank.len());
        let (len, centre) = (j - i, lo + (i + j) / 2);
        // All blank: nothing to tell the fold by. A gap must be in the band, 3 px at least.
        if len == blank.len() {
            return mid;
        }
        let key = (len, usize::MAX - centre.abs_diff(mid));
        if len >= 3 && centre.abs_diff(mid) <= band && best.is_none_or(|b| key > (b.0, usize::MAX - b.1.abs_diff(mid)))
        {
            best = Some((len, centre));
        }
        i = j;
    }
    if let Some((_, centre)) = best {
        return centre;
    }
    // The binding's shadow, in the rows that are paper away from the middle (the margins).
    let (a0, a1, b0, b1) = (r.x + r.w / 10, lo, hi, r.x + r.w * 9 / 10);
    let paper_row = |row: &[u8]| {
        let out = (a0..a1).chain(b0..b1).step_by(4);
        let (all, dark) = out.fold((0, 0), |(a, d), x| (a + 1, d + (row[x] <= BRIGHT) as usize));
        dark * 100 <= all
    };
    let paper: Vec<&&[u8]> = rows.iter().filter(|row| paper_row(row)).collect();
    if paper.len() < (n * 4 / 100).max(8) {
        return mid;
    }
    let mut sum = vec![0u64; hi - lo];
    for row in &paper {
        for (s, &v) in sum.iter_mut().zip(&row[lo..hi]) {
            *s += v as u64;
        }
    }
    let mean: Vec<u64> = sum.iter().map(|s| s / paper.len() as u64).collect();
    let smooth: Vec<u64> =
        (0..mean.len()).map(|i| mean[i.saturating_sub(2)..(i + 3).min(mean.len())].iter().sum::<u64>() / 5).collect();
    let Some(at) = (band..3 * band).min_by_key(|&i| (smooth[i], i.abs_diff(2 * band))) else { return mid };
    let edge = smooth[2..7].iter().chain(&smooth[smooth.len() - 7..smooth.len() - 2]).copied().min().unwrap_or(0);
    let (left, right) = (
        smooth[2..at].iter().max().copied().unwrap_or(0),
        smooth[at..smooth.len() - 2].iter().max().copied().unwrap_or(0),
    );
    if left.min(right) >= smooth[at] + 40 && edge + 15 >= left.min(right) && edge > BRIGHT as u64 - 20 {
        return lo + at;
    }
    mid
}

/// Rows `[y0, y1)` of `r` to show one screen at a time when a long strip (webtoon) is scaled
/// to the screen width, `slice` source rows being one screen. A cut goes into a gutter (a row of
/// nearly one colour) in the last quarter of a slice when there is one, else slices overlap by a
/// twelfth so a line cut in two is whole on one of them. Gutter rows at the top of a slice and
/// blank rows at the very end are skipped.
pub fn strip_cuts(g: &Gray, r: Rect, slice: usize) -> Vec<(usize, usize)> {
    let quiet = |y: usize| {
        let row = &g.px[y * g.w + r.x..y * g.w + r.x + r.w];
        let (lo, hi) = row.iter().step_by(2).fold((255u8, 0u8), |(lo, hi), &v| (lo.min(v), hi.max(v)));
        hi - lo < 16
    };
    let (end, slice) = (r.y + r.h, slice.max(16));
    let mut cuts = Vec::new();
    let mut y0 = r.y;
    while y0 < end {
        let start = y0;
        while y0 < end && !cuts.is_empty() && y0 < start + slice / 4 && quiet(y0) {
            y0 += 1;
        }
        if end - y0 <= slice {
            let mut e = end;
            while e > y0 && quiet(e - 1) {
                e -= 1;
            }
            if e > y0 {
                cuts.push((y0, e));
            } else if cuts.is_empty() {
                cuts.push((y0, end));
            }
            break;
        }
        let target = y0 + slice;
        match (y0 + slice * 3 / 4..target).rev().find(|&y| quiet(y)) {
            Some(c) => {
                cuts.push((y0, c));
                y0 = c;
            }
            None => {
                cuts.push((y0, target));
                y0 = target - slice / 12;
            }
        }
    }
    cuts
}

/// Largest size with the source aspect ratio that fits in (max_w, max_h).
/// Never returns a zero dimension (extreme aspect ratios round up to 1).
pub fn fit(src_w: usize, src_h: usize, max_w: usize, max_h: usize) -> (usize, usize) {
    // In u128: the products overflow a 32-bit usize (the Kindle) on a long side, and u128 holds
    // any usize product. Each result is at most max_w or max_h, so it fits back in a usize.
    let (src_w, src_h) = (src_w.max(1) as u128, src_h.max(1) as u128);
    let (max_w, max_h) = (max_w as u128, max_h as u128);
    let (w, h) = if src_w * max_h > src_h * max_w {
        (max_w, (src_h * max_w + src_w / 2) / src_w)
    } else {
        ((src_w * max_h + src_h / 2) / src_h, max_h)
    };
    (w.max(1) as usize, h.max(1) as usize)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    /// Exact area averaging (box filter of width = scale). Sharpest; can still alias on screentone.
    Box,
    /// Tent filter of width 2×scale. Softer, suppresses screentone moiré better.
    Tent,
    /// Catmull-Rom cubic of width 4×scale: keeps edges sharper when enlarging (small negative
    /// lobes; results are clamped to 0..255).
    Cubic,
    /// Cubic when enlarging by more than 1.15×, Tent otherwise (the reader's default). Measured
    /// by `upscale_report` against pages drawn at screen size, with the reader's sharpening:
    /// enlarging 1.33× / 1.85×, error seen after a light blur 6.6 → 4.6 / 14.9 → 11.8; at 1.07×
    /// and when shrinking Tent is as good or better (Cubic then over-sharpens).
    Auto,
}

impl Filter {
    /// The filter used to go from `src` samples to `dst`.
    fn resolve(self, src: usize, dst: usize) -> Filter {
        match self {
            Filter::Auto if dst as f64 > src as f64 * 1.15 => Filter::Cubic,
            Filter::Auto => Filter::Tent,
            f => f,
        }
    }
}

/// Catmull-Rom: the cubic through the samples with slopes from their neighbours (B = 0, C = ½).
fn catmull_rom(x: f64) -> f64 {
    let x = x.abs();
    if x < 1.0 {
        1.5 * x * x * x - 2.5 * x * x + 1.0
    } else if x < 2.0 {
        -0.5 * x * x * x + 2.5 * x * x - 4.0 * x + 2.0
    } else {
        0.0
    }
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
    let filter = filter.resolve(src, dst);
    let scale = src as f64 / dst as f64;
    let support = match filter {
        Filter::Box => 0.5 * scale.max(1.0),
        Filter::Tent => scale.max(1.0),
        Filter::Cubic => 2.0 * scale.max(1.0),
        Filter::Auto => unreachable!("resolved above"),
    };
    let fscale = scale.max(1.0);
    // Each output's span start and integer weights.
    let mut spans: Vec<(usize, Vec<i32>)> = Vec::with_capacity(dst);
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
                Filter::Cubic => catmull_rom((s as f64 + 0.5 - center) / fscale),
                Filter::Auto => unreachable!("resolved above"),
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
        spans.push((lo, ws));
    }
    // The span's end samples often weigh nothing (the filter is 0 there, or rounds to it): leave
    // them out, so the longest list, and with it the kernel's window, is as short as the weights.
    // For a page 1.3–2× the screen that is 4 taps, not 5 (an 8-wide window). A zero weight adds
    // nothing, so the results do not change. Starts must not go back (the vertical kernel streams
    // rows forward): where a later output starts sooner, an earlier one keeps its zeros up to
    // there (the cubic's outer lobe is 0 at both its ends, so its first weight can come and go).
    let mut cut: Vec<(usize, usize)> = spans
        .iter()
        .map(|(lo, ws)| {
            let first = ws.iter().position(|&v| v != 0).unwrap_or(0);
            let end = ws.iter().rposition(|&v| v != 0).map_or(ws.len(), |e| e + 1);
            (lo + first, lo + end)
        })
        .collect();
    for i in (0..cut.len().saturating_sub(1)).rev() {
        cut[i].0 = cut[i].0.min(cut[i + 1].0);
    }
    let mut t = Taps { start: vec![], len: vec![], w: vec![], off: vec![] };
    for ((lo, ws), (a, b)) in spans.iter().zip(cut) {
        t.start.push(a as u32);
        t.len.push((b - a) as u16);
        t.off.push(t.w.len() as u32);
        t.w.extend_from_slice(&ws[a - lo..b - lo]);
    }
    t
}

/// Fixed-width tap windows: every output reads exactly `n` consecutive source samples from
/// `start[i]` (shifted left near the far edge), with zero weights padding the real taps. Integer
/// sums are order-independent and the padding adds 0, so results equal the variable-length taps
/// exactly, while the kernel becomes branch-free and unrollable for a constant `n`.
struct FixedTaps {
    n: usize,
    start: Vec<u32>,
    w: Vec<i16>,
}

fn fixed_taps(t: &Taps, src: usize, n: usize) -> Option<FixedTaps> {
    if src < n {
        return None;
    }
    let dst = t.start.len();
    let mut f = FixedTaps { n, start: Vec::with_capacity(dst), w: vec![0; dst * n] };
    for i in 0..dst {
        let (s, len, off) = (t.start[i] as usize, t.len[i] as usize, t.off[i] as usize);
        if len > n {
            return None;
        }
        let s2 = s.min(src - n);
        f.start.push(s2 as u32);
        for k in 0..len {
            // Weights are within ±2^14 (cubic lobes are small), so they fit i16.
            f.w[i * n + (s - s2) + k] = t.w[off + k] as i16;
        }
    }
    Some(f)
}

/// Smallest supported window width that covers every tap list (None → generic path).
fn window_for(t: &Taps) -> Option<usize> {
    let m = t.len.iter().copied().max().unwrap_or(0) as usize;
    [4, 6, 8, 16].into_iter().find(|&n| n >= m)
}

unsafe extern "C" {
    #[allow(clippy::too_many_arguments)]
    fn kpw6_resample(
        src: *const u8,
        stride: usize,
        sw: usize,
        sh: usize,
        xs: *const u32,
        xw: *const i16,
        nx: usize,
        dw: usize,
        ys: *const u32,
        yw: *const i16,
        ny: usize,
        dh: usize,
        ring: *mut u16,
        t: *mut u16,
        out: *mut u8,
    );
    fn kpw6_ring_rows() -> usize;
    fn kpw6_simd_neon() -> i32;
}

/// True when the C resample kernels were built with NEON (ARM targets).
pub fn simd_neon() -> bool {
    // SAFETY: no arguments, returns a constant.
    unsafe { kpw6_simd_neon() != 0 }
}

/// Separable resample with fixed-point weights. Works for both down- and up-scaling.
#[cfg(test)]
pub fn resample(img: &Gray, dw: usize, dh: usize, filter: Filter) -> Gray {
    resample_rect(img, Rect { x: 0, y: 0, w: img.w, h: img.h }, dw, dh, filter)
}

/// Resample the `r` window of `img` (no crop copy needed) to `dw`×`dh`.
///
/// Horizontal pass into a u16 intermediate with 6 fractional bits, then vertical — the same
/// arithmetic as the straightforward variable-tap loops (kept as `resample_generic` for odd
/// cases), so results are bit-identical. Fixed windows make both passes branch-free; the kernel
/// (simd.c, NEON) streams rows through a small ring instead of a full-size intermediate.
pub fn resample_rect(img: &Gray, r: Rect, dw: usize, dh: usize, filter: Filter) -> Gray {
    assert!(r.x + r.w <= img.w && r.y + r.h <= img.h && r.w > 0 && r.h > 0 && dw > 0 && dh > 0);
    let tx = taps(r.w, dw, filter);
    let ty = taps(r.h, dh, filter);
    let fx = window_for(&tx).and_then(|n| fixed_taps(&tx, r.w, n));
    let fy = window_for(&ty).and_then(|n| fixed_taps(&ty, r.h, n));
    let (Some(fx), Some(fy)) = (fx, fy) else { return resample_generic(img, r, &tx, &ty, dw, dh) };
    // The C kernel trusts these; they are cheap to check (a few thousand compares).
    assert!(fx.start.iter().all(|&s| s as usize + fx.n <= r.w) && fx.w.len() == dw * fx.n);
    assert!(fy.start.iter().all(|&s| s as usize + fy.n <= r.h) && fy.w.len() == dh * fy.n);
    assert!(fy.start.windows(2).all(|p| p[0] <= p[1]));
    // SAFETY: no arguments, returns a constant.
    let mut ring = vec![0u16; unsafe { kpw6_ring_rows() } * dw];
    let mut band = vec![0u16; 8 * r.w];
    let mut out = Gray::new(dw, dh, 255);
    // SAFETY: the window r lies inside img (asserted above), so row y of the window starts at
    // (r.y + y) * img.w + r.x and has r.w readable bytes; the tap invariants the kernel relies on
    // are asserted just above; ring holds kpw6_ring_rows() * dw, band 8 * r.w and out dw * dh
    // elements.
    unsafe {
        kpw6_resample(
            img.px.as_ptr().add(r.y * img.w + r.x),
            img.w,
            r.w,
            r.h,
            fx.start.as_ptr(),
            fx.w.as_ptr(),
            fx.n,
            dw,
            fy.start.as_ptr(),
            fy.w.as_ptr(),
            fy.n,
            dh,
            ring.as_mut_ptr(),
            band.as_mut_ptr(),
            out.px.as_mut_ptr(),
        );
    }
    out
}

/// Variable-tap fallback (tiny sources, or extreme downscales with more than 16 taps); also the
/// independent oracle for `selftest`.
fn resample_generic(img: &Gray, r: Rect, tx: &Taps, ty: &Taps, dw: usize, dh: usize) -> Gray {
    let mut mid = vec![0u16; dw * r.h];
    for y in 0..r.h {
        let row = &img.px[(r.y + y) * img.w + r.x..(r.y + y) * img.w + r.x + r.w];
        for (x, o) in mid[y * dw..(y + 1) * dw].iter_mut().enumerate() {
            let (s, off, n) = (tx.start[x] as usize, tx.off[x] as usize, tx.len[x] as usize);
            let a: i32 = (0..n).map(|k| row[s + k] as i32 * tx.w[off + k]).sum();
            *o = ((a + (1 << (WSHIFT - 7))) >> (WSHIFT - 6)).clamp(0, 255 << 6) as u16;
        }
    }
    let mut out = Gray::new(dw, dh, 255);
    let shift = WSHIFT + 6;
    for y in 0..dh {
        let (s, off, n) = (ty.start[y] as usize, ty.off[y] as usize, ty.len[y] as usize);
        for x in 0..dw {
            let a: i32 = (0..n).map(|k| mid[(s + k) * dw + x] as i32 * ty.w[off + k]).sum();
            out.px[y * dw + x] = ((a + (1 << (shift - 1))) >> shift).clamp(0, 255) as u8;
        }
    }
    out
}

/// Histogram of every other row (plenty for levels; four tables so successive increments do
/// not wait on each other).
pub fn histogram(img: &Gray) -> [u32; 256] {
    let mut t = [[0u32; 256]; 4];
    for row in img.px.chunks_exact(img.w.max(1)).step_by(2) {
        let (q, rest) = row.as_chunks::<4>();
        for c in q {
            t[0][c[0] as usize] += 1;
            t[1][c[1] as usize] += 1;
            t[2][c[2] as usize] += 1;
            t[3][c[3] as usize] += 1;
        }
        rest.iter().for_each(|&v| t[0][v as usize] += 1);
    }
    let mut h = [0u32; 256];
    for (i, v) in h.iter_mut().enumerate() {
        *v = t[0][i] + t[1][i] + t[2][i] + t[3][i];
    }
    h
}

/// Levels and gamma in place (see `Tone`).
pub fn apply_tone(img: &mut Gray, black: u8, white: u8, gamma: f32) {
    Tone::new(black, white, gamma).apply(&mut img.px);
}

/// What `apply_tone` does to each pixel, as a table, to run over any run of pixels. Levels alone
/// are v' = (v − black) · k / 128 with k = 255·128 / (white − black) ≤ 255; a gamma curve comes
/// from `tone_lut`. A table lookup a pixel measured faster than the vectorised arithmetic on the
/// host (x86) and on armv7 (in qemu), and it lets `sharpen` tone each row as it reads it.
/// None when it changes nothing.
struct Tone(Option<[u8; 256]>);

impl Tone {
    fn new(black: u8, white: u8, gamma: f32) -> Tone {
        if (gamma - 1.0).abs() > 1e-3 {
            return Tone(Some(tone_lut(black, white, gamma)));
        }
        if (black, white) == (0, 255) {
            return Tone(None);
        }
        let k = ((255 * 128) as f32 / (white.max(black + 1) - black) as f32).round().min(255.0) as u16;
        Tone(Some(std::array::from_fn(|v| ((((v as u8).saturating_sub(black) as u16 * k) + 64) >> 7).min(255) as u8)))
    }

    fn apply(&self, px: &mut [u8]) {
        if let Some(lut) = &self.0 {
            px.iter_mut().for_each(|v| *v = lut[*v as usize]);
        }
    }
}

/// Black and white points for a page, from its histogram: the lower edge of the paper peak
/// becomes white and the upper edge of the ink peak black, so a scan's gray, noisy paper and gray
/// ink use the panel's whole range (and paper noise no longer dithers into speckles).
/// A page without a dominant near-white paper peak (≥ 10% of pixels around a mode ≥ 220, e.g. a
/// colour page) keeps its white point; black moves (at most to 32) only on a black-and-white
/// page (`colour` false) with paper and an ink peak (≥ 2% around a mode ≤ 80), since the dark
/// areas of colour art carry detail. Returns (0, 255) when there is nothing to do.
pub fn auto_levels(h: &[u32; 256], colour: bool) -> (u8, u8) {
    let n: u64 = h.iter().map(|&c| c as u64).sum();
    if n == 0 {
        return (0, 255);
    }
    let mass = |m: usize| h[m.saturating_sub(6)..=(m + 6).min(255)].iter().map(|&c| c as u64).sum::<u64>();
    // Smoothed count for finding the mode.
    let sm = |v: usize| (h[v.saturating_sub(1)] as u64 + 2 * h[v] as u64 + h[(v + 1).min(255)] as u64) / 4;
    let mode = |lo: usize, hi: usize| (lo..=hi).max_by_key(|&v| (sm(v), v)).unwrap();
    let mut white = 255usize;
    let m = mode(220, 255);
    if mass(m) * 10 >= n {
        let floor = sm(m) / 8;
        let mut v = m;
        // Step over a single empty bin (quantised JPEG noise), not over two.
        while v > 200 && (h[v - 1] as u64 > floor || h[v - 2] as u64 > floor) {
            v -= 1;
        }
        white = v;
    }
    // Ink is only stretched on pages with paper, and never past 32: dark areas of colour art
    // (navy, maroon, hair shading) sit at 40–60 and must keep their detail.
    let mut black = 0usize;
    let m = mode(0, 80);
    if !colour && white < 255 && mass(m) * 50 >= n {
        let floor = sm(m) / 8;
        let mut v = m;
        while v < 72 && (h[v + 1] as u64 > floor || h[v + 2] as u64 > floor) {
            v += 1;
        }
        black = v.min(32);
    }
    if white < black + 128 {
        return (0, 255);
    }
    (black as u8, white as u8)
}

/// Levels then gamma as one LUT: [black, white] stretched to [0, 255], then the gamma curve.
pub fn tone_lut(black: u8, white: u8, gamma: f32) -> [u8; 256] {
    let (b, w) = (black as f32, (white as f32).max(black as f32 + 1.0));
    let mut lut = [0u8; 256];
    for (i, v) in lut.iter_mut().enumerate() {
        let t = ((i as f32 - b) / (w - b)).clamp(0.0, 1.0);
        *v = (t.powf(gamma) * 255.0).round() as u8;
    }
    lut
}

/// `apply_tone` then `sharpen`, in one pass over the screen: each row is toned just before
/// sharpening first reads it. The same result, with one fewer trip through the screen's memory.
pub fn tone_and_sharpen(img: &mut Gray, black: u8, white: u8, gamma: f32, amount: f32) {
    if !sharpens(img, amount) {
        return apply_tone(img, black, white, gamma);
    }
    sharpen_toned(img, amount, &Tone::new(black, white, gamma));
}

/// Whether `sharpen` changes anything on `img`.
fn sharpens(img: &Gray, amount: f32) -> bool {
    !(amount.is_nan() || amount <= 0.0 || img.w < 3 || img.h < 3)
}

/// Unsharp mask with a 3×3 binomial blur: v + amount·(v − blur), in place. Restores the edge
/// contrast that downscaling takes off line art and lettering (0.5 ≈ the softening of a 0.7×
/// tent downscale). Rows are blurred horizontally into a 3-row ring before they are overwritten.
#[cfg(test)]
pub fn sharpen(img: &mut Gray, amount: f32) {
    sharpen_toned(img, amount, &Tone(None));
}

/// `sharpen`, with each row first toned just before it is first read.
fn sharpen_toned(img: &mut Gray, amount: f32, tone: &Tone) {
    let (w, h) = (img.w, img.h);
    if !sharpens(img, amount) {
        return;
    }
    let tone_row = |px: &mut [u8], y: usize| tone.apply(&mut px[y * w..(y + 1) * w]);
    // In 1/16, so a·(v − blur) ≤ 64·255 stays inside i16 (8 Neon lanes).
    let a = (amount.min(4.0) * 16.0).round() as i16;
    let hblur = |row: &[u8], out: &mut [u16]| {
        out[0] = 3 * row[0] as u16 + row[1] as u16;
        for ((o, win), _) in out[1..w - 1].iter_mut().zip(row.windows(3)).zip(0..) {
            *o = win[0] as u16 + 2 * win[1] as u16 + win[2] as u16;
        }
        out[w - 1] = row[w - 2] as u16 + 3 * row[w - 1] as u16;
    };
    let mut ring = vec![0u16; 3 * w];
    let (r0, rest) = ring.split_at_mut(w);
    let (r1, r2) = rest.split_at_mut(w);
    let (mut prev, mut cur, mut next) = (r0, r1, r2);
    tone_row(&mut img.px, 0);
    hblur(img.row(0), cur);
    prev.copy_from_slice(cur);
    for y in 0..h {
        if y + 1 < h {
            tone_row(&mut img.px, y + 1);
            hblur(img.row(y + 1), next);
        } else {
            next.copy_from_slice(cur);
        }
        let row = &mut img.px[y * w..(y + 1) * w];
        for (((v, &p), &c), &n) in row.iter_mut().zip(prev.iter()).zip(cur.iter()).zip(next.iter()) {
            let blur = ((p + 2 * c + n + 8) >> 4) as i16;
            let d = *v as i16 - blur;
            *v = (*v as i16 + ((a * d + 8) >> 4)).clamp(0, 255) as u8;
        }
        std::mem::swap(&mut prev, &mut cur);
        std::mem::swap(&mut cur, &mut next);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dither {
    /// Round to the nearest of the 16 levels (banding on gradients).
    None,
    /// 8×8 ordered (Bayer) dithering.
    Bayer,
    /// 64×64 blue-noise threshold matrix (void-and-cluster, see tools/gen_bluenoise.py).
    BlueNoise,
    /// Floyd–Steinberg error diffusion, serpentine (lowest error; serial, and its patterns move
    /// when the picture changes a little).
    Fs,
}

const BAYER8: [u8; 64] = {
    let mut m = [0u8; 64];
    let mut y = 0;
    while y < 8 {
        let mut x = 0;
        while x < 8 {
            // Standard recursive Bayer index via bit interleave of (x ^ y, y), reversed.
            let xy = x ^ y;
            let v =
                ((xy & 1) << 5) | ((y & 1) << 4) | ((xy & 2) << 2) | ((y & 2) << 1) | ((xy & 4) >> 1) | ((y & 4) >> 2);
            m[y * 8 + x] = (v * 4 + 2) as u8; // 0..63 → 2..254, centred
            x += 1;
        }
        y += 1;
    }
    m
};

/// Threshold tables with every entry ≤ 254 (a threshold of 255 would push exact panel levels,
/// v = 17n, up a step), each row widened to 64 entries so all modes share one loop.
static BN_T: [u8; 4096] = {
    let src = include_bytes!("../../assets/bluenoise64.bin");
    let mut t = [0u8; 4096];
    let mut i = 0;
    while i < 4096 {
        t[i] = if src[i] > 254 { 254 } else { src[i] };
        i += 1;
    }
    t
};
static BAYER_T: [u8; 512] = {
    let mut t = [0u8; 512];
    let mut i = 0;
    while i < 512 {
        t[i] = BAYER8[(i / 64) * 8 + i % 8];
        i += 1;
    }
    t
};
static FLAT_T: [u8; 64] = [127; 64];

/// Quantize to the panel's 16 gray levels (0x00, 0x11, … 0xFF), in place.
///
/// level = floor((v·15 + t) / 255), t ∈ [0, 254] from the threshold matrix
/// (t = 127 for plain rounding). Output value = level·17. The division is done as
/// (x + 1 + (x >> 8)) >> 8, exact for x < 65535 (here x ≤ 4079), so the loop is pure u16 SIMD.
pub fn quantize16(img: &mut Gray, dither: Dither) {
    if dither == Dither::Fs {
        return quantize_fs(img);
    }
    let w = img.w;
    for (y, row) in img.px.chunks_exact_mut(w).enumerate() {
        let t: &[u8; 64] = match dither {
            Dither::Fs => unreachable!(),
            Dither::None => &FLAT_T,
            Dither::Bayer => BAYER_T[(y & 7) * 64..(y & 7) * 64 + 64].try_into().unwrap(),
            Dither::BlueNoise => BN_T[(y & 63) * 64..(y & 63) * 64 + 64].try_into().unwrap(),
        };
        for chunk in row.chunks_mut(64) {
            for (v, &th) in chunk.iter_mut().zip(t) {
                let x = *v as u16 * 15 + th as u16;
                *v = (((x + 1 + (x >> 8)) >> 8) * 17) as u8;
            }
        }
    }
}

/// Floyd–Steinberg to the 16 levels, left to right on even rows and right to left on odd ones.
/// Errors are kept in 1/16 units; a pixel plus its incoming error is clamped to 0..255 first, so
/// errors stay bounded (|e| ≤ 8) and exact levels stay exact. Bit-identical to the plain version
/// in `reference`, but the error to the right and the three below travel in registers, so each
/// pixel reads one value from the row above and writes one for the row below.
fn quantize_fs(img: &mut Gray) {
    // Incoming error is at most (9 + 7)·8 / 16 = 8 levels' worth either way, so p + error lies
    // in −8 ..= 263. For each (offset by 8) one word: the level (bits 0-7), the error left over
    // (bits 8-15, signed) and 7·error + 8 (bits 16-31): the share for the pixel to the right with
    // the rounding constant of the >> 4 folded in. One load, then a shift, on the serial path.
    // 512 entries so that `& 511` is the bounds check.
    const LUT: [i32; 512] = {
        let mut t = [0i32; 512];
        let mut i = 0;
        while i < 272 {
            let v = if i < 8 {
                0
            } else if i > 263 {
                255
            } else {
                i as i32 - 8
            };
            let q = (v * 15 + 127) / 255 * 17;
            let e = v - q;
            t[i] = ((7 * e + 8) << 16) | ((e & 0xff) << 8) | q;
            i += 1;
        }
        t
    };
    let w = img.w;
    // Index x + 1 is pixel x; 0 and w + 1 catch the errors that fall off the edges.
    let (mut cur, mut next) = (vec![0i32; w + 2], vec![0i32; w + 2]);
    #[inline(always)]
    fn step(p: &mut u8, err: i32) -> (i32, i32) {
        let t = LUT[((*p as i32 + 8 + (err >> 4)) & 511) as usize];
        *p = t as u8;
        ((t << 16) >> 24, t >> 16)
    }
    for (y, row) in img.px.chunks_exact_mut(w).enumerate() {
        // carry: 7/16 of the last error (+ 8) for the next pixel; a, b: what the next two cells
        // below have so far.
        let (mut carry, mut a, mut b) = (8i32, 0i32, 0i32);
        if y % 2 == 0 {
            for ((p, &c), n) in row.iter_mut().zip(&cur[1..=w]).zip(&mut next[..w]) {
                let e;
                (e, carry) = step(p, c + carry);
                *n = a + 3 * e;
                (a, b) = (b + 5 * e, e);
            }
            (next[w], next[w + 1]) = (a, b);
        } else {
            for ((p, &c), n) in row.iter_mut().zip(&cur[1..=w]).zip(&mut next[2..]).rev() {
                let e;
                (e, carry) = step(p, c + carry);
                *n = a + 3 * e;
                (a, b) = (b + 5 * e, e);
            }
            (next[1], next[0]) = (a, b);
        }
        std::mem::swap(&mut cur, &mut next);
    }
}

/// A screen at the panel's 16 levels kept at 4 bits a pixel, half a `Gray`'s bytes: two pixels
/// a byte, the first in the low nibble. Made from a `quantize16`d screen (whose values are all
/// level·17) it unpacks exactly; any other value is kept as its nearest level.
pub struct Packed {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
    /// `dark_permille` of the screen, worked out while packing.
    pub dark: u32,
}

impl Packed {
    pub fn new(g: &Gray) -> Packed {
        // Nearest level (exact for level·17).
        const LEVEL: [u8; 256] = {
            let mut t = [0u8; 256];
            let mut v = 0;
            while v < 256 {
                t[v] = ((v * 15 + 127) / 255) as u8;
                v += 1;
            }
            t
        };
        let mut px = Vec::with_capacity(g.px.len().div_ceil(2));
        let (pairs, rest) = g.px.as_chunks::<2>();
        for p in pairs {
            px.push(LEVEL[p[0] as usize] | LEVEL[p[1] as usize] << 4);
        }
        if let [last] = rest {
            px.push(LEVEL[*last as usize]);
        }
        Packed { w: g.w, h: g.h, px, dark: dark_permille(g) }
    }

    /// Back to one byte a pixel, into `out` (resized to fit; its memory is used again).
    pub fn unpack_into(&self, out: &mut Gray) {
        // Each byte's two pixels as one little-endian pair: level·17 = level | level << 4.
        const PAIR: [[u8; 2]; 256] = {
            let mut t = [[0u8; 2]; 256];
            let mut b = 0;
            while b < 256 {
                t[b] = [((b & 15) * 17) as u8, ((b >> 4) * 17) as u8];
                b += 1;
            }
            t
        };
        let n = self.w * self.h;
        (out.w, out.h) = (self.w, self.h);
        out.px.resize(self.px.len() * 2, 0);
        for (o, &b) in out.px.as_chunks_mut::<2>().0.iter_mut().zip(&self.px) {
            o.copy_from_slice(&PAIR[b as usize]);
        }
        out.px.truncate(n);
    }

    #[cfg(test)]
    pub fn unpack(&self) -> Gray {
        let mut g = Gray { w: 0, h: 0, px: Vec::new() };
        self.unpack_into(&mut g);
        g
    }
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
    /// Add the time since `since` to step `name` (repeated steps, e.g. both halves of a spread,
    /// accumulate), and restart `since`.
    pub fn lap(&mut self, name: &'static str, since: &mut Instant) {
        let now = Instant::now();
        let ms = (now - *since).as_secs_f64() * 1000.0;
        match self.steps.iter_mut().find(|s| s.0 == name) {
            Some(s) => s.1 += ms,
            None => self.steps.push((name, ms)),
        }
        *since = now;
    }
    pub fn report(&self) -> String {
        let total: f64 = self.steps.iter().map(|s| s.1).sum();
        let mut s: String = self.steps.iter().map(|(n, ms)| format!("{n}={ms:.1}ms ")).collect();
        s.push_str(&format!("total={total:.1}ms"));
        s
    }
}

/// Deterministic synthetic page: gradients, a screentone-like checker, LCG noise and solid
/// blocks (used by the unit tests and by `kpw6 selftest`).
pub fn synth(w: usize, h: usize, seed: u32) -> Gray {
    let mut st = seed.wrapping_mul(2654435761).wrapping_add(1);
    let mut px = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            st = st.wrapping_mul(1664525).wrapping_add(1013904223);
            let v: u32 = match (x / 37 + y / 41) % 4 {
                0 => (x * 255 / w.max(1)) as u32,
                1 => {
                    if (x + y) % 3 == 0 {
                        0
                    } else {
                        255
                    }
                }
                2 => st >> 24,
                _ => {
                    if (x / 5 + y / 7) % 2 == 0 {
                        20
                    } else {
                        235
                    }
                }
            };
            px.push(v as u8);
        }
    }
    Gray { w, h, px }
}

/// On-device check (draws nothing): the NEON resample kernels and the vectorized quantizer must
/// match their scalar oracles bit for bit on this CPU/compiler combination.
pub fn selftest() -> Result<String, String> {
    let mut rep = format!("simd_neon={}\n", simd_neon());
    let cases = [
        (1800, 2560, 1168, 1696),
        (2700, 3840, 1193, 1696),
        (3600, 2560, 1272, 904),
        (600, 800, 1272, 1696),
        (640, 924, 1174, 1696),
        (853, 1280, 1130, 1696),
        (1272, 1696, 1272, 1696),
        (37, 53, 11, 13),
        (5000, 300, 1272, 76),
    ];
    for (i, &(sw, sh, dw, dh)) in cases.iter().enumerate() {
        let g = synth(sw, sh, i as u32);
        let rects = [
            Rect { x: 0, y: 0, w: sw, h: sh },
            Rect { x: sw / 10, y: sh / 9, w: sw - sw / 10 - sw / 7, h: sh - sh / 9 - sh / 11 },
        ];
        for r in rects {
            if r.w == 0 || r.h == 0 {
                continue;
            }
            for f in [Filter::Box, Filter::Tent, Filter::Cubic, Filter::Auto] {
                let (dw, dh) = (dw.min(r.w * 4), dh.min(r.h * 4));
                let t0 = Instant::now();
                let a = resample_rect(&g, r, dw, dh, f);
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                let b = resample_generic(&g, r, &taps(r.w, dw, f), &taps(r.h, dh, f), dw, dh);
                if a.px != b.px {
                    let n = a.px.iter().zip(&b.px).filter(|(x, y)| x != y).count();
                    return Err(format!("{rep}resample {r:?} -> {dw}x{dh} {f:?}: {n} pixels differ"));
                }
                rep += &format!("ok resample {}x{} -> {dw}x{dh} {f:?} {ms:.1}ms\n", r.w, r.h);
            }
        }
    }
    let bn = include_bytes!("../../assets/bluenoise64.bin");
    for d in [Dither::None, Dither::Bayer, Dither::BlueNoise] {
        let src = synth(1271, 203, 9);
        let want: Vec<u8> = src
            .px
            .iter()
            .enumerate()
            .map(|(i, &v)| {
                let (x, y) = (i % src.w, i / src.w);
                let t = match d {
                    Dither::Fs => unreachable!(),
                    Dither::None => 127,
                    Dither::Bayer => BAYER8[(y & 7) * 8 + (x & 7)],
                    Dither::BlueNoise => bn[(y & 63) * 64 + (x & 63)].min(254),
                };
                ((v as u32 * 15 + t as u32) / 255 * 17) as u8
            })
            .collect();
        let mut got = src.clone();
        quantize16(&mut got, d);
        if got.px != want {
            return Err(format!("{rep}quantize {d:?} differs"));
        }
        rep += &format!("ok quantize {d:?}\n");
    }
    Ok(rep)
}

/// The original straightforward implementations, kept as a bit-exactness oracle.
#[cfg(test)]
mod reference {
    use super::*;

    pub fn autocrop(img: &Gray, white: u8, min_ink_permille: usize, max_trim_pct: usize) -> Rect {
        let ink_row = |y: usize| img.row(y).iter().filter(|&&v| v < white).count() * 1000 > img.w * min_ink_permille;
        let ink_col =
            |x: usize| (0..img.h).filter(|&y| img.px[y * img.w + x] < white).count() * 1000 > img.h * min_ink_permille;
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

    /// Separable resample with fixed-point weights. Works for both down- and up-scaling.
    pub fn resample(img: &Gray, dw: usize, dh: usize, filter: Filter) -> Gray {
        let tx = taps(img.w, dw, filter);
        let ty = taps(img.h, dh, filter);
        // Horizontal pass → u16 intermediate holding value << 6 (keeps 6 fractional bits).
        let mut mid = vec![0u16; dw * img.h];
        for y in 0..img.h {
            let row = img.row(y);
            let out = &mut mid[y * dw..(y + 1) * dw];
            for (x, px) in out.iter_mut().enumerate() {
                let s = tx.start[x] as usize;
                let o = tx.off[x] as usize;
                let n = tx.len[x] as usize;
                let mut acc: i32 = 0;
                for k in 0..n {
                    acc += row[s + k] as i32 * tx.w[o + k];
                }
                *px = ((acc + (1 << (WSHIFT - 7))) >> (WSHIFT - 6)).clamp(0, 255 << 6) as u16;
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

    /// Quantize to the panel's 16 gray levels (0x00, 0x11, … 0xFF), in place.
    ///
    /// level = floor((v·15 + t) / 255), t ∈ [0, 254] from the threshold matrix
    /// (t = 127 for plain rounding). t must stay below 255, or exact panel levels (v = 17n) would be
    /// pushed up a step. Output value = level·17.
    pub fn quantize16(img: &mut Gray, dither: Dither) {
        if dither == Dither::Fs {
            return quantize_fs(img);
        }
        let w = img.w;
        for (y, row) in img.px.chunks_exact_mut(w).enumerate() {
            match dither {
                Dither::Fs => unreachable!(),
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

    /// Floyd–Steinberg to the 16 levels, left to right on even rows and right to left on odd ones.
    /// Errors are kept in 1/16 units in two row buffers; a pixel plus its incoming error is clamped
    /// to 0..255 first, so errors stay bounded (|e| ≤ 8.5 levels·17) and exact levels stay exact.
    pub fn quantize_fs(img: &mut Gray) {
        // Nearest level for every clamped value (no division in the loop).
        const NEAREST: [u8; 256] = {
            let mut t = [0u8; 256];
            let mut v = 0;
            while v < 256 {
                t[v] = ((v * 15 + 127) / 255 * 17) as u8;
                v += 1;
            }
            t
        };
        let w = img.w;
        let (mut cur, mut next) = (vec![0i32; w + 2], vec![0i32; w + 2]);
        // Buffers are offset by one: index x + 1 is pixel x.
        #[inline(always)]
        fn step(p: &mut u8, err: i32) -> i32 {
            let v = (*p as i32 + ((err + 8) >> 4)).clamp(0, 255);
            let q = NEAREST[v as usize];
            *p = q;
            v - q as i32
        }
        for (y, row) in img.px.chunks_exact_mut(w).enumerate() {
            if y % 2 == 0 {
                for x in 0..w {
                    let e = step(&mut row[x], cur[x + 1]);
                    cur[x + 2] += 7 * e;
                    next[x] += 3 * e;
                    next[x + 1] += 5 * e;
                    next[x + 2] += e;
                }
            } else {
                for x in (0..w).rev() {
                    let e = step(&mut row[x], cur[x + 1]);
                    cur[x] += 7 * e;
                    next[x + 2] += 3 * e;
                    next[x + 1] += 5 * e;
                    next[x] += e;
                }
            }
            std::mem::swap(&mut cur, &mut next);
            next.fill(0);
        }
    }

    #[inline(always)]
    fn q(v: u8, t: u8) -> u8 {
        let level = ((v as u32 * 15 + t.min(254) as u32) / 255).min(15);
        (level * 17) as u8
    }

    static BLUE_NOISE: &[u8; 4096] = include_bytes!("../../assets/bluenoise64.bin");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_image(w: usize, h: usize, seed: u32) -> Gray {
        synth(w, h, seed)
    }

    /// Tone and sharpen in one pass give exactly what tone then sharpen gave, for linear levels,
    /// gamma, no change at all, any sharpening (none included), and screens down to 1 pixel.
    #[test]
    fn tone_and_sharpen_together_are_tone_then_sharpen() {
        let tones = [(0, 255, 1.0), (16, 235, 1.0), (40, 200, 1.0), (0, 255, 1.6), (10, 240, 0.8), (200, 201, 1.0)];
        for (k, (w, h)) in [(1272, 1696), (37, 21), (3, 3), (2, 9), (1, 1)].into_iter().enumerate() {
            for &(black, white, gamma) in &tones {
                for amount in [0.0, 0.5, 1.0, 4.0] {
                    let src = test_image(w, h, 3 + k as u32);
                    let mut a = src.clone();
                    apply_tone(&mut a, black, white, gamma);
                    sharpen(&mut a, amount);
                    let mut b = src.clone();
                    tone_and_sharpen(&mut b, black, white, gamma, amount);
                    assert!(a.px == b.px, "{w}x{h} levels {black}..{white} gamma {gamma} sharpen {amount}");
                }
                // Levels alone are the stretch they always were: (v − black)·k/128, rounded.
                if gamma == 1.0 {
                    let mut ramp = Gray { w: 256, h: 1, px: (0..=255).collect() };
                    apply_tone(&mut ramp, black, white, gamma);
                    let k = ((255 * 128) as f32 / (white.max(black + 1) - black) as f32).round().min(255.0) as u32;
                    for v in 0..=255u32 {
                        let want = if (black, white) == (0, 255) {
                            v
                        } else {
                            ((v.saturating_sub(black as u32) * k + 64) >> 7).min(255)
                        };
                        assert_eq!(ramp.px[v as usize] as u32, want, "{black}..{white} at {v}");
                    }
                }
            }
        }
    }

    /// A screen quantized to the 16 levels, with any dither, packs to half its bytes and unpacks
    /// to exactly what it was (odd pixel counts too); a buffer used before is resized to fit.
    #[test]
    fn packed_screens_unpack_exactly() {
        let mut out = Gray::new(500, 500, 7);
        for (w, h) in [(1272, 1696), (37, 21), (1, 1), (3, 3)] {
            for (k, dither) in [Dither::None, Dither::Bayer, Dither::BlueNoise, Dither::Fs].into_iter().enumerate() {
                let mut g = test_image(w, h, 11 + k as u32);
                quantize16(&mut g, dither);
                let p = Packed::new(&g);
                assert_eq!(p.px.len(), (w * h).div_ceil(2), "{w}x{h}");
                assert_eq!(p.dark, dark_permille(&g));
                p.unpack_into(&mut out);
                assert!(out.w == w && out.h == h && out.px == g.px, "{w}x{h} {dither:?}");
            }
        }
        // Every level, in both nibbles.
        let g = Gray { w: 16, h: 2, px: (0..16u8).map(|l| l * 17).chain((0..16u8).rev().map(|l| l * 17)).collect() };
        assert!(Packed::new(&g).unpack().px == g.px);
        // A value between levels keeps the nearest.
        assert_eq!(Packed::new(&Gray { w: 2, h: 1, px: vec![9, 250] }).unpack().px, [17, 255]);
    }

    #[test]
    fn rotate_ccw_puts_the_top_at_the_left() {
        // 3 wide, 2 tall: a b c / d e f  turned counter-clockwise:  c f / b e / a d
        let g = Gray { w: 3, h: 2, px: vec![1, 2, 3, 4, 5, 6] };
        let r = rotate_ccw(&g);
        assert_eq!((r.w, r.h, r.px), (2, 3, vec![3, 6, 2, 5, 1, 4]));
        // Larger than a block, odd sizes: four turns give it back.
        let g = Gray { w: 70, h: 45, px: (0..70 * 45).map(|i| (i * 7 % 251) as u8).collect() };
        let back = rotate_ccw(&rotate_ccw(&rotate_ccw(&rotate_ccw(&g))));
        assert_eq!((back.w, back.h), (70, 45));
        assert!(back.px == g.px);
    }

    #[test]
    fn resample_matches_reference_bit_exact() {
        let cases = [
            (1800, 2560, 1168, 1696),
            (2700, 3840, 1193, 1696),
            (3600, 2560, 1272, 904),
            (600, 800, 1272, 1696),
            (1, 300, 1, 1696),
            (300, 1, 1272, 1),
            (7, 5, 3, 2),
            (1272, 1696, 1272, 1696),
            (1273, 1697, 1272, 1696),
        ];
        for (i, &(sw, sh, dw, dh)) in cases.iter().enumerate() {
            let g = test_image(sw, sh, i as u32);
            for f in [Filter::Box, Filter::Tent, Filter::Cubic, Filter::Auto] {
                let a = resample(&g, dw, dh, f);
                let b = reference::resample(&g, dw, dh, f);
                assert!(a.px == b.px, "{sw}x{sh}->{dw}x{dh} {f:?}");
            }
        }
    }

    /// The window the kernels use for common page sizes: the 4-wide one for pages up to about
    /// twice the screen (end samples that weigh nothing are not read), 6 up to about three
    /// times, 8 beyond.
    #[test]
    fn common_pages_resample_with_narrow_windows() {
        for (src, dst, f, want) in [
            (1800, 1192, Filter::Tent, 4),
            (2560, 1696, Filter::Tent, 4),
            (2000, 1170, Filter::Tent, 4),
            (2900, 1696, Filter::Tent, 4),
            (1200, 1197, Filter::Tent, 4),
            (2700, 1192, Filter::Tent, 6),
            (3840, 1696, Filter::Tent, 6),
            (3508, 1696, Filter::Tent, 6),
            (6000, 1696, Filter::Tent, 8),
            (800, 1272, Filter::Cubic, 4),
            (600, 1272, Filter::Auto, 4),
        ] {
            let t = taps(src, dst, f);
            assert_eq!(window_for(&t), Some(want), "{src}->{dst} {f:?}");
            assert!(t.start.windows(2).all(|p| p[0] <= p[1]), "{src}->{dst}: starts go back");
        }
        // Still exactly the reference on those sizes (the bit-exact test covers the rest).
        for (sw, sh) in [(1800, 2560), (2000, 2900), (2700, 3840), (2480, 3508)] {
            let g = test_image(sw, sh, 3);
            let (dw, dh) = fit(sw, sh, 1272, 1696);
            assert!(resample(&g, dw, dh, Filter::Auto).px == reference::resample(&g, dw, dh, Filter::Auto).px);
        }
    }

    #[test]
    fn resample_rect_matches_crop_then_resample() {
        let g = test_image(1000, 1400, 7);
        for r in [
            Rect { x: 60, y: 90, w: 880, h: 1220 },
            Rect { x: 0, y: 0, w: 1000, h: 1400 },
            Rect { x: 999, y: 0, w: 1, h: 1400 },
        ] {
            let (dw, dh) = fit(r.w, r.h, 1272, 1696);
            for f in [Filter::Box, Filter::Tent, Filter::Cubic, Filter::Auto] {
                let a = resample_rect(&g, r, dw, dh, f);
                let b = reference::resample(&reference::crop(&g, r), dw, dh, f);
                assert!(a.px == b.px, "{r:?} {f:?}");
            }
        }
    }

    #[test]
    fn autocrop_matches_reference() {
        for (i, &(w, h)) in [(200, 300), (1800, 2560), (31, 17), (1, 1), (5, 400)].iter().enumerate() {
            let mut g = test_image(w, h, 100 + i as u32);
            // White margins of different widths on each side.
            for y in 0..h {
                for x in 0..w {
                    if x < w / 20 || x >= w - w / 13 || y < h / 25 || y >= h - h / 9 {
                        g.px[y * w + x] = 250;
                    }
                }
            }
            for (white, ink, pct) in [(235, 5, 12), (240, 0, 25), (200, 50, 5)] {
                assert_eq!(autocrop(&g, white, ink, pct), reference::autocrop(&g, white, ink, pct), "{w}x{h}");
            }
            let blank = Gray::new(w, h, 255);
            assert_eq!(autocrop(&blank, 235, 5, 12), reference::autocrop(&blank, 235, 5, 12));
        }
    }

    #[test]
    fn quantize_matches_reference() {
        for (w, h) in [(1272, 130), (65, 70), (1, 3), (100, 1)] {
            let g = test_image(w, h, 3);
            let ramp = Gray { w: 256, h: 70, px: (0..256 * 70).map(|i| (i % 256) as u8).collect() };
            for d in [Dither::None, Dither::Bayer, Dither::BlueNoise, Dither::Fs] {
                for src in [&g, &ramp] {
                    let (mut a, mut b) = (src.clone(), src.clone());
                    quantize16(&mut a, d);
                    reference::quantize16(&mut b, d);
                    assert!(a.px == b.px, "{}x{} {d:?}", src.w, src.h);
                }
            }
        }
    }

    #[test]
    fn quantize_levels_are_multiples_of_17() {
        let mut g = Gray { w: 256, h: 64, px: (0..256 * 64).map(|i| (i % 256) as u8).collect() };
        for d in [Dither::None, Dither::Bayer, Dither::BlueNoise, Dither::Fs] {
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
        for d in [Dither::None, Dither::Bayer, Dither::BlueNoise, Dither::Fs] {
            for n in 0..=15u8 {
                let mut g = Gray::new(128, 128, n * 17);
                quantize16(&mut g, d);
                assert!(g.px.iter().all(|&v| v == n * 17), "{d:?} level {n}");
            }
        }
    }

    #[test]
    fn dither_preserves_mean() {
        for d in [Dither::Bayer, Dither::BlueNoise, Dither::Fs] {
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
        for f in [Filter::Box, Filter::Tent, Filter::Cubic, Filter::Auto] {
            let (w, h) = fit(g.w, g.h, 1264, 1680);
            let r = resample(&g, w, h, f);
            assert_eq!((r.w, r.h), (w, h));
            assert!(r.px.iter().all(|&v| v == 100), "{f:?}");
        }
        for f in [Filter::Tent, Filter::Cubic] {
            let up = resample(&Gray::new(600, 800, 7), 1264, 1680, f);
            assert!(up.px.iter().all(|&v| v == 7), "{f:?}");
        }
    }

    /// `kpw6 selftest` as a test: on armv7 (the qemu CI job) the NEON resample and quantize
    /// kernels must match their scalar oracles bit for bit. Elsewhere there is no NEON to check.
    #[cfg(target_arch = "arm")]
    #[test]
    fn neon_kernels_match_scalar() {
        assert!(simd_neon(), "built for armv7 without NEON");
        let r = selftest().unwrap_or_else(|e| panic!("{e}"));
        assert!(r.lines().filter(|l| l.starts_with("ok ")).count() > 50, "{r}");
    }

    #[test]
    fn fit_keeps_aspect() {
        assert_eq!(fit(1800, 2560, 1264, 1680), (1181, 1680));
        assert_eq!(fit(3600, 2560, 1264, 1680), (1264, 899));
        assert_eq!(fit(4, 16384, 1272, 1696), (1, 1696));
        // Products past usize: wrong (or a panic) before they were done in a wider type. The
        // first is the issue's case on a 32-bit usize; the others overflow a 64-bit one too.
        assert_eq!(fit(2_556_529, 8, 1272, 1696), (1272, 1));
        assert_eq!(fit(8, 2_556_529, 1272, 1696), (1, 1696));
        assert_eq!(fit(usize::MAX, usize::MAX / 2, 1272, 1696), (1272, 636));
        assert_eq!(fit(usize::MAX / 2, usize::MAX, 1272, 1696), (848, 1696));
    }

    /// A scanned page for the dark edge tests: white paper (with light noise) of `w`×`h`, panels
    /// of inked art inside margins of 120 px, then `edge` painted over it.
    fn scan(w: usize, h: usize, edge: impl Fn(usize, usize) -> Option<u8>) -> Gray {
        let mut g = Gray::new(w, h, 255);
        let mut n = 7u32;
        for y in 0..h {
            for x in 0..w {
                n = n.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let noise = (n >> 24) as u8 % 12;
                let art = (120..w - 120).contains(&x) && (120..h - 120).contains(&y);
                let ink = art && ((x / 4 + y / 7) % 6 == 0 || x % 300 < 4 || y % 400 < 4);
                g.px[y * w + x] = match edge(x, y) {
                    Some(v) => v.saturating_add(noise * 2),
                    None if ink => 20 + noise,
                    None => 255 - noise,
                };
            }
        }
        g
    }

    /// A dark strip at the outer edge that comes from scanning (flat, along the whole side, with
    /// white paper inside it) is cut off: on one side, on several, grey, skewed, noisy; what is
    /// left is the paper and the art, which the white crop then trims as before.
    #[test]
    fn a_dark_scan_edge_next_to_paper_is_cut() {
        let (w, h) = (900, 1280);
        let full = Rect { x: 0, y: 0, w, h };
        // On the left only, 40 px.
        let g = scan(w, h, |x, _| (x < 40).then_some(25));
        let r = dark_edges(&g, full);
        assert!((40..=44).contains(&r.x) && r.y == 0 && r.x + r.w == w && r.h == h, "{r:?}");
        // The white crop inside it: all of the art (120 px in from each side), none of the strip.
        let art = |c: Rect, strip: usize| {
            c.x >= strip && c.x <= 120 && c.x + c.w >= w - 120 && c.y <= 120 && c.y + c.h >= h - 120
        };
        let c = autocrop_in(&g, r, 235, 5, 12);
        assert!(art(c, 40), "{c:?}");
        // Dark grey, at the top and the right.
        let g = scan(w, h, |x, y| (y < 30 || x >= w - 55).then_some(85));
        let r = dark_edges(&g, full);
        assert!((30..=34).contains(&r.y) && (w - 59..=w - 55).contains(&(r.x + r.w)) && r.x == 0, "{r:?}");
        // At the bottom only.
        let g = scan(w, h, |_, y| (y >= h - 25).then_some(10));
        let r = dark_edges(&g, full);
        assert!(r.y == 0 && (h - 29..=h - 25).contains(&(r.y + r.h)), "{r:?}");
        // Skewed: 20 px wide at the top, 50 at the bottom (about 1.3°).
        let g = scan(w, h, |x, y| (x < 20 + 30 * y / h).then_some(30));
        let r = dark_edges(&g, full);
        assert!((50..=56).contains(&r.x), "{r:?}");
        let c = autocrop_in(&g, r, 235, 5, 12);
        assert!(art(c, 50), "{c:?}");
        // A half of a spread: its own edge (its left), not the middle of the scan.
        let g = scan(2 * w, h, |x, _| (x < 40).then_some(25));
        let half = Rect { x: 0, y: 0, w, h };
        assert!((40..=44).contains(&dark_edges(&g, half).x));
        let other = Rect { x: w, y: 0, w, h };
        assert_eq!(dark_edges(&g, other), other);
    }

    /// Dark at the edge that is part of the page is left alone: black gutters around the art
    /// (no white paper inside them), a night scene to the edge, a black page, a black panel to
    /// the edge on part of the side only, a full-height black bar with art in it, a strip much
    /// too wide to be a scan's edge, a black panel to the edge with only a gutter inside it, and
    /// a page with no strip at all.
    #[test]
    fn dark_edges_that_belong_to_the_page_stay() {
        let (w, h) = (900, 1280);
        let full = Rect { x: 0, y: 0, w, h };
        let cases: Vec<(&str, Gray)> = vec![
            (
                "black gutters, art straight inside",
                scan(w, h, |x, y| (x < 120 || x >= w - 120 || y < 120 || y >= h - 120).then_some(15)),
            ),
            ("night scene to the edge", {
                let mut g = scan(w, h, |x, _| (x < 300).then_some(20));
                for y in 0..h {
                    for x in 0..300 {
                        if (x * 7 + y * 3) % 23 == 0 {
                            g.px[y * w + x] = 230;
                        }
                    }
                }
                g
            }),
            ("a black page", scan(w, h, |_, _| Some(10))),
            ("a black panel on half the side", scan(w, h, |x, y| (x < 60 && y < h / 2).then_some(15))),
            (
                "a black bar with art in it",
                scan(w, h, |x, y| (x < 60).then_some(if (x + y) % 9 < 2 { 220 } else { 15 })),
            ),
            ("much too wide", scan(w, h, |x, _| (x < 200).then_some(15))),
            ("a black panel, a gutter, then art", {
                let mut g = scan(w, h, |x, _| (x < 90).then_some(15));
                for y in 0..h {
                    for x in 110..120 {
                        g.px[y * w + x] = 20;
                    }
                }
                g
            }),
            ("a thin frame line", scan(w, h, |x, _| (x < 2).then_some(0))),
            ("no strip", scan(w, h, |_, _| None)),
        ];
        for (name, g) in cases {
            assert_eq!(dark_edges(&g, full), full, "{name}");
        }
    }

    #[test]
    fn autocrop_in_matches_crop_then_autocrop() {
        let mut g = test_image(900, 700, 3);
        for y in 0..700 {
            for x in 0..900 {
                if !(60..420).contains(&x) && !(470..860).contains(&x) || !(40..650).contains(&y) {
                    g.px[y * 900 + x] = 255;
                }
            }
        }
        let (l, r) = split_spread(Rect { x: 0, y: 0, w: 900, h: 700 });
        assert_eq!((l, r), (Rect { x: 0, y: 0, w: 450, h: 700 }, Rect { x: 450, y: 0, w: 450, h: 700 }));
        for part in [l, r, Rect { x: 13, y: 7, w: 501, h: 333 }] {
            let a = autocrop_in(&g, part, 235, 5, 25);
            let b = reference::autocrop(&reference::crop(&g, part), 235, 5, 25);
            assert_eq!(a, Rect { x: b.x + part.x, y: b.y + part.y, ..b }, "{part:?}");
        }
        assert_eq!(autocrop_in(&g, l, 235, 5, 25), Rect { x: 60, y: 40, w: 360, h: 610 });
        assert_eq!(autocrop_in(&g, r, 235, 5, 25), Rect { x: 470, y: 40, w: 390, h: 610 });
    }

    /// A scanned spread of `w`×`h`: white paper, inked art on each page inside 120 px margins
    /// (the left page's art ends `gap` px left of `fold`, the right page's starts `gap` px right
    /// of it); then `paint` over it.
    fn spread(w: usize, h: usize, fold: usize, gap: usize, paint: impl Fn(usize, usize, u8) -> u8) -> Gray {
        let mut g = Gray::new(w, h, 255);
        let mut n = 11u32;
        for y in 0..h {
            for x in 0..w {
                n = n.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let noise = (n >> 24) as u8 % 10;
                let art = (120..h - 120).contains(&y)
                    && ((120..fold - gap).contains(&x) || (fold + gap..w - 120).contains(&x));
                let ink = art && ((x / 4 + y / 7) % 6 == 0 || x % 300 < 4 || y % 400 < 4);
                let v = if ink { 20 + noise } else { 255 - noise };
                g.px[y * w + x] = paint(x, y, v);
            }
        }
        g
    }

    /// The fold of a spread is found where the scan shows it: a white gap between the pages, or
    /// the dark shadow of the binding, a little off the middle; the halves are split there.
    #[test]
    fn a_spread_is_split_at_its_fold() {
        let (w, h) = (1800, 1280);
        let full = Rect { x: 0, y: 0, w, h };
        // A white gap 50 px right of the middle (the scan not centred).
        let g = spread(w, h, 950, 60, |_, _, v| v);
        let x = spread_fold(&g, full);
        assert!((945..=955).contains(&x), "{x}");
        let (l, r) = split_spread_at(full, x);
        assert_eq!((l.x, l.w, r.x, r.x + r.w), (0, x, x, w));
        // The binding's shadow, 40 px left of the middle, art up to it, across the margins too.
        let shade = |x: usize| 255 - (110 - (x as i32 - 860).unsigned_abs().min(110) as i32) as u8;
        let g = spread(w, h, 860, 8, |x, _, v| v.min(shade(x)));
        let x = spread_fold(&g, full);
        assert!((855..=865).contains(&x), "{x}");
        // The same split each time it is made.
        assert_eq!(spread_fold(&g, full), x);
        // In a window of a larger image (its coordinates).
        let mut big = Gray::new(w + 100, h + 10, 255);
        for y in 0..h {
            big.px[(y + 10) * (w + 100) + 100..(y + 10) * (w + 100) + 100 + w].copy_from_slice(g.row(y));
        }
        assert_eq!(spread_fold(&big, Rect { x: 100, y: 10, w, h }), x + 100);
    }

    /// When nothing shows the fold clearly, the middle: art drawn across both pages, a dark
    /// pole in it near the middle (not reaching the white margins), a blank spread, a gap far
    /// from the middle (another panel's gutter), a thin gap only part of the height.
    #[test]
    fn a_spread_with_no_clear_fold_is_split_in_the_middle() {
        let (w, h) = (1800, 1280);
        let full = Rect { x: 0, y: 0, w, h };
        let across = |x: usize, y: usize| {
            (120..h - 120).contains(&y) && (120..w - 120).contains(&x) && (x / 4 + y / 7).is_multiple_of(6)
        };
        let cases: Vec<(&str, Gray)> = vec![
            ("art across both pages", spread(w, h, 900, 0, |_, _, v| v)),
            (
                "a dark pole in the art",
                spread(
                    w,
                    h,
                    900,
                    0,
                    |x, y, v| if (870..885).contains(&x) && (150..h - 150).contains(&y) { 15 } else { v },
                ),
            ),
            ("a blank spread", Gray::new(w, h, 250)),
            (
                "a gutter far from the middle",
                spread(w, h, 900, 0, |x, y, v| if (1300..1330).contains(&x) && !across(x, y) { 255 } else { v }),
            ),
            (
                "a gap down half the page",
                spread(w, h, 900, 0, |x, y, v| if (930..950).contains(&x) && y < h / 2 { 255 } else { v }),
            ),
            (
                "a faint line all the way down",
                spread(w, h, 900, 0, |x, _, v| if (920..926).contains(&x) { v.saturating_sub(25) } else { v }),
            ),
        ];
        for (name, g) in cases {
            assert_eq!(spread_fold(&g, full), w / 2, "{name}");
        }
    }

    #[test]
    fn spreads_are_landscape() {
        assert!(is_spread(3600, 2560) && !is_spread(1800, 2560) && !is_spread(1000, 1000) && !is_spread(1, 0));
        let (l, r) = split_spread(Rect { x: 5, y: 2, w: 7, h: 3 });
        assert_eq!((l.x, l.w, r.x, r.w), (5, 3, 8, 4));
    }

    #[test]
    fn levels_find_paper_and_ink() {
        // Scan-like: 70% paper around 232 (±6), 10% ink around 40 (±6), the rest in between.
        let mut h = [0u32; 256];
        for d in -6i32..=6 {
            let wgt = (36 - d * d / 2) as u32;
            h[(232 + d) as usize] += 2000 * wgt;
            h[(40 + d) as usize] += 300 * wgt;
        }
        for v in &mut h[60..200] {
            *v += 600;
        }
        let (b, w) = auto_levels(&h, false);
        assert!(b == 32 && (222..=228).contains(&w), "{b} {w}");
        // Clean digital page: paper exactly 255, ink exactly 0 → nothing to stretch.
        let mut h = [0u32; 256];
        h[255] = 80_000;
        h[0] = 10_000;
        h[128] = 10_000;
        assert_eq!(auto_levels(&h, false), (0, 255));
        // No paper peak (a colour page of mid tones): white stays.
        let mut h = [0u32; 256];
        h[60..200].fill(1000);
        assert_eq!(auto_levels(&h, false).1, 255);
        // The fast stretch agrees with the LUT within one level.
        for (b, w) in [(0u8, 250u8), (32, 225), (20, 160), (0, 128)] {
            let mut g = Gray { w: 256, h: 1, px: (0..=255).collect() };
            apply_tone(&mut g, b, w, 1.0);
            let lut = tone_lut(b, w, 1.0);
            assert!(g.px.iter().zip(lut.iter()).all(|(&x, &y)| (x as i32 - y as i32).abs() <= 1), "{b} {w}");
        }
        let lut = tone_lut(40, 230, 1.0);
        assert_eq!((lut[0], lut[40], lut[135], lut[230], lut[255]), (0, 0, 128, 255, 255));
    }

    #[test]
    fn sharpen_keeps_flat_and_steepens_edges() {
        let mut g = Gray::new(16, 9, 100);
        sharpen(&mut g, 1.0);
        assert!(g.px.iter().all(|&v| v == 100));
        let mut g = Gray::new(16, 3, 0);
        for y in 0..3 {
            for x in 0..16 {
                g.px[y * 16 + x] = if x < 8 { 60 } else { 200 };
            }
        }
        let before = g.clone();
        sharpen(&mut g, 1.0);
        assert!(g.px[16 + 7] < before.px[16 + 7] && g.px[16 + 8] > before.px[16 + 8]);
        assert_eq!((g.px[16 + 2], g.px[16 + 13]), (60, 200));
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

    #[test]
    fn strips_cut_in_gutters_or_overlap() {
        // 400 wide, panels of noise separated by white gutters at rows 900..940 and 1700..1760.
        let (w, h) = (400, 2600);
        let mut g = Gray::new(w, h, 255);
        for y in 0..h {
            let gutter = (900..940).contains(&y) || (1700..1760).contains(&y) || y >= 2500;
            if !gutter {
                for x in 0..w {
                    g.px[y * w + x] = ((x * 7 + y * 13) % 200) as u8;
                }
            }
        }
        let r = Rect { x: 0, y: 0, w, h };
        let cuts = strip_cuts(&g, r, 1000);
        // First cut in the first gutter, the next slice starts below it, the blank end is dropped.
        assert_eq!(cuts[0].0, 0);
        assert!((900..940).contains(&cuts[0].1), "{cuts:?}");
        assert!(cuts[1].0 >= 940 && (1700..1760).contains(&cuts[1].1), "{cuts:?}");
        assert!(cuts[2].0 >= 1760 && cuts.last().unwrap().1 <= 2500 + 1, "{cuts:?}");
        for &(a, b) in &cuts {
            assert!(b > a && b - a <= 1000);
        }
        // No gutters at all: full slices that overlap a little, covering every row.
        let noisy = Gray { px: (0..w * h).map(|i| ((i * 31) % 251) as u8).collect(), w, h };
        let cuts = strip_cuts(&noisy, r, 1000);
        assert_eq!(cuts.first().unwrap().0, 0);
        assert_eq!(cuts.last().unwrap().1, h);
        for p in cuts.windows(2) {
            assert!(p[1].0 < p[0].1 && p[0].1 - p[1].0 == 1000 / 12, "{cuts:?}");
        }
        // A strip shorter than a slice is one piece.
        assert_eq!(strip_cuts(&noisy, Rect { x: 0, y: 0, w, h: 500 }, 1000), vec![(0, 500)]);
    }

    /// What the eye sees of each dither: RMS of the quantization error after a small blur
    /// (binomial 5x5 ≈ σ 1 px; at 300 ppi and reading distance the eye blurs about that much).
    /// Run with
    /// How close enlarging a small page comes to the page drawn at screen size:
    /// `cargo test --release upscale_report -- --ignored --nocapture` after gen_testpages.py.
    /// A high-resolution page box-filtered to screen size is the truth; the same page made
    /// smaller by `1/k` (a low-resolution source) is enlarged back with each filter, with and
    /// without the reader's sharpening, and compared (RMS, and RMS of the error blurred like the
    /// eye at reading distance).
    #[test]
    #[ignore]
    fn upscale_report() {
        let gen = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/generated/");
        for name in ["page_big.jpg", "page_tall.jpg"] {
            let Ok(data) = std::fs::read(format!("{gen}{name}")) else { continue };
            let g =
                crate::img::decode::decode_gray_with(&data, crate::img::decode::WebpDecoder::Libwebp, true).unwrap();
            let (dw, dh) = fit(g.w, g.h, 1272, 1696);
            let truth = resample(&g, dw, dh, Filter::Box);
            for k in [0.5, 0.94, 1.07, 1.33, 1.85] {
                let small = resample(&g, (dw as f64 / k) as usize, (dh as f64 / k) as usize, Filter::Box);
                for f in [Filter::Box, Filter::Tent, Filter::Cubic, Filter::Auto] {
                    for sh in [0.0, 0.5, 1.0] {
                        let mut up = resample(&small, dw, dh, f);
                        sharpen(&mut up, sh);
                        let e: Vec<i32> = up.px.iter().zip(&truth.px).map(|(&a, &b)| a as i32 - b as i32).collect();
                        let rms = |v: &[i32]| (v.iter().map(|&x| (x * x) as f64).sum::<f64>() / v.len() as f64).sqrt();
                        let mut be = vec![0i32; e.len()];
                        for y in 1..dh - 1 {
                            for x in 1..dw - 1 {
                                let at = |dx: isize, dy: isize| {
                                    e[(y as isize + dy) as usize * dw + (x as isize + dx) as usize]
                                };
                                be[y * dw + x] = (4 * at(0, 0)
                                    + 2 * (at(-1, 0) + at(1, 0) + at(0, -1) + at(0, 1))
                                    + at(-1, -1)
                                    + at(1, -1)
                                    + at(-1, 1)
                                    + at(1, 1))
                                    / 16;
                            }
                        }
                        outln!("{name:14} x{k:<4} {f:6?} sharpen {sh:3.1}: rms {:5.2}  seen {:5.2}", rms(&e), rms(&be));
                    }
                }
            }
        }
    }

    /// `cargo test --release dither_report -- --ignored --nocapture` after gen_testpages.py.
    #[test]
    #[ignore]
    fn dither_report() {
        let gen = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/generated/");
        let blur = |e: &[i32], w: usize, h: usize| -> Vec<i32> {
            let k = [1, 4, 6, 4, 1];
            let mut t = vec![0; w * h];
            for y in 0..h {
                for x in 0..w {
                    t[y * w + x] = (0..5).map(|i| k[i] * e[y * w + (x + i).saturating_sub(2).min(w - 1)]).sum();
                }
            }
            let mut o = vec![0; w * h];
            for y in 0..h {
                for x in 0..w {
                    o[y * w + x] =
                        (0..5).map(|i| k[i] * t[(y + i).saturating_sub(2).min(h - 1) * w + x]).sum::<i32>() / 256;
                }
            }
            o
        };
        for name in ["page_tall.jpg", "scan.jpg", "color.jpg", "dark.jpg"] {
            let Ok(data) = std::fs::read(format!("{gen}{name}")) else { continue };
            let g =
                crate::img::decode::decode_gray_with(&data, crate::img::decode::WebpDecoder::Libwebp, true).unwrap();
            let (dw, dh) = fit(g.w, g.h, 1272, 1696);
            let s = resample(&g, dw, dh, Filter::Tent);
            for d in [Dither::None, Dither::Bayer, Dither::BlueNoise, Dither::Fs] {
                let mut q = s.clone();
                let t0 = std::time::Instant::now();
                quantize16(&mut q, d);
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                let e: Vec<i32> = q.px.iter().zip(&s.px).map(|(&a, &b)| a as i32 - b as i32).collect();
                let be = blur(&e, s.w, s.h);
                let rms = |v: &[i32]| (v.iter().map(|&x| (x * x) as f64).sum::<f64>() / v.len() as f64).sqrt();
                outln!("{name:14} {d:10?} raw rms {:5.2}  seen rms {:5.2}  {ms:5.1} ms", rms(&e), rms(&be));
            }
        }
    }
}
