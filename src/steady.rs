//! One scale for a book's pages when their white margins are cropped.
//!
//! Each page is cropped to its own content (`pipeline::autocrop_in`), so a page with a page
//! number under its frame, a last panel shorter than the others or a panel to the edge would be
//! shown at another size than the page before it. A book's pages are drawn instead in a window
//! at least the size of its typical content box: each page's own box widened, around its own
//! centre (mirrored margins of facing pages keep their own place), to that size. A page whose
//! own box is larger (a cover, a full-bleed page) keeps its own and only it is smaller.
//!
//! The typical box is learned from the first [`SAMPLES`] pages read (the median of their boxes,
//! as a share of the page), for each shape of page ([`class`]), and kept in `crops.tsv` beside
//! the reading positions: a comic read online learns from its chapters together, a book on the
//! Kindle from itself. A book takes the box known when it is first looked at and keeps it while
//! it is open ([`Hold`]), so a page looks the same going back and forth; what it learns
//! meanwhile is for the next time it opens.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::img::pipeline::Rect;

/// Pages whose boxes make a typical one.
pub const SAMPLES: usize = 8;

/// Shapes of page remembered (the oldest dropped first).
const MAX_LINES: usize = 2000;

/// The file beside the reading positions `state`.
pub fn beside(state: &Path) -> PathBuf {
    state.with_file_name("crops.tsv")
}

/// What pages share a typical box: long strips by their width alone, other pages by their
/// shape (width to height, in steps of 2.5%), so pages of another pixel size but the same shape
/// share it and a page of another shape does not.
pub fn class(part: Rect, strip: bool) -> String {
    if strip {
        "strip".into()
    } else {
        format!("{}", part.w * 40 / part.h.max(1))
    }
}

/// A typical box, as a share of the page (‰ of its width and height; a strip's height is 0).
type Share = (u32, u32);

/// One book as it is read: the boxes known when it was first looked at, and what it learns.
struct Book {
    known: HashMap<String, Share>,
    /// Boxes of pages not seen before, for a shape with none known yet.
    learning: HashMap<String, Vec<Share>>,
    seen: HashSet<String>,
}

/// Books looked at and not closed yet, by key.
static OPEN: Mutex<Option<HashMap<String, Arc<Mutex<Book>>>>> = Mutex::new(None);

/// While it lives, the book `key` keeps the boxes it was first shown with; then it is
/// forgotten, and the next time it opens it takes what was learned.
pub struct Hold(pub String);

impl Drop for Hold {
    fn drop(&mut self) {
        if let Some(open) = OPEN.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            open.remove(&self.0);
        }
    }
}

/// The boxes kept in `file` for `owner`.
fn load(file: &Path, owner: &str) -> HashMap<String, Share> {
    let mut known = HashMap::new();
    for l in crate::atomic::read_text(file).unwrap_or_default().lines() {
        let f: Vec<&str> = l.split('\t').collect();
        if let [o, c, w, h] = f[..] {
            if let (true, Ok(w), Ok(h)) = (o == owner, w.parse::<u32>(), h.parse::<u32>()) {
                if (1..=1000).contains(&w) && h <= 1000 {
                    known.entry(c.to_owned()).or_insert((w, h));
                }
            }
        }
    }
    known
}

/// Keep `share` for `owner`'s pages of `class` in `file` (the newest first).
fn keep(file: &Path, owner: &str, class: &str, share: Share) {
    let line = format!("{}\t{class}\t{}\t{}", crate::progress::clean(owner), share.0, share.1);
    let mine = format!("{}\t{class}\t", crate::progress::clean(owner));
    let text = crate::atomic::read_text(file).unwrap_or_default();
    let rest = text.lines().filter(|l| !l.starts_with(&mine) && l.split('\t').count() == 4);
    let body: Vec<&str> = std::iter::once(line.as_str()).chain(rest).take(MAX_LINES).collect();
    if let Err(e) = crate::atomic::write(file, (body.join("\n") + "\n").as_bytes()) {
        elog!("crop not kept: {}: {e}", file.display());
    }
}

/// The median of each side (of an even count, the upper one: a box most pages fit in).
fn median(v: &[Share]) -> Share {
    let mut w: Vec<u32> = v.iter().map(|s| s.0).collect();
    let mut h: Vec<u32> = v.iter().map(|s| s.1).collect();
    w.sort_unstable();
    h.sort_unstable();
    (w[w.len() / 2], h[h.len() / 2])
}

/// `own`, the content box of `part` of page `page` of book `book` (of `owner`: a comic for its
/// chapters), widened to the book's typical box of its `class` (inside `bounds`: the part
/// without a scan's dark edges); `own` itself when none is known yet. Pages not seen before
/// teach it.
#[allow(clippy::too_many_arguments)]
pub fn content(
    file: &Path,
    owner: &str,
    book: &str,
    page: &str,
    class: &str,
    part: Rect,
    bounds: Rect,
    own: Rect,
    strip: bool,
) -> Rect {
    let b = {
        let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        let open = open.get_or_insert_with(HashMap::new);
        open.entry(book.to_owned())
            .or_insert_with(|| {
                Arc::new(Mutex::new(Book { known: load(file, owner), learning: HashMap::new(), seen: HashSet::new() }))
            })
            .clone()
    };
    let mut b = b.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&share) = b.known.get(class) {
        return widen(part, bounds, own, share, strip);
    }
    // Rounded up, so a page of the typical box fits in it whole.
    let share = (
        (own.w as u64 * 1000).div_ceil(part.w.max(1) as u64) as u32,
        if strip { 0 } else { (own.h as u64 * 1000).div_ceil(part.h.max(1) as u64) as u32 },
    );
    if b.seen.insert(format!("{page}\t{class}\t{}\t{}", part.x, part.y)) {
        let v = b.learning.entry(class.to_owned()).or_default();
        v.push(share);
        if v.len() == SAMPLES {
            keep(file, owner, class, median(v));
        }
    }
    own
}

/// Most a page's box is widened, as a share of the page (‰) on each side: a page of another
/// kind (another book in the folder, another scan of the comic) whose content is much smaller
/// keeps its own crop rather than being shown much smaller.
const MAX_GROWTH: usize = 120;

/// `own` widened to `share` of `part`, around its centre, inside `bounds` (moved in where it
/// would leave them); `own` when that would widen it by more than `MAX_GROWTH`.
pub fn widen(part: Rect, bounds: Rect, own: Rect, share: Share, strip: bool) -> Rect {
    let size = |of: usize, s: u32| ((of as u64 * s as u64).div_ceil(1000) as usize).min(of);
    let far = |len: usize, of: usize, s: u32| size(of, s).saturating_sub(len) * 1000 > of * MAX_GROWTH;
    if far(own.w, part.w, share.0) || !strip && far(own.h, part.h, share.1) {
        return own;
    }
    let side = |at: usize, len: usize, p0: usize, plen: usize, want: usize| {
        let len2 = len.max(want).min(plen);
        let centre = at + len / 2;
        let start = centre.saturating_sub(len2 / 2).clamp(p0, p0 + plen - len2);
        (start, len2)
    };
    let (x, w) = side(own.x, own.w, bounds.x, bounds.w, size(part.w, share.0));
    let (y, h) = if strip { (own.y, own.h) } else { side(own.y, own.h, bounds.y, bounds.h, size(part.h, share.1)) };
    Rect { x, y, w, h }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::img::pipeline::{fit, Gray};

    /// A manga page of `w`×`h`: three rows of framed panels inside margins `m` (left, top,
    /// right, bottom), with a page number under them, the last row `short` pixels shorter, or
    /// panels to an edge ('r', 'b', or 'a' for every edge: a cover).
    pub(crate) fn sample_page(
        w: usize,
        h: usize,
        m: (usize, usize, usize, usize),
        number: bool,
        bleed: Option<char>,
        short: usize,
    ) -> Gray {
        let mut g = Gray::new(w, h, 255);
        let (l, t, r, b) = m;
        let (mut x0, mut y0, mut x1, mut y1) = (l, t, w - r, h - b - short);
        match bleed {
            Some('r') => x1 = w,
            Some('b') => y1 = h,
            Some('a') => (x0, y0, x1, y1) = (0, 0, w, h),
            _ => {}
        }
        let third = (y1 - y0) / 3;
        for (ya, yb) in [(y0, y0 + third - 10), (y0 + third + 10, y0 + 2 * third - 10), (y0 + 2 * third + 10, y1)] {
            for y in ya..yb {
                for x in x0..x1 {
                    let border = y < ya + 3 || y + 3 >= yb || x < x0 + 3 || x + 3 >= x1;
                    g.px[y * w + x] = if border {
                        0
                    } else if (x / 3 + y / 5) % 9 == 0 {
                        60
                    } else {
                        250
                    };
                }
            }
        }
        if number {
            let (cy, cx) = (h - b / 2, w / 2);
            for y in cy - 8..cy + 8 {
                for x in cx - 10..cx + 10 {
                    if (x + y) % 3 != 0 && !(cx - 6..cx - 2).contains(&x) {
                        g.px[y * w + x] = 20;
                    }
                }
            }
        }
        g
    }

    fn scale(r: Rect) -> f64 {
        fit(r.w, r.h, 1272, 1696).0 as f64 / r.w as f64
    }

    /// Pages whose own boxes differ (a page number under the frame, a short last panel, mirrored
    /// margins) are shown at one scale once widened to the typical box; a full-bleed page is not
    /// shrunk to it and keeps its own.
    #[test]
    fn widened_pages_share_one_scale() {
        let part = Rect { x: 0, y: 0, w: 1800, h: 2560 };
        let typical = Rect { x: 150, y: 160, w: 1540, h: 2230 };
        let share = ((typical.w * 1000).div_ceil(1800) as u32, (typical.h * 1000).div_ceil(2560) as u32);
        let own =
            [typical, Rect { x: 110, ..typical }, Rect { h: 2093, ..typical }, Rect { x: 110, h: 2140, ..typical }];
        let s0 = scale(widen(part, part, own[0], share, false));
        for r in own {
            let v = widen(part, part, r, share, false);
            assert!((scale(v) - s0).abs() < 0.001, "{r:?} → {v:?}: {} vs {s0}", scale(v));
            assert!(v.x <= r.x && v.y <= r.y && v.x + v.w >= r.x + r.w && v.y + v.h >= r.y + r.h, "cut into {r:?}");
        }
        // Mirrored margins keep their own place.
        assert_ne!(widen(part, part, own[0], share, false).x, widen(part, part, own[1], share, false).x);
        // Larger than typical: its own box, so nothing of it is cut.
        let bleed = Rect { x: 0, y: 0, w: 1800, h: 2560 };
        assert_eq!(widen(part, part, bleed, share, false), bleed);
        let low = Rect { y: 160, h: 2400, ..typical };
        let v = widen(part, part, low, share, false);
        assert_eq!((v.y, v.h), (160, 2400));
        // Near an edge: moved in, never out of the page.
        let edge = Rect { x: 300, y: 400, w: 1500, h: 2000 };
        let v = widen(part, part, edge, share, false);
        assert!(v.x + v.w <= 1800 && v.y + v.h <= 2560 && v.w >= typical.w && v.h >= typical.h, "{v:?}");
        // Much smaller content (more than 12% of the page to add): its own crop.
        let small = Rect { x: 300, y: 300, w: 1300, h: 2000 };
        assert_eq!(widen(part, part, small, share, false), small);
        // A half of a spread: inside its half.
        let half = Rect { x: 900, y: 0, w: 900, h: 2560 };
        let v = widen(half, half, Rect { x: 1000, y: 200, w: 700, h: 2100 }, (850, 880), false);
        assert!(v.x >= 900 && v.x + v.w <= 1800 && v.w == 765, "{v:?}");
        // Not into a scan's dark edge (left of x = 60 here).
        let bounds = Rect { x: 60, ..part };
        let v = widen(part, bounds, Rect { x: 70, ..typical }, share, false);
        assert!(v.x >= 60 && v.w >= typical.w, "{v:?}");
        // A long strip: its width only.
        let strip = Rect { x: 0, y: 0, w: 800, h: 20000 };
        let v = widen(strip, strip, Rect { x: 60, y: 0, w: 700, h: 20000 }, (950, 0), true);
        assert_eq!(v, Rect { x: 30, y: 0, w: 760, h: 20000 });
    }

    /// The typical box is learned from the first pages read and kept; a book open keeps what it
    /// started with, and takes the learned box the next time it opens. Another chapter of the
    /// same comic takes it from its first page. The same page seen again counts once; a cover
    /// among them does not move the median; another shape learns apart.
    #[test]
    fn the_typical_box_is_learned_then_kept() {
        let d = std::env::temp_dir().join(format!("kpw6-steady-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let file = d.join("crops.tsv");
        let part = Rect { x: 0, y: 0, w: 1800, h: 2560 };
        let c = class(part, false);
        let own = |h: usize| Rect { x: 150, y: 160, w: 1540, h };
        let hold = Hold("pica:cc:1".into());
        let look = |book: &str, page: usize, r: Rect| {
            content(&file, "pica:cc", book, &format!("p{page}"), &c, part, part, r, false)
        };
        // The cover first, then pages of three heights; one page twice.
        assert_eq!(look("pica:cc:1", 0, part), part);
        for p in 1..SAMPLES {
            let r = own([2230, 2330, 2093][p % 3]);
            assert_eq!(look("pica:cc:1", p, r), r);
            if p == 2 {
                assert_eq!(look("pica:cc:1", p, r), r);
            }
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "pica:cc\t28\t856\t911\n");
        // Still open: its pages as first shown.
        assert_eq!(look("pica:cc:1", 3, own(2093)), own(2093));
        // The next chapter: widened from its first page.
        let _next = Hold("pica:cc:2".into());
        let v = look("pica:cc:2", 0, own(2093));
        assert_eq!((v.w, v.h), (1541, 2333));
        assert_eq!(look("pica:cc:2", 1, own(2330)).h, 2333);
        // Closed and opened again: widened too.
        drop(hold);
        assert_eq!(look("pica:cc:1", 3, own(2093)).h, 2333);
        Hold("pica:cc:1".into());
        // Another shape (a page of half the width) learns apart, and another comic has none.
        let narrow = Rect { w: 900, ..part };
        assert_ne!(class(narrow, false), c);
        assert_eq!(content(&file, "pica:other", "pica:other:1", "p1", &c, part, part, own(2093), false), own(2093));
        Hold("pica:other:1".into());
        let _ = std::fs::remove_dir_all(&d);
    }
}
