//! The reading menu: a tap in the middle of a page lays a top bar and a bottom panel over it
//! with where you are (chapter, page n of N), a progress bar to jump anywhere in the chapter,
//! previous/next chapter and a list of all of them (when the caller has chapters) and the front
//! light. A tap on the page area between them closes the menu.

use std::time::{Duration, Instant};

use crate::hal::display::{wfm_by_name, Display};
use crate::hal::input::{Phase, TouchDevice};
use crate::img::pipeline::Gray;
use crate::ui::{self, Fonts, Rect, BLACK, GRAY, LIGHT, WHITE};

const TOP: usize = 140;
const PANEL: usize = 430;
const PAD: usize = 40;
const T_BIG: f32 = 48.0;
const T_SMALL: f32 = 34.0;

/// What the reader knows that the menu shows.
pub struct Info<'a> {
    pub title: &'a str,
    /// Current file (0-based) and how many there are.
    pub page: usize,
    pub pages: usize,
    /// The chapters (or a folder's books) and which one this is; empty: none.
    pub chapters: &'a [String],
    pub current: usize,
    /// Manga order: page 1 sits at the right end of the progress bar.
    pub rtl: bool,
    /// The direction can be switched here (for this comic or folder).
    pub flip_dir: bool,
    /// The bookmarked pages (0-based), shown on the progress bar; None: no bookmarks here.
    pub marks: Option<&'a [usize]>,
    /// How much of each chapter (as `chapters`) was read, 1.0 finished, for a line under it in
    /// the list; None for one not known (empty: none known).
    pub parts: &'a [Option<f32>],
    /// The pages are shown inverted (反色), for its button.
    pub invert: bool,
    /// The page (0-based) read before the last jump in this chapter or book, for 回到第 N 页.
    pub back: Option<usize>,
    /// Another chapter (or book) read before the last jump from the list: its name and the page
    /// (0-based) it was left at, for its own 回到 button.
    pub back_chapter: Option<(&'a str, usize)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Out {
    Close,
    /// Switch 反色 (the reader shows the page again the other way).
    Invert,
    /// Go to this file (0-based).
    Jump(usize),
    /// 回到第 N 页: back to where reading was before the last jump (the reader knows where).
    Back,
    /// 回到 the chapter (or book) read before the last jump from the list.
    BackChapter,
    /// Leave the reader.
    Quit,
    /// The previous (false) or next (true) chapter.
    Chapter(bool),
    /// Chapter i of `Info::chapters`, picked from the list.
    Goto(usize),
    /// Switch the page direction (of this comic or folder).
    Direction,
}

impl Info<'_> {
    fn prev_chapter(&self) -> bool {
        self.current > 0 && self.current < self.chapters.len()
    }
    fn next_chapter(&self) -> bool {
        self.current + 1 < self.chapters.len()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    Quit,
    Bar,
    Chapter(bool),
    Light(i32),
    /// The warm light a step warmer (1) or cooler (-1).
    Warm(i32),
    /// 反色 on or off.
    Invert,
    Close,
    /// The chapter list.
    Toc,
    Direction,
    /// Bookmark this page, or take its bookmark away.
    Mark,
    /// The list of bookmarks.
    Marks,
    /// 回到第 N 页: the page read before the last jump.
    Back,
    /// 回到 the chapter read before the last jump from the list.
    BackChapter,
}

/// Front light level 0..=max through powerd (None off a Kindle).
pub fn light() -> Option<(i32, i32)> {
    let get = |p: &str| -> Option<i32> {
        let o = std::process::Command::new("lipc-get-prop").args(["com.lab126.powerd", p]).output().ok()?;
        String::from_utf8_lossy(&o.stdout).trim().parse().ok().filter(|_| o.status.success())
    };
    Some((get("flIntensity")?, get("flMaxIntensity")?))
}

/// The warm light's level and its top (0..=top) through powerd, as KOReader does on these
/// Kindles (currentAmberLevel); None without one, or off a Kindle. Never set but on a tap.
pub fn warmth() -> Option<(i32, i32)> {
    static TOP: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let get = |p: &str| -> Option<String> {
        let o = std::process::Command::new("lipc-get-prop").args(["com.lab126.powerd", p]).output().ok()?;
        o.status.success().then(|| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    warmth_by(&get, &TOP)
}

/// [`warmth`] with `get` asking powerd: the level each time, the top once (kept in `top`), and
/// only when there is a level.
fn warmth_by(get: &dyn Fn(&str) -> Option<String>, top: &std::sync::OnceLock<Option<String>>) -> Option<(i32, i32)> {
    let level = get("currentAmberLevel")?;
    warmth_from(Some(&level), top.get_or_init(|| get("maxAmberLevel")).as_deref())
}

/// The warm light from powerd's answers: the level, and the top it reports (none reported:
/// 24, powerd's range as KOReader has it); None unless the level is a number in 0..=top and
/// a top it reports is 1..=100.
fn warmth_from(level: Option<&str>, top: Option<&str>) -> Option<(i32, i32)> {
    let top = match top {
        Some(t) => t.parse::<i32>().ok().filter(|t| (1..=100).contains(t))?,
        None => 24,
    };
    let v = level?.parse::<i32>().ok().filter(|v| (0..=top).contains(v))?;
    Some((v, top))
}

fn set_warmth(v: i32) -> bool {
    std::process::Command::new("lipc-set-prop")
        .args(["-i", "com.lab126.powerd", "currentAmberLevel", &v.to_string()])
        .status()
        .is_ok_and(|s| s.success())
}

/// The front light and the warm light, each level and top, as the menu shows them.
#[derive(Clone, Copy, Debug, Default)]
struct Lights {
    front: Option<(i32, i32)>,
    warm: Option<(i32, i32)>,
}

/// The row above the progress bar (反色, the warm light).
const WARM_ROW: usize = 170;

fn set_light(v: i32) -> bool {
    std::process::Command::new("lipc-set-prop")
        .args(["-i", "com.lab126.powerd", "flIntensity", &v.to_string()])
        .status()
        .is_ok_and(|s| s.success())
}

/// Bar position (x on screen) → file index, and back.
fn bar_rect(w: usize, h: usize) -> Rect {
    Rect::new(PAD, h - PANEL + 70, w - 2 * PAD, 110)
}

fn page_at(x: usize, bar: Rect, info: &Info) -> usize {
    let f = (x.clamp(bar.x, bar.x + bar.w - 1) - bar.x) as f64 / (bar.w - 1).max(1) as f64;
    let f = if info.rtl { 1.0 - f } else { f };
    ((f * (info.pages.max(1) - 1) as f64).round() as usize).min(info.pages.saturating_sub(1))
}

fn x_of(page: usize, bar: Rect, info: &Info) -> usize {
    let f = if info.pages > 1 { page as f64 / (info.pages - 1) as f64 } else { 0.0 };
    let f = if info.rtl { 1.0 - f } else { f };
    bar.x + (f * (bar.w - 1) as f64).round() as usize
}

/// A time as local "12-15 09:30" (month-day hour:minute).
pub fn day_time(t: std::time::SystemTime) -> String {
    // (`as _`: libc's time_t is the type localtime_r takes, whatever its width on this target.)
    let secs = t.duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()) as _;
    // SAFETY: localtime_r writes the tm we pass and nothing else.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return String::new();
    }
    format!("{:02}-{:02} {:02}:{:02}", tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min)
}

/// Local (year, month, day) of a Unix time; and of now with `None`.
pub fn local_ymd(secs: Option<i64>) -> Option<(i32, u32, u32)> {
    // SAFETY: time(NULL) only returns; localtime_r writes the tm we pass and nothing else.
    let t = secs.map_or_else(|| unsafe { libc::time(std::ptr::null_mut()) }, |s| s as _);
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    (!unsafe { libc::localtime_r(&t, &mut tm) }.is_null()).then_some((
        tm.tm_year + 1900,
        tm.tm_mon as u32 + 1,
        tm.tm_mday as u32,
    ))
}

fn centered(f: &Fonts, g: &mut Gray, r: Rect, size: f32, color: u8, s: &str) {
    let line = f.fit(size, s, r.w.saturating_sub(16));
    let tw = f.width(size, &line);
    let em = f.ascent(size) - f.descent(size);
    let y = (r.y as f32 + (r.h as f32 - em) / 2.0).max(0.0) as usize;
    f.draw(g, r.x + r.w.saturating_sub(tw) / 2, y, size, color, &line, r);
}

/// The page with the menu drawn over it, and where its buttons are. `shown` is the page the bar
/// marks (it follows the finger while dragging).
/// The two lines of the button that goes back to chapter `name`, page `page` (0-based).
fn chapter_back_lines(name: &str, page: usize) -> (String, String) {
    (format!("回到 {}", name.trim()), format!("第 {} 页", page + 1))
}

/// The button that goes back to page `b` (0-based).
fn back_label(b: usize) -> String {
    format!("回到第 {} 页", b + 1)
}

fn draw(
    f: &Fonts,
    page: &Gray,
    info: &Info,
    shown: usize,
    lights: Lights,
    marks: &[usize],
    status: &str,
) -> (Gray, Vec<(Rect, Hit)>) {
    let Lights { front: light, warm } = lights;
    let mut g = page.clone();
    let (w, h) = (g.w, g.h);
    let mut hits = Vec::new();
    // Top bar: back, title, page.
    ui::fill(&mut g, Rect::new(0, 0, w, TOP), WHITE);
    ui::fill(&mut g, Rect::new(0, TOP - 4, w, 4), BLACK);
    let back = Rect::new(0, 0, 230, TOP - 4);
    centered(f, &mut g, back, T_BIG, BLACK, "返回");
    hits.push((back, Hit::Quit));
    ui::fill(&mut g, Rect::new(230, 30, 2, TOP - 64), LIGHT);
    // Right: the chapter list when there are chapters, else the page number.
    let pw = if info.chapters.len() > 1 {
        let r = Rect::new(w - 230, 0, 230, TOP - 4);
        ui::fill(&mut g, Rect::new(w - 232, 30, 2, TOP - 64), LIGHT);
        centered(f, &mut g, r, T_BIG, BLACK, "目录");
        hits.push((r, Hit::Toc));
        230 - PAD
    } else {
        let pg = format!("{} / {}", shown + 1, info.pages);
        let pw = f.width(T_SMALL, &pg);
        f.draw(&mut g, w - PAD - pw, (TOP - 46) / 2, T_SMALL, GRAY, &pg, Rect::new(0, 0, w, TOP));
        pw
    };
    // The bookmarks, when there are any: their list, left of that.
    let pw = if marks.is_empty() || info.marks.is_none() {
        pw
    } else {
        let x = w - pw - PAD - 230 - 20;
        let r = Rect::new(x, 0, 230, TOP - 4);
        ui::fill(&mut g, Rect::new(x - 2, 30, 2, TOP - 64), LIGHT);
        centered(f, &mut g, r, T_BIG, BLACK, &format!("书签 {}", marks.len()));
        hits.push((r, Hit::Marks));
        pw + 250
    };
    let tw = w - 260 - pw - PAD - 30;
    let title = f.fit(T_BIG, info.title, tw);
    f.draw(&mut g, 260, (TOP - 64) / 2, T_BIG, BLACK, &title, Rect::new(260, 0, tw, TOP));
    // Bottom panel: a row for 反色 (and the warm light, when there is one), the progress bar,
    // then chapter and light buttons.
    let py = h - PANEL - WARM_ROW;
    ui::fill(&mut g, Rect::new(0, py, w, h - py), WHITE);
    ui::fill(&mut g, Rect::new(0, py, w, 4), BLACK);
    let label = format!("第 {} 页，共 {} 页", shown + 1, info.pages);
    f.draw(&mut g, PAD, py + 22, T_SMALL, GRAY, &label, Rect::new(0, py, w, PANEL));
    // The direction, after it: a button when it can be switched here.
    let dir = if info.rtl { "从右往左" } else { "从左往右" };
    let dx = PAD + f.width(T_SMALL, &label) + 24;
    let mx = if info.flip_dir {
        let text = format!("{dir} · 换");
        let r = Rect::new(dx, py + 12, f.width(T_SMALL, &text) + 36, 56);
        ui::frame(&mut g, r, 2, BLACK);
        f.draw(&mut g, r.x + 18, py + 22, T_SMALL, BLACK, &text, r);
        hits.push((r, Hit::Direction));
        r.x + r.w + 24
    } else {
        let text = format!("（{dir}）");
        f.draw(&mut g, dx, py + 22, T_SMALL, GRAY, &text, Rect::new(0, py, w, PANEL));
        dx + f.width(T_SMALL, &text) + 24
    };
    // The bookmark of the page being read (not the one the bar points at while dragging).
    if info.marks.is_some() {
        let text = if marks.contains(&info.page) { "删书签" } else { "加书签" };
        let r = Rect::new(mx, py + 12, f.width(T_SMALL, text) + 36, 56);
        ui::frame(&mut g, r, 2, BLACK);
        f.draw(&mut g, r.x + 18, py + 22, T_SMALL, BLACK, text, r);
        hits.push((r, Hit::Mark));
    }
    // 回到第 N 页, after a jump: next in this row (it fits beside the longest page numbers and
    // status on the Kindle's screen; on a narrower one, only when it fits).
    if let Some(b) = info.back {
        let after = hits.iter().filter(|(r, _)| r.y == py + 12).map(|(r, _)| r.x + r.w + 24).max().unwrap_or(mx);
        let text = back_label(b);
        let r = Rect::new(after.max(mx), py + 12, f.width(T_SMALL, &text) + 36, 56);
        if r.x + r.w + 24 + f.width(T_SMALL, status) + PAD <= w {
            ui::frame(&mut g, r, 2, BLACK);
            f.draw(&mut g, r.x + 18, py + 22, T_SMALL, BLACK, &text, r);
            hits.push((r, Hit::Back));
        }
    }
    let sw = f.width(T_SMALL, status);
    f.draw(&mut g, w - PAD - sw, py + 22, T_SMALL, GRAY, status, Rect::new(w / 2, py, w / 2, PANEL));
    let bar = bar_rect(w, h);
    let line_y = bar.y + bar.h / 2;
    ui::fill(&mut g, Rect::new(bar.x, line_y - 3, bar.w, 6), LIGHT);
    let (x0, xc) = (x_of(0, bar, info), x_of(shown, bar, info));
    let (a, b) = (x0.min(xc), x0.max(xc));
    ui::fill(&mut g, Rect::new(a, line_y - 5, b - a + 1, 10), BLACK);
    // Bookmarks: a tick above the bar at each.
    for &m in marks.iter().filter(|&&m| m < info.pages) {
        ui::fill(&mut g, Rect::new(x_of(m, bar, info).saturating_sub(4), line_y - 52, 8, 20), BLACK);
    }
    let knob = Rect::new(xc.saturating_sub(18).min(w - 36), line_y - 30, 36, 60);
    ui::fill(&mut g, knob, BLACK);
    hits.push((Rect::new(0, bar.y, w, bar.h), Hit::Bar));
    let by = h - 210;
    let bw = (w - 2 * PAD - 4 * 20) / 5;
    let light_label =
        light.map_or("—".to_string(), |(v, m)| if v == 0 { "灯 关".into() } else { format!("灯 {v}/{m}") });
    let buttons: [(&str, Option<Hit>); 5] = [
        ("上一话", info.prev_chapter().then_some(Hit::Chapter(false))),
        ("暗", light.filter(|l| l.0 > 0).map(|_| Hit::Light(-1))),
        (&light_label, None),
        ("亮", light.filter(|l| l.0 < l.1).map(|_| Hit::Light(1))),
        ("下一话", info.next_chapter().then_some(Hit::Chapter(true))),
    ];
    for (i, (label, hit)) in buttons.into_iter().enumerate() {
        let r = Rect::new(PAD + i * (bw + 20), by, bw, 150);
        let on = hit.is_some();
        if i != 2 {
            ui::frame(&mut g, r, 3, if on { BLACK } else { LIGHT });
        }
        centered(f, &mut g, r, if i == 2 { T_SMALL } else { T_BIG }, if on || i == 2 { BLACK } else { LIGHT }, label);
        if let Some(hit) = hit {
            hits.push((r, hit));
        }
    }
    let wy = py + 75;
    {
        let r = Rect::new(PAD, wy, bw, 130);
        let label = if info.invert { "反色 开" } else { "反色" };
        if info.invert {
            ui::fill(&mut g, r, BLACK);
        } else {
            ui::frame(&mut g, r, 3, BLACK);
        }
        centered(f, &mut g, r, T_SMALL, if info.invert { WHITE } else { BLACK }, label);
        hits.push((r, Hit::Invert));
    }
    // 回到 the chapter read before the jump from the list: the row's last place (the warm light
    // takes the three before it), the chapter on one line (cut short), the page on the next.
    if let Some((name, page)) = info.back_chapter {
        let r = Rect::new(PAD + 4 * (bw + 20), wy, bw, 130);
        ui::frame(&mut g, r, 3, BLACK);
        let (top, bottom) = chapter_back_lines(name, page);
        centered(f, &mut g, Rect::new(r.x, r.y + 8, r.w, 62), T_SMALL, BLACK, &top);
        centered(f, &mut g, Rect::new(r.x, r.y + 64, r.w, 58), T_SMALL, GRAY, &bottom);
        hits.push((r, Hit::BackChapter));
    }
    if let Some((v, m)) = warm {
        let row: [(String, Option<Hit>); 3] = [
            ("冷".into(), (v > 0).then_some(Hit::Warm(-1))),
            (format!("暖光 {v}/{m}"), None),
            ("暖".into(), (v < m).then_some(Hit::Warm(1))),
        ];
        for (k, (label, hit)) in row.into_iter().enumerate() {
            let r = Rect::new(PAD + (k + 1) * (bw + 20), wy, bw, 130);
            let on = hit.is_some();
            if k != 1 {
                ui::frame(&mut g, r, 3, if on { BLACK } else { LIGHT });
            }
            centered(
                f,
                &mut g,
                r,
                if k == 1 { T_SMALL } else { T_BIG },
                if on || k == 1 { BLACK } else { LIGHT },
                &label,
            );
            if let Some(hit) = hit {
                hits.push((r, hit));
            }
        }
    }
    hits.push((Rect::new(0, TOP, w, py - TOP), Hit::Close));
    (g, hits)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TocHit {
    Close,
    Screen(bool),
    Pick(usize),
    /// 跳到…: a number on a keypad ([`crate::jump`]).
    Jump,
}

const TOC_COLS: usize = 2;
const TOC_ROW: usize = 124;
const TOC_FOOT: usize = 150;

fn toc_per_screen(h: usize) -> usize {
    TOC_COLS * ((h - TOP - 30 - TOC_FOOT) / TOC_ROW).max(1)
}

/// The chapter list, a screen at a time: the current one dark, a tap picks one.
/// A list to pick from, a screen at a time: the chapters (目录), or the bookmarks.
struct List<'a> {
    title: String,
    labels: &'a [String],
    /// The one shown dark (the chapter read, the bookmark of the page read).
    current: Option<usize>,
    /// What the log calls it ("toc", "marks"), for the tests that tap it.
    name: &'static str,
    /// How much of each was read (a line along the bottom of its box), where known.
    parts: &'a [Option<f32>],
    /// 跳到…: a number typed finds one by name (the chapters).
    jump: bool,
}

impl<'a> List<'a> {
    fn toc(info: &Info<'a>) -> Self {
        List {
            title: format!("目录（共 {} 话）", info.chapters.len()),
            labels: info.chapters,
            current: Some(info.current),
            name: "toc",
            parts: info.parts,
            jump: true,
        }
    }
}

/// The labels of bookmarks on pages `marks` (0-based, in order).
fn mark_labels(marks: &[usize]) -> Vec<String> {
    marks.iter().map(|m| format!("第 {} 页", m + 1)).collect()
}

/// The list's screen `screen`; `found`: the one a jump found, marked grey, and `note` what the
/// jump says, in place of the title.
fn draw_toc(
    f: &Fonts,
    w: usize,
    h: usize,
    list: &List,
    screen: usize,
    found: Option<usize>,
    note: Option<&str>,
) -> (Gray, Vec<(Rect, TocHit)>) {
    let mut g = Gray::new(w, h, WHITE);
    let mut hits = Vec::new();
    let per = toc_per_screen(h);
    let screens = list.labels.len().div_ceil(per).max(1);
    match note {
        Some(n) => {
            let line = f.fit(T_SMALL, n, w - 240 - PAD);
            f.draw(&mut g, PAD, (TOP - 46) / 2, T_SMALL, BLACK, &line, Rect::new(0, 0, w - 240, TOP));
        }
        None => {
            f.draw(&mut g, PAD, (TOP - 64) / 2, T_BIG, BLACK, &list.title, Rect::new(0, 0, w - 240, TOP));
        }
    }
    let close = Rect::new(w - 230, 0, 230, TOP - 4);
    ui::fill(&mut g, Rect::new(w - 232, 30, 2, TOP - 64), LIGHT);
    centered(f, &mut g, close, T_BIG, BLACK, "关闭");
    hits.push((close, TocHit::Close));
    ui::fill(&mut g, Rect::new(0, TOP - 4, w, 4), BLACK);
    let cw = (w - 2 * PAD - (TOC_COLS - 1) * 20) / TOC_COLS;
    for (k, label) in list.labels.iter().enumerate().skip(screen * per).take(per) {
        let j = k - screen * per;
        // Down the first column, then the second: the list reads like a book's contents.
        let rows = per / TOC_COLS;
        let r = Rect::new(PAD + (j / rows) * (cw + 20), TOP + 30 + (j % rows) * TOC_ROW, cw, TOC_ROW - 20);
        let dark = Some(k) == list.current;
        if dark {
            ui::fill(&mut g, r, BLACK);
            centered(f, &mut g, r, T_SMALL, WHITE, label);
        } else if Some(k) == found {
            ui::fill(&mut g, r, LIGHT);
            ui::frame(&mut g, r, 6, BLACK);
            centered(f, &mut g, r, T_SMALL, BLACK, label);
        } else {
            ui::frame(&mut g, r, 3, BLACK);
            centered(f, &mut g, r, T_SMALL, BLACK, label);
        }
        // How far it was read: a line along the bottom, inside the frame.
        if let Some(Some(part)) = list.parts.get(k) {
            let len = ((r.w - 28) as f32 * part.clamp(0.0, 1.0)).round() as usize;
            ui::fill(&mut g, Rect::new(r.x + 14, r.y + r.h - 14, len.max(6), 6), if dark { WHITE } else { BLACK });
        }
        hits.push((r, TocHit::Pick(k)));
    }
    let fy = h - TOC_FOOT;
    ui::fill(&mut g, Rect::new(0, fy, w, 3), BLACK);
    let third = w / 3;
    for (fwd, x, label, on) in [(false, 0, "上一页", screen > 0), (true, w - third, "下一页", screen + 1 < screens)]
    {
        let r = Rect::new(x, fy + 3, third, TOC_FOOT - 3);
        centered(f, &mut g, r, T_BIG, if on { BLACK } else { LIGHT }, label);
        if on {
            hits.push((r, TocHit::Screen(fwd)));
        }
    }
    let mid = Rect::new(third, fy + 3, third, TOC_FOOT - 3);
    if list.jump && list.labels.len() > 1 {
        let b = Rect::new(mid.x + 20, mid.y + 20, mid.w - 40, mid.h - 40);
        ui::frame(&mut g, b, 3, BLACK);
        centered(f, &mut g, b, T_SMALL, BLACK, &format!("跳到… · {} / {screens}", screen + 1));
        hits.push((b, TocHit::Jump));
    } else {
        centered(f, &mut g, mid, T_SMALL, GRAY, &format!("{} / {screens}", screen + 1));
    }
    (g, hits)
}

/// The keypad screen of 跳到…: what was typed, how it is found ([`crate::jump::HINT`]), the
/// keys.
fn draw_pad(f: &Fonts, w: usize, h: usize, typed: &str) -> (Gray, Vec<(Rect, crate::jump::Key)>) {
    let mut g = Gray::new(w, h, WHITE);
    f.draw(&mut g, PAD, (TOP - 64) / 2, T_BIG, BLACK, "跳到第几话", Rect::new(0, 0, w, TOP));
    ui::fill(&mut g, Rect::new(0, TOP - 4, w, 4), BLACK);
    let field = Rect::new(PAD, TOP + 40, w - 2 * PAD, 150);
    ui::frame(&mut g, field, 3, BLACK);
    if typed.is_empty() {
        centered(f, &mut g, field, T_SMALL, GRAY, "输入数字");
    } else {
        centered(f, &mut g, field, T_BIG * 1.4, BLACK, typed);
    }
    let lh = (T_SMALL * 1.4) as usize;
    let mut y = field.y + field.h + 30;
    for line in f.wrap(T_SMALL, crate::jump::HINT, w - 2 * PAD, 3) {
        f.draw(&mut g, PAD, y, T_SMALL, GRAY, &line, Rect::new(0, 0, w, h));
        y += lh;
    }
    let top = y + 40;
    let keys = crate::jump::pad_keys(Rect::new(PAD, top, w - 2 * PAD, h.saturating_sub(top + PAD)));
    crate::jump::draw_keys(f, &mut g, &keys, T_BIG);
    (g, keys)
}

/// The keypad until 跳过去 with a number typed (Some) or 取消 (None).
fn pad(
    d: &mut Display,
    t: &mut TouchDevice,
    f: &Fonts,
    last_input: &mut Instant,
    idle: Duration,
) -> Result<Option<String>, String> {
    use crate::jump::Key;
    let mut typed = String::new();
    let mut fast = false;
    let mut keys = Vec::new();
    let mut redraw = true;
    let mut down: Option<Option<Key>> = None;
    while last_input.elapsed() < idle {
        if redraw {
            let (g, k) = draw_pad(f, d.w(), d.h(), &typed);
            keys = k;
            show(d, &g, fast)?;
            fast = true;
            redraw = false;
            outln!("menu pad {typed:?}");
            if std::env::var_os("KPW6_TAP_FIFO").is_some() {
                for (r, k) in &keys {
                    outln!("pad-hit {k:?} {} {} {} {}", r.x, r.y, r.w, r.h);
                }
            }
        }
        for ev in t.poll(idle.saturating_sub(last_input.elapsed())).map_err(|e| e.to_string())? {
            let (x, y) = crate::map_touch(t, d, &ev);
            let at = keys.iter().find(|(r, _)| r.contains(x, y)).map(|(_, k)| *k);
            match ev.phase {
                Phase::Down => down = Some(at),
                Phase::Move => {}
                Phase::Up => {
                    let Some(first) = down.take() else { continue };
                    if first != at || !crate::accept_tap(last_input) {
                        continue;
                    }
                    match at {
                        Some(Key::Cancel) => return Ok(None),
                        Some(Key::Go) if typed.parse::<f64>().is_ok() => return Ok(Some(typed)),
                        Some(k) => {
                            crate::jump::typed(&mut typed, k);
                            redraw = true;
                        }
                        None => {}
                    }
                }
            }
        }
    }
    Ok(None)
}

/// A list (the chapters, the bookmarks) until one is picked (Some) or it is closed (None).
fn toc(
    d: &mut Display,
    t: &mut TouchDevice,
    f: &Fonts,
    list: &List,
    last_input: &mut Instant,
    idle: Duration,
) -> Result<Option<usize>, String> {
    let per = toc_per_screen(d.h());
    let screens = list.labels.len().div_ceil(per).max(1);
    let mut screen = list.current.unwrap_or(0) / per;
    let say = |hits: &[(Rect, TocHit)], screen: usize| {
        outln!("menu {} {}/{screens}", list.name, screen + 1);
        if std::env::var_os("KPW6_TAP_FIFO").is_some() {
            for (r, h) in hits {
                outln!("{}-hit {h:?} {} {} {} {}", list.name, r.x, r.y, r.w, r.h);
            }
        }
    };
    // What a jump found, and what it says.
    let mut found: Option<usize> = None;
    let mut note: Option<String> = None;
    let (g, mut hits) = draw_toc(f, d.w(), d.h(), list, screen, None, None);
    show(d, &g, false)?;
    say(&hits, screen);
    let mut down: Option<Option<TocHit>> = None;
    while last_input.elapsed() < idle {
        // Nothing changes on its own here: wait for a tap or the idle timeout.
        for ev in t.poll(idle.saturating_sub(last_input.elapsed())).map_err(|e| e.to_string())? {
            let (x, y) = crate::map_touch(t, d, &ev);
            let at = hits.iter().find(|(r, _)| r.contains(x, y)).map(|(_, h)| *h);
            match ev.phase {
                Phase::Down => down = Some(at),
                Phase::Move => {}
                Phase::Up => {
                    let Some(first) = down.take() else { continue };
                    if first != at || at.is_none() || !crate::accept_tap(last_input) {
                        continue;
                    }
                    match at.unwrap() {
                        TocHit::Close => return Ok(None),
                        TocHit::Pick(k) => return Ok(Some(k)),
                        TocHit::Screen(fwd) => {
                            screen = if fwd { screen + 1 } else { screen.saturating_sub(1) };
                            let (g, h) = draw_toc(f, d.w(), d.h(), list, screen, found, note.as_deref());
                            hits = h;
                            show(d, &g, false)?;
                            say(&hits, screen);
                        }
                        TocHit::Jump => {
                            // Not opened: the list goes to the one found, marked, and says it.
                            if let Some(typed) = pad(d, t, f, last_input, idle)? {
                                if let Some(fd) = crate::jump::find(list.labels, &typed) {
                                    let said = crate::jump::said(list.labels, &typed, fd);
                                    outln!("menu {} jump {typed} -> {fd:?} {said}", list.name);
                                    (found, note, screen) = (Some(fd.index()), Some(said), fd.index() / per);
                                }
                            }
                            let (g, h) = draw_toc(f, d.w(), d.h(), list, screen, found, note.as_deref());
                            hits = h;
                            show(d, &g, false)?;
                            say(&hits, screen);
                        }
                    }
                }
            }
        }
    }
    Ok(None)
}

/// Under test (synthetic taps), say where the buttons are, like pica ui's screens.
fn print_hits(hits: &[(Rect, Hit)]) {
    if std::env::var_os("KPW6_TAP_FIFO").is_some() {
        for (r, h) in hits {
            outln!("menu-hit {h:?} {} {} {} {}", r.x, r.y, r.w, r.h);
        }
    }
}

fn show(d: &mut Display, g: &Gray, fast: bool) -> Result<(), String> {
    d.blit(g, 0, 0);
    let wfm = wfm_by_name(if fast { "DU" } else { "GC16" }).unwrap();
    d.refresh(0, 0, 0, 0, wfm, false, false).map(|_| ())
}

/// Run the menu over what the screen shows until it is closed or something is chosen. Taps count
/// as activity (`last_input`); after `idle` without one the menu closes.
/// A page saying page `n` could not be shown, why, and what a tap does now.
pub fn error_page(f: &Fonts, w: usize, h: usize, n: usize, why: &str) -> Gray {
    let mut g = Gray::new(w, h, WHITE);
    let mut y = h / 3;
    centered(f, &mut g, Rect::new(0, y, w, 80), T_BIG, BLACK, &format!("第 {n} 页打不开"));
    y += 130;
    let lh = (T_SMALL * 1.4) as usize;
    for line in f.wrap(T_SMALL, why, w - 4 * PAD, 6) {
        let lw = f.width(T_SMALL, &line);
        f.draw(&mut g, w.saturating_sub(lw) / 2, y, T_SMALL, GRAY, &line, Rect::new(0, 0, w, h));
        y += lh;
    }
    y += 60;
    for line in ["往同一边再点一次：重试", "点另一边：回到刚才那页", "点中间：菜单"] {
        centered(f, &mut g, Rect::new(0, y, w, lh), T_SMALL, BLACK, line);
        y += lh + 10;
    }
    g
}

pub fn run(
    d: &mut Display,
    t: &mut TouchDevice,
    f: &Fonts,
    info: &Info,
    last_input: &mut Instant,
    idle: Duration,
    mark: &mut dyn FnMut() -> Option<bool>,
) -> Result<Out, String> {
    // The whole screen (the page centred on white), not the page: the bars span the width.
    let page = &d.snapshot();
    let mut lt = light();
    let mut wm = warmth();
    let mut shown = info.page;
    let mut marks: Vec<usize> = info.marks.unwrap_or_default().to_vec();
    // The clock and the battery as the menu opens (none of its own wakeups to keep them
    // current); the low battery note once per drop.
    let status = match crate::power::status() {
        (line, Some(_)) => format!("{line} · 记得充电"),
        (line, None) => line,
    };
    let (g, mut hits) = draw(f, page, info, shown, Lights { front: lt, warm: wm }, &marks, &status);
    show(d, &g, false)?;
    outln!("menu page {}/{} light {lt:?} status {}", info.page + 1, info.pages, status);
    outln!("menu warmth {wm:?}");
    print_hits(&hits);
    let bar = bar_rect(d.w(), d.h());
    let mut down: Option<(usize, usize, Option<Hit>)> = None;
    while last_input.elapsed() < idle {
        // Nothing changes on its own here: wait for a tap or the idle timeout.
        for ev in t.poll(idle.saturating_sub(last_input.elapsed())).map_err(|e| e.to_string())? {
            let (x, y) = crate::map_touch(t, d, &ev);
            let at = hits.iter().find(|(r, _)| r.contains(x, y)).map(|(_, h)| *h);
            match ev.phase {
                Phase::Down => down = Some((x, y, at)),
                // Dragging along the bar moves the marker (DU: fast enough to follow a finger).
                Phase::Move if matches!(down, Some((_, _, Some(Hit::Bar)))) => {
                    let p = page_at(x, bar, info);
                    if p != shown {
                        shown = p;
                        let (g, h) = draw(f, page, info, shown, Lights { front: lt, warm: wm }, &marks, &status);
                        hits = h;
                        show(d, &g, true)?;
                    }
                }
                Phase::Move => {}
                Phase::Up => {
                    let Some((_, _, first)) = down.take() else { continue };
                    if !crate::accept_tap(last_input) {
                        continue;
                    }
                    // A tap counts where it started (a drag off the bar still jumps).
                    match first {
                        Some(Hit::Quit) if at == first => return Ok(Out::Quit),
                        Some(Hit::Close) if at == first => return Ok(Out::Close),
                        Some(Hit::Chapter(n)) if at == first => return Ok(Out::Chapter(n)),
                        Some(Hit::Direction) if at == first => return Ok(Out::Direction),
                        Some(Hit::Marks) if at == first => {
                            let labels = mark_labels(&marks);
                            let list = List {
                                title: format!("书签（共 {} 个）", marks.len()),
                                labels: &labels,
                                current: marks.iter().position(|&m| m == info.page),
                                name: "marks",
                                parts: &[],
                                jump: false,
                            };
                            match toc(d, t, f, &list, last_input, idle)? {
                                Some(k) if marks[k] == info.page => return Ok(Out::Close),
                                Some(k) => return Ok(Out::Jump(marks[k])),
                                None => {
                                    let (g, h) =
                                        draw(f, page, info, shown, Lights { front: lt, warm: wm }, &marks, &status);
                                    hits = h;
                                    show(d, &g, false)?;
                                    print_hits(&hits);
                                }
                            }
                        }
                        Some(Hit::Toc) if at == first => match toc(d, t, f, &List::toc(info), last_input, idle)? {
                            Some(k) if k == info.current => return Ok(Out::Close),
                            Some(k) => return Ok(Out::Goto(k)),
                            None => {
                                let (g, h) =
                                    draw(f, page, info, shown, Lights { front: lt, warm: wm }, &marks, &status);
                                hits = h;
                                show(d, &g, false)?;
                                outln!("menu page {}/{} light {lt:?} status {}", info.page + 1, info.pages, status);
                                print_hits(&hits);
                            }
                        },
                        Some(Hit::Bar) => {
                            let p = page_at(x, bar, info);
                            return Ok(if p == info.page { Out::Close } else { Out::Jump(p) });
                        }
                        Some(Hit::Mark) if at == first => {
                            // Marked (true) or not (false) now; None when it could not be saved.
                            if let Some(on) = mark() {
                                marks.retain(|&m| m != info.page);
                                if on {
                                    marks.push(info.page);
                                    marks.sort_unstable();
                                }
                                let (g, h) =
                                    draw(f, page, info, shown, Lights { front: lt, warm: wm }, &marks, &status);
                                hits = h;
                                show(d, &g, true)?;
                                print_hits(&hits);
                                outln!("mark page {} {}", info.page + 1, if on { "on" } else { "off" });
                            }
                        }
                        Some(Hit::Invert) if at == first => return Ok(Out::Invert),
                        Some(Hit::BackChapter) if at == first => {
                            if let Some((name, page)) = info.back_chapter {
                                outln!("menu back chapter {} page {}", name.trim(), page + 1);
                                return Ok(Out::BackChapter);
                            }
                        }
                        Some(Hit::Back) if at == first => {
                            if let Some(b) = info.back {
                                outln!("menu back {}", b + 1);
                                return Ok(Out::Back);
                            }
                        }
                        Some(Hit::Warm(dv)) if at == first => {
                            // Only on a tap, a step inside the range powerd reports; read back.
                            if let Some((v, m)) = wm {
                                let nv = (v + dv).clamp(0, m);
                                if nv != v && set_warmth(nv) {
                                    wm = warmth().or(Some((nv, m)));
                                }
                                let (g, h) =
                                    draw(f, page, info, shown, Lights { front: lt, warm: wm }, &marks, &status);
                                hits = h;
                                show(d, &g, true)?;
                                print_hits(&hits);
                                outln!("warmth {v} -> {}", wm.map_or(v, |w| w.0));
                            }
                        }
                        Some(Hit::Light(dv)) if at == first => {
                            if let Some((v, m)) = lt {
                                let nv = (v + dv * if v + dv > 8 || v > 8 { 2 } else { 1 }).clamp(0, m);
                                if set_light(nv) {
                                    lt = light().or(Some((nv, m)));
                                }
                                let (g, h) =
                                    draw(f, page, info, shown, Lights { front: lt, warm: wm }, &marks, &status);
                                hits = h;
                                show(d, &g, true)?;
                                // Printed after the redraw: a test waits for this line, then taps.
                                print_hits(&hits);
                                outln!("light {v} -> {}", lt.map_or(v, |l| l.0));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    Ok(Out::Close)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_maps_both_ways_in_both_directions() {
        let bar = bar_rect(1272, 1696);
        for rtl in [false, true] {
            let info = Info {
                title: "t",
                page: 0,
                pages: 37,
                chapters: &[],
                current: 0,
                rtl,
                flip_dir: false,
                marks: None,
                parts: &[],
                invert: false,
                back: None,
                back_chapter: None,
            };
            for p in 0..37 {
                assert_eq!(page_at(x_of(p, bar, &info), bar, &info), p);
            }
            let left = page_at(0, bar, &info);
            assert_eq!(left, if rtl { 36 } else { 0 });
        }
        let one = Info {
            title: "t",
            page: 0,
            pages: 1,
            chapters: &[],
            current: 0,
            rtl: true,
            flip_dir: false,
            marks: None,
            parts: &[],
            invert: false,
            back: None,
            back_chapter: None,
        };
        assert_eq!(page_at(700, bar, &one), 0);
    }

    /// The chapter list has 跳到… (the bookmarks have not); a jump shows the screen of the one
    /// found, marked (grey, not opened), with what was found in place of the title. The keypad
    /// fits the screen.
    /// The warm light's level and range as powerd reports them: the current level must be a
    /// number inside the range; a range that powerd reports must make sense (none reported:
    /// powerd's 0..=24, the one KOReader goes by on these Kindles).
    #[test]
    fn the_warm_light_is_read_as_powerd_has_it() {
        assert_eq!(warmth_from(Some("5"), Some("24")), Some((5, 24)));
        assert_eq!(warmth_from(Some("0"), None), Some((0, 24)));
        assert_eq!(warmth_from(Some("30"), None), None, "outside the range");
        assert_eq!(warmth_from(Some("5"), Some("0")), None, "a range that makes no sense");
        assert_eq!(warmth_from(Some("5"), Some("x")), None);
        assert_eq!(warmth_from(Some("-1"), Some("24")), None);
        assert_eq!(warmth_from(Some(""), None), None);
        assert_eq!(warmth_from(None, Some("24")), None, "no warm light");
    }

    /// The warm light's top is asked of powerd once (it does not change), the level every time
    /// the menu opens: a menu opening runs no more programs than it needs.
    #[test]
    fn the_warm_lights_top_is_asked_once() {
        let asked = std::cell::RefCell::new(Vec::new());
        let get = |p: &str| -> Option<String> {
            asked.borrow_mut().push(p.to_string());
            Some(if p == "maxAmberLevel" { "24".into() } else { "7".into() })
        };
        let top = std::sync::OnceLock::new();
        assert_eq!(warmth_by(&get, &top), Some((7, 24)));
        assert_eq!(warmth_by(&get, &top), Some((7, 24)));
        assert_eq!(asked.borrow().iter().filter(|p| *p == "maxAmberLevel").count(), 1);
        assert_eq!(asked.borrow().iter().filter(|p| *p == "currentAmberLevel").count(), 2);
        // No level (no warm light): the top is not asked at all.
        let none = |p: &str| -> Option<String> {
            asked.borrow_mut().push(p.to_string());
            None
        };
        let top = std::sync::OnceLock::new();
        asked.borrow_mut().clear();
        assert_eq!(warmth_by(&none, &top), None);
        assert_eq!(*asked.borrow(), ["currentAmberLevel"]);
    }

    /// A row above the progress bar: 反色 always (its state on it), and with a warm light 冷 and
    /// 暖 inside its range; clear of everything else, the panel white to the bottom.
    #[test]
    fn the_menu_has_the_warm_light_when_there_is_one() {
        let Some(f) = Fonts::for_test() else { return };
        let page = Gray::new(1272, 1696, 0x88);
        let info = Info {
            title: "t",
            page: 0,
            pages: 10,
            chapters: &[],
            current: 0,
            rtl: true,
            flip_dir: false,
            marks: Some(&[]),
            parts: &[],
            invert: false,
            back: None,
            back_chapter: None,
        };
        let (g, plain) = draw(&f, &page, &info, 0, Lights { front: Some((5, 24)), warm: None }, &[], "");
        assert!(!plain.iter().any(|(_, h)| matches!(h, Hit::Warm(_))));
        let inv = plain.iter().find(|(_, h)| *h == Hit::Invert).expect("反色").0;
        // Off: its button framed on white; on: dark.
        assert_eq!(g.px[(inv.y + 10) * 1272 + inv.x + 20], WHITE);
        let (g, _) = draw(&f, &page, &Info { invert: true, ..info }, 0, Lights::default(), &[], "");
        assert_eq!(g.px[(inv.y + 10) * 1272 + inv.x + 20], BLACK);
        for (v, down, up) in [(5, true, true), (0, false, true), (24, true, false)] {
            let (_, hits) = draw(&f, &page, &info, 0, Lights { front: Some((5, 24)), warm: Some((v, 24)) }, &[], "");
            let has = |x: Hit| hits.iter().any(|(_, h)| *h == x);
            assert_eq!((has(Hit::Warm(-1)), has(Hit::Warm(1))), (down, up), "at {v}");
            for (i, (a, _)) in hits.iter().enumerate() {
                assert!(a.x + a.w <= 1272 && a.y + a.h <= 1696, "{a:?}");
                for (b, _) in hits.iter().skip(i + 1).filter(|(_, h)| *h != Hit::Close) {
                    assert!(
                        a.x + a.w <= b.x || b.x + b.w <= a.x || a.y + a.h <= b.y || b.y + b.h <= a.y,
                        "{a:?} {b:?}"
                    );
                }
            }
            assert!(has(Hit::Invert));
            let (g, _) = draw(&f, &page, &info, 0, Lights { front: Some((5, 24)), warm: Some((v, 24)) }, &[], "");
            assert_eq!(g.px[1690 * 1272 + 10], WHITE, "the panel white to the bottom");
        }
    }

    #[test]
    fn jumping_in_the_contents_marks_the_chapter() {
        let Some(f) = Fonts::for_test() else { return };
        let chapters: Vec<String> = (1..=200).map(|i| format!("第{i}话")).collect();
        let info = Info {
            title: "t",
            page: 0,
            pages: 10,
            chapters: &chapters,
            current: 0,
            rtl: true,
            flip_dir: false,
            marks: None,
            parts: &[],
            invert: false,
            back: None,
            back_chapter: None,
        };
        let list = List::toc(&info);
        let (_, hits) = draw_toc(&f, 1272, 1696, &list, 0, None, None);
        assert!(hits.iter().any(|(_, h)| *h == TocHit::Jump));
        let labels = mark_labels(&[1, 2]);
        let marks =
            List { title: "书签".into(), labels: &labels, current: None, name: "marks", parts: &[], jump: false };
        assert!(!draw_toc(&f, 1272, 1696, &marks, 0, None, None).1.iter().any(|(_, h)| *h == TocHit::Jump));
        let per = toc_per_screen(1696);
        let k = 150;
        let (g, hits) = draw_toc(&f, 1272, 1696, &list, k / per, Some(k), Some("第151话"));
        let r = hits.iter().find(|(_, h)| *h == TocHit::Pick(k)).expect("on that screen").0;
        assert_eq!(g.px[(r.y + 8) * 1272 + r.x + 30], LIGHT, "marked");
        let other = hits.iter().find(|(_, h)| *h == TocHit::Pick(k + 1)).unwrap().0;
        assert_eq!(g.px[(other.y + 8) * 1272 + other.x + 30], WHITE);
        let (g, keys) = draw_pad(&f, 1272, 1696, "12.5");
        assert_eq!(keys.len(), 14);
        assert!(keys.iter().all(|(r, _)| r.x + r.w <= g.w && r.y + r.h <= g.h && r.y > TOP));
    }

    #[test]
    fn menu_draws_inside_the_page() {
        let Some(f) = Fonts::for_test() else { return };
        let page = Gray::new(1272, 1696, 0x88);
        let chapters: Vec<String> = (1..=45).map(|i| format!("第 {i} 话 · 标题")).collect();
        let info = Info {
            title: "第 3 话 · 一个很长很长很长很长很长很长很长很长很长很长的标题",
            page: 5,
            pages: 20,
            chapters: &chapters[..3],
            current: 2,
            rtl: true,
            flip_dir: true,
            marks: Some(&[5, 12]),
            parts: &[],
            invert: false,
            back: None,
            back_chapter: None,
        };
        let (g, hits) =
            draw(&f, &page, &info, 5, Lights { front: Some((0, 24)), warm: None }, &[5, 12], "21:05 · 电量 87%");
        assert_eq!((g.w, g.h), (1272, 1696));
        for (r, _) in &hits {
            assert!(r.x + r.w <= 1272 && r.y + r.h <= 1696, "{r:?}");
        }
        let has = |h: Hit| hits.iter().any(|(_, x)| *x == h);
        assert!(
            has(Hit::Chapter(false))
                && !has(Hit::Chapter(true))
                && has(Hit::Light(1))
                && !has(Hit::Light(-1))
                && has(Hit::Toc)
                && has(Hit::Direction)
                && has(Hit::Mark)
        );
        // A tick above the bar at each bookmark.
        let bar = bar_rect(1272, 1696);
        let tick_y = bar.y + bar.h / 2 - 42;
        for m in [5, 12] {
            assert_eq!(g.px[tick_y * 1272 + x_of(m, bar, &info)], BLACK);
        }
        assert_ne!(g.px[tick_y * 1272 + x_of(8, bar, &info)], BLACK);
        // 回到第 N 页 after a jump: a button in the same row, fitting beside the rest even with
        // long numbers and a long status; none without a page to go back to.
        assert!(!has(Hit::Back));
        let long = Info { page: 998, pages: 999, back: Some(997), ..info };
        let (_, bh) = draw(
            &f,
            &page,
            &long,
            998,
            Lights { front: Some((0, 24)), warm: None },
            &[5, 998],
            "23:59 · 充电 100% · 记得充电",
        );
        let back = bh.iter().find(|(_, h)| *h == Hit::Back).map(|(r, _)| *r).expect("a 回到 button");
        for (r, h) in &bh {
            let apart = r.x + r.w <= back.x || back.x + back.w <= r.x || r.y + r.h <= back.y || back.y + back.h <= r.y;
            assert!(*h == Hit::Back || apart, "{h:?} {r:?} under {back:?}");
            assert!(r.x + r.w <= 1272, "{h:?} {r:?}");
        }
        assert_eq!(back_label(997), "回到第 998 页");
        // 回到 another chapter: its own button in the 反色 row's last place, naming the chapter
        // (cut short when long) and the page; beside the warm light too; none without one.
        for warm in [None, Some((3, 24))] {
            let long =
                Info { back_chapter: Some(("第 123 话 · 一个很长很长很长很长的标题", 41)), ..info };
            let (g, ch) =
                draw(&f, &page, &long, 5, Lights { front: Some((0, 24)), warm }, &[5, 12], "23:59 · 充电 100%");
            let r = ch.iter().find(|(_, h)| *h == Hit::BackChapter).map(|(r, _)| *r).expect("a 回到 chapter button");
            for (q, h) in &ch {
                let apart = q.x + q.w <= r.x || r.x + r.w <= q.x || q.y + q.h <= r.y || r.y + r.h <= q.y;
                assert!(*h == Hit::BackChapter || *h == Hit::Close || apart, "{h:?} {q:?} under {r:?}");
            }
            assert!(r.x + r.w <= 1272 - PAD + 1 && r.h >= 100, "{r:?}");
            assert!(g.px[(r.y + 2) * 1272 + r.x + 2] == BLACK, "framed");
        }
        assert!(!has(Hit::BackChapter));
        assert_eq!(chapter_back_lines("第 3 话", 11), ("回到 第 3 话".to_string(), "第 12 页".to_string()));
        // No bookmarks here (none given): no button.
        let plain = Info { marks: None, ..info };
        let (_, plain_hits) = draw(&f, &page, &plain, 5, Lights { front: None, warm: None }, &[], "");
        assert!(!plain_hits.iter().any(|(_, h)| matches!(h, Hit::Mark | Hit::Marks)));
        // The list of bookmarks: its button only when there are some.
        assert!(has(Hit::Marks));
        let (_, none) =
            draw(&f, &page, &Info { marks: Some(&[]), ..info }, 5, Lights { front: None, warm: None }, &[], "");
        assert!(none.iter().any(|(_, h)| *h == Hit::Mark) && !none.iter().any(|(_, h)| *h == Hit::Marks));
        // Each bookmark on exactly one screen of its list, the page's own one dark.
        let many: Vec<usize> = (0..40).map(|i| i * 3).collect();
        let labels = mark_labels(&many);
        assert_eq!(labels[2], "第 7 页");
        let list =
            List { title: "书签".into(), labels: &labels, current: Some(2), name: "marks", parts: &[], jump: false };
        let per = toc_per_screen(1696);
        let mut seen = vec![0; many.len()];
        for screen in 0..many.len().div_ceil(per) {
            for (_, h) in draw_toc(&f, 1272, 1696, &list, screen, None, None).1 {
                if let TocHit::Pick(k) = h {
                    seen[k] += 1;
                }
            }
        }
        assert!(seen.iter().all(|&n| n == 1), "{seen:?}");
        // No two targets overlap.
        for (i, (a, _)) in hits.iter().enumerate() {
            for (b, _) in hits.iter().skip(i + 1).filter(|(_, h)| *h != Hit::Close) {
                assert!(a.x + a.w <= b.x || b.x + b.w <= a.x || a.y + a.h <= b.y || b.y + b.h <= a.y, "{a:?} {b:?}");
            }
        }
        // The page shows between the bars.
        assert_eq!(g.px[800 * 1272 + 600], 0x88);
        // The list: every chapter on exactly one screen, inside it, the current one included.
        let info = Info { chapters: &chapters, current: 30, ..info };
        let per = toc_per_screen(1696);
        let screens = chapters.len().div_ceil(per);
        let mut seen = vec![0; chapters.len()];
        for screen in 0..screens {
            let (_, hits) = draw_toc(&f, 1272, 1696, &List::toc(&info), screen, None, None);
            for (r, h) in &hits {
                assert!(r.x + r.w <= 1272 && r.y + r.h <= 1696 - TOC_FOOT || !matches!(h, TocHit::Pick(_)), "{r:?}");
                if let TocHit::Pick(k) = h {
                    seen[*k] += 1;
                }
            }
            assert_eq!(hits.iter().any(|(_, h)| *h == TocHit::Screen(true)), screen + 1 < screens);
        }
        assert!(seen.iter().all(|&n| n == 1), "{seen:?}");
        // How far each chapter was read: a line along the bottom of its box, whole, part, none.
        let parts = [Some(1.0), Some(0.5), None];
        let three = &chapters[..3];
        let info = Info { chapters: three, current: 2, parts: &parts, ..info };
        let (g, hits) = draw_toc(&f, 1272, 1696, &List::toc(&info), 0, None, None);
        let at = |k: usize, frac: f32| {
            let r = hits.iter().find(|(_, h)| *h == TocHit::Pick(k)).unwrap().0;
            g.px[(r.y + r.h - 12) * 1272 + r.x + 14 + ((r.w - 30) as f32 * frac) as usize]
        };
        assert_eq!((at(0, 0.05), at(0, 0.95)), (BLACK, BLACK));
        assert_eq!((at(1, 0.3), at(1, 0.9)), (BLACK, WHITE));
        // The current one is dark: nothing drawn on it here (no part known).
        assert_eq!(at(2, 0.05), BLACK);
    }
}
