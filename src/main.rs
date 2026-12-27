//! kpw6 — validation skeleton for a standalone Kindle PW6 manga reader.
//!
//! Subcommands (run on the Kindle; anything that draws should go through dist/kpw6-run.sh):
//!   kpw6 info                          FBInk state + touch device ranges (no drawing)
//!   kpw6 bench FILE [-n N] [opts]      decode + pipeline timings only (no drawing);
//!                                      --hash also prints an FNV-1a hash of each decoded page
//!   kpw6 show FILE [opts] [--hold S]   draw one page, report pipeline + refresh timings
//!   kpw6 sweep FILE [opts]             refresh the page once per waveform mode, report timings
//!   kpw6 touch [--secs S] [--no-grab]  print touches, draw a dot at each (DU), report touch→screen latency
//!   kpw6 flip FILE... [opts]           tiny reader: tap/swipe to turn pages, top-centre to quit,
//!                                      centre for the menu (page n/N, jump, front light),
//!                                      exits after --secs (min 30) without input; SIGUSR1 = redraw
//!                                      and reopens where the book was left (--from-start, --state F)
//!   kpw6 cls                           clear to white (GC16 flash)
//!   kpw6 fbshot OUT.png                save the screen's current content (no drawing)
//!   kpw6 render FILE... --out DIR      the page pipeline to PNGs (any machine; compare options)
//!   kpw6 jpeginfo FILE...              how each JPEG is encoded (headers only)
//!   kpw6 selftest                      check NEON kernels against scalar oracles (no drawing)
//!   kpw6 pinyin PY...                  the search keyboard's candidates for pinyin, with timings
//!   kpw6 sim FILE... [--script S]      the flip reader without screen or touch: S is a page-turn
//!                                      script (f = forward, b = back, r = redraw; default: to the
//!                                      end and back), --pause-ms between turns, --refresh-ms per page
//!
//!   kpw6 pica ...                      PicACG (哔咔) with your own account: login, search, fav,
//!                                      rank, info, read (online, cached), get, and `pica ui`, the
//!                                      on-screen app (library entry: dist/PicACG.sh); `kpw6 pica` for help
//!
//! FILE may be an image (JPEG/WebP/PNG), a directory of images, or a .cbz/.zip archive; directory
//! and archive pages are read in natural order (p2 before p10).
//!
//! Pipeline opts: --dither fs|bn|bayer|none  --filter auto|tent|box|cubic (auto: cubic when
//!                enlarging over 1.15×, else tent)  --gamma G (0.2..5)  --no-crop  --no-split
//!                --no-strip (long strips are otherwise cut into screens at the screen's width)
//!                --no-levels (keep a scan's gray paper/ink)  --sharpen A (default 0.5, 0 = off)
//!                --luma (colour pages as plain luma, not contrast-keeping gray)
//!                --page-number (a small "N/M" in each page's bottom-right corner)
//!                (landscape images are split into two pages at the fold, in reading order)
//!                --rotate-spreads (instead, landscape images turned to fill the screen whole)
//!                --webp-ref (decode WebP with pure-Rust image-webp instead of libwebp)
//! Refresh opts:  --wfm NAME  --flash  --hwdither  --flash-every N  --ltr

#![deny(clippy::print_stdout)] // stdout goes through out!/outln!, which never panic

/// eprintln!, but the line goes out in one write: stderr is unbuffered, and eprintln! writes
/// each piece of the line separately, so a line from another thread (or stdout, when both go
/// to one file) could land in the middle of it.
macro_rules! elog {
    () => {
        elog!("")
    };
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let line = format!("{}\n", format_args!($($t)*));
        let _ = std::io::stderr().lock().write_all(line.as_bytes());
    }};
}

/// println!, except that a failed write never panics. Plain println! panics on any stdout
/// error, and with panic = "abort" that kills the reader over a log line. See `out_to`.
macro_rules! outln {
    () => {
        $crate::out(format_args!("\n"))
    };
    ($($t:tt)*) => {
        $crate::out(format_args!("{}\n", format_args!($($t)*)))
    };
}

/// print!, with `outln!`'s handling of failed writes.
macro_rules! out {
    ($($t:tt)*) => {
        $crate::out(format_args!($($t)*))
    };
}

/// Writes to stdout for `out!`/`outln!`; ends the program when `out_to` says to.
fn out(args: std::fmt::Arguments) {
    if !out_to(&mut std::io::stdout().lock(), args) {
        // What a SIGPIPE death reports (128 + 13), so `set -o pipefail` scripts see the same
        // status as with cat or seq; nothing is printed, as nobody would read it.
        std::process::exit(141);
    }
}

/// Writes `args`; false when the reader of the pipe has gone (`kpw6 … | head`), as nothing
/// more can be shown, and the caller should end. Any other error (a full disk under a log
/// file, a dropped SSH tty) loses this line only.
fn out_to(w: &mut dyn std::io::Write, args: std::fmt::Arguments) -> bool {
    !matches!(w.write_fmt(args), Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe)
}

mod atomic;
mod book;
mod calib;
mod hal;
mod img;
mod jump;
mod marks;
mod menu;
mod pica;
mod pica_cli;
mod pica_ui;
mod pinyin;
mod power;
mod progress;
mod readtime;
mod settings;
mod sevenz;
mod shelf;
mod steady;
mod tar;
mod ui;

use std::path::Path;
use std::time::{Duration, Instant};

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use hal::display::{wfm_by_name, Display};
use hal::input::{now_monotonic, Phase, TouchDevice};
use img::decode::WebpDecoder;

/// musl's own allocator (mallocng) does not reuse the memory the reader frees, a few MB at a
/// time from make-ahead threads: a long reading session on the Kindle grew without end (160 MB
/// after 3000 page turns, still climbing). mimalloc levels off. glibc (host builds) is fine.
/// Built with mimalloc's "override", C's malloc (the decoders, FBInk) goes to it as well: with
/// only Rust's allocations there, memory still crept up (69 to 93 MB over 6240 turns).
#[cfg(all(target_env = "musl", not(test)))]
#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;
/// The tests of the Kindle build use the same allocator, counting what Rust holds in it.
#[cfg(all(target_env = "musl", test))]
#[global_allocator]
static ALLOC: tests::Counting = tests::Counting(mimalloc::MiMalloc);
use img::pipeline::{self, Dither, Filter, Gray, Timings};

/// Touchscreen, found by name (never by event number; never grab bd71828-pwrkey).
const TOUCH_NAME: &str = "pt_mt";

#[derive(Clone)]
struct Opts {
    files: Vec<String>,
    /// Pages of all `files` (images, directories, archives), resolved by `parse`.
    pages: Vec<book::Page>,
    dither: Dither,
    filter: Filter,
    gamma: f32,
    /// Auto-levels: stretch a scan's paper to white and ink to black (default on).
    levels: bool,
    /// Unsharp-mask amount after resampling (0 = off).
    sharpen: f32,
    /// Colour JPEGs: keep colour contrast in gray (img::color) instead of plain luma.
    color: bool,
    crop: bool,
    webp: WebpDecoder,
    hash: bool,
    wfm: String,
    flash: bool,
    hw_dither: bool,
    hold: f64,
    n: usize,
    secs: u64,
    grab: bool,
    flash_every: u32,
    ltr: bool,
    split: bool,
    /// Landscape images turned a quarter turn to fill the screen whole (read with the Kindle
    /// turned); used instead of `split`.
    rotate: bool,
    /// Cut long strips (webtoons) into screens at the screen's width.
    strip: bool,
    script: Option<String>,
    pause_ms: u64,
    refresh_ms: u64,
    /// Reading-position file (flip: default DEFAULT_STATE; sim: only when given).
    state: Option<String>,
    from_start: bool,
    /// The place it opens at is not saved until a page is turned: a finished book opened again
    /// at its start keeps its place (and the shelf its 读完) if it is closed straight away.
    hold_place: bool,
    /// Open here instead of the saved place (回到 another chapter: where it was left), when the
    /// book still has that file.
    start_at: Option<Pos>,
    /// render: output directory.
    out: Option<String>,
    /// Where the typical content box of a comic's or a folder's pages is kept (`steady`), so
    /// cropped pages are shown at one scale; None: each page cropped on its own.
    crops: Option<std::path::PathBuf>,
    /// A small "N/M" (file N of M) in the bottom-right corner of each page (设置 → 页码).
    page_number: bool,
    /// Pages shown inverted, light on dark (设置 → 反色; the reading menu switches it).
    invert: bool,
    /// A tap on either side turns forward (设置 → 点按翻页 → 单手); swipes go back.
    one_hand: bool,
    /// A thin line along the bottom of the page, how far into the book (设置 → 进度线).
    progress_line: bool,
    /// The page number's box says the time too (设置 → 页码 → 第几页和时间).
    page_clock: bool,
}

/// Where `flip` remembers reading positions (under /mnt/us: the only place the app writes).
const DEFAULT_STATE: &str = "/mnt/us/kpw6/progress.txt";

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        files: vec![],
        pages: vec![],
        dither: Dither::Fs,
        filter: Filter::Auto,
        gamma: 1.0,
        levels: true,
        sharpen: 0.5,
        color: true,
        crop: true,
        webp: WebpDecoder::Libwebp,
        hash: false,
        wfm: "GC16".into(),
        flash: false,
        hw_dither: false,
        hold: 0.0,
        n: 5,
        secs: 20,
        grab: true,
        flash_every: 8,
        ltr: false,
        split: true,
        rotate: false,
        strip: true,
        script: None,
        pause_ms: 800,
        refresh_ms: 250,
        state: None,
        from_start: false,
        hold_place: false,
        start_at: None,
        out: None,
        crops: None,
        page_number: false,
        invert: false,
        one_hand: false,
        progress_line: false,
        page_clock: false,
    };
    let mut it = args.iter();
    let val = |it: &mut std::slice::Iter<String>, k: &str| it.next().cloned().ok_or(format!("{k} needs a value"));
    while let Some(a) = it.next() {
        match a.as_str() {
            "--dither" => {
                o.dither = match val(&mut it, a)?.as_str() {
                    "bn" | "bluenoise" => Dither::BlueNoise,
                    "bayer" => Dither::Bayer,
                    "none" => Dither::None,
                    "fs" => Dither::Fs,
                    v => return Err(format!("unknown dither {v}")),
                }
            }
            "--filter" => {
                o.filter = match val(&mut it, a)?.as_str() {
                    "auto" => Filter::Auto,
                    "tent" => Filter::Tent,
                    "box" => Filter::Box,
                    "cubic" => Filter::Cubic,
                    v => return Err(format!("unknown filter {v}")),
                }
            }
            "--gamma" => {
                o.gamma = val(&mut it, a)?.parse().map_err(|_| "bad --gamma")?;
                // contains() is false for NaN, so this also refuses nan and ±inf.
                if !(0.2..=5.0).contains(&o.gamma) {
                    return Err("--gamma must be 0.2..5".into());
                }
            }
            "--no-crop" => o.crop = false,
            "--page-number" => o.page_number = true,
            "--invert" => o.invert = true,
            "--one-hand" => o.one_hand = true,
            "--progress-line" => o.progress_line = true,
            "--page-clock" => (o.page_number, o.page_clock) = (true, true),
            "--no-levels" => o.levels = false,
            "--luma" => o.color = false,
            "--sharpen" => {
                o.sharpen = val(&mut it, a)?.parse().map_err(|_| "bad --sharpen")?;
                if !(0.0..=4.0).contains(&o.sharpen) {
                    return Err("--sharpen must be 0..4".into());
                }
            }
            "--out" => o.out = Some(val(&mut it, a)?),
            "--webp-ref" => o.webp = WebpDecoder::ImageWebp,
            "--hash" => o.hash = true,
            "--wfm" => {
                o.wfm = val(&mut it, a)?;
                wfm_by_name(&o.wfm).ok_or(format!("unknown waveform {}", o.wfm))?;
            }
            "--flash" => o.flash = true,
            "--hwdither" => o.hw_dither = true,
            "--hold" => {
                o.hold = val(&mut it, a)?.parse().map_err(|_| "bad --hold")?;
                if !(o.hold.is_finite() && (0.0..3600.0).contains(&o.hold)) {
                    return Err("--hold must be 0..3600 seconds".into());
                }
            }
            "-n" => o.n = val(&mut it, a)?.parse().map_err(|_| "bad -n")?,
            "--secs" => o.secs = val(&mut it, a)?.parse::<u64>().map_err(|_| "bad --secs")?.min(86_400),
            "--no-grab" => o.grab = false,
            "--flash-every" => o.flash_every = val(&mut it, a)?.parse().map_err(|_| "bad --flash-every")?,
            "--ltr" => o.ltr = true,
            "--no-split" => o.split = false,
            "--rotate-spreads" => (o.split, o.rotate) = (false, true),
            "--no-strip" => o.strip = false,
            "--state" => o.state = Some(val(&mut it, a)?),
            "--from-start" => o.from_start = true,
            "--script" => {
                let v = val(&mut it, a)?;
                if let Some(c) = v.chars().find(|c| !"fbr".contains(*c)) {
                    return Err(format!("--script: unknown step {c:?} (use f, b, r)"));
                }
                o.script = Some(v);
            }
            "--pause-ms" => o.pause_ms = val(&mut it, a)?.parse::<u64>().map_err(|_| "bad --pause-ms")?.min(60_000),
            "--refresh-ms" => {
                o.refresh_ms = val(&mut it, a)?.parse::<u64>().map_err(|_| "bad --refresh-ms")?.min(10_000)
            }
            s if s.starts_with("--") => return Err(format!("unknown option {s}")),
            f => o.files.push(f.to_string()),
        }
    }
    o.pages = book::open(&o.files)?;
    Ok(o)
}

/// Read + decode, then crop + resample + tone + quantize each page for a (w, h) target.
/// A landscape image (a two-page spread) becomes two pages in reading order unless --no-split.
/// A page file read, decoded and made gray; and whether it was in colour.
/// A page file read, decoded and made gray: whether it was in colour, and the weights its colour
/// was turned to gray with (img::color; None for plain luma).
/// A decoded page: its gray, whether it is in colour, the weights colour was turned to gray
/// with, and whether it was turned a quarter turn (a spread, `Opts::rotate`).
type Source = (Gray, bool, Option<(i32, i32)>, bool);

/// Pages `decode_source` decoded whole (tests count them).
#[cfg(test)]
static DECODED_WHOLE: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn decode_source(page: &book::Page, o: &Opts, t: &mut Timings, lap: &mut Instant) -> Result<Source, String> {
    #[cfg(test)]
    DECODED_WHOLE.lock().unwrap().push(page.key());
    let (data, got) = match page {
        book::Page::Remote(r) => r.read_noting()?,
        _ => (page.read()?, book::Got::Kept),
    };
    t.lap("read", lap);
    let decode = |data: &[u8]| {
        img::decode::decode_page_noting(data, o.webp, o.color).map_err(|e| {
            // A downloaded page that does not decode is not kept: the next try downloads it again.
            if let book::Page::Remote(r) = page {
                r.discard();
            }
            format!("{}: {e}", page.name())
        })
    };
    let mut d = decode(&data)?;
    drop(data);
    if d.short {
        // Its data ends early (the rest would be gray, though the end marker can be there): a
        // download is downloaded again once. A cut-short copy (its download failed) has its own
        // retry; with Wi-Fi off, or the server's own copy like that, it is shown as it is.
        let why = match page {
            book::Page::Remote(_) if got == book::Got::CutShort => "the download failed",
            book::Page::Remote(r) if r.short_seen() => "downloaded again already",
            book::Page::Remote(_) if got == book::Got::Kept && pica::wifi_down() => "Wi-Fi is off",
            book::Page::Remote(r) => match r.redownload() {
                Ok(b) => {
                    elog!("{}: data ended early; downloaded again", page.name());
                    d = decode(&b)?;
                    ""
                }
                Err(e) => {
                    elog!("{}: data ends early, shown as it is ({e})", page.name());
                    ""
                }
            },
            _ => "not a download",
        };
        if !why.is_empty() {
            elog!("{}: data ends early, shown as it is ({why})", page.name());
        }
    }
    let img::decode::Decoded { gray: mut g, chroma, .. } = d;
    t.lap("decode", lap);
    let mut weights = None;
    let colour = !chroma.is_empty() && {
        let c = img::color::decolor(&mut g, &chroma);
        if std::env::var_os("KPW6_DEBUG_COLOR").is_some() {
            elog!("{}: {c:?}", page.name());
        }
        weights = c.weights;
        c.colourful
    };
    if !chroma.is_empty() {
        drop(chroma);
        t.lap("color", lap);
    }
    let turned = o.rotate && pipeline::is_spread(g.w, g.h);
    if turned {
        g = pipeline::rotate_ccw(&g);
        t.lap("rotate", lap);
    }
    Ok((g, colour, weights, turned))
}

/// The halves of a spread in reading order, or the whole page.
fn page_parts(g: &Gray, o: &Opts) -> Vec<pipeline::Rect> {
    let full = pipeline::Rect { x: 0, y: 0, w: g.w, h: g.h };
    if o.split && pipeline::is_spread(g.w, g.h) {
        let (l, r) = pipeline::split_spread_at(full, pipeline::spread_fold(g, full));
        if o.ltr {
            vec![l, r]
        } else {
            vec![r, l]
        }
    } else {
        vec![full]
    }
}

/// The rows of long strip `r` in `g` that make each screen, at a (`w`, `h`) screen's width.
fn strip_screens(g: &Gray, r: pipeline::Rect, w: usize, h: usize) -> Vec<(usize, usize)> {
    let scale = w as f64 / r.w.max(1) as f64;
    pipeline::strip_cuts(g, r, (h as f64 / scale).floor() as usize)
}

/// The levels every screen of a long strip is shown with: taken from the whole strip.
fn strip_levels(g: &Gray, colour: bool, o: &Opts) -> (u8, u8) {
    if o.levels {
        pipeline::auto_levels(&pipeline::histogram(g), colour)
    } else {
        (0, 255)
    }
}

/// Whether content box `r` is a long strip, shown one screen at a time at the screen's width.
fn is_strip(r: pipeline::Rect, w: usize, h: usize, o: &Opts) -> bool {
    let scale = w as f64 / r.w.max(1) as f64;
    o.strip && r.w >= 200 && r.h as f64 * scale > 2.0 * h as f64
}

/// Screens of a long strip made at a time (about 17 MB at 1272x1696). A strip of more is made
/// one such chunk at a time, so a narrow strip tens of thousands of pixels tall (a hundred
/// screens and more) never holds them all in memory.
const STRIP_CHUNK: usize = 8;

/// Screens of one file as made: all of them, or for a long strip of more than `STRIP_CHUNK`
/// screens a run of its chunks, screens `first..first + screens.len()` of `total`. The reader
/// keeps them packed (`Packed`, 4 bits a pixel).
struct Made<S = Gray> {
    first: usize,
    total: usize,
    screens: Vec<S>,
    /// For a long strip, how its screens were made (zoom makes one again from only its rows).
    plan: Option<Arc<StripPlan>>,
    /// Made from a spread turned a quarter turn (read with the Kindle turned right).
    turned: bool,
}

/// How the screens of a long strip are made from its page: what the zoom of one needs to make
/// it from only its rows of the page.
struct StripPlan {
    /// The decoded page's size, its content box, and the rows of each screen in it.
    size: (usize, usize),
    rect: pipeline::Rect,
    cuts: Vec<(usize, usize)>,
    /// The tone of every screen, and the weights colour was turned to gray with.
    levels: (u8, u8),
    weights: Option<(i32, i32)>,
}

/// What a kept screen costs in memory.
trait Bytes {
    fn bytes(&self) -> usize;
}

impl Bytes for Gray {
    fn bytes(&self) -> usize {
        self.px.len()
    }
}

impl Bytes for pipeline::Packed {
    fn bytes(&self) -> usize {
        self.px.len()
    }
}

impl Made {
    fn all(screens: Vec<Gray>) -> Made {
        Made { first: 0, total: screens.len(), screens, plan: None, turned: false }
    }

    /// Packed for keeping (half the memory).
    fn pack(self) -> Made<pipeline::Packed> {
        let screens = self.screens.iter().map(pipeline::Packed::new).collect();
        Made { first: self.first, total: self.total, screens, plan: self.plan, turned: self.turned }
    }
}

impl<S: Bytes> Made<S> {
    /// Screen `k` of the file (`usize::MAX` and past the end mean the last), if held.
    fn get(&self, k: usize) -> Option<&S> {
        self.screens.get(self.at(k).checked_sub(self.first)?)
    }

    /// Screen `k` as an index (`usize::MAX` and past the end mean the last).
    fn at(&self, k: usize) -> usize {
        k.min(self.total.saturating_sub(1))
    }

    fn bytes(&self) -> usize {
        self.screens.iter().map(Bytes::bytes).sum()
    }

    /// Whether `merge` would keep the chunk holding screen `k` (a strip's chunks start at
    /// multiples of STRIP_CHUNK), next to these, with the reader at screen `near`: asking for one
    /// it would drop at once (the screens nearest the reader are kept) makes it again and again.
    fn keeps_chunk(&self, k: usize, near: usize) -> bool {
        let from = k / STRIP_CHUNK * STRIP_CHUNK;
        let to = (from + STRIP_CHUNK).min(self.total);
        let (mut first, mut end) = (self.first.min(from), (self.first + self.screens.len()).max(to));
        let near = self.at(near);
        // As `merge` trims.
        while end - first > 2 * STRIP_CHUNK {
            let n = (end - first - 2 * STRIP_CHUNK).min(STRIP_CHUNK);
            if near.saturating_sub(first) >= (end - 1).saturating_sub(near) {
                first += n;
            } else {
                end -= n;
            }
        }
        first <= from && to <= end
    }

    /// Take in `more`, another run of the same file's screens: joined with these where the two
    /// touch or overlap (else it replaces them), keeping at most two chunks' worth, the screens
    /// nearest screen `near`.
    fn merge(&mut self, more: Made<S>, near: usize) {
        let plan = more.plan.clone().or_else(|| self.plan.take());
        let (end, more_end) = (self.first + self.screens.len(), more.first + more.screens.len());
        if more.total != self.total || more.first > end || more_end < self.first {
            *self = more;
        } else {
            let first = self.first.min(more.first);
            let mut slots: Vec<Option<S>> = (first..end.max(more_end)).map(|_| None).collect();
            for (k, g) in self.screens.drain(..).enumerate() {
                slots[self.first + k - first] = Some(g);
            }
            for (k, g) in more.screens.into_iter().enumerate() {
                slots[more.first + k - first] = Some(g);
            }
            (self.first, self.screens) = (first, slots.into_iter().map(|g| g.expect("a gap")).collect());
        }
        self.plan = plan;
        let near = self.at(near);
        while self.screens.len() > 2 * STRIP_CHUNK {
            let n = (self.screens.len() - 2 * STRIP_CHUNK).min(STRIP_CHUNK);
            let end = self.first + self.screens.len();
            if near.saturating_sub(self.first) >= (end - 1).saturating_sub(near) {
                self.screens.drain(..n);
                self.first += n;
            } else {
                self.screens.truncate(self.screens.len() - n);
            }
        }
    }
}

/// All the screens of `page` (a long strip's chunks one after another): for the command-line
/// tools and tests, which want them all.
fn prepare(page: &book::Page, w: usize, h: usize, o: &Opts, t: &mut Timings) -> Result<Vec<Gray>, String> {
    let mut m = prepare_from(page, w, h, o, t, 0)?;
    while m.first + m.screens.len() < m.total {
        let next = prepare_chunk(page, w, h, o, t, m.first + m.screens.len(), m.plan.as_ref())?;
        m.screens.extend(next.screens);
    }
    Ok(m.screens)
}

/// Tone, sharpen and quantize a screen-sized picture.
fn finish_screen(mut s: Gray, levels: (u8, u8), o: &Opts, t: &mut Timings, lap: &mut Instant) -> Gray {
    if o.sharpen > 0.0 {
        pipeline::tone_and_sharpen(&mut s, levels.0, levels.1, o.gamma, o.sharpen);
        t.lap("tone+sharpen", lap);
    } else {
        pipeline::apply_tone(&mut s, levels.0, levels.1, o.gamma);
        t.lap("tone", lap);
    }
    pipeline::quantize16(&mut s, o.dither);
    t.lap("quantize", lap);
    s
}

/// `prepare_from`, but with the `plan` of a long strip made a chunk at a time (noted when its
/// first chunk was made) a chunk is made from only its rows of a JPEG: the same screens, without
/// decoding the whole strip again. Without a plan, or for a file that cannot be decoded part-way,
/// as `prepare_from`.
fn prepare_chunk(
    page: &book::Page,
    w: usize,
    h: usize,
    o: &Opts,
    t: &mut Timings,
    want: usize,
    plan: Option<&Arc<StripPlan>>,
) -> Result<Made, String> {
    if let Some(p) = plan {
        if let Some(m) = chunk_from_rows(page, w, h, o, t, want, p)? {
            return Ok(m);
        }
    }
    prepare_from(page, w, h, o, t, want)
}

/// The chunk holding screen `want` of strip `p`, from only its rows of the page; None when they
/// cannot be decoded alone (not a JPEG that can start part-way, or data that ends early, which
/// `prepare_from` deals with).
fn chunk_from_rows(
    page: &book::Page,
    w: usize,
    h: usize,
    o: &Opts,
    t: &mut Timings,
    want: usize,
    p: &Arc<StripPlan>,
) -> Result<Option<Made>, String> {
    let total = p.cuts.len();
    if total <= STRIP_CHUNK {
        return Ok(None);
    }
    let mut lap = Instant::now();
    let first = want.min(total - 1) / STRIP_CHUNK * STRIP_CHUNK;
    let cuts = &p.cuts[first..total.min(first + STRIP_CHUNK)];
    let (ya, yb) = (cuts.iter().map(|c| c.0).min().unwrap_or(0), cuts.iter().map(|c| c.1).max().unwrap_or(0));
    let data = page.read()?;
    t.lap("read", &mut lap);
    let rows = img::decode::decode_rows(&data, o.webp, o.color, ya, yb, p.size)
        .map_err(|e| format!("{}: {e}", page.name()))?;
    drop(data);
    let Some((mut d, top)) = rows.filter(|(d, _)| !d.short && d.gray.w == p.size.0) else { return Ok(None) };
    t.lap("decode", &mut lap);
    if let (Some((a, b)), false) = (p.weights, d.chroma.is_empty()) {
        img::color::apply(&mut d.gray, &d.chroma, a, b);
        t.lap("color", &mut lap);
    }
    let r = p.rect;
    let scale = w as f64 / r.w.max(1) as f64;
    let mut screens = Vec::with_capacity(cuts.len());
    for &(y0, y1) in cuts {
        let sub = pipeline::Rect { x: r.x, y: y0 - top, w: r.w, h: y1 - y0 };
        let dh = ((sub.h as f64 * scale).round() as usize).clamp(1, h);
        let s = pipeline::resample_rect(&d.gray, sub, w, dh, o.filter);
        t.lap("resample", &mut lap);
        screens.push(finish_screen(s, p.levels, o, t, &mut lap));
    }
    Ok(Some(Made { first, total, screens, plan: Some(p.clone()), turned: false }))
}

/// What of `part` of `page` (decoded as `g`) is shown on a (`w`, `h`) screen: its content
/// without a scan's dark edges and the white margins (with `crop`), widened to its book's
/// typical box (`steady`).
fn content_box(g: &Gray, part: pipeline::Rect, page: &book::Page, o: &Opts, w: usize, h: usize) -> pipeline::Rect {
    if !o.crop {
        return part;
    }
    // A scan's dark edges first, then the white margins inside them.
    let inner = pipeline::dark_edges(g, part);
    let own = pipeline::autocrop_in(g, inner, 235, 5, 12);
    let Some(file) = &o.crops else { return own };
    let strip = is_strip(own, w, h, o);
    let book = progress::key(&o.files);
    // A comic's chapters together; a book on the Kindle with the others in its folder.
    let owner = match o.files.first().and_then(|f| f.strip_prefix("pica:")) {
        Some(rest) if o.files.len() == 1 => format!("pica:{}", rest.split(':').next().unwrap_or_default()),
        _ => book.rsplit_once('/').map_or(book.clone(), |(dir, _)| dir.to_owned()),
    };
    steady::content(file, &owner, &book, &page.key(), &steady::class(part, strip), part, inner, own, strip)
}

/// The screens of `page`: all of them, or for a long strip of more than `STRIP_CHUNK` screens
/// the chunk that holds screen `want` (`usize::MAX`: the last).
fn prepare_from(page: &book::Page, w: usize, h: usize, o: &Opts, t: &mut Timings, want: usize) -> Result<Made, String> {
    let mut lap = Instant::now();
    let (g, colour, weights, turned) = decode_source(page, o, t, &mut lap)?;
    let parts = page_parts(&g, o);
    let mut pages = Vec::with_capacity(parts.len());
    let mut chunk = None;
    let mut plan = None;
    let finish = |s: Gray, levels: (u8, u8), t: &mut Timings, lap: &mut Instant| finish_screen(s, levels, o, t, lap);
    let parts_n = parts.len();
    for (k, part) in parts.into_iter().enumerate() {
        let r = content_box(&g, part, page, o, w, h);
        if o.crop {
            t.lap("crop", &mut lap);
        }
        // What of the page is shown (for the device check): "crop NAME PART/PARTS: X Y W H of W H".
        outln!("crop {} {}/{parts_n}: {} {} {} {} of {} {}", page.name(), k + 1, r.x, r.y, r.w, r.h, g.w, g.h);
        // A long strip at the screen's width would be more than ~2 screens tall: one screen at a
        // time, all with the same levels (taken from the whole strip).
        let scale = w as f64 / r.w.max(1) as f64;
        if is_strip(r, w, h, o) {
            let levels = strip_levels(&g, colour, o);
            let mut cuts = strip_screens(&g, r, w, h);
            t.lap("strip", &mut lap);
            if parts_n == 1 {
                let p = StripPlan { size: (g.w, g.h), rect: r, cuts: cuts.clone(), levels, weights };
                plan = Some(Arc::new(p));
            }
            if parts_n == 1 && cuts.len() > STRIP_CHUNK {
                // One chunk of it: the cuts are the same each time (same picture, same maths).
                let total = cuts.len();
                let first = want.min(total - 1) / STRIP_CHUNK * STRIP_CHUNK;
                cuts = cuts.drain(first..total.min(first + STRIP_CHUNK)).collect();
                chunk = Some((first, total));
            }
            for (y0, y1) in cuts {
                let sub = pipeline::Rect { y: y0, h: y1 - y0, ..r };
                let dh = ((sub.h as f64 * scale).round() as usize).clamp(1, h);
                let s = pipeline::resample_rect(&g, sub, w, dh, o.filter);
                t.lap("resample", &mut lap);
                pages.push(finish(s, levels, t, &mut lap));
            }
            continue;
        }
        // Resample straight from the content box: no cropped copy of the page is made.
        let (dw, dh) = pipeline::fit(r.w, r.h, w, h);
        let s = pipeline::resample_rect(&g, r, dw, dh, o.filter);
        t.lap("resample", &mut lap);
        let levels = if o.levels { pipeline::auto_levels(&pipeline::histogram(&s), colour) } else { (0, 255) };
        pages.push(finish(s, levels, t, &mut lap));
    }
    let mut m = match chunk {
        Some((first, total)) => Made { first, total, screens: pages, plan: None, turned },
        None => Made::all(pages),
    };
    (m.plan, m.turned) = (plan, turned);
    Ok(m)
}

/// A part of a page shown at twice the size it has on screen (long press on it).
struct Zoom {
    file: usize,
    part: usize,
    /// The page, decoded; the part's content box in it; the tone the part has on screen.
    src: Gray,
    rect: pipeline::Rect,
    levels: (u8, u8),
    /// Centre of the view, in page pixels.
    cx: f64,
    cy: f64,
}

impl Zoom {
    const FACTOR: f64 = 2.0;

    /// Part `part` of page file `file`, centred where (fx, fy) (0..1 across the part as shown)
    /// was pressed. Of a long strip, `part` is the screen shown: its rows only, at twice the
    /// screen's width.
    /// `plan`, when the reader has it for a long strip, makes it from only the screen's rows of
    /// a JPEG (much less to decode on a tall strip).
    #[allow(clippy::too_many_arguments)] // where, how big, and the plan
    fn new(
        o: &Opts,
        file: usize,
        part: usize,
        fx: f64,
        fy: f64,
        w: usize,
        h: usize,
        plan: Option<&StripPlan>,
    ) -> Result<Zoom, String> {
        if let Some(p) = plan {
            let &(y0, y1) = p.cuts.get(part).ok_or("no such part")?;
            let data = o.pages[file].read()?;
            let rows = img::decode::decode_rows(&data, o.webp, o.color, y0, y1, p.size)
                .map_err(|e| format!("{}: {e}", o.pages[file].name()))?;
            if let Some((mut d, top)) = rows.filter(|(d, _)| d.gray.w == p.size.0) {
                if let (Some((a, b)), false) = (p.weights, d.chroma.is_empty()) {
                    img::color::apply(&mut d.gray, &d.chroma, a, b);
                }
                let r = p.rect;
                let mut src = Gray { w: r.w, h: y1 - y0, px: Vec::with_capacity(r.w * (y1 - y0)) };
                for y in y0 - top..y1 - top {
                    src.px.extend_from_slice(&d.gray.px[y * d.gray.w + r.x..y * d.gray.w + r.x + r.w]);
                }
                let rect = pipeline::Rect { x: 0, y: 0, w: src.w, h: src.h };
                let (cx, cy) = (fx.clamp(0.0, 1.0) * src.w as f64, fy.clamp(0.0, 1.0) * src.h as f64);
                return Ok(Zoom { file, part, src, rect, levels: p.levels, cx, cy });
            }
        }
        let mut t = Timings::default();
        let mut lap = Instant::now();
        let (src, colour, _, _) = decode_source(&o.pages[file], o, &mut t, &mut lap)?;
        let rects: Vec<pipeline::Rect> =
            page_parts(&src, o).into_iter().map(|p| content_box(&src, p, &o.pages[file], o, w, h)).collect();
        if let [r] = rects[..] {
            if is_strip(r, w, h, o) {
                // The screen's rows, cut as when it was made; only they are kept (not the whole
                // strip, which can be 40 MB), with the tone of the whole strip, as shown.
                let (y0, y1) = *strip_screens(&src, r, w, h).get(part).ok_or("no such part")?;
                let levels = strip_levels(&src, colour, o);
                let mut rows = Gray { w: r.w, h: y1 - y0, px: Vec::with_capacity(r.w * (y1 - y0)) };
                for y in y0..y1 {
                    rows.px.extend_from_slice(&src.px[y * src.w + r.x..y * src.w + r.x + r.w]);
                }
                let rect = pipeline::Rect { x: 0, y: 0, w: rows.w, h: rows.h };
                let (cx, cy) = (fx.clamp(0.0, 1.0) * rows.w as f64, fy.clamp(0.0, 1.0) * rows.h as f64);
                return Ok(Zoom { file, part, src: rows, rect, levels, cx, cy });
            }
        }
        if rects.iter().any(|&r| is_strip(r, w, h, o)) {
            return Err("长条漫不放大".into());
        }
        let rect = *rects.get(part).filter(|r| r.w >= 2 && r.h >= 2).ok_or("no such part")?;
        // The tone of the page as shown (the levels come from the screen-sized image).
        let levels = if o.levels {
            let (dw, dh) = pipeline::fit(rect.w, rect.h, w, h);
            pipeline::auto_levels(&pipeline::histogram(&pipeline::resample_rect(&src, rect, dw, dh, o.filter)), colour)
        } else {
            (0, 255)
        };
        let (cx, cy) =
            (rect.x as f64 + fx.clamp(0.0, 1.0) * rect.w as f64, rect.y as f64 + fy.clamp(0.0, 1.0) * rect.h as f64);
        Ok(Zoom { file, part, src, rect, levels, cx, cy })
    }

    /// Scale from page pixels to the screen, and the view's size in page pixels.
    fn view(&self, w: usize, h: usize) -> (f64, f64, f64) {
        let r = self.rect;
        let s = (w as f64 / r.w.max(1) as f64).min(h as f64 / r.h.max(1) as f64) * Self::FACTOR;
        (s, (w as f64 / s).min(r.w as f64), (h as f64 / s).min(r.h as f64))
    }

    /// Move the view by (dx, dy) of its own size (kept inside the part).
    fn pan(&mut self, dx: f64, dy: f64, w: usize, h: usize) {
        let (_, vw, vh) = self.view(w, h);
        self.cx += dx * vw;
        self.cy += dy * vh;
    }

    /// The view as it goes on screen. Keeps the centre inside the part.
    fn render(&mut self, w: usize, h: usize, o: &Opts) -> Gray {
        let r = self.rect;
        let (s, vw, vh) = self.view(w, h);
        self.cx = self.cx.clamp(r.x as f64 + vw / 2.0, (r.x + r.w) as f64 - vw / 2.0);
        self.cy = self.cy.clamp(r.y as f64 + vh / 2.0, (r.y + r.h) as f64 - vh / 2.0);
        let x0 = ((self.cx - vw / 2.0).round() as usize).clamp(r.x, r.x + r.w - 1);
        let y0 = ((self.cy - vh / 2.0).round() as usize).clamp(r.y, r.y + r.h - 1);
        let sub = pipeline::Rect {
            x: x0,
            y: y0,
            w: (vw.round() as usize).clamp(1, r.x + r.w - x0),
            h: (vh.round() as usize).clamp(1, r.y + r.h - y0),
        };
        let (dw, dh) =
            (((sub.w as f64 * s).round() as usize).clamp(1, w), ((sub.h as f64 * s).round() as usize).clamp(1, h));
        let mut g = pipeline::resample_rect(&self.src, sub, dw, dh, o.filter);
        pipeline::tone_and_sharpen(&mut g, self.levels.0, self.levels.1, o.gamma, o.sharpen);
        pipeline::quantize16(&mut g, o.dither);
        g
    }
}

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines().find(|l| l.starts_with("VmHWM:")).and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("help");
    if cmd == "jpeginfo" {
        if args.len() < 3 {
            elog!("usage: kpw6 jpeginfo FILE...");
            std::process::exit(2);
        }
        let mut failed = false;
        for f in &args[2..] {
            match std::fs::read(f).map_err(|e| e.to_string()).and_then(|d| img::decode::jpeg_info(&d)) {
                Ok(i) => outln!("{f}: {i}"),
                Err(e) => {
                    outln!("{f}: error: {e}");
                    failed = true;
                }
            }
        }
        // Each file said on its own line; any that could not be read: not 0, for scripts.
        if failed {
            std::process::exit(1);
        }
        return;
    }
    if cmd == "fbshot" {
        if let Err(e) = args.get(2).ok_or("usage: kpw6 fbshot OUT.png".to_string()).and_then(|o| cmd_fbshot(o)) {
            elog!("error: {e}");
            std::process::exit(1);
        }
        return;
    }
    if cmd == "pinyin" {
        // The search keyboard's candidates for each pinyin given, and how long finding them took.
        for py in &args[2..] {
            let t = std::time::Instant::now();
            let c = pinyin::candidates(py);
            let took = t.elapsed();
            let shown: Vec<String> = c.iter().take(12).map(|(s, n)| format!("{s}/{n}")).collect();
            outln!("{py}: {} candidates in {:.2} ms: {}", c.len(), took.as_secs_f64() * 1e3, shown.join(" "));
        }
        return;
    }
    if cmd == "pica" {
        if let Err(e) = pica_cli::main(&args[2..]) {
            elog!("error: {e}");
            std::process::exit(1);
        }
        return;
    }
    let opts = match parse(&args[2.min(args.len())..]) {
        Ok(o) => o,
        Err(e) => {
            elog!("error: {e}");
            std::process::exit(2);
        }
    };
    let rc = match cmd {
        "info" => cmd_info(),
        "bench" => cmd_bench(&opts),
        "show" => cmd_show(&opts),
        "sweep" => cmd_sweep(&opts),
        "touch" => cmd_touch(&opts),
        "flip" => cmd_flip(&opts),
        "cls" => cmd_cls(),
        "selftest" => img::pipeline::selftest().map(|r| out!("{r}")),
        "sim" => cmd_sim(&opts),
        "render" => cmd_render(&opts),
        _ => {
            elog!(
                "{}",
                include_str!("main.rs")
                    .lines()
                    .take_while(|l| l.starts_with("//!"))
                    .map(|l| l.trim_start_matches("//!"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
            // Help asked for is fine; a command that is not there (a typo) is a usage error.
            if !matches!(cmd, "help" | "-h" | "--help") {
                elog!("error: no such command: {cmd}");
                std::process::exit(2);
            }
            Ok(())
        }
    };
    if let Err(e) = rc {
        elog!("error: {e}");
        std::process::exit(1);
    }
}

fn open_touch(o: &Opts) -> Result<TouchDevice, String> {
    let mut t = TouchDevice::find(TOUCH_NAME).map_err(|e| e.to_string())?;
    if o.grab {
        t.grab(true).map_err(|e| format!("EVIOCGRAB {}: {e}", t.path))?;
    }
    Ok(t)
}

fn cmd_info() -> Result<(), String> {
    let d = Display::open(true)?;
    outln!("{}", d.describe());
    match TouchDevice::find(TOUCH_NAME) {
        Ok(t) => outln!(
            "touch {} '{}' x={}..{} y={}..{} monotonic_ts={}",
            t.path,
            t.name,
            t.abs_x.minimum,
            t.abs_x.maximum,
            t.abs_y.minimum,
            t.abs_y.maximum,
            t.mono_ts
        ),
        Err(e) => outln!("touch: {e}"),
    }
    Ok(())
}

fn cmd_bench(o: &Opts) -> Result<(), String> {
    // PW6 view is 1272x1696; the fallback only matters when run without a framebuffer.
    let (w, h) = Display::open(false).map(|d| (d.w(), d.h())).unwrap_or((1272, 1696));
    for f in &o.pages {
        let mut best: Option<Timings> = None;
        let mut best_total = f64::MAX;
        let mut parts = 0;
        for _ in 0..o.n.max(1) {
            let mut t = Timings::default();
            let g = prepare(f, w, h, o, &mut t)?;
            parts = g.len();
            let total: f64 = t.steps.iter().map(|s| s.1).sum();
            if total < best_total {
                best_total = total;
                best = Some(t);
            }
            std::hint::black_box(&g);
        }
        outln!(
            "{} → {parts}× {}x{} best of {}: {}  peakRSS={}KB",
            f.name(),
            w,
            h,
            o.n.max(1),
            best.unwrap().report(),
            rss_kb()
        );
        if o.hash {
            // Hash the decoder output itself (before crop/resample/quantize can hide a ±1), so
            // decoders and builds can be compared across machines.
            let g =
                img::decode::decode_gray_with(&f.read()?, o.webp, o.color).map_err(|e| format!("{}: {e}", f.name()))?;
            outln!("  decoded {}x{} fnv1a={:016x}", g.w, g.h, fnv1a(&g.px));
        }
    }
    Ok(())
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3))
}

fn cmd_show(o: &Opts) -> Result<(), String> {
    let f = o.pages.first().ok_or("show needs a file")?;
    let mut d = Display::open(false)?;
    let mut t = Timings::default();
    let g = prepare(f, d.w(), d.h(), o, &mut t)?.swap_remove(0); // first page of a spread
    let mut lap = Instant::now();
    d.show_centered(&g);
    t.lap("blit", &mut lap);
    let r = d.refresh(0, 0, 0, 0, wfm_by_name(&o.wfm).unwrap(), o.flash, o.hw_dither)?;
    outln!(
        "{}  | {} flash={} submit={:.1}ms complete={:.1}ms  page={}x{} dark={}‰ peakRSS={}KB",
        t.report(),
        o.wfm,
        o.flash,
        r.submit_ms,
        r.complete_ms,
        g.w,
        g.h,
        pipeline::dark_permille(&g),
        rss_kb()
    );
    if o.hold > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(o.hold));
    }
    Ok(())
}

fn cmd_sweep(o: &Opts) -> Result<(), String> {
    let f = o.pages.first().ok_or("sweep needs a file")?;
    let mut d = Display::open(false)?;
    let g = prepare(f, d.w(), d.h(), o, &mut Timings::default())?.swap_remove(0);
    let (w, h) = (d.w(), d.h());
    // Full view, and a centred region below the MTK auto-REAGL threshold (1/3 width × 1/4 height).
    let regions = [("full", 0, 0, 0, 0), ("small", w * 3 / 8, h * 3 / 8, w / 4, h / 5)];
    let modes = ["GC16", "GL16", "REAGL", "REAGLD", "GCK16", "DU4", "DU", "A2", "DUNM", "AUTO"];
    let hold = Duration::from_secs_f64(o.hold.max(1.5));
    outln!("{:<6} {:<8} {:>6} {:>11} {:>13}", "area", "wfm", "flash", "submit(ms)", "complete(ms)");
    for (area, x, y, rw, rh) in regions {
        for (i, m) in modes.iter().chain(["GC16"].iter()).enumerate() {
            let flash = i == modes.len(); // last pass: GC16 with flash
                                          // Start every pass from white so each mode does the same white→page transition.
            d.fill(0xFF);
            d.refresh(0, 0, 0, 0, wfm_by_name("GC16").unwrap(), true, false)?;
            d.show_centered(&g);
            match d.refresh(x, y, rw, rh, wfm_by_name(m).unwrap(), flash, o.hw_dither) {
                Ok(r) => outln!("{area:<6} {m:<8} {flash:>6} {:>11.1} {:>13.1}", r.submit_ms, r.complete_ms),
                Err(e) => outln!("{area:<6} {m:<8} {flash:>6} error: {e}"),
            }
            std::thread::sleep(hold);
        }
    }
    outln!("note: on MTK the kernel may upgrade large non-flash DU/GL16/GC16 updates to REAGL (day mode); REAGL/REAGLD are always sent as FULL");
    Ok(())
}

/// Touch → view coordinates (validated on device with `kpw6 touch`).
fn map_touch(t: &TouchDevice, d: &Display, ev: &hal::input::Touch) -> (usize, usize) {
    if ev.view {
        return (ev.x.clamp(0, d.w() as i32 - 1) as usize, ev.y.clamp(0, d.h() as i32 - 1) as usize);
    }
    let (x, y) = (ev.x, ev.y);
    let sx = |v: i32, a: &hal::input::AbsInfo, n: usize| {
        let span = (a.maximum - a.minimum).max(1) as i64;
        (((v - a.minimum).clamp(0, span as i32) as i64 * (n as i64 - 1)) / span) as usize
    };
    let st = d.state();
    let (mut mx, mut my) = (sx(x, &t.abs_x, d.w()), sx(y, &t.abs_y, d.h()));
    if st.touch_swap_axes {
        (mx, my) = (sx(y, &t.abs_y, d.w()), sx(x, &t.abs_x, d.h()));
    }
    if st.touch_mirror_x {
        mx = d.w() - 1 - mx;
    }
    if st.touch_mirror_y {
        my = d.h() - 1 - my;
    }
    (mx, my)
}

fn cmd_touch(o: &Opts) -> Result<(), String> {
    let mut d = Display::open(false)?;
    let mut t = open_touch(o)?;
    outln!(
        "touch {} '{}' x={}..{} y={}..{} grab={} monotonic_ts={} — tap around for {}s (corners help verify mapping)",
        t.path,
        t.name,
        t.abs_x.minimum,
        t.abs_x.maximum,
        t.abs_y.minimum,
        t.abs_y.maximum,
        o.grab,
        t.mono_ts,
        o.secs
    );
    d.fill(0xFF);
    d.refresh(0, 0, 0, 0, wfm_by_name("GC16").unwrap(), true, false)?;
    let end = Instant::now() + Duration::from_secs(o.secs);
    while Instant::now() < end {
        for ev in t.poll(Duration::from_millis(200)).map_err(|e| e.to_string())? {
            if ev.phase != Phase::Down {
                outln!("{:?} raw=({},{})", ev.phase, ev.x, ev.y);
                continue;
            }
            let (mx, my) = map_touch(&t, &d, &ev);
            let s = 24usize;
            let (rx, ry) = (mx.saturating_sub(s / 2).min(d.w() - s), my.saturating_sub(s / 2).min(d.h() - s));
            d.fill_rect(rx, ry, s, s, 0x00);
            let r = d.refresh(rx, ry, s, s, wfm_by_name("DU").unwrap(), false, false)?;
            let lat = if t.mono_ts {
                format!("{:.1}ms", now_monotonic().saturating_sub(ev.ts).as_secs_f64() * 1000.0)
            } else {
                "n/a".into()
            };
            outln!("Down raw=({},{}) view=({mx},{my}) refresh={:.1}ms touch→complete={lat}", ev.x, ev.y, r.complete_ms);
        }
    }
    Ok(())
}

/// Run the page pipeline for the PW6 screen and save each result as PNG (no device needed).
fn cmd_render(o: &Opts) -> Result<(), String> {
    let dir = o.out.as_deref().ok_or("render needs --out DIR")?;
    // With --state, cropped as the reader does it: at the book's one scale once it is known.
    let mut o = o.clone();
    o.crops = o.state.as_deref().map(|s| steady::beside(Path::new(s)));
    let o = &o;
    let _steady = steady::Hold(progress::key(&o.files));
    std::fs::create_dir_all(dir).map_err(|e| format!("{dir}: {e}"))?;
    for (i, page) in o.pages.iter().enumerate() {
        let mut t = Timings::default();
        for (k, g) in prepare(page, 1272, 1696, o, &mut t)?.iter().enumerate() {
            // 001.png, then 001b.png, 001c.png... for the further pages of a spread or strip.
            let suffix = if k == 0 { String::new() } else { char::from(b'a' + (k % 26) as u8).to_string() };
            let out = format!("{dir}/{:03}{suffix}.png", i + 1);
            ui::write_png(g, &out)?;
            outln!("{out}  {}", t.report());
        }
    }
    Ok(())
}

/// Save what the screen shows (the view) as a PNG; draws nothing.
fn cmd_fbshot(out: &str) -> Result<(), String> {
    let d = Display::open(false)?;
    ui::write_png(&d.snapshot(), out)
}

fn cmd_cls() -> Result<(), String> {
    let mut d = Display::open(false)?;
    d.fill(0xFF);
    d.refresh(0, 0, 0, 0, wfm_by_name("GC16").unwrap(), true, false)?;
    Ok(())
}

pub(crate) static REDRAW: AtomicBool = AtomicBool::new(false);

/// A page made ahead for the next reader: the first page of the next chapter, decoded while the
/// one before is read, so turning into it needs no decoding (of a long strip, its first chunk).
/// Kept packed, with the page's name; only for the generation it was made in (`warm_reset`
/// starts a new one when the settings it was made with may be gone).
static WARM: Mutex<Option<(String, Made<pipeline::Packed>)>> = Mutex::new(None);
static WARM_GEN: AtomicU64 = AtomicU64::new(0);

/// Drop any page made ahead and start a generation; pages made for older ones are not kept.
pub(crate) fn warm_reset() -> u64 {
    let mut slot = WARM.lock().unwrap_or_else(|e| e.into_inner());
    *slot = None;
    WARM_GEN.fetch_add(1, Ordering::AcqRel) + 1
}

/// Make `page` ahead (at low priority: it must not slow the page being read) for the next reader
/// in generation `gen`. Of a long strip, only the first chunk is made and kept (at most
/// `STRIP_CHUNK` screens, packed: about 8.6 MB at 1272x1696).
pub(crate) fn warm(page: &book::Page, w: usize, h: usize, o: &Opts, gen: u64) {
    let key = page.key();
    // SAFETY: plain syscall; who = 0 is the calling thread on Linux, and nice 10 only lowers it.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
    let t = Instant::now();
    match prepare_from(page, w, h, o, &mut Timings::default(), 0) {
        Ok(m) if m.screens.len() <= STRIP_CHUNK => {
            let m = m.pack();
            let mut slot = WARM.lock().unwrap_or_else(|e| e.into_inner());
            if WARM_GEN.load(Ordering::Acquire) == gen {
                outln!("warm {} ({:.0} ms)", page.name(), t.elapsed().as_secs_f64() * 1e3);
                *slot = Some((key, m));
            }
        }
        Ok(_) => {}
        Err(e) => elog!("warm {}: {e}", page.name()),
    }
}

extern "C" fn on_usr1(_: libc::c_int) {
    REDRAW.store(true, Ordering::Relaxed);
}

/// SIGUSR1 = "redraw now" (kpw6-run.sh APP_SIGNALS=1, after the screensaver). SA_RESTART keeps
/// FBInk's blocking wait ioctls from failing with EINTR; poll() still returns early.
fn install_redraw_handler() {
    // SAFETY: the handler only stores to an atomic (async-signal-safe).
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_usr1 as extern "C" fn(libc::c_int) as libc::sighandler_t;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut());
    }
}

/// File, the screen it was asked for (see `prepare_from`), and the work.
type Job = (usize, usize, JoinHandle<Result<Made<pipeline::Packed>, String>>);

fn join(j: Job) -> Result<Made<pipeline::Packed>, String> {
    j.2.join().unwrap_or_else(|_| Err("worker panicked".into()))
}

/// At most this many background decodes at once (the PW6 has two cores; each decode peaks at
/// roughly 2x the decoded page size in RAM).
const MAX_JOBS: usize = 2;

/// Where the reader puts pages: the e-ink display, or nothing (`sim`).
trait Screen {
    /// Show `g` centred; returns the refresh time in ms.
    fn present(&mut self, g: &Gray, wfm: u8, flash: bool, hw_dither: bool) -> Result<f64, String>;

    /// [`Screen::present`], the screen around `g` filled with `bg` (black when inverted).
    fn present_on(&mut self, g: &Gray, bg: u8, wfm: u8, flash: bool, hw_dither: bool) -> Result<f64, String> {
        let _ = bg;
        self.present(g, wfm, flash, hw_dither)
    }
}

impl Screen for Display {
    fn present(&mut self, g: &Gray, wfm: u8, flash: bool, hw_dither: bool) -> Result<f64, String> {
        self.present_on(g, 0xFF, wfm, flash, hw_dither)
    }

    fn present_on(&mut self, g: &Gray, bg: u8, wfm: u8, flash: bool, hw_dither: bool) -> Result<f64, String> {
        self.fill(bg);
        self.blit(g, self.w().saturating_sub(g.w) / 2, self.h().saturating_sub(g.h) / 2);
        Ok(self.refresh(0, 0, 0, 0, wfm, flash, hw_dither).map_err(|e| e.to_string())?.complete_ms)
    }
}

/// Light on dark (反色), in place: at display time only, never on a page kept made or on disk.
fn invert(g: &mut Gray) {
    for v in g.px.iter_mut() {
        *v = !*v;
    }
}

/// How dark (‰ black) a page made `dark` looks on the screen, inverted or not: what the flash
/// after a heavy-black page goes by.
fn shown_dark(dark: u32, inverted: bool) -> u32 {
    if inverted {
        1000u32.saturating_sub(dark)
    } else {
        dark
    }
}

/// Pages shown inverted flash every this many at most, whatever 全屏刷新 says: the one place
/// to change it once ghosting has been seen on the Kindle (None: as the setting).
const INVERTED_FLASH_EVERY: Option<u32> = None;

/// How often (pages) to flash: 全屏刷新's `setting`, or less far apart when inverted
/// ([`INVERTED_FLASH_EVERY`]).
fn flash_every(setting: u32, inverted: bool) -> u32 {
    match INVERTED_FLASH_EVERY {
        Some(n) if inverted => n.min(setting),
        _ => setting,
    }
}

/// `sim` stand-in: draws nothing, but takes as long as an e-ink refresh so background decodes
/// overlap with it as they do on the real screen.
struct NullScreen(Duration);

impl Screen for NullScreen {
    fn present(&mut self, _: &Gray, _: u8, _: bool, _: bool) -> Result<f64, String> {
        std::thread::sleep(self.0);
        Ok(self.0.as_secs_f64() * 1000.0)
    }
}

/// Position in the book: (file, page within the file). A spread file holds two pages.
type Pos = (usize, usize);

/// A page that could not be shown (its error page is up): where, the way it was turned to,
/// and how many times running it failed.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Failed {
    at: Pos,
    fwd: bool,
    times: u32,
}

impl Failed {
    /// `at` failed (again, if it is the page that failed last).
    fn record(last: Option<Failed>, at: Pos, fwd: bool) -> Failed {
        let times = last.filter(|f| f.at == at).map_or(0, |f| f.times) + 1;
        Failed { at, fwd, times }
    }
}

/// Where a page turn goes from `cur` (`fwd`: forward), after an error page or not. The same way
/// tries the failed page again (a download may come now), and once it has failed twice running
/// passes over it (a broken picture would fail for ever); the other way goes back to the page it
/// was turned from, or past the failed one when nothing was shown before it (the book opened
/// on it).
fn target_after(r: &Reader, cur: Pos, failed: Option<Failed>, fwd: bool) -> Option<Pos> {
    match failed {
        Some(f) if f.fwd == fwd && f.times >= 2 => r.step(f.at, fwd),
        Some(f) if f.fwd == fwd => Some(f.at),
        Some(f) if f.at == cur => r.step(f.at, fwd),
        Some(_) => Some(cur),
        None => r.step(cur, fwd),
    }
}

/// Page cache holding the current file and both neighbours (all pages of each). While the user
/// reads, `tick` keeps both neighbours decoding in the background (direction of travel first),
/// so a page turn either way is normally a cache hit. Jobs are never waited for unless they
/// produce the wanted file.
/// Most bytes of prepared pages the reader keeps (about 60 screens, packed at 4 bits a pixel).
const CACHE_BYTES: usize = 64 << 20;

/// How long a page made from a cut-short online copy waits before it is downloaded again when
/// turned to (a page turn with Wi-Fi off would otherwise wait on every failed download).
const PARTIAL_RETRY: Duration = Duration::from_secs(30);

struct Reader<'a> {
    o: &'a Opts,
    w: usize,
    h: usize,
    wfm: u8,
    cache: HashMap<usize, Made<pipeline::Packed>>,
    /// The screen being shown, unpacked (its memory is used again for the next one).
    shown: Gray,
    /// The screen shown last within its file (where a long strip's chunks are kept around).
    screen: usize,
    jobs: Vec<Job>,
    /// A page made ahead (`warm`), used if it is one of ours when first wanted.
    warm: Option<(String, Made<pipeline::Packed>)>,
    since_flash: u32,
    prev_dark: u32,
    /// Direction of the last page turn (shapes the cache window).
    heading: bool,
    /// Online pages kept made from a cut-short copy (Wi-Fi was off), and when: turned to again
    /// `retry` later with the network up, they are downloaded and made again.
    partial: HashMap<usize, Instant>,
    retry: Duration,
    /// Files that could not be made ahead, and when: not tried again ahead until `retry` later
    /// (a broken picture fails every time; an online page may come once Wi-Fi is back). Turned
    /// to, a file is always tried.
    failed_ahead: HashMap<usize, Instant>,
    /// For the page number (`Opts::page_number`), loaded the first time it is drawn.
    fonts: Option<ui::Fonts>,
    /// Shown inverted (`Opts::invert`, switched from the reading menu while reading).
    invert: bool,
}

impl<'a> Reader<'a> {
    fn new(o: &'a Opts, w: usize, h: usize) -> Self {
        // A page made ahead for this book (not one for the book after it, made meanwhile).
        let warm = {
            let mut slot = WARM.lock().unwrap_or_else(|e| e.into_inner());
            match slot.as_ref() {
                Some((key, _)) if o.pages.iter().any(|p| p.key() == *key) => slot.take(),
                _ => None,
            }
        };
        Reader {
            o,
            w,
            h,
            wfm: wfm_by_name(&o.wfm).unwrap(),
            cache: HashMap::new(),
            jobs: Vec::new(),
            warm,
            since_flash: u32::MAX,
            prev_dark: 0,
            heading: true,
            partial: HashMap::new(),
            retry: PARTIAL_RETRY,
            failed_ahead: HashMap::new(),
            screen: 0,
            shown: Gray { w: 0, h: 0, px: Vec::new() },
            fonts: None,
            invert: o.invert,
        }
    }

    /// File `i` made (or a chunk of it) and kept: remembered when it came from a cut-short online
    /// copy. A chunk joins those of the file already kept, as near screen `near` as two chunks go.
    fn keep(&mut self, i: usize, g: Made<pipeline::Packed>, near: usize) {
        self.failed_ahead.remove(&i);
        match self.o.pages.get(i) {
            Some(book::Page::Remote(r)) if !book::cached_whole(&r.cache) => {
                self.partial.insert(i, Instant::now());
            }
            _ => {
                self.partial.remove(&i);
            }
        }
        match self.cache.get_mut(&i) {
            Some(m) => m.merge(g, near),
            None => {
                self.cache.insert(i, g);
            }
        }
    }

    /// File `i` is kept made from a cut-short copy, and it is time to download it again.
    fn refresh_due(&self, i: usize) -> bool {
        self.cache.contains_key(&i)
            && self.partial.get(&i).is_some_and(|t| t.elapsed() >= self.retry)
            && !pica::wifi_down()
    }

    /// Files worth keeping around `i`: one behind and two ahead in the direction of travel (the
    /// page we came from is already cached, and fast readers outrun a single page of lookahead).
    fn in_window(i: usize, k: usize, fwd: bool) -> bool {
        if fwd {
            k + 1 >= i && k <= i + 2
        } else {
            k + 2 >= i && k <= i + 1
        }
    }

    /// Move finished jobs into the cache (if still useful) and drop the rest.
    fn reap(&mut self, i: usize) {
        let fwd = self.heading;
        let mut k = 0;
        while k < self.jobs.len() {
            if !self.jobs[k].2.is_finished() {
                k += 1;
                continue;
            }
            let j = self.jobs.swap_remove(k);
            let (p, want) = (j.0, j.1);
            match join(j) {
                Ok(g) if Self::in_window(i, p, fwd) => {
                    let near = if p == i { self.screen } else { want };
                    self.keep(p, g, near);
                }
                Ok(_) => {}
                Err(e) => {
                    elog!("prefetch file {}: {e}", p + 1);
                    self.failed_ahead.insert(p, Instant::now());
                }
            }
        }
    }

    /// Background work while idle: keep the window around `cur` decoded, nearest page in the
    /// direction of travel first, then the one after it, then the neighbour behind. True while
    /// some of it is still running or waiting to start (the caller checks back soon); false once
    /// the window is all in, when there is nothing to wake up for until the next tap.
    fn tick(&mut self, cur: usize, fwd: bool) -> bool {
        self.heading = fwd;
        self.reap(cur);
        let n = self.o.pages.len();
        let at = |d: isize| cur.checked_add_signed(d).filter(|&p| p < n);
        let mut want = if fwd { [at(1), at(2), at(-1)] } else { [at(-1), at(-2), at(1)] };
        // A long strip is many screens already: look one file ahead only (memory).
        if self.cache.get(&cur).is_some_and(|v| v.total > 4) {
            want[1] = None;
            want[2] = None;
        }
        // A long strip made a chunk at a time: the next chunk the way the reader goes, first;
        // once the reader is near enough for it to be kept with the screens around them.
        let mut asks: Vec<(usize, usize)> = Vec::new();
        if let Some(m) = self.cache.get(&cur) {
            let end = m.first + m.screens.len();
            let next = if fwd && end < m.total {
                Some(end)
            } else if !fwd && m.first > 0 {
                Some(m.first - 1)
            } else {
                None
            };
            if let Some(k) = next.filter(|&k| m.keeps_chunk(k, self.screen)) {
                asks.push((cur, k));
            }
        }
        for p in want.into_iter().flatten() {
            // Turned back into, a file opens on its last screen.
            asks.push((p, if p > cur { 0 } else { usize::MAX }));
        }
        for (p, screen) in asks {
            let held = self.cache.get(&p).is_some_and(|m| p != cur || m.get(screen).is_some());
            let failed = self.failed_ahead.get(&p).is_some_and(|t| t.elapsed() < self.retry);
            if held || failed || self.jobs.iter().any(|j| j.0 == p) {
                continue;
            }
            if self.jobs.len() >= MAX_JOBS {
                return true;
            }
            let (f, o, w, h) = (self.o.pages[p].clone(), self.o.clone(), self.w, self.h);
            let plan = self.cache.get(&p).and_then(|m| m.plan.clone());
            let job = std::thread::spawn(move || {
                prepare_chunk(&f, w, h, &o, &mut Timings::default(), screen, plan.as_ref()).map(Made::pack)
            });
            self.jobs.push((p, screen, job));
        }
        !self.jobs.is_empty()
    }

    /// Have screen `k` of file `i` made (`usize::MAX`: its last).
    fn get(&mut self, i: usize, k: usize) -> Result<&'static str, String> {
        if i >= self.o.pages.len() {
            return Err(format!("没有第 {} 页（共 {} 页）", i + 1, self.o.pages.len()));
        }
        self.reap(i);
        // A page to download first: background downloads give way until it is in.
        let _waiting = self.needs_download(i).then(book::reader_waits);
        let make = |r: &Self| {
            let plan = r.cache.get(&i).and_then(|m| m.plan.clone());
            prepare_chunk(&r.o.pages[i], r.w, r.h, r.o, &mut Timings::default(), k, plan.as_ref()).map(Made::pack)
        };
        if self.refresh_due(i) {
            // Made from a cut-short copy with Wi-Fi off: downloaded whole now if it can be,
            // else shown as it was. Made afresh: a strip's plan from the cut-short copy is not
            // its plan.
            let fresh = prepare_from(&self.o.pages[i], self.w, self.h, self.o, &mut Timings::default(), k);
            match fresh.map(Made::pack) {
                Ok(g) => {
                    self.cache.remove(&i);
                    self.keep(i, g, k);
                    return Ok("again");
                }
                Err(e) => {
                    elog!("page {}: {e}", i + 1);
                    self.partial.insert(i, Instant::now());
                }
            }
        }
        let held = |r: &Self| r.cache.get(&i).is_some_and(|m| m.get(k).is_some());
        if held(self) {
            return Ok("cache");
        }
        while let Some(n) = self.jobs.iter().position(|j| j.0 == i) {
            let j = self.jobs.swap_remove(n);
            let want = j.1;
            let g = join(j)?;
            self.keep(i, g, if want == usize::MAX { usize::MAX } else { k });
            if held(self) {
                return Ok("prefetch");
            }
        }
        if let Some((key, g)) = self.warm.take() {
            if self.o.pages[i].key() == key {
                self.keep(i, g, k);
                if held(self) {
                    return Ok("warm");
                }
            }
        }
        let g = make(self)?;
        self.keep(i, g, k);
        Ok("cold")
    }

    /// The page after (`fwd`) or before `p`, crossing into the neighbouring file when needed.
    /// Going back into a file lands on its last page (`usize::MAX`, resolved by `show`).
    fn step(&self, p: Pos, fwd: bool) -> Option<Pos> {
        let parts = self.cache.get(&p.0).map_or(1, |m| m.total);
        if fwd {
            if p.1 + 1 < parts {
                Some((p.0, p.1 + 1))
            } else {
                Some((p.0 + 1, 0)).filter(|q| q.0 < self.o.pages.len())
            }
        } else if p.1 > 0 {
            Some((p.0, p.1 - 1))
        } else {
            p.0.checked_sub(1).map(|f| (f, usize::MAX))
        }
    }

    /// Show page `p` (its page index is clamped to the file's pages); returns where it landed.
    fn show(&mut self, d: &mut dyn Screen, p: Pos, fwd: bool, force_flash: bool) -> Result<Pos, String> {
        let o = self.o;
        let t0 = Instant::now();
        let hit = self.get(p.0, p.1)?;
        let ready_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let pages = &self.cache[&p.0];
        if pages.total == 0 {
            return Err(format!("第 {} 页没有内容", p.0 + 1));
        }
        let p = (p.0, pages.at(p.1));
        let packed = pages.get(p.1).ok_or("screen not made")?;
        let tu = Instant::now();
        packed.unpack_into(&mut self.shown);
        let unpack_ms = tu.elapsed().as_secs_f64() * 1000.0;
        if o.page_number {
            if self.fonts.is_none() {
                self.fonts = ui::Fonts::load().map_err(|e| elog!("page number: {e}")).ok();
            }
            if let Some(f) = &self.fonts {
                let label = corner_text(p.0, o.pages.len(), if o.page_clock { power::clock() } else { None });
                if pages.turned {
                    stamp_corner_turned(&mut self.shown, f, &label);
                } else {
                    stamp_corner(&mut self.shown, f, &label);
                }
                // Under test (the device check), what the corner says.
                if std::env::var_os("KPW6_TAP_FIFO").is_some() {
                    outln!("page number {label}");
                }
            }
        }
        if o.progress_line {
            let frac = progress_frac(p.0, o.pages.len(), p.1, pages.total);
            progress_line(&mut self.shown, frac, o.ltr, pages.turned);
            // Under test (the device check), how far it says.
            if std::env::var_os("KPW6_TAP_FIFO").is_some() {
                outln!("progress line {:.0}%", frac * 100.0);
            }
        }
        if self.invert {
            invert(&mut self.shown);
        }
        let (g, dark) = (&self.shown, shown_dark(packed.dark, self.invert));
        // Flash every N pages, or when leaving a heavy-black page for a much lighter one (ghosting).
        let every = flash_every(o.flash_every, self.invert);
        let flash = force_flash
            || self.since_flash.saturating_add(1) >= every
            || (self.prev_dark > 200 && dark + 150 < self.prev_dark);
        let wfm = if flash { wfm_by_name("GC16").unwrap() } else { self.wfm };
        let refresh_ms = d.present_on(g, if self.invert { 0 } else { 0xFF }, wfm, flash, o.hw_dither)?;
        self.since_flash = if flash { 0 } else { self.since_flash.saturating_add(1) };
        self.prev_dark = dark;
        let part = if pages.total > 1 { format!(".{}", p.1 + 1) } else { String::new() };
        outln!("page {}{part}/{} [{hit}] ready={ready_ms:.1}ms unpack={unpack_ms:.1}ms refresh={refresh_ms:.1}ms flash={flash} dark={dark}‰ total={:.1}ms rss={}KB",
            p.0 + 1, o.pages.len(), t0.elapsed().as_secs_f64() * 1000.0, rss_kb());
        self.heading = fwd;
        self.screen = p.1;
        self.cache.retain(|&k, _| Self::in_window(p.0, k, fwd));
        self.partial.retain(|k, _| self.cache.contains_key(k));
        self.trim(p.0);
        self.tick(p.0, fwd);
        Ok(p)
    }

    /// Showing file `i` has to download it first (an online page not on the Kindle yet).
    /// File `i` is shown as a spread turned a quarter turn (as made so far).
    fn turned(&self, i: usize) -> bool {
        self.cache.get(&i).is_some_and(|m| m.turned)
    }

    fn needs_download(&self, i: usize) -> bool {
        (!self.cache.contains_key(&i) || self.refresh_due(i))
            && matches!(self.o.pages.get(i), Some(book::Page::Remote(r)) if !book::cached_whole(&r.cache))
    }

    /// The size of the page shown at `p` (it is centred on the screen).
    fn shown_size(&self, p: Pos) -> Option<(usize, usize)> {
        self.cache.get(&p.0)?.get(p.1).map(|g| (g.w, g.h))
    }

    /// Show a zoomed view (a flash going in; leaving, the page is shown with a flash again).
    fn present_zoom(&self, d: &mut dyn Screen, g: &mut Gray, flash: bool) -> Result<f64, String> {
        if self.invert {
            invert(g);
        }
        let bg = if self.invert { 0 } else { 0xFF };
        d.present_on(g, bg, if flash { wfm_by_name("GC16").unwrap() } else { self.wfm }, flash, self.o.hw_dither)
    }

    /// Keep the cache under CACHE_BYTES (long strips make many pages per file): drop the files
    /// farthest from `cur` first, never `cur` itself.
    fn trim(&mut self, cur: usize) {
        while self.cache.values().map(Made::bytes).sum::<usize>() > CACHE_BYTES {
            let Some(&k) = self.cache.keys().filter(|&&k| k != cur).max_by_key(|&&k| k.abs_diff(cur)) else { break };
            self.cache.remove(&k);
        }
    }
}

/// Reading position bookkeeping shared by `flip` and `sim`.
struct Bookmark(Option<progress::Progress>);

/// The book closing (another opens, the reader goes back to a list, or quits): its page turns
/// are folded into the file of places.
impl Drop for Bookmark {
    fn drop(&mut self) {
        if let Some(p) = &self.0 {
            p.settle();
        }
    }
}

impl Bookmark {
    fn new(o: &Opts, default: Option<&str>) -> Self {
        Bookmark(
            o.state
                .as_deref()
                .or(default)
                .map(|p| progress::Progress::new(Path::new(p), &o.files).with_id(book::identity(&o.pages))),
        )
    }

    /// Where the book opens (saved position, unless --from-start).
    fn position(&self, o: &Opts) -> Option<Pos> {
        let p = self.0.as_ref().filter(|_| !o.from_start)?;
        let names: Vec<String> = o.pages.iter().map(book::Page::name).collect();
        p.load().and_then(|s| progress::resolve(&s, &names))
    }

    /// Where to open the book, said out loud.
    fn start(&self, o: &Opts) -> Pos {
        match o.start_at.filter(|p| p.0 < o.pages.len()).or_else(|| self.position(o)) {
            Some(pos) => {
                outln!("resuming at file {}/{}", pos.0 + 1, o.pages.len());
                pos
            }
            None => (0, 0),
        }
    }

    /// The book's bookmarks, kept beside its place (none where no place is kept).
    fn marks(&self, o: &Opts) -> Option<marks::Marks> {
        let p = self.0.as_ref()?;
        Some(marks::Marks::new(&marks::beside(p.path()), &o.files).with_id(&book::identity(&o.pages)))
    }

    /// The place the book opened at, saved unless it is to wait for a page turn
    /// (`Opts::hold_place`).
    fn save_opened(&self, o: &Opts, p: Pos) {
        if !o.hold_place {
            self.save(o, p);
        }
    }

    fn save(&self, o: &Opts, p: Pos) {
        if let (Some(b), Some(page)) = (&self.0, o.pages.get(p.0)) {
            let t = Instant::now();
            match b.save(p.0, p.1, &page.name()) {
                Err(e) => elog!("progress not saved: {e}"),
                // For the device test: what a page turn's write costs on the Kindle's flash.
                Ok(()) => outln!("progress saved {:.1}ms", t.elapsed().as_secs_f64() * 1e3),
            }
        }
    }
}

/// Minimal reader loop.
fn cmd_flip(o: &Opts) -> Result<(), String> {
    if o.pages.is_empty() {
        return Err("flip needs files".into());
    }
    install_redraw_handler();
    let mut d = Display::open(false)?;
    let mut t = open_touch(o)?;
    // Only on the Kindle by default: never drop state files into a host's /mnt/us.
    let default = Path::new("/mnt/us/kpw6").is_dir().then_some(DEFAULT_STATE);
    let bm = Bookmark::new(o, default);
    let mut o = o.clone();
    o.crops = o.state.as_deref().or(default).map(|s| steady::beside(Path::new(s)));
    let o = &o;
    let title = o
        .files
        .iter()
        .map(|f| Path::new(f).file_name().map_or(f.clone(), |n| n.to_string_lossy().into_owned()))
        .collect::<Vec<_>>()
        .join(", ");
    flip_loop(
        &mut d,
        &mut t,
        o,
        &bm,
        &ReadCtx {
            stop_at_end: false,
            title: &title,
            chapters: &[],
            current: 0,
            busy: &|| false,
            flip_dir: false,
            parts: &[],
            end_note: None,
            time_file: None,
            on_invert: None,
            back_to: None,
            left: None,
            open_note: None,
        },
    )?;
    Ok(())
}

/// What `flip_loop` is reading, for its menu.
struct ReadCtx<'a> {
    /// A forward turn on the last page ends the loop (Outcome::End) instead of doing nothing.
    stop_at_end: bool,
    title: &'a str,
    /// The chapters (or books of a folder) around this one, for the menu's previous / next
    /// (Outcome::Chapter) and its list (Outcome::Goto); `current` is this one's index.
    chapters: &'a [String],
    current: usize,
    /// Work going on in the background (a download) that the idle timeout waits for: it counts
    /// from the later of the last tap and the end of that work.
    busy: &'a dyn Fn() -> bool,
    /// The menu offers to switch the page direction (Outcome::Direction).
    flip_dir: bool,
    /// How much of each of `chapters` was read (1.0 finished), where known: a line in the
    /// menu's list.
    parts: &'a [Option<f32>],
    /// Nothing comes after this one (the last book of its folder, the last chapter there is):
    /// what a forward turn on its last page says first ([`end_step`]).
    end_note: Option<&'a str>,
    /// Where how long was read is kept ([`readtime`]); None: not kept.
    time_file: Option<&'a Path>,
    /// 反色 switched in the reading menu: told the new state, to keep it (None: not kept).
    on_invert: Option<&'a dyn Fn(bool)>,
    /// 回到 another chapter (or book) of `chapters`: its name and where it was left ([`ChapterBack`]).
    back_to: Option<(&'a str, Pos)>,
    /// Set to where reading was when the loop returns for another chapter (Goto, Return).
    left: Option<&'a std::cell::Cell<Pos>>,
    /// Said in a box over the first page shown (why 回到 could not open the other one).
    open_note: Option<&'a str>,
}

/// 回到 across the chapters (or books) a reading loop opens: where reading was before the last
/// jump to another one from the menu's list, kept in memory by that loop. `K` names a chapter
/// (a book's index, a chapter's order).
#[derive(Debug, Default)]
struct ChapterBack<K> {
    ret: Option<(K, Pos)>,
}

impl<K: Copy + PartialEq> ChapterBack<K> {
    /// A jump from `from`, left at `at`, to another one from the list.
    fn jumped(&mut self, from: K, at: Pos) {
        self.ret = Some((from, at));
    }

    /// What 回到 offers while `now` is read: the place, unless it is in `now` itself.
    fn offer(&self, now: K) -> Option<(K, Pos)> {
        self.ret.filter(|r| r.0 != now)
    }

    /// 回到 pressed in `now`, left at `at`: where to open; the way back is now `now`.
    fn go(&mut self, now: K, at: Pos) -> Option<(K, Pos)> {
        let to = self.offer(now)?;
        self.ret = Some((now, at));
        Some(to)
    }

    /// Opening `to` failed: 回到 offers it again, as before the press.
    fn undo(&mut self, to: (K, Pos)) {
        self.ret = Some(to);
    }
}

/// What a forward turn on the last page does ([`ReadCtx::end_note`], `warned`: it was said
/// since the page was shown; `stop`: [`ReadCtx::stop_at_end`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EndStep {
    /// Say the note.
    Note,
    /// End the loop (Outcome::End).
    End,
    Nothing,
}

fn end_step(note: Option<&str>, warned: bool, stop: bool) -> EndStep {
    match (note, warned, stop) {
        (Some(_), false, _) => EndStep::Note,
        (_, _, true) => EndStep::End,
        _ => EndStep::Nothing,
    }
}

/// Why `flip_loop` returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    /// Tap on the top middle.
    Quit,
    /// No taps for `--secs`.
    Idle,
    /// A forward turn on the last page (only with `stop_at_end`).
    End,
    /// Previous (false) or next (true) chapter, chosen in the menu.
    Chapter(bool),
    /// A chapter picked from the menu's list (index into `ReadCtx::chapters`).
    Goto(usize),
    /// The page direction switched in the menu (only with `ReadCtx::flip_dir`): the caller
    /// saves it and opens the chapter again where it was.
    Direction,
    /// 回到 the other chapter (`ReadCtx::back_to`) pressed in the menu.
    Return,
}

/// The reader on an open screen and touchscreen. A forward turn on the last page returns
/// `End` when `stop_at_end`, else it does nothing.
/// What a touch from press to lift does in the reader (not zoomed in).
#[derive(Debug, PartialEq)]
enum Gesture {
    Nothing,
    Quit,
    Zoom,
    Menu,
    /// A page turn: forward or back.
    Turn(bool),
}

/// The gesture of a touch moved by (dx, dy) and lifted at `at` after `held`, on a screen of
/// `size`: a long press zooms; a sideways swipe turns (manga: to the right is forward); a swipe
/// up or down turns, up forward whichever way the book reads (the way on along a long strip;
/// before, it was a tap where the finger came up, so on the right side it went back); a tap
/// at the top middle quits, in the middle opens the menu, and on either side turns (manga: the
/// left side is forward).
/// A touch (`dx`, `dy` moved, lifted `at` on a screen of `size`) as the page is read: on a
/// spread turned a quarter turn (`turned`, read with the Kindle turned right) the screen's bottom
/// is the left as read, its top the right and its left edge the top; upright, as it is.
fn as_read(
    dx: i64,
    dy: i64,
    at: (usize, usize),
    size: (usize, usize),
    turned: bool,
) -> (i64, i64, (usize, usize), (usize, usize)) {
    if !turned {
        return (dx, dy, at, size);
    }
    let ((x, y), (w, h)) = (at, size);
    (-dy, dx, (h.saturating_sub(1).saturating_sub(y.min(h.saturating_sub(1))), x), (h, w))
}

/// What a touch on the page does (`one_hand`: a tap on either side turns forward).
fn gesture(
    dx: i64,
    dy: i64,
    at: (usize, usize),
    size: (usize, usize),
    held: Duration,
    ltr: bool,
    one_hand: bool,
) -> Gesture {
    let ((mx, my), (w, h)) = (at, size);
    let still = dx.abs() < (w / 20) as i64 && dy.abs() < (h / 20) as i64;
    if still && held >= Duration::from_millis(500) {
        return Gesture::Zoom;
    }
    let swipe = dx.abs() > (w / 8) as i64 && dx.abs() > 2 * dy.abs();
    if swipe {
        let right = dx > 0;
        return Gesture::Turn(right != ltr);
    }
    if dy.abs() > (h / 8) as i64 && dy.abs() > 2 * dx.abs() {
        return Gesture::Turn(dy < 0);
    }
    if my < h / 10 && mx > w * 3 / 10 && mx < w * 7 / 10 {
        return Gesture::Quit;
    }
    if mx >= w * 2 / 5 && mx <= w * 3 / 5 {
        return Gesture::Menu;
    }
    let (left, right) = (mx < w * 2 / 5, mx > w * 3 / 5);
    if one_hand && (left || right) {
        return Gesture::Turn(true);
    }
    match (left, right) {
        (true, _) => Gesture::Turn(!ltr),
        (_, true) => Gesture::Turn(ltr),
        _ => Gesture::Nothing,
    }
}

/// The page 回到第 N 页 offers: the one read before the last jump (`back`), unless it is the page
/// shown or no longer in the book.
fn back_offer(back: Option<usize>, cur: usize, pages: usize) -> Option<usize> {
    back.filter(|&b| b != cur && b < pages)
}

/// A jump from the menu (the bar, a bookmark, 回到第 N 页) to `to`: shown, and `back` set to the
/// place it left, screen and all, so 回到 lands on the screen that was read (a long strip's, a
/// split spread's half), and a second 回到 returns.
fn menu_jump(r: &mut Reader, d: &mut dyn Screen, cur: Pos, to: Pos, back: &mut Option<Pos>) -> Result<Pos, String> {
    let np = r.show(d, to, to > cur, true)?;
    *back = Some(cur);
    Ok(np)
}

fn flip_loop(d: &mut Display, t: &mut TouchDevice, o: &Opts, bm: &Bookmark, ctx: &ReadCtx) -> Result<Outcome, String> {
    let (w, h) = (d.w(), d.h());
    // Its pages keep the scale they were first shown at while it is open.
    let _steady = steady::Hold(progress::key(&o.files));
    let mut r = Reader::new(o, w, h);
    let mut heading = true; // last page turn was forward
                            // The page the book opens at could not be shown (a broken picture where it was left):
                            // its error page, and the turns go on from there, instead of the book not opening at all.
    let start = bm.start(o);
    let mut failed: Option<Failed> = None;
    // The last page's note was shown (`end_step`): said again once another page was shown.
    let mut warned = false;
    // Where reading was before the last jump from the menu (bar, bookmarks, 回到), in memory only.
    let mut back: Option<Pos> = None;
    let mut cur = match r.show(d, start, heading, false) {
        Ok(p) => p,
        Err(e) if !o.pages.is_empty() => {
            show_failed(d, &mut None, start.0, &e)?;
            failed = Some(Failed::record(None, start, true));
            start
        }
        Err(e) => return Err(e),
    };
    bm.save_opened(o, cur);
    // How long was read: the gaps between the pages shown, written when reading ends.
    let mut read_time = readtime::Recorder::new(ctx.time_file.map(Path::to_path_buf));
    read_time.shown();
    let marks = bm.marks(o);
    // A book moved or renamed: its bookmarks follow it now, for the shelf to count where it is.
    if let Some(Err(e)) = marks.as_ref().map(marks::Marks::adopt) {
        elog!("bookmarks not moved: {e}");
    }
    let idle = Duration::from_secs(o.secs.max(30));
    let mut last_input = Instant::now();
    let mut down_at: Option<(usize, usize, Duration)> = None;
    let mut fonts: Option<ui::Fonts> = None;
    if let Some(note) = ctx.open_note {
        show_box(d, &mut fonts, note);
    }
    let mut zoom: Option<Zoom> = None;
    let mut working = r.tick(cur.0, heading);
    let mut awake_at = Instant::now();
    loop {
        let busy = (ctx.busy)();
        if busy {
            awake_at = Instant::now();
            note_activity();
        }
        let quiet = last_input.elapsed().min(awake_at.elapsed());
        if quiet >= idle {
            break;
        }
        // Short waits only while pages are being decoded ahead (and a look every 30 s while a
        // download runs); then sleep until a tap (or a signal, which interrupts the wait) or the
        // idle timeout.
        let wait = if working {
            Duration::from_millis(100)
        } else if busy {
            (idle - quiet).min(Duration::from_secs(30))
        } else {
            idle - quiet
        };
        let evs = t.poll(wait).map_err(|e| e.to_string())?;
        working = r.tick(cur.0, heading);
        if REDRAW.swap(false, Ordering::Relaxed) {
            outln!("redraw (SIGUSR1)");
            r.show(d, cur, heading, true)?;
        }
        for ev in evs {
            let (mx, my) = map_touch(t, d, &ev);
            match ev.phase {
                Phase::Down => {
                    down_at = Some((mx, my, ev.ts));
                    continue;
                }
                Phase::Move => continue,
                Phase::Up => {}
            }
            let Some((dx0, dy0, t0)) = down_at.take() else { continue };
            if !accept_tap(&mut last_input) {
                continue;
            }
            let dx = mx as i64 - dx0 as i64;
            let dy = my as i64 - dy0 as i64;
            // Zoomed in: a swipe moves the view (the page follows the finger), a tap leaves.
            if let Some(z) = zoom.as_mut() {
                let (ax, ay) = (dx.abs() > (w / 8) as i64, dy.abs() > (h / 8) as i64);
                if ax || ay {
                    let along = |d: i64, big: bool| if big { -(d.signum() as f64) / 2.0 } else { 0.0 };
                    z.pan(along(dx, ax && dx.abs() >= dy.abs() / 2), along(dy, ay && dy.abs() >= dx.abs() / 2), w, h);
                    let t1 = Instant::now();
                    let mut g = z.render(w, h, o);
                    let ms = r.present_zoom(d, &mut g, false)?;
                    outln!(
                        "zoom pan to {:.0},{:.0} ({:.0} ms + refresh {ms:.0} ms)",
                        z.cx,
                        z.cy,
                        t1.elapsed().as_secs_f64() * 1000.0 - ms
                    );
                } else {
                    zoom = None;
                    outln!("zoom off");
                    r.show(d, cur, heading, true)?;
                }
                continue;
            }
            let (rdx, rdy, at, size) = as_read(dx, dy, (mx, my), (w, h), r.turned(cur.0));
            let fwd = match gesture(rdx, rdy, at, size, ev.ts.saturating_sub(t0), o.ltr, o.one_hand) {
                Gesture::Nothing => continue,
                Gesture::Quit => {
                    outln!("quit");
                    return Ok(Outcome::Quit);
                }
                // A long press on the page: that part of it, twice as large.
                Gesture::Zoom => {
                    let Some((gw, gh)) = r.shown_size(cur) else { continue };
                    let fx = (mx as f64 - w.saturating_sub(gw) as f64 / 2.0) / gw.max(1) as f64;
                    let fy = (my as f64 - h.saturating_sub(gh) as f64 / 2.0) / gh.max(1) as f64;
                    let t1 = Instant::now();
                    let plan = r.cache.get(&cur.0).and_then(|m| m.plan.clone());
                    match Zoom::new(o, cur.0, cur.1, fx, fy, w, h, plan.as_deref()) {
                        Ok(mut z) => {
                            let mut g = z.render(w, h, o);
                            let ms = r.present_zoom(d, &mut g, true)?;
                            outln!(
                                "zoom {}.{} at {:.0},{:.0} ({:.0} ms + refresh {ms:.0} ms)",
                                z.file + 1,
                                z.part + 1,
                                z.cx,
                                z.cy,
                                t1.elapsed().as_secs_f64() * 1000.0 - ms
                            );
                            zoom = Some(z);
                        }
                        Err(e) => outln!("zoom: {e}"),
                    }
                    continue;
                }
                // The middle of the page (between the turn zones): the menu.
                Gesture::Menu => {
                    if fonts.is_none() {
                        fonts = ui::Fonts::load().map_err(|e| elog!("menu: {e}")).ok();
                    }
                    let Some(f) = fonts.as_ref() else { continue };
                    let names: Vec<String> = o.pages.iter().map(book::Page::name).collect();
                    let marked = marks.as_ref().map(|m| m.files(&names));
                    let info = menu::Info {
                        title: ctx.title,
                        page: cur.0,
                        pages: o.pages.len(),
                        chapters: ctx.chapters,
                        current: ctx.current,
                        rtl: !o.ltr,
                        flip_dir: ctx.flip_dir,
                        marks: marked.as_deref(),
                        parts: ctx.parts,
                        invert: r.invert,
                        back: back_offer(back.map(|b| b.0), cur.0, o.pages.len()),
                        back_chapter: ctx.back_to.map(|(name, at)| (name, at.0)),
                    };
                    let page_name = names.get(cur.0).cloned().unwrap_or_default();
                    let mut mark = || {
                        let m = marks.as_ref()?;
                        m.toggle(&page_name, &names).map_err(|e| elog!("bookmark not saved: {e}")).ok()
                    };
                    let out = menu::run(d, t, f, &info, &mut last_input, idle, &mut mark)?;
                    match out {
                        menu::Out::Quit => return Ok(Outcome::Quit),
                        menu::Out::Chapter(next) => return Ok(Outcome::Chapter(next)),
                        menu::Out::Goto(i) => {
                            if let Some(l) = ctx.left {
                                l.set(cur);
                            }
                            return Ok(Outcome::Goto(i));
                        }
                        menu::Out::BackChapter => {
                            if let Some(l) = ctx.left {
                                l.set(cur);
                            }
                            return Ok(Outcome::Return);
                        }
                        menu::Out::Invert => {
                            // The page made stays; shown again the other way, with a flash.
                            r.invert = !r.invert;
                            outln!("invert {}", if r.invert { "on" } else { "off" });
                            if let Some(save) = ctx.on_invert {
                                save(r.invert);
                            }
                            r.show(d, cur, heading, true)?;
                        }
                        menu::Out::Direction => {
                            // Opened again on the same page, after the switch: kept from here.
                            bm.save(o, cur);
                            return Ok(Outcome::Direction);
                        }
                        menu::Out::Close => match r.show(d, cur, heading, false) {
                            Ok(_) => failed = None,
                            // Still the page that could not be shown (the book opened on it).
                            Err(e) => show_failed(d, &mut fonts, cur.0, &e)?,
                        },
                        menu::Out::Jump(_) | menu::Out::Back => {
                            let to = match out {
                                menu::Out::Jump(p) => (p, 0),
                                _ => back.unwrap_or(cur),
                            };
                            let (p, fwd) = (to.0, to > cur);
                            if r.needs_download(p) {
                                show_loading(d, &mut fonts, p);
                            }
                            let t_show = Instant::now();
                            match menu_jump(&mut r, d, cur, to, &mut back) {
                                Ok(np) => {
                                    (cur, heading, failed) = (np, fwd, None);
                                    bm.save(o, cur);
                                    read_time.shown();
                                }
                                Err(e) => {
                                    show_failed(d, &mut fonts, p, &e)?;
                                    failed = Some(Failed::record(failed, to, fwd));
                                }
                            }
                            if t_show.elapsed() > Duration::from_millis(SLOW_PAGE_MS) {
                                drop_stale_taps(t, &mut down_at)?;
                            }
                        }
                    }
                    // Touches during the menu belong to it.
                    break;
                }
                Gesture::Turn(fwd) => fwd,
            };
            let after_error = failed.is_some();
            let last = failed.take();
            let target = target_after(&r, cur, last, fwd);
            let Some(target) = target else {
                if fwd {
                    match end_step(ctx.end_note, warned, ctx.stop_at_end) {
                        EndStep::Note => {
                            warned = true;
                            outln!("end note");
                            show_box(d, &mut fonts, ctx.end_note.unwrap_or_default());
                        }
                        EndStep::End => {
                            outln!("end");
                            return Ok(Outcome::End);
                        }
                        EndStep::Nothing => {}
                    }
                }
                continue;
            };
            let t_show = Instant::now();
            if r.needs_download(target.0) {
                show_loading(d, &mut fonts, target.0);
            }
            match r.show(d, target, fwd, after_error) {
                Ok(p) => {
                    (cur, heading, warned) = (p, fwd, false);
                    bm.save(o, cur);
                    read_time.shown();
                }
                Err(e) => {
                    show_failed(d, &mut fonts, target.0, &e)?;
                    failed = Some(Failed::record(last, target, fwd));
                }
            }
            // Taps made while a slow page was coming were aimed at the page before it: they go
            // (an impatient double tap would otherwise skip the page just loaded).
            if t_show.elapsed() > Duration::from_millis(SLOW_PAGE_MS) {
                drop_stale_taps(t, &mut down_at)?;
                break;
            }
        }
    }
    outln!("idle timeout ({}s)", idle.as_secs());
    Ok(Outcome::Idle)
}

/// What to say first about a failed download when the Kindle's Wi-Fi is not up (`wlan`: the
/// contents of /sys/class/net/wlan0/operstate, None when there is no such interface).
pub(crate) fn wifi_hint(e: &str, wlan: Option<&str>) -> Option<&'static str> {
    let network = e.contains("网络错误") || e.contains("图片下载失败");
    match wlan.map(str::trim) {
        Some(s) if network && s != "up" => {
            Some("Wi-Fi 没有连上：在 Kindle 的设置里打开 Wi-Fi（飞行模式要关）；已下载的漫画不用网络也能读。")
        }
        _ => None,
    }
}

/// `e`, after what the Kindle's Wi-Fi has to do with it (if anything).
pub(crate) fn explain(e: String) -> String {
    match wifi_hint(&e, std::fs::read_to_string("/sys/class/net/wlan0/operstate").ok().as_deref()) {
        Some(h) => format!("{h}\n\n{e}"),
        None => e,
    }
}

/// A page turn that took longer than this: the taps made meanwhile are dropped.
const SLOW_PAGE_MS: u64 = 700;

/// After a slow page: the touches waiting to be read (and a press begun meanwhile) were aimed at
/// the page before it, so they go; an impatient double tap would otherwise skip the new page.
fn drop_stale_taps(t: &mut TouchDevice, down_at: &mut Option<(usize, usize, Duration)>) -> Result<(), String> {
    let stale = t.poll(Duration::ZERO).map_err(|e| e.to_string())?;
    let taps = stale.iter().filter(|e| matches!(e.phase, Phase::Up)).count() + usize::from(down_at.take().is_some());
    if taps > 0 {
        outln!("slow page: {taps} taps made meanwhile dropped");
    }
    Ok(())
}

/// What the page number says for file `file` (0-based) of `files`: "2/3".
/// What the corner box says: the page ("2/3"), then the time when asked ("2/3 · 21:05").
fn corner_text(file: usize, files: usize, clock: Option<(u32, u32)>) -> String {
    match clock {
        Some((h, m)) => format!("{} · {h}:{m:02}", page_label(file, files)),
        None => page_label(file, files),
    }
}

fn page_label(file: usize, files: usize) -> String {
    format!("{}/{files}", file + 1)
}

/// How tall the progress line is: a white edge, a dark core, a white edge.
const PROGRESS_H: usize = 8;

/// How far into the book screen `screen` of `screens` of file `file` of `files` is, 0 to 1: the
/// files before it and the screens of its file up to and including this one.
fn progress_frac(file: usize, files: usize, screen: usize, screens: usize) -> f64 {
    if files == 0 || screens == 0 {
        return 0.0;
    }
    ((file as f64 + (screen + 1).min(screens) as f64 / screens as f64) / files as f64).min(1.0)
}

/// A thin line along the bottom of `g`, `frac` of it black from the side the book starts
/// (`ltr`: the left), a light gray track for the rest, edged in white above and below, so it
/// shows on black and on white page bottoms. `turned`: a spread turned a quarter turn; the line
/// runs along the screen's right edge (the bottom as read), from its bottom for `ltr`.
fn progress_line(g: &mut Gray, frac: f64, ltr: bool, turned: bool) {
    let (len, across) = if turned { (g.h, g.w) } else { (g.w, g.h) };
    if across < PROGRESS_H {
        return;
    }
    let read = (frac.clamp(0.0, 1.0) * len as f64).round() as usize;
    let edge = PROGRESS_H / 4;
    for c in 0..PROGRESS_H {
        let cross = across - PROGRESS_H + c;
        let rim = c < edge || c >= PROGRESS_H - edge;
        for t in 0..len {
            let v = if rim {
                255
            } else if t < read {
                0
            } else {
                170
            };
            let (x, y) = match (turned, ltr) {
                (false, true) => (t, cross),
                (false, false) => (len - 1 - t, cross),
                (true, true) => (cross, len - 1 - t),
                (true, false) => (cross, t),
            };
            g.px[y * g.w + x] = v;
        }
    }
}

/// `text` in a small white box in the bottom-right corner of `g`, black on white (drawn on the
/// screen made, so the page made ahead and kept is not changed).
fn stamp_corner(g: &mut Gray, f: &ui::Fonts, text: &str) {
    let size = 26.0;
    let (pad, lh) = (8, (size * 1.25) as usize);
    let (bw, bh) = ((f.width(size, text) + 2 * pad).min(g.w), (lh + pad).min(g.h));
    let r = ui::Rect::new(g.w - bw, g.h - bh, bw, bh);
    ui::fill(g, r, 255);
    f.draw(g, r.x + pad, r.y + pad / 2 + 2, size, 0, text, r);
}

/// `stamp_corner` for a screen made from a spread turned a quarter turn: the box turned with
/// the picture, at the bottom right as it is read with the Kindle turned right (the screen's
/// top right).
fn stamp_corner_turned(g: &mut Gray, f: &ui::Fonts, text: &str) {
    let mut label = Gray::new(g.h.min(400), g.w.min(200), 128);
    stamp_corner(&mut label, f, text);
    // Only the box (bottom right of `label`), turned: its top goes to the left.
    let turned = pipeline::rotate_ccw(&label);
    let (bw, bh) = (
        (0..turned.w).rev().take_while(|&x| turned.px[x] != 128).count(),
        (0..turned.h).take_while(|&y| turned.px[y * turned.w + turned.w - 1] != 128).count(),
    );
    for y in 0..bh.min(g.h) {
        for x in 0..bw.min(g.w) {
            g.px[y * g.w + g.w - bw + x] = turned.px[y * turned.w + turned.w - bw + x];
        }
    }
}

/// Page file `file` (0-based) has to be downloaded first: a small box at the bottom says so (DU,
/// no flash; the page covers it when it comes), so a slow image server does not look like a
/// tap that did nothing.
fn show_loading(d: &mut Display, fonts: &mut Option<ui::Fonts>, file: usize) {
    outln!("page {} loading", file + 1);
    show_box(d, fonts, &format!("正在下载第 {} 页…", file + 1));
}

/// `text` in a small box at the bottom of the screen, over the page (DU, no flash; the next
/// page covers it), in one or two lines.
fn show_box(d: &mut Display, fonts: &mut Option<ui::Fonts>, text: &str) {
    if fonts.is_none() {
        *fonts = ui::Fonts::load().map_err(|e| elog!("menu: {e}")).ok();
    }
    let Some(f) = fonts.as_ref() else { return };
    let size = 34.0;
    let lh = (size * 1.3) as usize;
    let lines = f.wrap(size, text, d.w() - 160, 2);
    let tw = lines.iter().map(|l| f.width(size, l)).max().unwrap_or(0);
    let (bw, bh) = ((tw + 80).min(d.w()), lines.len() * lh + 100 - lh);
    let mut g = Gray::new(bw, bh, 255);
    ui::frame(&mut g, ui::Rect::new(0, 0, bw, bh), 3, 0);
    for (i, l) in lines.iter().enumerate() {
        f.draw(&mut g, 40, (100 - lh) / 2 + 4 + i * lh, size, 0, l, ui::Rect::new(0, 0, bw, bh));
    }
    let (x, y) = ((d.w() - bw) / 2, d.h().saturating_sub(bh + 80));
    d.blit(&g, x, y);
    if let Err(e) = d.refresh(x, y, bw, bh, wfm_by_name("DU").unwrap(), false, false) {
        elog!("box: {e}");
    }
}

/// Page file `file` (0-based) could not be shown: say so on the screen (or at least in the log).
fn show_failed(d: &mut Display, fonts: &mut Option<ui::Fonts>, file: usize, e: &str) -> Result<(), String> {
    elog!("file {}: {e}", file + 1);
    outln!("page {} failed", file + 1);
    let e = &explain(e.to_string());
    if fonts.is_none() {
        *fonts = ui::Fonts::load().map_err(|e| elog!("menu: {e}")).ok();
    }
    let Some(f) = fonts.as_ref() else { return Ok(()) };
    let g = menu::error_page(f, d.w(), d.h(), file + 1, e);
    Screen::present(d, &g, wfm_by_name("GC16").unwrap(), false, false).map(|_| ())
}

/// Taps that reach us never reach powerd (the touchscreen is grabbed), so its idle timer would
/// start the screensaver ~10 minutes after the launch tap however much the user reads. Report
/// activity like a touch would, at most once a minute (as KOReader does). Also while a download
/// runs: the Kindle asleep would stop it.
pub(crate) fn note_activity() {
    static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) || !Path::new("/usr/bin/lipc-set-prop").exists() {
        return;
    }
    *last = Some(Instant::now());
    let _ = std::process::Command::new("lipc-set-prop")
        .args(["-i", "com.lab126.powerd", "touchScreenSaverTimeout", "1"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|mut c| std::thread::spawn(move || c.wait()));
}

/// Whether the screen is on (not the screensaver). Unknown (not a Kindle) counts as on.
fn screen_awake() -> bool {
    match std::process::Command::new("lipc-get-prop").args(["com.lab126.powerd", "state"]).output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim() == "active",
        _ => true,
    }
}

/// A completed tap: after a pause long enough for the screensaver to have come on, check that
/// it is not showing (a tap on the screensaver must not turn a page under it).
fn accept_tap(last_input: &mut Instant) -> bool {
    if last_input.elapsed() > Duration::from_secs(60) && !screen_awake() {
        outln!("tap ignored: screen is asleep");
        return false;
    }
    *last_input = Instant::now();
    note_activity();
    true
}

/// The flip reader driven by a script instead of touches, on a screen that draws nothing: checks
/// page order (spreads included), prefetch hits and memory on the device without touching it.
fn cmd_sim(o: &Opts) -> Result<(), String> {
    if o.pages.is_empty() {
        return Err("sim needs files".into());
    }
    // With --state, cropped as the reader does it (the book's one scale, `steady`).
    let mut o = o.clone();
    o.crops = o.state.as_deref().map(|s| steady::beside(Path::new(s)));
    let o = &o;
    let _steady = steady::Hold(progress::key(&o.files));
    let mut d = NullScreen(Duration::from_millis(o.refresh_ms));
    let mut r = Reader::new(o, 1272, 1696);
    let mut heading = true;
    let bm = Bookmark::new(o, None);
    let mut cur = r.show(&mut d, bm.start(o), heading, false)?;
    // Default: every page to the end (spreads count twice), then back to the start.
    let script = o.script.clone().unwrap_or_else(|| "f".repeat(2 * o.pages.len()) + &"b".repeat(2 * o.pages.len()));
    let (mut turns, mut misses, t0) = (0usize, 0usize, Instant::now());
    let (mut waited, mut worst) = (0f64, 0f64);
    for c in script.chars() {
        // Reading time: background decodes run as in the flip loop's poll.
        let until = Instant::now() + Duration::from_millis(o.pause_ms);
        while Instant::now() < until {
            r.tick(cur.0, heading);
            std::thread::sleep(Duration::from_millis(50).min(until.saturating_duration_since(Instant::now())));
        }
        let (fwd, target) = match c {
            'f' => (true, r.step(cur, true)),
            'b' => (false, r.step(cur, false)),
            _ => (heading, Some(cur)),
        };
        let Some(target) = target else { continue };
        let before = (r.cache.contains_key(&target.0), target.0);
        let ts = Instant::now();
        cur = r.show(&mut d, target, fwd, c == 'r')?;
        bm.save(o, cur);
        // Time the reader stood waiting for the page, beyond the (simulated) refresh.
        let w = (ts.elapsed().as_secs_f64() * 1000.0 - o.refresh_ms as f64).max(0.0);
        (waited, worst) = (waited + w, worst.max(w));
        heading = fwd;
        turns += 1;
        misses += (!before.0) as usize;
    }
    outln!("sim: {turns} turns, {misses} not already cached, waited {waited:.0}ms (worst {worst:.0}ms), {:.1}s, peakRSS={}KB",
        t0.elapsed().as_secs_f64(), rss_kb());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdout_errors_end_only_on_a_closed_pipe() {
        use std::io::{Error, ErrorKind, Write};
        struct Failing(ErrorKind);
        impl Write for Failing {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(Error::from(self.0))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut buf = Vec::new();
        assert!(out_to(&mut buf, format_args!("{} {}\n", "page", 3)));
        assert_eq!(buf, b"page 3\n");
        assert!(!out_to(&mut Failing(ErrorKind::BrokenPipe), format_args!("x\n")));
        for k in [ErrorKind::StorageFull, ErrorKind::Other] {
            assert!(out_to(&mut Failing(k), format_args!("x\n")), "{k:?} must not end kpw6");
        }
    }

    #[test]
    fn gamma_must_be_finite_and_in_range() {
        let gamma = |v: &str| parse(&["--gamma".into(), v.into()]).map(|o| o.gamma);
        for ok in ["0.2", "0.85", "1", "2.5", "5"] {
            assert_eq!(gamma(ok), Ok(ok.parse().unwrap()), "{ok}");
        }
        for bad in ["nan", "NaN", "inf", "-inf", "-1", "0", "0.1", "5.5", "1e9", "x"] {
            assert!(gamma(bad).is_err(), "{bad} was accepted");
        }
    }

    /// Mean of a gray image.
    fn mean(g: &Gray) -> f64 {
        g.px.iter().map(|&v| v as f64).sum::<f64>() / g.px.len() as f64
    }

    #[test]
    fn wifi_is_named_when_it_is_down() {
        let net = "网络错误（试了 1 次）：picaapi.picacomic.com: io: failed to lookup address";
        let img = "图片下载失败：s3.picacomic.com: timeout";
        for wlan in ["down\n", "dormant", "lowerlayerdown"] {
            assert!(wifi_hint(net, Some(wlan)).is_some() && wifi_hint(img, Some(wlan)).is_some(), "{wlan}");
        }
        // Up (the server's fault, then), not a network error, or not a Kindle.
        assert_eq!(wifi_hint(net, Some("up\n")), None);
        assert_eq!(wifi_hint("服务器错误 400/1004：invalid", Some("down")), None);
        assert_eq!(wifi_hint(net, None), None);
    }

    /// A downloaded page that does not decode is dropped from the cache (downloaded again next
    /// time, not failing for good).
    #[test]
    fn a_held_place_is_not_saved_on_opening() {
        let d = std::env::temp_dir().join(format!("kpw6-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let book = d.join("a.cbz");
        std::fs::write(&book, book::tests::zip(&[("1.png", b"a", false), ("2.png", b"b", false)])).unwrap();
        let state = d.join("progress").to_string_lossy().into_owned();
        let mut o = parse(&[]).unwrap();
        o.files = vec![book.to_string_lossy().into_owned()];
        o.pages = book::open(&o.files).unwrap();
        o.state = Some(state.clone());
        let bm = Bookmark::new(&o, None);
        bm.save(&o, (1, 0));
        // Opened again at its start, held: its place stays where it was.
        o.from_start = true;
        o.hold_place = true;
        let bm = Bookmark::new(&o, None);
        assert_eq!(bm.start(&o), (0, 0));
        bm.save_opened(&o, (0, 0));
        let saved = progress::Progress::new(Path::new(&state), &o.files).load().map(|s| s.0);
        assert_eq!(saved, Some(1));
        // Not held: saved as it opens.
        o.hold_place = false;
        bm.save_opened(&o, (0, 0));
        assert_eq!(progress::Progress::new(Path::new(&state), &o.files).load().map(|s| s.0), Some(0));
    }

    /// 回到 across chapters or books: nothing before a jump from the list; then the place it
    /// left, not offered in that same one; pressed, it goes there and offers the way back; a
    /// failed open puts it back as it was.
    #[test]
    fn going_back_to_another_chapter() {
        let mut cb = ChapterBack::default();
        assert_eq!(cb.offer(3), None);
        cb.jumped(3, (11, 1));
        assert_eq!(cb.offer(7), Some((3, (11, 1))));
        assert_eq!(cb.offer(3), None, "not in the one it goes back to");
        assert_eq!(cb.go(7, (2, 0)), Some((3, (11, 1))));
        assert_eq!(cb.offer(3), Some((7, (2, 0))), "and the way back again");
        // Opening it failed: as before the press.
        cb.undo((3, (11, 1)));
        assert_eq!(cb.offer(7), Some((3, (11, 1))));
        assert_eq!(cb.go(3, (0, 0)), None, "nothing to go to from there");
    }

    /// Opened again at the place it was left by 回到 (`Opts::start_at`), held: it opens there,
    /// and what is saved for it (读完 included) stays until a page is turned.
    #[test]
    fn going_back_opens_at_the_place_and_keeps_what_was_saved() {
        let d = std::env::temp_dir().join(format!("kpw6-start-at-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let book = d.join("a.cbz");
        let files: Vec<(&str, &[u8], bool)> =
            vec![("1.png", b"a", false), ("2.png", b"b", false), ("3.png", b"c", false)];
        std::fs::write(&book, book::tests::zip(&files)).unwrap();
        let state = d.join("progress").to_string_lossy().into_owned();
        let mut o = parse(&[]).unwrap();
        o.files = vec![book.to_string_lossy().into_owned()];
        o.pages = book::open(&o.files).unwrap();
        o.state = Some(state.clone());
        Bookmark::new(&o, None).save(&o, (2, 0));
        o.start_at = Some((1, 0));
        o.hold_place = true;
        let bm = Bookmark::new(&o, None);
        assert_eq!(bm.start(&o), (1, 0));
        bm.save_opened(&o, (1, 0));
        let saved = || progress::Progress::new(Path::new(&state), &o.files).load().map(|s| s.0);
        assert_eq!(saved(), Some(2), "what was saved is kept");
        // A place past the book's end (it changed): where it was saved instead.
        o.start_at = Some((9, 0));
        assert_eq!(Bookmark::new(&o, None).start(&o), (2, 0));
    }

    #[test]
    fn a_cached_page_that_does_not_decode_is_dropped() {
        struct Never;
        impl book::Fetch for Never {
            fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
                Err("offline".into())
            }
        }
        let dir = std::env::temp_dir().join(format!("kpw6-baddecode-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.png");
        ui::write_png(&Gray { w: 8, h: 8, px: vec![255; 64] }, path.to_str().unwrap()).unwrap();
        let o = parse(&[path.to_str().unwrap().to_string()]).unwrap();
        let cache = dir.join("0001.jpg");
        std::fs::write(&cache, b"<html>not an image</html>").unwrap();
        let page = book::Page::Remote(std::sync::Arc::new(book::Remote {
            name: "c/1/0001.jpg".into(),
            url: "http://x/1.jpg".into(),
            cache: cache.clone(),
            fetch: std::sync::Arc::new(Never),
        }));
        assert!(decode_source(&page, &o, &mut Timings::default(), &mut Instant::now()).is_err());
        assert!(!cache.exists(), "the bad page stayed in the cache");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A page read online that failed with Wi-Fi off, shown or made ahead, comes once the
    /// network is back: turned to again, it is downloaded, not failing for the rest of the
    /// chapter.
    #[test]
    fn a_page_that_failed_offline_comes_once_back_online() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        struct Net(Vec<u8>, AtomicBool, AtomicUsize);
        impl book::Fetch for Net {
            fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
                self.2.fetch_add(1, Ordering::SeqCst);
                if self.1.load(Ordering::SeqCst) {
                    Ok(self.0.clone())
                } else {
                    Err("图片下载失败：network is unreachable".into())
                }
            }
        }
        let dir = std::env::temp_dir().join(format!("kpw6-offline-page-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.png");
        ui::write_png(&Gray { w: 64, h: 96, px: vec![255; 64 * 96] }, path.to_str().unwrap()).unwrap();
        let net = std::sync::Arc::new(Net(std::fs::read(&path).unwrap(), AtomicBool::new(false), AtomicUsize::new(0)));
        let mut o = parse(&[path.to_str().unwrap().to_string()]).unwrap();
        o.pages = (0..3)
            .map(|i| {
                book::Page::Remote(std::sync::Arc::new(book::Remote {
                    name: format!("c/1/{i:04}.png"),
                    url: format!("http://x/{i}.png"),
                    cache: dir.join(format!("{i:04}.png")),
                    fetch: net.clone(),
                }))
            })
            .collect();
        let mut r = Reader::new(&o, 1272, 1696);
        let d = &mut NullScreen(Duration::ZERO);
        // Offline: the first page fails; tried again while still offline it fails again.
        assert!(r.show(d, (0, 0), true, false).is_err());
        assert!(r.show(d, (0, 0), true, true).is_err());
        // Back online: tried again, it comes.
        net.1.store(true, Ordering::SeqCst);
        assert_eq!(r.show(d, (0, 0), true, true).unwrap(), (0, 0));
        // Showing it started making the next pages ahead, still online. Let that finish, then
        // forget them (from memory and from the cache on disk), so making them ahead again has to
        // download them. Joined, not waited for by the clock: under emulation (armv7 in qemu) a
        // wait can be too short, and a page made ahead online would leave nothing to fail below.
        for (_, _, j) in r.jobs.drain(..) {
            let _ = j.join();
        }
        for i in 1..3 {
            r.cache.remove(&i);
            let _ = std::fs::remove_file(dir.join(format!("{i:04}.png")));
        }
        // Offline again while the next pages are made ahead: they fail in the background.
        net.1.store(false, Ordering::SeqCst);
        let before = net.2.load(Ordering::SeqCst);
        assert!(r.tick(0, true), "nothing to make ahead");
        for (_, _, j) in r.jobs.drain(..) {
            assert!(j.join().unwrap().is_err(), "made ahead with the network down");
        }
        assert!(net.2.load(Ordering::SeqCst) > before, "nothing was made ahead");
        // Back online: turning to them shows them, with no error page first.
        net.1.store(true, Ordering::SeqCst);
        assert_eq!(r.show(d, (1, 0), true, false).unwrap(), (1, 0));
        assert_eq!(r.show(d, (2, 0), true, false).unwrap(), (2, 0));
        // Kept: the next start of the chapter reads them from the cache.
        assert!((0..3).all(|i| dir.join(format!("{i:04}.png")).exists()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A page read online that was cut short on disk and shown that way with Wi-Fi off (its
    /// missing rows gray): once the network is back, turned back to, it is downloaded whole and
    /// shown whole, not kept as it was.
    #[test]
    fn a_cut_short_page_shown_offline_is_shown_whole_once_back_online() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        struct Net(Vec<u8>, AtomicBool, AtomicUsize);
        impl book::Fetch for Net {
            fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
                self.2.fetch_add(1, Ordering::SeqCst);
                if self.1.load(Ordering::SeqCst) {
                    Ok(self.0.clone())
                } else {
                    Err("图片下载失败：network is unreachable".into())
                }
            }
        }
        let dir = std::env::temp_dir().join(format!("kpw6-cut-page-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let jpg = include_bytes!("../testdata/jpeg/gray.jpg").to_vec();
        let net = std::sync::Arc::new(Net(jpg.clone(), AtomicBool::new(false), AtomicUsize::new(0)));
        let cut = dir.join("0000.jpg");
        std::fs::write(&cut, &jpg[..jpg.len() * 3 / 5]).unwrap();
        let other = dir.join("p.png");
        ui::write_png(&Gray { w: 64, h: 96, px: vec![255; 64 * 96] }, other.to_str().unwrap()).unwrap();
        let mut o = parse(&[other.to_str().unwrap().to_string()]).unwrap();
        let remote = book::Page::Remote(std::sync::Arc::new(book::Remote {
            name: "c/1/0000.jpg".into(),
            url: "http://x/0.jpg".into(),
            cache: cut.clone(),
            fetch: net.clone(),
        }));
        o.pages = vec![remote, book::Page::File(other.clone())];
        let whole = {
            let w = dir.join("whole.jpg");
            std::fs::write(&w, &jpg).unwrap();
            prepare(&book::Page::File(w), 1272, 1696, &o, &mut Timings::default()).unwrap()
        };
        let mut r = Reader::new(&o, 1272, 1696);
        // No wait counted in time: a slow machine (armv7 under emulation) takes longer than any
        // short wait just to make the pages.
        r.retry = Duration::from_secs(3600);
        let d = &mut NullScreen(Duration::ZERO);
        // Offline: the cut-short copy is what there is, and it shows.
        assert_eq!(r.show(d, (0, 0), true, false).unwrap(), (0, 0));
        assert!(r.cache[&0].screens[0].unpack().px != whole[0].px, "the cut-short copy decoded whole");
        // Turned back to at once, still offline: shown as it was, with no download tried.
        let tries = net.2.load(Ordering::SeqCst);
        assert_eq!(r.show(d, (1, 0), true, false).unwrap(), (1, 0));
        assert_eq!(r.show(d, (0, 0), false, false).unwrap(), (0, 0));
        assert_eq!(net.2.load(Ordering::SeqCst), tries);
        // Back online, a while later; on to the next page and back again: the page comes whole.
        r.retry = Duration::ZERO;
        net.1.store(true, Ordering::SeqCst);
        assert_eq!(r.show(d, (1, 0), true, false).unwrap(), (1, 0));
        for _ in 0..500 {
            r.tick(1, true);
            if r.jobs.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(r.show(d, (0, 0), false, false).unwrap(), (0, 0));
        assert!(book::cached_whole(&cut), "not downloaded again");
        assert!(r.cache[&0].screens[0].unpack().px == whole[0].px, "shown as it was, cut short");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pages_of_odd_sizes_come_out_on_screen() {
        // A page one pixel across, a line, a sliver of a spread, a strip one pixel wide or with
        // a single pixel of ink: whatever the settings, each comes out as a picture that fits
        // the screen, and pressing on it zooms or says why not, never a crash.
        let dir = std::env::temp_dir().join(format!("kpw6-odd-sizes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (w, h) = (1272, 1696);
        let sizes = [(1, 1), (2, 1), (1, 2), (3, 2), (2, 3), (1, 4000), (4000, 1), (200, 4000), (4000, 200), (201, 2)];
        let fills: [fn(usize, usize, usize) -> u8; 3] = [
            |_, _, _| 255,
            |i, _, _| (i.wrapping_mul(2654435761) >> 7) as u8,
            |i, pw, ph| if i == (ph / 2) * pw + pw / 2 { 0 } else { 255 },
        ];
        let settings: [&[&str]; 5] = [
            &[],
            &["--no-crop", "--no-levels"],
            &["--rotate-spreads", "--sharpen", "0"],
            &["--no-strip", "--ltr"],
            &["--dither", "none", "--no-crop", "--no-split"],
        ];
        let mut zoomed = 0;
        for (pw, ph) in sizes {
            for (k, fill) in fills.iter().enumerate() {
                let path = dir.join(format!("{pw}x{ph}-{k}.png"));
                let px = (0..pw * ph).map(|i| fill(i, pw, ph)).collect();
                ui::write_png(&Gray { w: pw, h: ph, px }, path.to_str().unwrap()).unwrap();
                for extra in settings {
                    let mut args = vec![path.to_str().unwrap().to_string()];
                    args.extend(extra.iter().map(|s| s.to_string()));
                    let o = parse(&args).unwrap();
                    let at = format!("{pw}x{ph} fill {k} {extra:?}");
                    let pages =
                        prepare(&o.pages[0], w, h, &o, &mut Timings::default()).unwrap_or_else(|e| panic!("{at}: {e}"));
                    assert!(!pages.is_empty(), "{at}: no pages");
                    for g in &pages {
                        assert!(g.w >= 1 && g.h >= 1 && g.w <= w && g.h <= h, "{at}: {}x{}", g.w, g.h);
                        assert_eq!(g.px.len(), g.w * g.h, "{at}");
                    }
                    for part in 0..pages.len() {
                        if let Ok(mut z) = Zoom::new(&o, 0, part, 0.5, 0.5, w, h, None) {
                            zoomed += 1;
                            z.pan(1.0, -1.0, w, h);
                            let g = z.render(w, h, &o);
                            assert!(g.w >= 1 && g.h >= 1 && g.w <= w && g.h <= h, "{at} zoom: {}x{}", g.w, g.h);
                        }
                    }
                }
            }
        }
        assert!(zoomed > 0, "no page zoomed at all");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The reader's way of using memory, alone: worker threads that use mid-size scratch
    /// buffers and hand back a big result with small things that live on, freed later on the
    /// reader's thread, a few kept at a time. Memory must level off. With musl's own allocator
    /// it grew without end (the Kindle build reached 160 MB over 3000 page turns and kept
    /// climbing); with mimalloc, as with glibc, it levels off: past 3000 rounds, 1000 more add
    /// less than 6 MB (under 1.2 MB in 24 runs on a machine busy with eleven others; a leak of 7
    /// KB a round fails it). Measured in a process of its own (`memory_churn_child`), since other
    /// tests share this one.
    #[test]
    fn memory_levels_off_under_the_readers_way_of_using_it() {
        let (grew, text) = memory_grew_in_child("tests::memory_churn_child");
        assert!(grew < 6 << 10, "memory grew by {grew} KB over 1000 rounds after 3000\n{text}");
    }

    /// Bytes Rust holds in the allocator now (counted on the Kindle build only).
    #[cfg(target_env = "musl")]
    pub(crate) static LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// mimalloc, counting the bytes it holds for Rust in LIVE: under qemu-arm, where the armv7
    /// tests run, the process's resident size grows by about 28 KB for every thread ever started
    /// (qemu's own), and what mimalloc has taken from the system grows in steps of megabytes, so
    /// neither tells whether memory piles up.
    #[cfg(target_env = "musl")]
    pub(crate) struct Counting(pub mimalloc::MiMalloc);

    #[cfg(target_env = "musl")]
    // SAFETY: every call is passed on to mimalloc unchanged; only a counter is kept beside it.
    unsafe impl std::alloc::GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: std::alloc::Layout) -> *mut u8 {
            // SAFETY: as GlobalAlloc::alloc.
            let p = unsafe { self.0.alloc(l) };
            if !p.is_null() {
                LIVE.fetch_add(l.size(), std::sync::atomic::Ordering::Relaxed);
            }
            p
        }

        unsafe fn alloc_zeroed(&self, l: std::alloc::Layout) -> *mut u8 {
            // SAFETY: as GlobalAlloc::alloc_zeroed.
            let p = unsafe { self.0.alloc_zeroed(l) };
            if !p.is_null() {
                LIVE.fetch_add(l.size(), std::sync::atomic::Ordering::Relaxed);
            }
            p
        }

        unsafe fn dealloc(&self, p: *mut u8, l: std::alloc::Layout) {
            // SAFETY: as GlobalAlloc::dealloc.
            unsafe { self.0.dealloc(p, l) };
            LIVE.fetch_sub(l.size(), std::sync::atomic::Ordering::Relaxed);
        }

        unsafe fn realloc(&self, p: *mut u8, l: std::alloc::Layout, size: usize) -> *mut u8 {
            // SAFETY: as GlobalAlloc::realloc.
            let q = unsafe { self.0.realloc(p, l, size) };
            if !q.is_null() {
                LIVE.fetch_add(size, std::sync::atomic::Ordering::Relaxed);
                LIVE.fetch_sub(l.size(), std::sync::atomic::Ordering::Relaxed);
            }
            q
        }
    }

    /// Runs ignored test `name` alone in a process of its own and reads what it printed as
    /// "memory grew KB N": N, and all it printed.
    ///
    /// On the host the child measures its resident size, under glibc's malloc. That gives each
    /// thread an arena of its own (up to 8 a core), and every cover thread that lands on a new
    /// one adds its pages to the resident size for good: on a 4-core CI runner that alone came
    /// to 9 MB over the test's 8 (Dec 25), with nothing kept. One arena
    /// (MALLOC_ARENA_MAX=1) leaves what the program holds; the Kindle build uses mimalloc, and
    /// the musl child counts live bytes instead.
    pub(crate) fn memory_grew_in_child(name: &str) -> (usize, String) {
        let exe = std::env::current_exe().unwrap();
        let args = ["--exact", name, "--ignored", "--nocapture", "--test-threads=1"];
        let run = |cmd: &mut std::process::Command| cmd.env("MALLOC_ARENA_MAX", "1").output();
        let out = match run(std::process::Command::new(&exe).args(args)) {
            Ok(o) => o,
            // An armv7 test binary run under qemu-arm with no binfmt handler: its child is
            // started the same way.
            Err(e) if e.raw_os_error() == Some(libc::ENOEXEC) => {
                run(std::process::Command::new("qemu-arm").arg(&exe).args(args)).unwrap()
            }
            Err(e) => panic!("{}: {e}", exe.display()),
        };
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let grew: usize = text
            .lines()
            .find_map(|l| l.strip_prefix("memory grew KB "))
            .unwrap_or_else(|| panic!("no reading from {name}: {text}{}", String::from_utf8_lossy(&out.stderr)))
            .trim()
            .parse()
            .unwrap();
        (grew, text)
    }

    /// On the Kindle build C's malloc (libjpeg-turbo, libwebp, FBInk) goes to mimalloc too, not
    /// to musl's allocator, under which memory crept up over a long session.
    #[cfg(target_env = "musl")]
    #[test]
    fn c_allocations_go_to_mimalloc() {
        unsafe extern "C" {
            fn mi_is_in_heap_region(p: *const libc::c_void) -> bool;
        }
        for n in [16usize, 4096, 100_000, 3 << 20] {
            // SAFETY: allocated, asked about and freed once; never read or written.
            unsafe {
                let p = libc::malloc(n);
                assert!(!p.is_null());
                assert!(mi_is_in_heap_region(p), "malloc({n}) is not mimalloc's");
                libc::free(p);
            }
        }
    }

    /// The measurement for the test above, run alone in its own process.
    #[test]
    #[ignore = "run by memory_levels_off_under_the_readers_way_of_using_it, in a process of its own"]
    fn memory_churn_child() {
        use std::sync::mpsc;
        fn rss_kb() -> usize {
            std::fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|s| s.lines().find(|l| l.starts_with("VmRSS"))?.split_whitespace().nth(1)?.parse().ok())
                .unwrap_or(0)
        }
        fn work(s: u64) -> (Vec<u8>, Vec<u32>, String) {
            let mut tmp = Vec::new();
            for k in 0..20 {
                tmp.push(vec![k as u8; 1024 + ((s >> (k % 40)) as usize % 30_000)]);
                if k % 3 == 0 {
                    tmp.remove(0);
                }
            }
            (vec![1u8; 250_000 + (s as usize % 50_000)], vec![7u32; 4 + (s as usize % 3000)], format!("page {s}"))
        }
        let (done_tx, done) = mpsc::channel();
        let workers: Vec<mpsc::Sender<u64>> = (0..2)
            .map(|_| {
                let (tx, rx) = mpsc::channel::<u64>();
                let done_tx = done_tx.clone();
                std::thread::spawn(move || {
                    for s in rx {
                        if done_tx.send(work(s)).is_err() {
                            return;
                        }
                    }
                });
                tx
            })
            .collect();
        let mut cache = std::collections::VecDeque::new();
        let mut seed = 1u64;
        // The middle reading over the second half of a run: a moment's dip or peak (seen under
        // load, a MB or two either way) does not move it.
        let mut rounds = |n: usize| -> usize {
            let mut seen = Vec::with_capacity(n / 2 + 1);
            for i in 0..n {
                for w in &workers {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    w.send(seed).unwrap();
                }
                for _ in 0..workers.len() {
                    cache.push_back(done.recv().unwrap());
                }
                while cache.len() > 6 {
                    cache.pop_front();
                }
                if 2 * i >= n {
                    seen.push(rss_kb());
                }
            }
            seen.sort_unstable();
            seen[seen.len() / 2]
        };
        // Past the start, then two stretches alike, compared. How long memory takes to settle
        // depends on how the threads happen to run: on a machine busy with other tests it still
        // crept up by a few MB, more slowly each time, until about the 2000th round (and once
        // past 8 MB from round 1000 to 3000); musl's own allocator grew by some 12 MB every
        // 1000 rounds for good.
        rounds(2000);
        let before = rounds(1000);
        let after = rounds(1000);
        outln!("memory from KB {before}");
        outln!("memory grew KB {}", after.saturating_sub(before));
    }

    /// While the reader waits for a touch it makes the pages around the one shown: two ahead the
    /// way it is going and one behind. So a tap either way finds its page made, with no need to
    /// start on touch-down (which could not tell the way anyway), and turning round costs nothing.
    /// Pages outside that window are let go.
    /// Left on a page, the reader goes quiet once the pages around it are made: tick says there
    /// is nothing to wait for, again and again, so flip_loop sleeps until a tap. Checked on a
    /// long strip (made a chunk at a time) at its start, in its middle and at its end either way,
    /// and on the book's last page; a page next to it that cannot be made does not keep it busy
    /// either.
    #[test]
    fn a_reader_left_on_a_page_goes_quiet() {
        let dir = std::env::temp_dir().join(format!("kpw6-quiet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let page = |name: &str, w: usize, h: usize| {
            let p = dir.join(name);
            let px = (0..w * h).map(|k| ((k * 7 + k / w) % 251) as u8).collect();
            ui::write_png(&Gray { w, h, px }, p.to_str().unwrap()).unwrap();
            p.to_string_lossy().into_owned()
        };
        let broken = dir.join("3.png");
        std::fs::write(&broken, b"\x89PNG\r\n\x1a\n not a picture").unwrap();
        let files = [
            page("0.png", 300, 400),
            page("1.png", 300, 6000),
            page("2.png", 300, 400),
            broken.to_string_lossy().into_owned(),
        ];
        let o = parse(&files).unwrap();
        let mut r = Reader::new(&o, 1272, 1696);
        let d = &mut NullScreen(Duration::ZERO);
        let quiet = |r: &mut Reader, cur: usize, fwd: bool| {
            let t0 = Instant::now();
            while r.tick(cur, fwd) {
                assert!(t0.elapsed() < Duration::from_secs(60), "still busy on file {cur}");
                std::thread::sleep(Duration::from_millis(5));
            }
            for _ in 0..30 {
                assert!(!r.tick(cur, fwd) && r.jobs.is_empty(), "busy again on file {cur}");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        let mut at = r.show(d, (1, 0), true, false).unwrap();
        quiet(&mut r, 1, true);
        let screens = r.cache[&1].total;
        assert!(screens > 4, "not a long strip: {screens} screens");
        for k in [screens / 2, screens - 1] {
            at = r.show(d, (1, k), true, false).unwrap();
            quiet(&mut r, 1, true);
        }
        r.show(d, (1, at.1 - 1), false, false).unwrap();
        quiet(&mut r, 1, false);
        // The last page, the one before it not a picture.
        r.show(d, (2, 0), true, false).unwrap();
        quiet(&mut r, 2, true);
        assert!(r.show(d, (3, 0), true, false).is_err());
        quiet(&mut r, 2, true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_pages_either_side_are_made_before_the_next_tap() {
        let dir = std::env::temp_dir().join(format!("kpw6-ahead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut args = vec!["--no-crop".to_string()];
        for i in 0..7 {
            let p = dir.join(format!("{i}.png"));
            let px = (0..64 * 96).map(|k| ((k * (i + 1)) % 251) as u8).collect();
            ui::write_png(&Gray { w: 64, h: 96, px }, p.to_str().unwrap()).unwrap();
            args.insert(i, p.to_string_lossy().into_owned());
        }
        let o = parse(&args).unwrap();
        let (w, h) = (1272, 1696);
        let mut r = Reader::new(&o, w, h);
        let d = &mut NullScreen(Duration::ZERO);
        // Idle until the window is all made, as flip_loop polls between touches.
        let idle = |r: &mut Reader, cur: usize, fwd: bool| {
            let t0 = Instant::now();
            while r.tick(cur, fwd) {
                assert!(t0.elapsed() < Duration::from_secs(60), "made ahead for a minute");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let kept = |r: &Reader| {
            let mut k: Vec<usize> = r.cache.keys().copied().collect();
            k.sort();
            k
        };
        r.show(d, (2, 0), true, false).unwrap();
        idle(&mut r, 2, true);
        assert_eq!(kept(&r), [1, 2, 3, 4]);
        // Forward twice, quickly: both made already.
        assert_eq!(r.get(3, 0).unwrap(), "cache");
        r.show(d, (3, 0), true, false).unwrap();
        assert_eq!(r.get(4, 0).unwrap(), "cache");
        r.show(d, (4, 0), true, false).unwrap();
        idle(&mut r, 4, true);
        assert_eq!(kept(&r), [3, 4, 5, 6]);
        // Turning round: the page behind is made, and the window turns with the reader.
        assert_eq!(r.get(3, 0).unwrap(), "cache");
        r.show(d, (3, 0), false, false).unwrap();
        idle(&mut r, 3, false);
        assert_eq!(kept(&r), [1, 2, 3, 4]);
        assert_eq!(r.get(2, 0).unwrap(), "cache");
        r.show(d, (2, 0), false, false).unwrap();
        assert_eq!(r.get(1, 0).unwrap(), "cache");
        // And forward again from there: the one ahead was kept.
        r.show(d, (1, 0), false, false).unwrap();
        idle(&mut r, 1, false);
        assert_eq!(kept(&r), [0, 1, 2]);
        assert_eq!(r.get(2, 0).unwrap(), "cache");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_page_made_ahead_with_old_settings_is_not_shown() {
        // The only test that touches the page made ahead (a process-wide slot).
        let dir = std::env::temp_dir().join(format!("kpw6-warm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.png");
        let px = (0..64 * 96).map(|i| (i % 64 * 4) as u8).collect();
        ui::write_png(&Gray { w: 64, h: 96, px }, path.to_str().unwrap()).unwrap();
        let args = |extra: &[&str]| {
            let mut a = vec![path.to_str().unwrap().to_string(), "--no-crop".into()];
            a.extend(extra.iter().map(|s| s.to_string()));
            parse(&a).unwrap()
        };
        let (w, h) = (1272, 1696);
        let (old, new) = (args(&[]), args(&["--gamma", "1.5"]));
        // Made ahead and wanted with the same settings: used as it is.
        let gen = warm_reset();
        warm(&old.pages[0], w, h, &old, gen);
        let mut r = Reader::new(&old, w, h);
        assert_eq!(r.get(0, 0).unwrap(), "warm");
        // Made ahead, then the settings change (a new reader starts a new generation): made
        // again with the new ones, not shown as made before.
        let gen = warm_reset();
        warm(&old.pages[0], w, h, &old, gen);
        warm_reset();
        let mut r = Reader::new(&new, w, h);
        assert_eq!(r.get(0, 0).unwrap(), "cold");
        let fresh = prepare(&new.pages[0], w, h, &new, &mut Timings::default()).unwrap();
        let stale = prepare(&old.pages[0], w, h, &old, &mut Timings::default()).unwrap();
        assert!(stale[0].px != fresh[0].px, "the settings change nothing on this page");
        assert!(r.cache[&0].screens[0].unpack().px == fresh[0].px, "shown with the old settings");
        // Finished after its generation ended (a slow decode): not kept for anyone.
        let gen = warm_reset();
        warm_reset();
        warm(&old.pages[0], w, h, &old, gen);
        assert_eq!(Reader::new(&old, w, h).get(0, 0).unwrap(), "cold");
        // A long strip made ahead: its first chunk, packed, with its plan. Opened on its first
        // screen it needs no decoding; turned back into (its last screen), the chunk holding
        // that is made then.
        let strip = dir.join("strip.jpg");
        std::fs::copy(format!("{}/testdata/jpeg/strip420.jpg", env!("CARGO_MANIFEST_DIR")), &strip).unwrap();
        let o = parse(&[strip.to_str().unwrap().to_string()]).unwrap();
        let all = prepare(&o.pages[0], w, h, &o, &mut Timings::default()).unwrap();
        assert!(all.len() > STRIP_CHUNK);
        let gen = warm_reset();
        warm(&o.pages[0], w, h, &o, gen);
        {
            let slot = WARM.lock().unwrap();
            let (_, m) = slot.as_ref().expect("a long strip not made ahead");
            assert!(m.first == 0 && m.screens.len() == STRIP_CHUNK && m.total == all.len() && m.plan.is_some());
        }
        let mut r = Reader::new(&o, w, h);
        let d = &mut NullScreen(Duration::ZERO);
        assert_eq!(r.get(0, 0).unwrap(), "warm");
        assert_eq!(r.show(d, (0, 0), true, false).unwrap(), (0, 0));
        assert!(r.cache[&0].get(0).unwrap().unpack().px == all[0].px);
        let gen = warm_reset();
        warm(&o.pages[0], w, h, &o, gen);
        let mut r = Reader::new(&o, w, h);
        assert_eq!(r.get(0, usize::MAX).unwrap(), "cold");
        let last = r.show(d, (0, usize::MAX), false, false).unwrap();
        assert_eq!(last, (0, all.len() - 1));
        assert!(r.cache[&0].get(last.1).unwrap().unpack().px == all[last.1].px);
        warm_reset();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_downloaded_page_that_does_not_decode_is_downloaded_again_when_tried_again() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        struct Net(Vec<u8>, AtomicUsize);
        impl book::Fetch for Net {
            fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
                self.1.fetch_add(1, Ordering::SeqCst);
                Ok(self.0.clone())
            }
        }
        let dir = std::env::temp_dir().join(format!("kpw6-redownload-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("good.png");
        let px = (0..64 * 96).map(|i| (i * 7 % 251) as u8).collect();
        ui::write_png(&Gray { w: 64, h: 96, px }, src.to_str().unwrap()).unwrap();
        let png = std::fs::read(&src).unwrap();
        // On disk from an earlier download: whole by its start and end (PNG signature, IEND),
        // but its image data is garbage (a server that sent a broken picture once).
        let cache = dir.join("0000.png");
        let mut broken = png.clone();
        let mid = broken.len() / 2;
        broken[mid - 40..mid + 40].fill(0x55);
        std::fs::write(&cache, &broken).unwrap();
        assert!(book::cached_whole(&cache), "the broken copy should look whole");
        let net = std::sync::Arc::new(Net(png.clone(), AtomicUsize::new(0)));
        let mut o = parse(&[src.to_str().unwrap().to_string()]).unwrap();
        o.pages = vec![book::Page::Remote(std::sync::Arc::new(book::Remote {
            name: "c/1/0000.png".into(),
            url: "http://x/0.png".into(),
            cache: cache.clone(),
            fetch: net.clone(),
        }))];
        let mut r = Reader::new(&o, 1272, 1696);
        let d = &mut NullScreen(Duration::ZERO);
        // Shown: it does not decode (its error page), and the broken copy goes.
        assert!(r.show(d, (0, 0), true, false).is_err());
        assert!(!cache.exists(), "the broken copy was kept");
        assert_eq!(net.1.load(Ordering::SeqCst), 0);
        // Turned to again (the retry after an error page): downloaded once more, and shown.
        let failed = Some(Failed::record(None, (0, 0), true));
        let target = target_after(&r, (0, 0), failed, true).unwrap();
        assert_eq!(r.show(d, target, true, true).unwrap(), (0, 0));
        assert_eq!(net.1.load(Ordering::SeqCst), 1);
        assert_eq!(std::fs::read(&cache).unwrap(), png);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A page whose data ends early inside (a piece missing, so its end marker is there and it
    /// looks whole) shows gray from there on. It is downloaded again once, kept or just
    /// downloaded; with no network it is shown as it is, and if the server's own copy is like
    /// that it is shown without being downloaded again on every view.
    /// The reader turning to a page it has to download holds background downloads back while it
    /// does (they start no new page; see book::give_way), and lets them go once it is in. A page
    /// already downloaded needs no such wait.
    #[test]
    fn a_page_downloaded_to_be_shown_holds_background_downloads_back() {
        use std::sync::{Arc, Mutex};
        struct Net(Mutex<Vec<usize>>);
        impl book::Fetch for Net {
            fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
                self.0.lock().unwrap().push(book::readers_waiting());
                Ok(include_bytes!("../testdata/jpeg/huff.jpg").to_vec())
            }
        }
        let dir = std::env::temp_dir().join(format!("kpw6-give-way-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("p.jpg");
        std::fs::write(&f, include_bytes!("../testdata/jpeg/huff.jpg")).unwrap();
        let mut o = parse(&[f.to_str().unwrap().to_string()]).unwrap();
        let net = Arc::new(Net(Mutex::new(Vec::new())));
        o.pages = (0..2)
            .map(|i| {
                book::Page::Remote(Arc::new(book::Remote {
                    name: format!("c/1/{i}.jpg"),
                    url: format!("http://x/{i}.jpg"),
                    cache: dir.join(format!("{i}.jpg")),
                    fetch: net.clone(),
                }))
            })
            .collect();
        let mut r = Reader::new(&o, 1272, 1696);
        assert!(r.needs_download(0));
        assert_eq!(r.get(0, 0).unwrap(), "cold");
        let seen = net.0.lock().unwrap().clone();
        assert!(seen.len() == 1 && seen[0] >= 1, "downloaded with no hold on background downloads: {seen:?}");
        // Downloaded already (on disk, not yet made): nothing to wait for.
        let Some(book::Page::Remote(p1)) = o.pages.get(1) else { unreachable!() };
        p1.ensure_cached().unwrap();
        assert!(!r.needs_download(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_kept_page_missing_a_piece_is_downloaded_again_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};
        struct Net(Mutex<Result<Vec<u8>, String>>, AtomicUsize);
        impl book::Fetch for Net {
            fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
                self.1.fetch_add(1, Ordering::SeqCst);
                self.0.lock().unwrap().clone()
            }
        }
        let dir = std::env::temp_dir().join(format!("kpw6-short-page-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let good = include_bytes!("../testdata/jpeg/huff.jpg").to_vec();
        let mut short = good[..good.len() * 4 / 5].to_vec();
        short.extend_from_slice(&[0xFF, 0xD9]);
        let (w, h) = (1272, 1696);
        let made = |bytes: &[u8], name: &str| {
            let f = dir.join(name);
            std::fs::write(&f, bytes).unwrap();
            let o = parse(&[f.to_str().unwrap().to_string()]).unwrap();
            prepare(&o.pages[0], w, h, &o, &mut Timings::default()).unwrap()
        };
        let (whole, gray) = (made(&good, "good.jpg"), made(&short, "short.jpg"));
        assert!(whole[0].px != gray[0].px, "the missing piece changes nothing");
        let o = parse(&[dir.join("good.jpg").to_str().unwrap().to_string()]).unwrap();
        let net = Arc::new(Net(Mutex::new(Ok(good.clone())), AtomicUsize::new(0)));
        let page = |name: &str| {
            book::Page::Remote(Arc::new(book::Remote {
                name: format!("c/1/{name}"),
                url: format!("http://x/{name}"),
                cache: dir.join(name),
                fetch: net.clone(),
            }))
        };
        let show = |p: &book::Page| prepare(p, w, h, &o, &mut Timings::default()).unwrap();
        let hits = || net.1.load(Ordering::SeqCst);
        let reply = |r: Result<Vec<u8>, String>| *net.0.lock().unwrap() = r;

        // Kept, missing a piece: downloaded again, and shown whole.
        std::fs::write(dir.join("0001.jpg"), &short).unwrap();
        assert!(book::cached_whole(&dir.join("0001.jpg")), "the short copy should look whole");
        assert!(show(&page("0001.jpg"))[0].px == whole[0].px);
        assert_eq!(hits(), 1);
        assert_eq!(std::fs::read(dir.join("0001.jpg")).unwrap(), good);

        // No network: shown as it is, and kept; the next view tries again.
        reply(Err("network is unreachable".into()));
        std::fs::write(dir.join("0002.jpg"), &short).unwrap();
        assert!(show(&page("0002.jpg"))[0].px == gray[0].px);
        assert_eq!(hits(), 2);
        assert_eq!(std::fs::read(dir.join("0002.jpg")).unwrap(), short);
        reply(Ok(good.clone()));
        assert!(show(&page("0002.jpg"))[0].px == whole[0].px);
        assert_eq!(hits(), 3);

        // The server sends it broken: downloaded, at once again, then shown as it is, and not
        // downloaded again when it is next made from the kept copy.
        reply(Ok(short.clone()));
        assert!(show(&page("0003.jpg"))[0].px == gray[0].px);
        assert_eq!(hits(), 5);
        assert!(show(&page("0003.jpg"))[0].px == gray[0].px);
        assert_eq!(hits(), 5, "downloaded again on every view");
        // Kept before this run: downloaded again once, then shown as it is.
        std::fs::write(dir.join("0004.jpg"), &short).unwrap();
        assert!(show(&page("0004.jpg"))[0].px == gray[0].px);
        assert!(show(&page("0004.jpg"))[0].px == gray[0].px);
        assert_eq!(hits(), 6);
        // Just downloaded short, a moment's glitch: the second download is whole.
        *net.0.lock().unwrap() = Ok(short.clone());
        let p = page("0005.jpg");
        let book::Page::Remote(r) = &p else { unreachable!() };
        assert_eq!(r.read_noting().unwrap(), (short.clone(), book::Got::Downloaded));
        std::fs::remove_file(dir.join("0005.jpg")).unwrap();
        struct Glitch(AtomicUsize, Vec<u8>, Vec<u8>);
        impl book::Fetch for Glitch {
            fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
                Ok(if self.0.fetch_add(1, Ordering::SeqCst) == 0 { self.1.clone() } else { self.2.clone() })
            }
        }
        let glitch = Arc::new(Glitch(AtomicUsize::new(0), short.clone(), good.clone()));
        let p = book::Page::Remote(Arc::new(book::Remote {
            name: "c/1/0006.jpg".into(),
            url: "http://x/0006.jpg".into(),
            cache: dir.join("0006.jpg"),
            fetch: glitch.clone(),
        }));
        assert!(show(&p)[0].px == whole[0].px);
        assert_eq!(glitch.0.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A long strip `w` wide and `h` tall: panels 360 rows tall (grays from `lo` to 199) with
    /// 40-row gutters of `paper`.
    /// 设置里“页码”开着：每页右下角一个小白框写着第几页（本书或这一话的第几个文件 / 共几个），
    /// 关着（默认）什么都不加。
    #[test]
    fn the_page_number_is_shown_in_a_corner_when_asked() {
        let dir = std::env::temp_dir().join(format!("kpw6-pagenum-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Pages all mid gray, so the white box and its black text stand out.
        let files: Vec<String> = (1..=3)
            .map(|i| {
                let f = dir.join(format!("{i:02}.png"));
                ui::write_png(&Gray { w: 600, h: 800, px: vec![128; 600 * 800] }, f.to_str().unwrap()).unwrap();
                f.to_str().unwrap().to_string()
            })
            .collect();
        struct Seen(Gray);
        impl Screen for Seen {
            fn present(&mut self, g: &Gray, _: u8, _: bool, _: bool) -> Result<f64, String> {
                self.0 = g.clone();
                Ok(0.0)
            }
        }
        let corner = |g: &Gray| {
            let (mut white, mut black) = (0, 0);
            for y in g.h - 60..g.h {
                for x in g.w - 160..g.w {
                    let v = g.px[y * g.w + x];
                    white += (v > 240) as usize;
                    black += (v < 40) as usize;
                }
            }
            (white, black)
        };
        let mut args = files.clone();
        args.extend(["--no-crop".to_string(), "--dither".into(), "none".into()]);
        let off = parse(&args).unwrap();
        assert!(!off.page_number, "off unless asked");
        let d = &mut Seen(Gray { w: 0, h: 0, px: Vec::new() });
        Reader::new(&off, 1272, 1696).show(d, (1, 0), true, false).unwrap();
        assert_eq!(corner(&d.0), (0, 0), "nothing drawn with it off");
        args.push("--page-number".into());
        let on = parse(&args).unwrap();
        let mut r = Reader::new(&on, 1272, 1696);
        r.show(d, (1, 0), true, false).unwrap();
        let (white, black) = corner(&d.0);
        assert!(white > 1000 && black > 50, "box {white} white, {black} black");
        // The page itself is not changed elsewhere.
        assert!(d.0.px[..d.0.w * (d.0.h - 100)].iter().all(|&v| v == d.0.px[0]));
        assert_eq!(page_label(1, 3), "2/3");
        // The setting reaches the reader.
        let mut o = parse(&files).unwrap();
        let mut s = settings::Settings::load(&dir);
        let i = settings::ITEMS.iter().position(|i| i.key == "pagenum").expect("a 页码 setting");
        while s.value("pagenum") != "on" {
            s.cycle(i).unwrap();
        }
        s.apply(&mut o);
        assert!(o.page_number);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 反色: at display time only, the page dark and the screen around it too, its page number
    /// with it; the pages made (and the files on disk) as they were, so switching back shows
    /// them again without making them again. Off unless asked; the setting reaches the reader.
    #[test]
    fn inverted_reading_is_done_at_display_time() {
        let dir = std::env::temp_dir().join(format!("kpw6-invert-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let files: Vec<String> = (1..=3)
            .map(|i| {
                let f = dir.join(format!("{i:02}.png"));
                ui::write_png(&Gray { w: 600, h: 800, px: vec![64; 600 * 800] }, f.to_str().unwrap()).unwrap();
                f.to_str().unwrap().to_string()
            })
            .collect();
        struct Seen(Gray, u8);
        impl Screen for Seen {
            fn present(&mut self, g: &Gray, _: u8, _: bool, _: bool) -> Result<f64, String> {
                (self.0, self.1) = (g.clone(), 255);
                Ok(0.0)
            }
            fn present_on(&mut self, g: &Gray, bg: u8, _: u8, _: bool, _: bool) -> Result<f64, String> {
                (self.0, self.1) = (g.clone(), bg);
                Ok(0.0)
            }
        }
        let mut args = files.clone();
        args.extend(["--no-crop".to_string(), "--dither".into(), "none".into(), "--page-number".into()]);
        let o = parse(&args).unwrap();
        assert!(!o.invert, "off unless asked");
        let d = &mut Seen(Gray { w: 0, h: 0, px: Vec::new() }, 0);
        let mut r = Reader::new(&o, 1272, 1696);
        r.show(d, (1, 0), true, false).unwrap();
        // (As made: the pipeline's levels move the gray a little.)
        let v0 = d.0.px[0];
        assert!(d.0.px[..d.0.w * 600].iter().all(|&v| v == v0) && d.1 == 255);
        let made = |r: &Reader| {
            let mut g = Gray { w: 0, h: 0, px: Vec::new() };
            r.cache[&1].get(0).unwrap().unpack_into(&mut g);
            g.px[0]
        };
        r.invert = true;
        r.show(d, (1, 0), true, true).unwrap();
        assert_eq!((d.0.px[0], d.1), (255 - v0, 0), "the page and the screen around it dark");
        let (w, h) = (d.0.w, d.0.h);
        let corner_dark = (h - 60..h)
            .flat_map(|y| (w - 160..w).map(move |x| (x, y)))
            .filter(|&(x, y)| d.0.px[y * w + x] < 40)
            .count();
        assert!(corner_dark > 1000, "the page number's box inverted with it: {corner_dark}");
        assert_eq!(made(&r), v0, "the page made is kept as it was");
        // A zoomed view (a long press) too.
        let mut z = Gray { w: 1272, h: 1696, px: vec![v0; 1272 * 1696] };
        r.present_zoom(d, &mut z, true).unwrap();
        assert_eq!((d.0.px[0], d.1), (255 - v0, 0), "zoomed in, inverted as well");
        r.invert = false;
        r.show(d, (1, 0), true, true).unwrap();
        assert_eq!((d.0.px[0], d.1), (v0, 255));
        assert_eq!(shown_dark(300, false), 300);
        assert_eq!(shown_dark(300, true), 700);
        // The setting.
        let mut o = parse(&files).unwrap();
        let mut s = settings::Settings::load(&dir);
        assert_eq!(s.value("invert"), "off");
        s.set("invert", "on").unwrap();
        settings::Settings::load(&dir).apply(&mut o);
        assert!(o.invert, "saved and applied");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A spread turned a quarter turn (设置 → 横向跨页 → 转 90°): held so that it is upright
    /// (the Kindle turned right), the page number reads that way up too, at the bottom right as
    /// the reader sees it: the screen's top right corner, turned with the picture.
    #[test]
    fn the_page_number_turns_with_a_turned_spread() {
        let dir = std::env::temp_dir().join(format!("kpw6-pagenum-turned-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("spread.png");
        ui::write_png(&Gray { w: 1600, h: 1100, px: vec![128; 1600 * 1100] }, f.to_str().unwrap()).unwrap();
        let args: Vec<String> =
            [f.to_str().unwrap(), "--rotate-spreads", "--page-number", "--no-crop", "--dither", "none"]
                .map(String::from)
                .to_vec();
        let o = parse(&args).unwrap();
        struct Seen(Gray);
        impl Screen for Seen {
            fn present(&mut self, g: &Gray, _: u8, _: bool, _: bool) -> Result<f64, String> {
                self.0 = g.clone();
                Ok(0.0)
            }
        }
        let d = &mut Seen(Gray { w: 0, h: 0, px: Vec::new() });
        let mut r = Reader::new(&o, 1272, 1696);
        r.show(d, (0, 0), true, false).unwrap();
        assert!(r.turned(0), "the touches go by the turned picture");
        let g = &d.0;
        assert!(g.h > g.w, "turned: {}x{}", g.w, g.h);
        // The white box: where, and its shape (the text runs down the screen).
        let white: Vec<(usize, usize)> =
            (0..g.h).flat_map(|y| (0..g.w).map(move |x| (x, y))).filter(|&(x, y)| g.px[y * g.w + x] > 240).collect();
        assert!(!white.is_empty(), "no page number");
        let (x0, x1) = (white.iter().map(|p| p.0).min().unwrap(), white.iter().map(|p| p.0).max().unwrap());
        let (y0, y1) = (white.iter().map(|p| p.1).min().unwrap(), white.iter().map(|p| p.1).max().unwrap());
        assert_eq!((x1, y0), (g.w - 1, 0), "box at {x0}..{x1} x {y0}..{y1}");
        assert!(y1 - y0 > x1 - x0, "box {}x{}: not turned", x1 - x0 + 1, y1 - y0 + 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 进度线 (设置 → 阅读): a thin line along the bottom of the page, filled from the side the
    /// book starts as far as it has been read, white-edged so it shows on black and on white
    /// page bottoms; off unless chosen, nothing else of the page changed; turned spreads have
    /// it along the edge that is the bottom as read. The setting reaches the reader.
    #[test]
    fn the_progress_line_grows_the_way_the_book_reads() {
        assert_eq!(progress_frac(1, 3, 0, 1), 2.0 / 3.0);
        assert_eq!(progress_frac(0, 2, 1, 4), 0.25);
        assert_eq!(progress_frac(1, 2, 3, 4), 1.0);
        assert_eq!(progress_frac(0, 0, 0, 0), 0.0);
        // Along the bottom: black for what was read, a light track for the rest, white edges.
        for (ltr, from_left) in [(true, true), (false, false)] {
            for paper in [0u8, 128, 255] {
                let mut g = Gray { w: 300, h: 400, px: vec![paper; 300 * 400] };
                progress_line(&mut g, 2.0 / 3.0, ltr, false);
                let core = |x: usize| g.px[(g.h - PROGRESS_H / 2) * g.w + x];
                let (near, far) = if from_left { (10, 290) } else { (290, 10) };
                assert!(core(near) < 40 && core(far) > 120 && core(far) < 220, "ltr {ltr} paper {paper}");
                let read = (0..g.w).filter(|&x| core(x) < 40).count();
                assert!((199..=201).contains(&read), "{read} of 300 read");
                assert!(g.px[(g.h - PROGRESS_H) * g.w + 150] > 240 && g.px[(g.h - 1) * g.w + 150] > 240, "edges");
                // Shows on this page: both much darker and much lighter than it in the band.
                let band = &g.px[(g.h - PROGRESS_H) * g.w..];
                assert!(band.iter().any(|&v| v.abs_diff(paper) > 100), "paper {paper}");
                assert!(g.px[..(g.h - PROGRESS_H) * g.w].iter().all(|&v| v == paper), "nothing else changed");
            }
        }
        // Turned a quarter turn: the screen's right edge is the bottom as read; left to right
        // as read runs up the screen.
        for (ltr, from_bottom) in [(true, true), (false, false)] {
            let mut g = Gray { w: 300, h: 400, px: vec![128; 300 * 400] };
            progress_line(&mut g, 0.5, ltr, true);
            let core = |y: usize| g.px[y * g.w + g.w - PROGRESS_H / 2];
            let (near, far) = if from_bottom { (390, 10) } else { (10, 390) };
            assert!(core(near) < 40 && core(far) > 120, "turned, ltr {ltr}");
            assert!(g.px.chunks(g.w).all(|r| r[..g.w - PROGRESS_H].iter().all(|&v| v == 128)));
        }
        // In the reader: off unless chosen; on, the line on the page shown.
        let dir = std::env::temp_dir().join(format!("kpw6-progress-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let files: Vec<String> = (1..=3)
            .map(|i| {
                let f = dir.join(format!("{i:02}.png"));
                ui::write_png(&Gray { w: 600, h: 800, px: vec![128; 600 * 800] }, f.to_str().unwrap()).unwrap();
                f.to_str().unwrap().to_string()
            })
            .collect();
        struct Seen(Gray);
        impl Screen for Seen {
            fn present(&mut self, g: &Gray, _: u8, _: bool, _: bool) -> Result<f64, String> {
                self.0 = g.clone();
                Ok(0.0)
            }
        }
        let mut args = files.clone();
        args.extend(["--no-crop".to_string(), "--dither".into(), "none".into()]);
        let off = parse(&args).unwrap();
        assert!(!off.progress_line, "off unless chosen");
        let d = &mut Seen(Gray { w: 0, h: 0, px: Vec::new() });
        Reader::new(&off, 1272, 1696).show(d, (1, 0), true, false).unwrap();
        let bottom = |g: &Gray, x: usize| g.px[(g.h - PROGRESS_H / 2) * g.w + x];
        let plain = bottom(&d.0, 50);
        args.push("--progress-line".into());
        let on = parse(&args).unwrap();
        Reader::new(&on, 1272, 1696).show(d, (1, 0), true, false).unwrap();
        // Right to left (the default): two thirds read, from the right.
        assert!(bottom(&d.0, 1200) < 40 && bottom(&d.0, 50) > 120 && bottom(&d.0, 50) != plain);
        let mut o = parse(&files).unwrap();
        let mut s = settings::Settings::load(&dir);
        assert_eq!(s.value("progress"), "off");
        s.set("progress", "on").unwrap();
        settings::Settings::load(&dir).apply(&mut o);
        assert!(o.progress_line);
        assert!(settings::TABS.iter().any(|t| t.0 == "阅读" && t.1.contains(&"progress")), "on the 阅读 tab");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 回到第 N 页: nothing before a jump; after one, the page it left; going back offers the
    /// page jumped to, so a second tap returns; never the page shown or one outside the book.
    #[test]
    fn going_back_after_a_jump() {
        // The menu's jump sets `back` to the page it left (menu_jump).
        let mut back: Option<usize> = None;
        let mut cur = 2;
        assert_eq!(back_offer(back, cur, 12), None, "no jump yet");
        let jump = |to: usize, back: &mut Option<usize>, cur: &mut usize| {
            *back = Some(*cur);
            *cur = to;
        };
        jump(9, &mut back, &mut cur);
        assert_eq!(back_offer(back, cur, 12), Some(2));
        jump(2, &mut back, &mut cur);
        assert_eq!(back_offer(back, cur, 12), Some(9), "and back again");
        // Turned on by hand onto that page: nothing to go back to there.
        assert_eq!(back_offer(Some(9), 9, 12), None);
        assert_eq!(back_offer(Some(15), 3, 12), None);
    }

    /// 回到第 N 页 goes back to the very screen that was read: the screen of a long strip cut into
    /// many, the second half of a split spread, not the first screen of that file.
    #[test]
    fn going_back_lands_on_the_screen_that_was_read() {
        let dir = std::env::temp_dir().join(format!("kpw6-back-screen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let strip = strip_file(&dir, "01.png", 240, 8000, 0, 255);
        let spread = dir.join("02.png");
        let px = (0..1600 * 1100).map(|i| if i % 1600 < 800 { 40 } else { 200 }).collect();
        ui::write_png(&Gray { w: 1600, h: 1100, px }, spread.to_str().unwrap()).unwrap();
        let plain = dir.join("03.png");
        ui::write_png(&Gray { w: 600, h: 800, px: vec![128; 600 * 800] }, plain.to_str().unwrap()).unwrap();
        let o = parse(&[strip, spread, plain].map(|f| f.to_str().unwrap().to_string())).unwrap();
        struct Seen(Vec<u8>);
        impl Screen for Seen {
            fn present(&mut self, g: &Gray, _: u8, _: bool, _: bool) -> Result<f64, String> {
                self.0.clone_from(&g.px);
                Ok(0.0)
            }
        }
        let d = &mut Seen(Vec::new());
        let mut r = Reader::new(&o, 1272, 1696);
        for start in [(0, 3), (1, 1)] {
            let cur = r.show(d, start, true, false).unwrap();
            assert_eq!(cur, start);
            let read = d.0.clone();
            let mut back = None;
            let there = menu_jump(&mut r, d, cur, (2, 0), &mut back).unwrap();
            assert_eq!((there, back), ((2, 0), Some(start)));
            let again = menu_jump(&mut r, d, there, back.unwrap(), &mut back).unwrap();
            assert_eq!(again, start, "back on the screen read, not the file's first");
            assert!(d.0 == read, "the same screen shown");
            assert_eq!(back, Some((2, 0)), "and a second 回到 returns");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// 页码 → 第几页和时间: the corner box says the time after the page ("2/3 · 21:05"), so the
    /// time is there without opening the menu; only when chosen; the longest fits the box.
    #[test]
    fn the_corner_can_say_the_time() {
        assert_eq!(corner_text(1, 3, None), "2/3");
        assert_eq!(corner_text(1, 3, Some((21, 5))), "2/3 · 21:05");
        assert_eq!(corner_text(998, 999, Some((9, 0))), "999/999 · 9:00");
        let dir = std::env::temp_dir().join(format!("kpw6-page-clock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("1.png");
        ui::write_png(&Gray { w: 4, h: 4, px: vec![128; 16] }, f.to_str().unwrap()).unwrap();
        let mut o = parse(&[f.to_str().unwrap().to_string()]).unwrap();
        assert!(!o.page_clock, "off unless chosen");
        let mut s = settings::Settings::load(&dir);
        s.set("pagenum", "on").unwrap();
        settings::Settings::load(&dir).apply(&mut o);
        assert!(o.page_number && !o.page_clock, "页码 alone: no time");
        s.set("pagenum", "clock").unwrap();
        settings::Settings::load(&dir).apply(&mut o);
        assert!(o.page_number && o.page_clock);
        s.set("pagenum", "off").unwrap();
        settings::Settings::load(&dir).apply(&mut o);
        assert!(!o.page_number && !o.page_clock);
        // The box: as wide as the text needs, on a page and turned with a spread.
        if let Ok(fonts) = ui::Fonts::load() {
            let text = corner_text(998, 999, Some((23, 59)));
            let mut g = Gray { w: 1272, h: 1696, px: vec![128; 1272 * 1696] };
            stamp_corner(&mut g, &fonts, &text);
            let white = (0..g.w).filter(|&x| g.px[(g.h - 2) * g.w + x] > 240).count();
            assert!(white > fonts.width(26.0, &text) && white < 400, "{white} px wide");
            let mut t = Gray { w: 1272, h: 1696, px: vec![128; 1272 * 1696] };
            stamp_corner_turned(&mut t, &fonts, &text);
            let tall = (0..t.h).filter(|&y| t.px[y * t.w + t.w - 2] > 240).count();
            assert!(tall > fonts.width(26.0, &text) && tall < 400, "turned: {tall} px tall");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A forward turn on the last page of the last book of a folder, or of the last chapter
    /// there is: the first one says so (a box at the bottom), the next one goes back (to the
    /// shelf, to the comic; a book used to stay, a chapter to go back at once). With more after
    /// it (no note): on at once; outside the shelf and the comics (no note, no stop): nothing.
    #[test]
    fn the_last_page_of_the_last_one_says_so_first() {
        let note = Some("这是最后一话");
        assert_eq!(end_step(note, false, true), EndStep::Note);
        assert_eq!(end_step(note, true, true), EndStep::End);
        assert_eq!(end_step(None, false, true), EndStep::End);
        assert_eq!(end_step(None, false, false), EndStep::Nothing);
    }

    fn strip_file(dir: &Path, name: &str, w: usize, h: usize, lo: usize, paper: u8) -> std::path::PathBuf {
        let px = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                if y % 400 >= 360 {
                    paper
                } else {
                    (lo + (x * 7 + y * 3 + y / 400 * 13) % (200 - lo)) as u8
                }
            })
            .collect();
        let f = dir.join(name);
        ui::write_png(&Gray { w, h, px }, f.to_str().unwrap()).unwrap();
        f
    }

    /// Chunks of a long strip join where they touch or overlap, and no more than two chunks'
    /// worth is kept: the screens nearest where the reader is.
    #[test]
    fn strip_chunks_join_and_the_far_ones_go() {
        let g = |k: usize| Gray { w: 1, h: 1, px: vec![k as u8] };
        let run = |first: usize, n: usize| Made {
            first,
            total: 40,
            screens: (first..first + n).map(g).collect(),
            plan: None,
            turned: false,
        };
        let ids = |m: &Made| (m.first, m.screens.iter().map(|s| s.px[0] as usize).collect::<Vec<_>>());
        let c = STRIP_CHUNK;
        let mut m = run(0, c);
        m.merge(run(c, c), c);
        assert_eq!(ids(&m), (0, (0..2 * c).collect()));
        // A third chunk on: the one farthest from screen 2c + 1 goes.
        m.merge(run(2 * c, c), 2 * c + 1);
        assert_eq!(ids(&m), (c, (c..3 * c).collect()));
        // Going back: the chunk before joins, the last one goes.
        m.merge(run(0, c), c - 1);
        assert_eq!(ids(&m), (0, (0..2 * c).collect()));
        // Overlapping (the last chunk is short): joined, nothing twice.
        let mut m = run(32, 5);
        m.merge(run(24, 13), 36);
        assert_eq!(ids(&m), (24, (24..37).collect()));
        // Far away: it replaces them.
        m.merge(run(8, c), 9);
        assert_eq!(ids(&m), (8, (8..8 + c).collect()));
        // `usize::MAX` is the last screen.
        let m = run(32, 8);
        assert_eq!(m.get(usize::MAX).map(|s| s.px[0]), Some(39));
        assert!(m.get(31).is_none() && m.get(32).is_some());
    }

    /// A long strip of many screens is made a chunk at a time: read through either way, every
    /// screen is the one made all at once, and the reader never holds more than two chunks of it.
    #[test]
    fn a_long_strip_is_made_a_chunk_at_a_time() {
        let dir = std::env::temp_dir().join(format!("kpw6-strip-chunks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = strip_file(&dir, "strip.png", 240, 8000, 0, 255);
        let o = parse(&[f.to_str().unwrap().to_string()]).unwrap();
        let (w, h) = (1272, 1696);
        let all = prepare(&o.pages[0], w, h, &o, &mut Timings::default()).unwrap();
        let n = all.len();
        assert!(n > 2 * STRIP_CHUNK, "only {n} screens");
        let first = prepare_from(&o.pages[0], w, h, &o, &mut Timings::default(), 0).unwrap();
        assert_eq!((first.first, first.total, first.screens.len()), (0, n, STRIP_CHUNK));
        let last = prepare_from(&o.pages[0], w, h, &o, &mut Timings::default(), usize::MAX).unwrap();
        assert_eq!((last.first, last.first + last.screens.len()), ((n - 1) / STRIP_CHUNK * STRIP_CHUNK, n));
        // What the screen is given to show.
        struct Seen(Vec<u8>);
        impl Screen for Seen {
            fn present(&mut self, g: &Gray, _: u8, _: bool, _: bool) -> Result<f64, String> {
                self.0.clone_from(&g.px);
                Ok(0.0)
            }
        }
        let d = &mut Seen(Vec::new());
        for fwd in [true, false] {
            let mut r = Reader::new(&o, w, h);
            let mut p = (0, if fwd { 0 } else { usize::MAX });
            let mut seen = Vec::new();
            loop {
                p = r.show(d, p, fwd, false).unwrap();
                assert!(d.0 == all[p.1].px, "screen {}", p.1);
                assert!(r.cache[&0].screens.len() <= 2 * STRIP_CHUNK, "{} screens held", r.cache[&0].screens.len());
                seen.push(p.1);
                // Reading time: the next chunk is made ahead.
                r.tick(p.0, fwd);
                match r.step(p, fwd) {
                    Some(q) if q.0 == 0 => p = q,
                    _ => break,
                }
            }
            let want: Vec<usize> = if fwd { (0..n).collect() } else { (0..n).rev().collect() };
            assert_eq!(seen, want);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Cropped pages of a series are shown at one scale once its typical box is known: a page
    /// number under the frame or a short last panel no longer makes a page larger or smaller
    /// than the one before it. Facing pages with mirrored margins, the halves of a spread and a
    /// zoom go by the same box; a cover or a page to the edge keeps its own, smaller, and the
    /// pages around it are not changed by it. While a book is open its pages stay as first shown
    /// (forward and back alike); each page is made from itself alone.
    #[test]
    fn cropped_pages_are_shown_at_one_scale() {
        use steady::tests::sample_page;
        let dir = std::env::temp_dir().join(format!("kpw6-steady-crop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (odd, even) = ((75, 80, 55, 85), (55, 80, 75, 85));
        let pages = [
            sample_page(900, 1280, odd, false, Some('a'), 0),
            sample_page(900, 1280, odd, false, None, 0),
            sample_page(900, 1280, even, false, None, 0),
            sample_page(900, 1280, odd, true, None, 0),
            sample_page(900, 1280, even, false, None, 120),
            sample_page(900, 1280, odd, false, None, 0),
            sample_page(900, 1280, even, true, None, 0),
            sample_page(900, 1280, odd, false, Some('b'), 0),
            sample_page(900, 1280, even, true, None, 0),
        ];
        // A spread of two pages side by side.
        let (l, r) = (sample_page(900, 1280, even, true, None, 0), sample_page(900, 1280, odd, true, None, 0));
        let mut spread = pipeline::Gray::new(1800, 1280, 255);
        for y in 0..1280 {
            spread.px[y * 1800..y * 1800 + 900].copy_from_slice(l.row(y));
            spread.px[y * 1800 + 900..(y + 1) * 1800].copy_from_slice(r.row(y));
        }
        for vol in ["vol1", "vol2"] {
            std::fs::create_dir_all(dir.join(vol)).unwrap();
            for (i, g) in pages.iter().enumerate() {
                ui::write_png(g, dir.join(vol).join(format!("p{i:02}.png")).to_str().unwrap()).unwrap();
            }
            ui::write_png(&spread, dir.join(vol).join("p09.png").to_str().unwrap()).unwrap();
            // A scanned page with the scanner's dark edge down its left side.
            let mut scanned = sample_page(900, 1280, odd, false, None, 0);
            for y in 0..1280 {
                scanned.px[y * 900..y * 900 + 30].fill(25);
            }
            ui::write_png(&scanned, dir.join(vol).join("p10.png").to_str().unwrap()).unwrap();
        }
        let open = |vol: &str| {
            let mut o = parse(&[dir.join(vol).to_str().unwrap().to_string()]).unwrap();
            o.crops = Some(dir.join("crops.tsv"));
            o
        };
        let (w, h) = (1272, 1696);
        // The width on screen of a page's first panel (its black frame, a third of the way down
        // the panel row) and of each screen of the spread.
        let frame = |g: &pipeline::Gray| {
            let first = (0..g.h).find(|&y| g.row(y).iter().filter(|&&v| v < 64).count() > g.w / 2).unwrap();
            let row = g.row(first + 40);
            let ink: Vec<usize> = (0..g.w).filter(|&x| row[x] < 64).collect();
            ink.last().unwrap() - ink[0]
        };
        let widths = |o: &Opts, order: &mut dyn Iterator<Item = usize>| {
            let mut v = vec![Vec::new(); o.pages.len()];
            for i in order {
                v[i] = prepare(&o.pages[i], w, h, o, &mut Timings::default()).unwrap().iter().map(frame).collect();
            }
            v
        };
        let o = open("vol1");
        let key = progress::key(&o.files);
        let (first, back) = {
            let _open = steady::Hold(key.clone());
            (widths(&o, &mut (0..11)), widths(&o, &mut (0..11).rev()))
        };
        // Before the box is known: as each page is cropped on its own, the same back and forth.
        assert_eq!(first, back);
        assert!(first[3][0] + 20 < first[1][0] && first[4][0] > first[1][0] + 20, "{first:?}");
        assert!(dir.join("crops.tsv").exists());
        // Opened again, and the next volume from its first page: one scale.
        for vol in ["vol1", "vol2"] {
            let o = open(vol);
            let _open = steady::Hold(progress::key(&o.files));
            let mine = || {
                let at = dir.to_string_lossy().into_owned();
                DECODED_WHOLE
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .filter(|k| k.starts_with(&at))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            let before = mine().len();
            let one = widths(&o, &mut [4].into_iter());
            assert_eq!(mine()[before..], [o.pages[4].key()], "made from itself alone");
            let v = widths(&o, &mut (0..11));
            assert_eq!(one[4], v[4]);
            assert_eq!(v, widths(&o, &mut (0..11).rev()));
            // The scanned page: none of its dark edge on screen, so just as the same page
            // without it.
            let made = |i: usize| {
                prepare(&o.pages[i], w, h, &o, &mut Timings::default())
                    .unwrap()
                    .into_iter()
                    .map(|g| (g.w, g.h, g.px))
                    .collect::<Vec<_>>()
            };
            assert!(made(10) == made(1), "the scanned page is not shown as the same page without its edge");
            let plain = v[1][0];
            for (i, s) in v.iter().enumerate().filter(|&(i, _)| ![0, 7].contains(&i)) {
                assert!(s.iter().all(|&x| x.abs_diff(plain) <= 2), "page {i}: {s:?} vs {plain} ({v:?})");
            }
            // The cover (its frame is the whole page) and the page to its lower edge: their own
            // crop, at a smaller scale.
            assert!(v[0][0] as f64 / 900.0 < plain as f64 / 770.0 && v[7][0] < plain, "{v:?}");
            // A zoom of the page with its number: the same box as shown.
            let z = Zoom::new(&o, 3, 0, 0.5, 0.5, w, h, None).unwrap();
            let shown = pipeline::fit(z.rect.w, z.rect.h, w, h).0 as f64 / z.rect.w as f64;
            let plain_z = Zoom::new(&o, 1, 0, 0.5, 0.5, w, h, None).unwrap();
            assert!(
                (shown - pipeline::fit(plain_z.rect.w, plain_z.rect.h, w, h).0 as f64 / plain_z.rect.w as f64).abs()
                    < 0.002
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A long press on a screen of a long strip zooms that screen: its rows at twice the size,
    /// the same as zooming that part of the whole strip, with the strip's tone. Only its rows are
    /// held, and the view stays on them. A screen in a later chunk zooms the same way.
    #[test]
    fn a_screen_of_a_long_strip_zooms() {
        let dir = std::env::temp_dir().join(format!("kpw6-strip-zoom-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Gray paper: the strip's tone makes it white.
        let f = strip_file(&dir, "strip.png", 240, 8000, 0, 235);
        let o = parse(&[f.to_str().unwrap().to_string()]).unwrap();
        let (w, h) = (1272, 1696);
        let n = prepare(&o.pages[0], w, h, &o, &mut Timings::default()).unwrap().len();
        let full = img::decode::decode_gray_with(&std::fs::read(&f).unwrap(), o.webp, o.color).unwrap();
        let whole = pipeline::Rect { x: 0, y: 0, w: full.w, h: full.h };
        let r = if o.crop { pipeline::autocrop_in(&full, whole, 235, 5, 12) } else { whole };
        let cuts = strip_screens(&full, r, w, h);
        assert_eq!(cuts.len(), n);
        let k = STRIP_CHUNK + 2;
        let (y0, y1) = cuts[k];
        let mut z = Zoom::new(&o, 0, k, 0.5, 0.5, w, h, None).unwrap();
        assert_eq!((z.src.w, z.src.h), (r.w, y1 - y0));
        assert!(z.src.px.len() * 10 < full.px.len(), "the whole strip held");
        assert_eq!(z.levels, strip_levels(&full, false, &o));
        assert!(z.levels != (0, 255), "levels {:?} change nothing", z.levels);
        let g = z.render(w, h, &o);
        assert!(g.w <= w && g.h <= h);
        // The same part of the whole strip, zoomed the way a page is.
        let rect = pipeline::Rect { x: r.x, y: y0, w: r.w, h: y1 - y0 };
        let (cx, cy) = (r.x as f64 + 0.5 * r.w as f64, y0 as f64 + 0.5 * (y1 - y0) as f64);
        let mut there = Zoom { file: 0, part: k, src: full, rect, levels: z.levels, cx, cy };
        assert!(there.render(w, h, &o).px == g.px, "not that part of the strip");
        // Twice the size it has on screen.
        assert_eq!(z.view(w, h).0, 2.0 * w as f64 / r.w as f64);
        // Moved far down: the view stops at the screen's last rows.
        z.pan(0.0, 50.0, w, h);
        let low = z.render(w, h, &o);
        assert!(low.px != g.px && z.cy <= z.src.h as f64);
        // Another screen, another picture; past the last there is none.
        assert!(Zoom::new(&o, 0, k + 1, 0.5, 0.5, w, h, None).unwrap().render(w, h, &o).px != g.px);
        assert!(Zoom::new(&o, 0, n, 0.5, 0.5, w, h, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A long press on a strip screen the reader made is zoomed from only that screen's rows of
    /// the JPEG (with the strip's tone and colour weights the reader noted), and it is exactly
    /// the zoom made from the whole page: colour and gray, any screen, anywhere on it. Files that
    /// cannot be decoded from part-way (progressive) are decoded whole, as before.
    #[test]
    fn a_strip_screen_zooms_from_only_its_rows() {
        let fixture = |n: &str| format!("{}/testdata/jpeg/{n}", env!("CARGO_MANIFEST_DIR"));
        let (w, h) = (1272, 1696);
        let pngs = png_strips("png-strips-zoom");
        let colours = [true, true, false, true, true, true, true];
        let all = [(fixture("strip420.jpg"), true), (fixture("strip_gray.jpg"), false)]
            .into_iter()
            .chain(pngs.iter().cloned().zip(colours));
        for (name, colour) in all {
            let o = parse(std::slice::from_ref(&name)).unwrap();
            let m = prepare_from(&o.pages[0], w, h, &o, &mut Timings::default(), 0).unwrap();
            let plan = m.plan.clone().expect("no plan for a strip");
            assert!(m.total > STRIP_CHUNK, "{name}: {} screens", m.total);
            assert_eq!(plan.cuts.len(), m.total);
            assert_eq!(plan.weights.is_some(), colour, "{name}: weights {:?}", plan.weights);
            for k in [0, 1, STRIP_CHUNK + 1, m.total - 1] {
                for (fx, fy) in [(0.5, 0.5), (0.1, 0.9)] {
                    let mut a = Zoom::new(&o, 0, k, fx, fy, w, h, Some(&plan)).unwrap();
                    let mut b = Zoom::new(&o, 0, k, fx, fy, w, h, None).unwrap();
                    assert!(a.src.px == b.src.px && a.levels == b.levels, "{name} screen {k}");
                    assert!(a.render(w, h, &o).px == b.render(w, h, &o).px, "{name} screen {k} at {fx},{fy}");
                }
            }
            assert!(Zoom::new(&o, 0, m.total, 0.5, 0.5, w, h, Some(&plan)).is_err());
        }
        // The reader keeps the plan with the strip's screens, also as chunks come and go.
        let o = parse(&[fixture("strip420.jpg")]).unwrap();
        let mut r = Reader::new(&o, w, h);
        let d = &mut NullScreen(Duration::ZERO);
        r.show(d, (0, STRIP_CHUNK + 1), true, false).unwrap();
        assert!(r.cache[&0].plan.is_some());
    }

    /// Long PNG strips, written once per test into a folder named `tag`: RGB, RGBA (part see
    /// through), gray, and 16-bit RGB with colour in only part of it; then WebP strips, lossy,
    /// lossy with alpha and lossless; each of an odd height.
    fn png_strips(tag: &str) -> Vec<String> {
        let dir = std::env::temp_dir().join(format!("kpw6-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (w, h) = (300usize, 6001usize);
        let shade = |x: usize, y: usize| ((x * 3 + y / 7 + (y / 400) * 50) % 256) as u8;
        let mut out = Vec::new();
        for (name, ct, depth) in [
            ("rgb.png", png::ColorType::Rgb, png::BitDepth::Eight),
            ("rgba.png", png::ColorType::Rgba, png::BitDepth::Eight),
            ("gray.png", png::ColorType::Grayscale, png::BitDepth::Eight),
            ("rgb16.png", png::ColorType::Rgb, png::BitDepth::Sixteen),
        ] {
            let mut px = Vec::new();
            for y in 0..h {
                for x in 0..w {
                    let v = shade(x, y);
                    // Colour only in the strip's upper half for the 16-bit one.
                    let (r, g, b) =
                        if depth == png::BitDepth::Sixteen && y > h / 2 { (v, v, v) } else { (v, 255 - v, v / 2) };
                    let s: Vec<u8> = match ct {
                        png::ColorType::Rgb => vec![r, g, b],
                        png::ColorType::Rgba => vec![r, g, b, if (x / 20 + y / 30) % 3 == 0 { 120 } else { 255 }],
                        _ => vec![v],
                    };
                    for c in s {
                        px.push(c);
                        if depth == png::BitDepth::Sixteen {
                            px.push(c ^ 0x5A);
                        }
                    }
                }
            }
            let f = dir.join(name);
            let mut e =
                png::Encoder::new(std::io::BufWriter::new(std::fs::File::create(&f).unwrap()), w as u32, h as u32);
            e.set_color(ct);
            e.set_depth(depth);
            e.write_header().unwrap().write_image_data(&px).unwrap();
            out.push(f.to_string_lossy().into_owned());
        }
        // And WebP: lossy, lossy with alpha, lossless.
        for (name, alpha, quality) in
            [("lossy.webp", false, Some(80.0)), ("alpha.webp", true, Some(80.0)), ("lossless.webp", false, None)]
        {
            use crate::img::decode::webp_tests::{encode, synth};
            let f = dir.join(name);
            std::fs::write(&f, encode(&synth(w, h, alpha, 3), w, h, alpha, quality)).unwrap();
            out.push(f.to_string_lossy().into_owned());
        }
        out
    }

    /// With the plan noted when a JPEG strip's first chunk was made, its other chunks are made
    /// from only their rows: the same screens as from the whole page, colour and gray. Read
    /// through, the strip is decoded whole once.
    #[test]
    fn strip_chunks_after_the_first_decode_only_their_rows() {
        let fixture = |n: &str| format!("{}/testdata/jpeg/{n}", env!("CARGO_MANIFEST_DIR"));
        let (w, h) = (1272, 1696);
        let pngs = png_strips("png-strips-rows");
        for name in ["strip420.jpg", "strip_gray.jpg"].map(fixture).into_iter().chain(pngs.iter().cloned()) {
            let o = parse(std::slice::from_ref(&name)).unwrap();
            let m = prepare_from(&o.pages[0], w, h, &o, &mut Timings::default(), 0).unwrap();
            let plan = m.plan.clone().unwrap();
            for want in (STRIP_CHUNK..m.total).step_by(STRIP_CHUNK).chain([usize::MAX]) {
                let a = chunk_from_rows(&o.pages[0], w, h, &o, &mut Timings::default(), want, &plan).unwrap();
                let a = a.unwrap_or_else(|| panic!("{name} {want}: not from rows"));
                let b = prepare_from(&o.pages[0], w, h, &o, &mut Timings::default(), want).unwrap();
                assert_eq!((a.first, a.total, a.screens.len()), (b.first, b.total, b.screens.len()), "{name} {want}");
                for (k, (x, y)) in a.screens.iter().zip(&b.screens).enumerate() {
                    assert!(x.w == y.w && x.h == y.h && x.px == y.px, "{name} screen {}", a.first + k);
                }
                assert!(a.plan.is_some());
            }
        }
        // The reader, reading a copy of the colour strip to the end, JPEG and PNG: one whole
        // decode.
        let dir = std::env::temp_dir().join(format!("kpw6-strip-rows-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for (src, name) in [(fixture("strip420.jpg"), "strip.jpg"), (pngs[0].clone(), "strip.png")] {
            let f = dir.join(name);
            std::fs::copy(src, &f).unwrap();
            let o = parse(&[f.to_str().unwrap().to_string()]).unwrap();
            let all = prepare(&o.pages[0], w, h, &o, &mut Timings::default()).unwrap();
            let key = o.pages[0].key();
            let whole = || DECODED_WHOLE.lock().unwrap().iter().filter(|k| **k == key).count();
            let before = whole();
            let mut r = Reader::new(&o, w, h);
            let d = &mut NullScreen(Duration::ZERO);
            let mut p = (0, 0);
            loop {
                p = r.show(d, p, true, false).unwrap();
                assert!(r.cache[&0].get(p.1).unwrap().unpack().px == all[p.1].px, "{name} screen {}", p.1);
                r.tick(0, true);
                match r.step(p, true) {
                    Some(q) => p = q,
                    None => break,
                }
            }
            for (_, _, j) in r.jobs.drain(..) {
                let _ = j.join();
            }
            assert_eq!(p.1 + 1, all.len());
            assert_eq!(whole() - before, 1, "{name}: the strip decoded whole more than once");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Left on a screen in a later chunk of a long strip (made a chunk at a time), the book opens
    /// again on that same screen, showing what it showed; left on the last screen, on the last.
    /// Turning back from there goes on screen by screen, across chunks.
    #[test]
    fn a_long_strip_reopens_on_the_screen_it_was_left_on() {
        let dir = std::env::temp_dir().join(format!("kpw6-strip-resume-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("strip.jpg");
        std::fs::copy(format!("{}/testdata/jpeg/strip420.jpg", env!("CARGO_MANIFEST_DIR")), &f).unwrap();
        let state = dir.join("progress.txt");
        let args = [f.to_str().unwrap().to_string(), "--state".into(), state.to_str().unwrap().to_string()];
        let o = parse(&args).unwrap();
        let (w, h) = (1272, 1696);
        let all = prepare(&o.pages[0], w, h, &o, &mut Timings::default()).unwrap();
        let n = all.len();
        assert!(n > STRIP_CHUNK + 2, "{n} screens");
        let d = &mut NullScreen(Duration::ZERO);
        for left in [STRIP_CHUNK + 2, n - 1] {
            // Read from the start to `left`, saving as the reader does on each turn.
            let bm = Bookmark::new(&o, None);
            let mut r = Reader::new(&o, w, h);
            let mut p = r.show(d, (0, 0), true, false).unwrap();
            while p.1 < left {
                p = r.show(d, r.step(p, true).unwrap(), true, false).unwrap();
                bm.save(&o, p);
            }
            assert_eq!(p, (0, left));
            // Opened again: a new reader, the position read back.
            let bm = Bookmark::new(&o, None);
            assert_eq!(bm.position(&o), Some((0, left)));
            let mut r = Reader::new(&o, w, h);
            let p = r.show(d, bm.start(&o), true, false).unwrap();
            assert_eq!(p, (0, left));
            assert!(r.cache[&0].get(left).unwrap().unpack().px == all[left].px, "screen {left}");
            // Back from there, screen by screen into the chunk before.
            let mut q = p;
            for k in (left - STRIP_CHUNK..left).rev() {
                q = r.show(d, r.step(q, false).unwrap(), false, false).unwrap();
                assert_eq!(q, (0, k));
                assert!(r.cache[&0].get(k).unwrap().unpack().px == all[k].px, "screen {k}");
            }
        }
        // Saved with more screens than the strip has now (made for another screen size): the last.
        progress::Progress::new(&state, &o.files).save(0, 999, &o.pages[0].name()).unwrap();
        let mut r = Reader::new(&o, w, h);
        assert_eq!(r.show(d, Bookmark::new(&o, None).start(&o), true, false).unwrap(), (0, n - 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A strip taller than 16384 pixels (but far under the 40 Mpx cap) opens, a chunk at a time.
    #[test]
    fn a_very_tall_strip_opens() {
        let dir = std::env::temp_dir().join(format!("kpw6-strip-tall-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = strip_file(&dir, "tall.png", 200, 40000, 0, 255);
        let o = parse(&[f.to_str().unwrap().to_string()]).unwrap();
        let m = prepare_from(&o.pages[0], 1272, 1696, &o, &mut Timings::default(), usize::MAX).unwrap();
        assert!(m.total > 100, "{} screens", m.total);
        assert_eq!(m.first + m.screens.len(), m.total);
        assert!(m.screens.len() <= STRIP_CHUNK && m.screens.iter().all(|s| s.w == 1272 && s.h <= 1696));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A picture ahead that cannot be made (a damaged entry in a CBZ, a page that does not
    /// decode) is tried once while the reader waits, not again and again: the wait goes back to
    /// sleeping until a tap instead of reading and checking the picture every tenth of a second.
    /// Turned to, it is still tried (and its error page shown).
    #[test]
    fn a_broken_picture_ahead_is_not_tried_over_and_over() {
        let dir = std::env::temp_dir().join(format!("kpw6-broken-ahead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let png = {
            let p = dir.join("p.png");
            ui::write_png(&Gray { w: 64, h: 96, px: vec![200; 64 * 96] }, p.to_str().unwrap()).unwrap();
            std::fs::read(p).unwrap()
        };
        // Pictures in a folder, the middle one not a picture; and a CBZ whose middle entry is
        // damaged (its checksum does not match).
        let mut files = Vec::new();
        for i in 0..3 {
            let p = dir.join(format!("{i}.png"));
            std::fs::write(&p, if i == 1 { &b"\x89PNG\r\n\x1a\n not a picture"[..] } else { &png }).unwrap();
            files.push(p.to_str().unwrap().to_string());
        }
        let mut z = crate::book::tests::zip(&[("1.png", &png, false), ("2.png", &png, false), ("3.png", &png, false)]);
        let second = z.windows(4).enumerate().filter(|(_, w)| *w == b"PK\x03\x04").nth(1).unwrap().0;
        z[second + 30 + "2.png".len() + 40] ^= 0xFF;
        let cbz = dir.join("b.cbz");
        std::fs::write(&cbz, z).unwrap();
        for book in [files, vec![cbz.to_str().unwrap().to_string()]] {
            let o = parse(&book).unwrap();
            let mut r = Reader::new(&o, 1272, 1696);
            let d = &mut NullScreen(Duration::ZERO);
            r.show(d, (0, 0), true, false).unwrap();
            let t = Instant::now();
            while r.tick(0, true) {
                assert!(t.elapsed() < Duration::from_secs(5), "still trying the broken picture ahead: {book:?}");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(!r.cache.contains_key(&1));
            let e = r.show(d, (1, 0), true, false).expect_err("turned to, it is not tried");
            assert!(!book[0].ends_with(".cbz") || e.contains("CRC"), "{e}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_picture_is_turned_past() {
        let dir = std::env::temp_dir().join(format!("kpw6-broken-page-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut files = Vec::new();
        for i in 0..3 {
            let p = dir.join(format!("{i}.png"));
            ui::write_png(&Gray { w: 64, h: 96, px: vec![200; 64 * 96] }, p.to_str().unwrap()).unwrap();
            files.push(p.to_str().unwrap().to_string());
        }
        // The middle page: a picture that does not decode, whatever is tried.
        std::fs::write(&files[1], b"\x89PNG\r\n\x1a\n not a picture").unwrap();
        let o = parse(&files).unwrap();
        let mut r = Reader::new(&o, 1272, 1696);
        let d = &mut NullScreen(Duration::ZERO);
        // As flip_loop turns: a page that fails is tried once more the same way, then passed.
        fn turn(r: &mut Reader, d: &mut NullScreen, cur: &mut Pos, failed: &mut Option<Failed>, fwd: bool) -> Pos {
            let last = failed.take();
            let target = target_after(r, *cur, last, fwd).expect("no page that way");
            match r.show(d, target, fwd, last.is_some()) {
                Ok(p) => *cur = p,
                Err(_) => *failed = Some(Failed::record(last, target, fwd)),
            }
            target
        }
        let (mut cur, mut failed) = (r.show(d, (0, 0), true, false).unwrap(), None);
        assert_eq!(turn(&mut r, d, &mut cur, &mut failed, true), (1, 0));
        assert_eq!(failed.map(|f| f.times), Some(1));
        // Back the other way: the page it was turned from.
        let mut back = failed;
        assert_eq!(turn(&mut r, d, &mut cur, &mut back, false), (0, 0));
        // Forward again: tried once more, and then passed over.
        assert_eq!(turn(&mut r, d, &mut cur, &mut failed, true), (1, 0));
        assert_eq!(failed.map(|f| f.times), Some(2));
        assert_eq!(turn(&mut r, d, &mut cur, &mut failed, true), (2, 0));
        assert_eq!((cur, failed), ((2, 0), None));
        // The book opened on the broken page (left there): back goes to the page before it.
        let mut r = Reader::new(&o, 1272, 1696);
        assert!(r.show(d, (1, 0), true, false).is_err());
        let (mut cur, mut failed) = ((1, 0), Some(Failed::record(None, (1, 0), true)));
        assert_eq!(turn(&mut r, d, &mut cur, &mut failed, false).0, 0);
        assert_eq!(cur.0, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_book_with_no_pages_is_an_error_not_a_crash() {
        let dir = std::env::temp_dir().join(format!("kpw6-nopages-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.png");
        ui::write_png(&Gray { w: 8, h: 8, px: vec![255; 64] }, path.to_str().unwrap()).unwrap();
        let mut o = parse(&[path.to_str().unwrap().to_string()]).unwrap();
        // What an empty chapter would open as: no pages at all.
        o.pages.clear();
        let mut r = Reader::new(&o, 1272, 1696);
        let e = r.show(&mut NullScreen(Duration::ZERO), (0, 0), true, false).unwrap_err();
        assert!(e.contains("没有"), "{e}");
        // Nor is there a page to bookmark.
        let state = dir.join("state");
        Bookmark::new(&o, Some(state.to_str().unwrap())).save(&o, (0, 0));
        assert!(Bookmark::new(&o, Some(state.to_str().unwrap())).position(&o).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A spread scanned off-centre is split at its gap, the same way each time it is made and
    /// zoomed, in reading order; a place kept on a half (its part) is that half.
    #[test]
    fn a_spread_splits_at_its_fold_every_time() {
        let dir = std::env::temp_dir().join(format!("kpw6-fold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.png");
        let (pw, ph) = (1800, 1280);
        let ink = |x: usize, y: usize| {
            (120..ph - 120).contains(&y)
                && ((120..890).contains(&x) || (1010..1680).contains(&x))
                && (x / 4 + y / 7).is_multiple_of(6)
        };
        let px = (0..pw * ph).map(|i| if ink(i % pw, i / pw) { 20 } else { 255 }).collect();
        let g = Gray { w: pw, h: ph, px };
        ui::write_png(&g, path.to_str().unwrap()).unwrap();
        for ltr in [false, true] {
            let mut o = parse(&[path.to_str().unwrap().to_string()]).unwrap();
            o.ltr = ltr;
            let parts = page_parts(&g, &o);
            assert_eq!(parts, page_parts(&g, &o));
            let (right, left) = if ltr { (parts[1], parts[0]) } else { (parts[0], parts[1]) };
            assert!((945..=955).contains(&right.x) && left.x == 0 && left.w == right.x, "{parts:?}");
            let (w, h) = (1272, 1696);
            let made = |o: &Opts| prepare(&o.pages[0], w, h, o, &mut Timings::default()).unwrap();
            let a = made(&o);
            assert_eq!(a.len(), 2);
            assert!(a.iter().zip(made(&o)).all(|(x, y)| x.px == y.px));
            // The zoom of the first half in reading order is in that half.
            let z = Zoom::new(&o, 0, 0, 0.5, 0.5, w, h, None).unwrap();
            let first = if ltr { left } else { right };
            assert!(z.rect.x >= first.x && z.rect.x + z.rect.w <= first.x + first.w, "{:?} in {first:?}", z.rect);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn spreads_split_shrink_or_turn() {
        // A spread: the top quarter black, the rest white.
        let dir = std::env::temp_dir().join(format!("kpw6-spread-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.png");
        let (pw, ph) = (1600, 1150);
        let px = (0..pw * ph).map(|i| if i / pw < ph / 4 { 0 } else { 255 }).collect();
        ui::write_png(&Gray { w: pw, h: ph, px }, path.to_str().unwrap()).unwrap();
        let (w, h) = (1272, 1696);
        let shown = |extra: &[&str]| {
            let mut args = vec![path.to_str().unwrap().to_string(), "--no-crop".into()];
            args.extend(extra.iter().map(|s| s.to_string()));
            let mut o = parse(&args).unwrap();
            o.levels = false;
            o.sharpen = 0.0;
            prepare(&o.pages[0], w, h, &o, &mut Timings::default()).unwrap()
        };
        let split = shown(&[]);
        assert_eq!(split.len(), 2);
        let whole = shown(&["--no-split"]);
        assert_eq!((whole.len(), whole[0].w), (1, w));
        // Turned: one page, upright with the Kindle turned right (the top at the left), filling
        // the screen's height: a third larger than shrunk whole.
        let turned = shown(&["--rotate-spreads"]);
        assert_eq!((turned.len(), turned[0].h), (1, h));
        let g = &turned[0];
        assert!(g.w * g.h > whole[0].w * whole[0].h * 3 / 2, "{}x{}", g.w, g.h);
        let col = |x: usize| (0..g.h).map(|y| g.px[y * g.w + x] as f64).sum::<f64>() / g.h as f64;
        assert!(col(g.w / 10) < 10.0 && col(g.w * 9 / 10) > 245.0, "{} {}", col(g.w / 10), col(g.w * 9 / 10));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// What each touch does in the reader: swipes up and down turn whichever way the book
    /// reads (up is forward, as on a long strip), wherever the finger is lifted.
    #[test]
    fn touches_in_the_reader() {
        let (w, h) = (1272usize, 1696usize);
        let ms = Duration::from_millis;
        for ltr in [false, true] {
            let g = |dx: i64, dy: i64, at: (usize, usize), held: u64| gesture(dx, dy, at, (w, h), ms(held), ltr, false);
            // Taps: the left side is forward in manga order, the right side in book order.
            assert_eq!(g(0, 0, (100, 900), 80), Gesture::Turn(!ltr));
            assert_eq!(g(5, -5, (1200, 900), 80), Gesture::Turn(ltr));
            assert_eq!(g(0, 0, (636, 900), 80), Gesture::Menu);
            assert_eq!(g(0, 0, (636, 50), 80), Gesture::Quit);
            assert_eq!(g(0, 0, (636, 900), 600), Gesture::Zoom);
            // A long press that moved is not a zoom.
            assert_eq!(g(300, 0, (1000, 900), 600), Gesture::Turn(!ltr));
            // Sideways swipes: to the right is forward in manga order.
            assert_eq!(g(400, 30, (1000, 900), 150), Gesture::Turn(!ltr));
            assert_eq!(g(-400, -30, (300, 900), 150), Gesture::Turn(ltr));
            // Up and down, lifted on either side or in the middle: up forward, down back.
            for x in [100, 636, 1200] {
                assert_eq!(g(10, -500, (x, 400), 200), Gesture::Turn(true), "up, lifted at {x}");
                assert_eq!(g(-10, 500, (x, 1400), 200), Gesture::Turn(false), "down, lifted at {x}");
            }
            // Lifted at the top middle after a swipe up: still a turn, not the way out.
            assert_eq!(g(0, -800, (636, 60), 200), Gesture::Turn(true));
            // Diagonal and short moves stay taps where lifted.
            assert_eq!(g(200, -200, (100, 900), 150), Gesture::Turn(!ltr));
            assert_eq!(g(0, -150, (1200, 900), 150), Gesture::Turn(ltr));
        }
    }

    /// 单手翻页 (设置 → 点按翻页): a tap on either side turns forward, so one thumb reads on;
    /// swipes still go back (and forward), the middle is still the menu, the top middle the way
    /// out, a long press still zooms. Off unless chosen; the setting reaches the reader.
    #[test]
    fn one_handed_taps_both_turn_forward() {
        let (w, h) = (1272usize, 1696usize);
        let ms = Duration::from_millis;
        for ltr in [false, true] {
            let g = |dx: i64, dy: i64, at: (usize, usize), held: u64| gesture(dx, dy, at, (w, h), ms(held), ltr, true);
            assert_eq!(g(0, 0, (100, 900), 80), Gesture::Turn(true), "left side");
            assert_eq!(g(0, 0, (1200, 900), 80), Gesture::Turn(true), "right side");
            assert_eq!(g(0, 0, (100, 1650), 80), Gesture::Turn(true), "bottom corner");
            assert_eq!(g(0, 0, (636, 900), 80), Gesture::Menu);
            assert_eq!(g(0, 0, (636, 50), 80), Gesture::Quit);
            assert_eq!(g(0, 0, (636, 900), 600), Gesture::Zoom);
            // Swipes as before: one way back.
            assert_eq!(g(400, 30, (1000, 900), 150), Gesture::Turn(!ltr));
            assert_eq!(g(-400, -30, (300, 900), 150), Gesture::Turn(ltr));
            assert_eq!(g(-10, 500, (636, 1400), 200), Gesture::Turn(false));
        }
        let dir = std::env::temp_dir().join(format!("kpw6-one-hand-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("1.png");
        ui::write_png(&Gray { w: 4, h: 4, px: vec![128; 16] }, f.to_str().unwrap()).unwrap();
        let mut o = parse(&[f.to_str().unwrap().to_string()]).unwrap();
        assert!(!o.one_hand, "off unless chosen");
        let mut s = settings::Settings::load(&dir);
        assert_eq!(s.value("taps"), "sides");
        assert!(s.read_hint().contains("点左侧下一页"));
        s.set("taps", "forward").unwrap();
        settings::Settings::load(&dir).apply(&mut o);
        assert!(o.one_hand);
        assert!(s.read_hint().contains("点两边都是下一页"), "the home screen's hint says so");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A spread turned a quarter turn is read with the Kindle turned right: the touches go by
    /// the picture as it is held (the screen's bottom is the left as read, its top the right,
    /// its left edge the top), in both page orders and one-handed; upright pages as before.
    #[test]
    fn touches_on_a_turned_spread_go_by_the_picture() {
        let (w, h) = (1272usize, 1696usize);
        let ms = Duration::from_millis;
        for ltr in [false, true] {
            for one_hand in [false, true] {
                let g = |dx: i64, dy: i64, at: (usize, usize), held: u64| {
                    let (dx, dy, at, size) = as_read(dx, dy, at, (w, h), true);
                    gesture(dx, dy, at, size, ms(held), ltr, one_hand)
                };
                // The left as read (the screen's bottom) and the right (its top).
                let (left, right) = if one_hand { (true, true) } else { (!ltr, ltr) };
                assert_eq!(g(0, 0, (636, 1600), 80), Gesture::Turn(left), "ltr {ltr} one-hand {one_hand}");
                assert_eq!(g(0, 0, (636, 100), 80), Gesture::Turn(right), "ltr {ltr} one-hand {one_hand}");
                // The middle is the menu; the top middle as read (the screen's left edge) the way out.
                assert_eq!(g(0, 0, (636, 848), 80), Gesture::Menu);
                assert_eq!(g(0, 0, (60, 848), 80), Gesture::Quit);
                // The screen's top middle is the right side as read now: a turn, not the way out.
                assert_ne!(g(0, 0, (636, 50), 80), Gesture::Quit);
                assert_eq!(g(0, 0, (636, 848), 600), Gesture::Zoom);
                // Swipes as read: up the screen is to the right as read (forward in manga order).
                assert_eq!(g(30, -400, (636, 700), 150), Gesture::Turn(!ltr));
                assert_eq!(g(-30, 400, (636, 1000), 150), Gesture::Turn(ltr));
                // Across the screen is up and down as read: up as read is forward.
                assert_eq!(g(-500, 10, (300, 848), 200), Gesture::Turn(true));
                assert_eq!(g(500, -10, (1000, 848), 200), Gesture::Turn(false));
            }
        }
        // Upright: unchanged.
        assert_eq!(as_read(5, -7, (100, 900), (w, h), false), (5, -7, (100, 900), (w, h)));
    }

    #[test]
    fn zoom_shows_where_pressed_and_stays_inside_the_page() {
        // A page: black on the left, white on the right, a mid-gray band along the bottom.
        let dir = std::env::temp_dir().join(format!("kpw6-zoom-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.png");
        let (pw, ph) = (600, 800);
        let px = (0..pw * ph)
            .map(|i| {
                if i / pw >= 700 {
                    128
                } else if i % pw < 300 {
                    0
                } else {
                    255
                }
            })
            .collect();
        ui::write_png(&Gray { w: pw, h: ph, px }, path.to_str().unwrap()).unwrap();
        let mut o = parse(&[path.to_str().unwrap().to_string(), "--no-crop".into()]).unwrap();
        o.levels = false;
        let (w, h) = (1272, 1696);
        // Pressed in the black half, near the top: a black view, as big as the screen allows.
        let mut z = Zoom::new(&o, 0, 0, 0.1, 0.1, w, h, None).unwrap();
        let g = z.render(w, h, &o);
        assert!(g.w <= w && g.h <= h && g.w * g.h > w * h / 2, "{}x{}", g.w, g.h);
        assert!(mean(&g) < 10.0, "{}", mean(&g));
        // The view is a quarter of the page, kept inside it: its centre is a quarter in.
        assert_eq!((z.cx.round(), z.cy.round()), ((pw / 4) as f64, (ph / 4) as f64));
        // Panned right, as far as it goes: white; then down to the band.
        for _ in 0..5 {
            z.pan(0.5, 0.0, w, h);
        }
        assert!(mean(&z.render(w, h, &o)) > 245.0);
        assert_eq!(z.cx.round(), (pw * 3 / 4) as f64);
        for _ in 0..5 {
            z.pan(0.0, 0.5, w, h);
        }
        let g = z.render(w, h, &o);
        let band = &g.px[(g.h - 10) * g.w..];
        assert!(band.iter().all(|&v| (100..160).contains(&v)), "the band at the bottom of the view");
        // Pressed outside the page (beside it on screen): the nearest edge.
        let mut z = Zoom::new(&o, 0, 0, -3.0, 9.0, w, h, None).unwrap();
        z.render(w, h, &o);
        assert_eq!((z.cx.round(), z.cy.round()), ((pw / 4) as f64, (ph * 3 / 4) as f64));
        assert!(Zoom::new(&o, 0, 1, 0.5, 0.5, w, h, None).is_err(), "no second part");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
