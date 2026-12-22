//! Drawing for the on-screen menus: a grayscale canvas, rectangles, pictures and text.
//!
//! Text uses the Kindle's own fonts, read at run time (nothing is bundled): STHeiti for Chinese,
//! then TBGothic (Japanese) and code2000 for characters STHeiti lacks. `$KPW6_FONTS` overrides
//! the list (colon-separated; `file.ttc#N` picks face N of a collection).

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::rc::Rc;

use ab_glyph::{point, Font, FontRef, GlyphId, PxScale, ScaleFont};

use crate::img::pipeline::{self, Dither, Filter, Gray};

pub const WHITE: u8 = 0xFF;
pub const BLACK: u8 = 0x00;
pub const GRAY: u8 = 0x55;
pub const LIGHT: u8 = 0xBB;

const KINDLE_FONTS: &[&str] = &[
    "/usr/java/lib/fonts/STHeitiMedium.ttf",
    "/usr/java/lib/fonts/TBGothicMed_213.ttf",
    "/usr/java/lib/fonts/code2000.ttf",
];
/// For previews on a desktop Linux (index 2 of Noto Sans CJK is the Simplified Chinese face).
const DESKTOP_FONTS: &[&str] =
    &["/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc#2", "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rect {
    pub x: usize,
    pub y: usize,
    pub w: usize,
    pub h: usize,
}

impl Rect {
    pub const fn new(x: usize, y: usize, w: usize, h: usize) -> Self {
        Rect { x, y, w, h }
    }
    pub fn contains(&self, x: usize, y: usize) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
    pub fn union(&self, o: &Rect) -> Rect {
        if self.w == 0 || self.h == 0 {
            return *o;
        }
        let (x, y) = (self.x.min(o.x), self.y.min(o.y));
        Rect { x, y, w: (self.x + self.w).max(o.x + o.w) - x, h: (self.y + self.h).max(o.y + o.h) - y }
    }
}

pub fn fill(g: &mut Gray, r: Rect, v: u8) {
    let x1 = (r.x + r.w).min(g.w);
    if r.x >= x1 {
        return;
    }
    for y in r.y..(r.y + r.h).min(g.h) {
        g.px[y * g.w + r.x..y * g.w + x1].fill(v);
    }
}

/// A `t`-pixel border inside `r`.
pub fn frame(g: &mut Gray, r: Rect, t: usize, v: u8) {
    fill(g, Rect::new(r.x, r.y, r.w, t), v);
    fill(g, Rect::new(r.x, (r.y + r.h).saturating_sub(t), r.w, t), v);
    fill(g, Rect::new(r.x, r.y, t, r.h), v);
    fill(g, Rect::new((r.x + r.w).saturating_sub(t), r.y, t, r.h), v);
}

pub fn invert(g: &mut Gray, r: Rect) {
    for y in r.y..(r.y + r.h).min(g.h) {
        for p in &mut g.px[y * g.w + r.x.min(g.w)..y * g.w + (r.x + r.w).min(g.w)] {
            *p = !*p;
        }
    }
}

/// Copy `img` with its top-left at (x, y), clipped.
pub fn blit(g: &mut Gray, img: &Gray, x: usize, y: usize) {
    let cw = img.w.min(g.w.saturating_sub(x));
    for r in 0..img.h.min(g.h.saturating_sub(y)) {
        g.px[(y + r) * g.w + x..(y + r) * g.w + x + cw].copy_from_slice(&img.row(r)[..cw]);
    }
}

/// `img` scaled to fill `box_` (cropping the overflow, centred), dithered to the panel's 16 grays.
pub fn cover_fit(img: &Gray, bw: usize, bh: usize) -> Gray {
    if img.w == 0 || img.h == 0 || bw == 0 || bh == 0 {
        return Gray::new(bw, bh, LIGHT);
    }
    // Source window with the box's aspect ratio.
    let (sw, sh) = if img.w * bh > img.h * bw { (img.h * bw / bh, img.h) } else { (img.w, img.w * bh / bw) };
    let (sw, sh) = (sw.clamp(1, img.w), sh.clamp(1, img.h));
    let r = pipeline::Rect { x: (img.w - sw) / 2, y: (img.h - sh) / 2, w: sw, h: sh };
    let mut s = pipeline::resample_rect(img, r, bw, bh, Filter::Tent);
    pipeline::quantize16(&mut s, Dither::BlueNoise);
    s
}

/// Map a font file for the life of the process (the CJK font is 10 MB: only the glyphs used
/// are ever paged in).
fn map_file(path: &str) -> Option<&'static [u8]> {
    let f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len() as usize;
    if len == 0 {
        return None;
    }
    // SAFETY: read-only private mapping of a regular file, never unmapped (leaked on purpose);
    // system font files are not modified while we run.
    unsafe {
        let p = libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, f.as_raw_fd(), 0);
        if p == libc::MAP_FAILED {
            return None;
        }
        Some(std::slice::from_raw_parts(p as *const u8, len))
    }
}

struct Glyph {
    /// Offset of the bitmap from the pen position (top is relative to the baseline).
    left: i32,
    top: i32,
    w: usize,
    h: usize,
    cov: Vec<u8>,
    advance: f32,
}

/// A character that is not drawn on its own (Unicode's default-ignorable ones): it only picks a
/// form of the one before it (variation selectors, as after an emoji or in a Japanese name's
/// 葛), joins or splits neighbours (zero-width joiner, non-joiner, space, word joiner, BOM),
/// marks where a word may break (soft hyphen), or sets direction. A font without it would draw
/// its missing-glyph box, and some draw a hyphen for the soft one.
fn invisible(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}'
        | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}'
        | '\u{fff0}'..='\u{fff8}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}'
        | '\u{e0000}'..='\u{e0fff}')
}

pub struct Fonts {
    faces: Vec<FontRef<'static>>,
    cache: RefCell<HashMap<(usize, u16, u32), Rc<Glyph>>>,
}

/// Punctuation a line may not start with (closing marks, stops, small kana-like marks) and may
/// not end with (opening marks).
const NO_START: &str = "，。、；：！？）」』”’》〉】〕｝…—～·%,.;:!?)]}";
const NO_END: &str = "（「『“‘《〈【〔｛([{";

impl Fonts {
    pub fn load() -> Result<Self, String> {
        let list: Vec<String> = match std::env::var("KPW6_FONTS") {
            Ok(v) if !v.is_empty() => v.split(':').map(String::from).collect(),
            _ => KINDLE_FONTS.iter().chain(DESKTOP_FONTS).map(|s| s.to_string()).collect(),
        };
        let mut faces = Vec::new();
        for spec in &list {
            let (path, index) = match spec.rsplit_once('#') {
                Some((p, i)) => (p, i.parse().unwrap_or(0)),
                None => (spec.as_str(), 0),
            };
            if let Some(data) = map_file(path) {
                if let Ok(f) = FontRef::try_from_slice_and_index(data, index) {
                    faces.push(f);
                }
            }
        }
        if faces.is_empty() {
            return Err(format!("找不到中文字体（试过 {}）", list.join("、")));
        }
        Ok(Fonts { faces, cache: RefCell::new(HashMap::new()) })
    }

    /// For tests that measure or draw Chinese text: the fonts, or None (the test then skips)
    /// when no face has CJK glyphs, e.g. only DejaVu is installed. With `KPW6_REQUIRE_FONTS`
    /// set to anything but empty or 0 (CI does), that fails the test instead of skipping it.
    #[cfg(test)]
    pub fn for_test() -> Option<Self> {
        let why = match Fonts::load() {
            Ok(f) if f.faces.iter().any(|x| x.glyph_id('漫').0 != 0) => return Some(f),
            Ok(_) => "no font has CJK glyphs".to_string(),
            Err(e) => e,
        };
        if std::env::var("KPW6_REQUIRE_FONTS").is_ok_and(|v| !v.is_empty() && v != "0") {
            panic!("KPW6_REQUIRE_FONTS is set: {why}");
        }
        eprintln!("skipped, {why} (install fonts-noto-cjk or set KPW6_FONTS)");
        None
    }

    /// The first face that has `c`, and its glyph.
    fn face_for(&self, c: char) -> (usize, GlyphId) {
        for (i, f) in self.faces.iter().enumerate() {
            let id = f.glyph_id(c);
            if id.0 != 0 {
                return (i, id);
            }
        }
        (0, self.faces[0].glyph_id(c))
    }

    fn glyph(&self, c: char, size: f32) -> Rc<Glyph> {
        // A control character (the \r of a \r\n line end in a server's text, a stray \0 or
        // escape) has no glyph: the font would draw its "missing" box in its place.
        if c.is_control() || invisible(c) {
            return Rc::new(Glyph { left: 0, top: 0, w: 0, h: 0, cov: Vec::new(), advance: 0.0 });
        }
        let (fi, id) = self.face_for(c);
        let key = (fi, id.0, size.to_bits());
        if let Some(g) = self.cache.borrow().get(&key) {
            return g.clone();
        }
        let font = &self.faces[fi];
        let scale = PxScale::from(size);
        let advance = font.as_scaled(scale).h_advance(id);
        let mut g = Glyph { left: 0, top: 0, w: 0, h: 0, cov: Vec::new(), advance };
        if let Some(og) = font.outline_glyph(id.with_scale_and_position(scale, point(0.0, 0.0))) {
            let b = og.px_bounds();
            g.left = b.min.x as i32;
            g.top = b.min.y as i32;
            g.w = b.width() as usize;
            g.h = b.height() as usize;
            g.cov = vec![0; g.w * g.h];
            let (w, h) = (g.w, g.h);
            let cov = &mut g.cov;
            og.draw(|x, y, a| {
                if (x as usize) < w && (y as usize) < h {
                    cov[y as usize * w + x as usize] = (a.clamp(0.0, 1.0) * 255.0) as u8;
                }
            });
        }
        let g = Rc::new(g);
        self.cache.borrow_mut().insert(key, g.clone());
        g
    }

    /// Whether some face has `c`.
    fn has(&self, c: char) -> bool {
        self.faces.iter().any(|f| f.glyph_id(c).0 != 0)
    }

    /// Each character of `s` and whether it is drawn, as measured, drawn and wrapped alike: an
    /// emoji made of several characters that no face has shows one missing-glyph box, so the
    /// rest of it (another emoji after a zero-width joiner, a skin tone, the second letter of a
    /// flag, a keycap) is not drawn after a character no face has.
    fn marked<'a>(&'a self, s: &'a str) -> impl Iterator<Item = (char, bool)> + 'a {
        // (The last drawn character was missing; a zero-width joiner came since; the last was
        // the first letter of a flag.)
        let (mut missing, mut joined, mut flag) = (false, false, false);
        s.chars().map(move |c| {
            if c.is_control() || invisible(c) {
                joined |= c == '\u{200d}';
                return (c, true);
            }
            let lacks = !self.has(c);
            let letter = ('\u{1f1e6}'..='\u{1f1ff}').contains(&c);
            let rest = lacks
                && missing
                && (joined || ('\u{1f3fb}'..='\u{1f3ff}').contains(&c) || c == '\u{20e3}' || (letter && flag));
            joined = false;
            if rest {
                flag = false;
                return (c, false);
            }
            (missing, flag) = (lacks, lacks && letter);
            (c, true)
        })
    }

    /// The characters of `s` that are drawn (`marked`).
    fn shown<'a>(&'a self, s: &'a str) -> impl Iterator<Item = char> + 'a {
        self.marked(s).filter(|m| m.1).map(|m| m.0)
    }

    /// Distance from the top of a line to its baseline.
    pub fn ascent(&self, size: f32) -> f32 {
        self.faces[0].as_scaled(PxScale::from(size)).ascent()
    }

    /// Distance from the baseline to the bottom of a line (negative).
    pub fn descent(&self, size: f32) -> f32 {
        self.faces[0].as_scaled(PxScale::from(size)).descent()
    }

    pub fn width(&self, size: f32, s: &str) -> usize {
        self.shown(s).map(|c| self.glyph(c, size).advance).sum::<f32>().ceil() as usize
    }

    /// Draw one line with its top at `y`, clipped to `clip`; returns the width drawn.
    #[allow(clippy::too_many_arguments)] // target, position, style, text and clip of one line
    pub fn draw(&self, g: &mut Gray, x: usize, y: usize, size: f32, color: u8, s: &str, clip: Rect) -> usize {
        let base = y as f32 + self.ascent(size);
        let mut pen = x as f32;
        for c in self.shown(s) {
            let gl = self.glyph(c, size);
            let ox = pen.round() as i32 + gl.left;
            let oy = base.round() as i32 + gl.top;
            for r in 0..gl.h {
                let py = oy + r as i32;
                if py < clip.y as i32 || py >= (clip.y + clip.h).min(g.h) as i32 {
                    continue;
                }
                for col in 0..gl.w {
                    let px = ox + col as i32;
                    if px < clip.x as i32 || px >= (clip.x + clip.w).min(g.w) as i32 {
                        continue;
                    }
                    let a = gl.cov[r * gl.w + col] as i32;
                    if a == 0 {
                        continue;
                    }
                    let d = &mut g.px[py as usize * g.w + px as usize];
                    *d = (*d as i32 + (color as i32 - *d as i32) * a / 255) as u8;
                }
            }
            pen += gl.advance;
        }
        (pen - x as f32).ceil() as usize
    }

    /// Break `s` into at most `max_lines` lines of at most `max_w` pixels (anywhere: CJK has no
    /// spaces; Latin words are kept whole when they fit; no line starts with closing punctuation
    /// or ends with opening punctuation). An overflowing last line ends in "…".
    pub fn wrap(&self, size: f32, s: &str, max_w: usize, max_lines: usize) -> Vec<String> {
        let max_w = max_w as f32;
        let mut lines: Vec<String> = Vec::new();
        let mut cur = String::new();
        let mut w = 0.0;
        // (Each with whether it is drawn: the rest of an emoji no face has takes no width, and a
        // line never breaks before it.)
        let marks: Vec<(char, bool)> = self.marked(s).collect();
        let chars: Vec<char> = marks.iter().map(|&(c, _)| if c == '\n' || c == '\t' { ' ' } else { c }).collect();
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if cur.is_empty() && c == ' ' {
                i += 1;
                continue;
            }
            let a = if marks[i].1 { self.glyph(c, size).advance } else { 0.0 };
            if w + a > max_w && !cur.is_empty() {
                // Move a partial Latin word (and the punctuation after it) to the next line when
                // it fits there.
                let mut carry = String::new();
                if c.is_ascii_alphanumeric() || ",.;:!?)]}'\"%".contains(c) {
                    if let Some(sp) = cur.rfind(' ') {
                        let tail = &cur[sp + 1..];
                        if !tail.is_empty() && self.width(size, tail) as f32 + a <= max_w * 0.6 {
                            carry = tail.to_string();
                            cur.truncate(sp);
                        }
                    }
                }
                // CJK: carry a character or two over rather than start the next line with "，"
                // or end this one with "（" (never the whole line; not on the last line, which
                // is cut short anyway).
                if carry.is_empty() && lines.len() + 1 < max_lines {
                    let mut first = c;
                    while carry.chars().count() < 3 && cur.chars().count() > 1 {
                        let last = cur.chars().last().unwrap();
                        if !(NO_START.contains(first) || NO_END.contains(last)) {
                            break;
                        }
                        cur.pop();
                        carry.insert(0, last);
                        first = last;
                    }
                }
                lines.push(std::mem::take(&mut cur));
                if lines.len() == max_lines {
                    break;
                }
                w = self.width(size, &carry) as f32;
                cur = carry;
                continue;
            }
            cur.push(c);
            w += a;
            i += 1;
        }
        if !cur.is_empty() && lines.len() < max_lines {
            lines.push(cur);
        }
        if i < chars.len() {
            // Truncated: end the last line with an ellipsis that fits.
            if let Some(last) = lines.last_mut() {
                let ell = self.glyph('…', size).advance;
                while !last.is_empty() && self.width(size, last) as f32 + ell > max_w {
                    last.pop();
                }
                *last = last.trim_end().to_string() + "…";
            }
        }
        lines
    }

    /// One line, shortened with "…" to fit.
    pub fn fit(&self, size: f32, s: &str, max_w: usize) -> String {
        self.wrap(size, s, max_w, 1).pop().unwrap_or_default()
    }
}

pub fn write_png(g: &Gray, path: &str) -> Result<(), String> {
    let f = std::fs::File::create(path).map_err(|e| format!("{path}: {e}"))?;
    let mut e = png::Encoder::new(std::io::BufWriter::new(f), g.w as u32, g.h as u32);
    e.set_color(png::ColorType::Grayscale);
    e.set_depth(png::BitDepth::Eight);
    e.write_header().and_then(|mut w| w.write_image_data(&g.px)).map_err(|e| format!("{path}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_draw_nothing() {
        let Some(f) = Fonts::for_test() else { return };
        let shown = |s: &str| {
            let mut g = Gray::new(400, 80, WHITE);
            let w = f.draw(&mut g, 10, 10, 40.0, BLACK, s, Rect::new(0, 0, 400, 80));
            (w, g.px)
        };
        // A line ending in \r\n (split at \n), a stray NUL, bell or escape: as if not there.
        for s in ["漫画\r", "漫\u{0}画", "漫画\u{7}", "\u{1b}漫画"] {
            assert!(shown(s) == shown("漫画"), "{s:?} drew more than its letters");
            assert_eq!(f.width(40.0, s), f.width(40.0, "漫画"), "{s:?}");
        }
        // Wrapped as a paragraph, \r\n breaks like \n with nothing left on the lines.
        let lines = f.wrap(40.0, "第一行\r\n第二行", 1000, 3);
        assert!(lines.iter().all(|l| shown(l) == shown(&l.replace('\r', ""))), "{lines:?}");
    }

    /// Characters that only shape their neighbours or mark a place (the variation selector
    /// after an emoji, the joiner inside an emoji family, a zero-width space or joiner, a BOM
    /// left by Windows at the start of a name, a soft hyphen, direction marks) take no width and
    /// draw nothing, instead of the font's missing-glyph box.
    #[test]
    fn invisible_format_characters_draw_nothing() {
        let Some(f) = Fonts::for_test() else { return };
        let shown = |s: &str| {
            let mut g = Gray::new(400, 80, WHITE);
            let w = f.draw(&mut g, 10, 10, 40.0, BLACK, s, Rect::new(0, 0, 400, 80));
            (w, g.px)
        };
        for s in [
            "漫\u{fe0f}画",
            "漫\u{200d}画",
            "漫\u{200b}画",
            "\u{feff}漫画",
            "漫\u{ad}画",
            "\u{200e}漫画\u{200f}",
            "漫\u{2060}画",
            "漫\u{e0101}画",
            "漫画\u{202e}",
        ] {
            assert!(shown(s) == shown("漫画"), "{s:?} drew more than its letters");
            assert_eq!(f.width(40.0, s), f.width(40.0, "漫画"), "{s:?}");
        }
    }

    /// An emoji made of several characters that no font has (a family joined by zero-width
    /// joiners, a thumbs-up with a skin tone, a flag of two letters) shows one missing-glyph
    /// box, not one per character; two flags show two.
    #[test]
    fn an_emoji_the_fonts_lack_is_one_box() {
        let Some(f) = Fonts::for_test() else { return };
        let lacks = |c: char| f.faces.iter().all(|x| x.glyph_id(c).0 == 0);
        if !"👨👩👧👍🏽🇨🇳🇯🇵".chars().all(lacks) {
            eprintln!("skipped, a test font has emoji");
            return;
        }
        let shown = |s: &str| {
            let mut g = Gray::new(600, 80, WHITE);
            let w = f.draw(&mut g, 10, 10, 40.0, BLACK, s, Rect::new(0, 0, 600, 80));
            (w, g.px)
        };
        for (s, like) in [
            ("漫👨\u{200d}👩\u{200d}👧画", "漫👨画"),
            ("漫👍🏽画", "漫👍画"),
            ("漫🇨🇳画", "漫🇨画"),
            ("漫🇨🇳🇯🇵画", "漫👨👨画"),
        ] {
            assert!(shown(s) == shown(like), "{s:?} drew more boxes than {like:?}");
            assert_eq!(f.width(40.0, s), f.width(40.0, like), "{s:?}");
            assert_eq!(f.wrap(40.0, s, 1000, 1).len(), 1);
            assert!(f.wrap(40.0, s, 1000, 1).iter().all(|l| shown(l) == shown(like)), "{s:?} wrapped");
        }
    }

    #[test]
    fn rects() {
        let r = Rect::new(10, 20, 30, 40);
        assert!(r.contains(10, 20) && r.contains(39, 59) && !r.contains(40, 20) && !r.contains(10, 60));
        assert_eq!(r.union(&Rect::new(0, 0, 5, 5)), Rect::new(0, 0, 40, 60));
        assert_eq!(Rect::default().union(&r), r);
        let mut g = Gray::new(8, 8, WHITE);
        frame(&mut g, Rect::new(1, 1, 6, 6), 1, BLACK);
        assert_eq!(g.px.iter().filter(|&&p| p == BLACK).count(), 20);
        invert(&mut g, Rect::new(0, 0, 100, 1));
        assert!(g.row(0).iter().all(|&p| p == BLACK));
        let c = cover_fit(&Gray::new(300, 400, 0x80), 50, 100);
        assert_eq!((c.w, c.h), (50, 100));
    }

    /// Needs a CJK font on the machine (the Kindle's, via $KPW6_FONTS, or Noto Sans CJK).
    #[test]
    fn long_unbroken_words_and_links_wrap_within_the_width() {
        let Some(f) = Fonts::for_test() else { return };
        let s = 32.0;
        let url = format!("https://example.com/{}?q=中文&page=1", "path/".repeat(40));
        let inputs = [
            "a".repeat(400),
            url.clone(),
            format!("看这里 {url} 很好看"),
            format!("I said: {}!", "W".repeat(150)),
            format!("{}，{}。", "長".repeat(60), "x".repeat(60)),
            "aaa ".repeat(80),
        ];
        for text in &inputs {
            for max_w in [80, 300, 1100] {
                for max_lines in [1, 3, 1000] {
                    let lines = f.wrap(s, text, max_w, max_lines);
                    let at = format!("{max_w} px, {max_lines} lines: {text:?}");
                    assert!(!lines.is_empty() && lines.len() <= max_lines, "{at}: {lines:?}");
                    for l in &lines {
                        assert!(!l.is_empty() && !l.starts_with(' '), "{at}: {lines:?}");
                        assert!(f.width(s, l) <= max_w, "{at}: {l:?} is {} px", f.width(s, l));
                    }
                    // Nothing lost when there is room for it all (spaces at breaks aside).
                    if max_lines == 1000 {
                        let squeeze = |t: &str| t.chars().filter(|c| *c != ' ').collect::<String>();
                        assert_eq!(squeeze(&lines.concat()), squeeze(text), "{at}");
                    }
                }
            }
        }
    }

    #[test]
    fn text_wraps_and_draws() {
        let Some(f) = Fonts::for_test() else { return };
        let s = 40.0;
        let one = f.width(s, "漫");
        assert!(one > 20 && one <= 48, "{one}");
        let lines = f.wrap(s, "一二三四五六七八九十", one * 4 + 2, 2);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].chars().count(), 4);
        assert!(lines[1].ends_with('…'), "{lines:?}");
        assert!(f.width(s, &lines[1]) <= one * 4 + 2);
        assert_eq!(f.wrap(s, "短", 500, 3), vec!["短".to_string()]);
        let w = f.width(s, "hello world");
        let l = f.wrap(s, "hello world", w - 5, 2);
        assert_eq!(l, vec!["hello".to_string(), "world".to_string()]);
        // Line-breaking rules: no "，" or "」" starting a line, no "（" ending one.
        let three = one * 3 + 2;
        assert_eq!(f.wrap(s, "一二三，四五", three, 5), ["一二", "三，四", "五"]);
        assert_eq!(f.wrap(s, "一二（三四", three, 5), ["一二", "（三四"]);
        assert_eq!(f.wrap(s, "一二。」三", three, 5), ["一", "二。」", "三"]);
        assert_eq!(f.wrap(s, "一二三四五六", three, 5), ["一二三", "四五六"], "plain text as before");
        // Never more lines than asked for, Latin words moved or not.
        let word = f.width(s, "aaaa ");
        let l = f.wrap(s, "aaa bbb ccc ddd eee fff", word, 2);
        assert!(l.len() == 2 && l[1].ends_with('…'), "{l:?}");
        let mut g = Gray::new(200, 60, WHITE);
        let drawn = f.draw(&mut g, 4, 4, s, BLACK, "漫画", Rect::new(0, 0, 200, 60));
        assert!(drawn >= 2 * one - 1);
        assert!(g.px.iter().filter(|&&p| p < 0x80).count() > 100);
        // Clipped: nothing outside the clip rectangle changes.
        let mut g = Gray::new(200, 60, WHITE);
        f.draw(&mut g, 4, 4, s, BLACK, "漫画漫画", Rect::new(0, 0, 50, 60));
        assert!((0..60).all(|y| g.px[y * 200 + 50..y * 200 + 200].iter().all(|&p| p == WHITE)));
    }
}
