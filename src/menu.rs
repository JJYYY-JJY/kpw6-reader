//! The reading menu: a tap in the middle of a page lays a top bar and a bottom panel over it
//! with where you are (chapter, page n of N), a progress bar to jump anywhere in the chapter,
//! previous/next chapter (when the caller has chapters) and the front light. A tap on the page
//! area between them closes the menu.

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
    pub prev_chapter: bool,
    pub next_chapter: bool,
    /// Manga order: page 1 sits at the right end of the progress bar.
    pub rtl: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Out {
    Close,
    /// Go to this file (0-based).
    Jump(usize),
    /// Leave the reader.
    Quit,
    /// The previous (false) or next (true) chapter.
    Chapter(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hit {
    Quit,
    Bar,
    Chapter(bool),
    Light(i32),
    Close,
}

/// Front light level 0..=max through powerd (None off a Kindle).
pub fn light() -> Option<(i32, i32)> {
    let get = |p: &str| -> Option<i32> {
        let o = std::process::Command::new("lipc-get-prop").args(["com.lab126.powerd", p]).output().ok()?;
        String::from_utf8_lossy(&o.stdout).trim().parse().ok().filter(|_| o.status.success())
    };
    Some((get("flIntensity")?, get("flMaxIntensity")?))
}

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

fn centered(f: &Fonts, g: &mut Gray, r: Rect, size: f32, color: u8, s: &str) {
    let line = f.fit(size, s, r.w.saturating_sub(16));
    let tw = f.width(size, &line);
    let em = f.ascent(size) - f.descent(size);
    let y = (r.y as f32 + (r.h as f32 - em) / 2.0).max(0.0) as usize;
    f.draw(g, r.x + r.w.saturating_sub(tw) / 2, y, size, color, &line, r);
}

/// The page with the menu drawn over it, and where its buttons are. `shown` is the page the bar
/// marks (it follows the finger while dragging).
fn draw(f: &Fonts, page: &Gray, info: &Info, shown: usize, light: Option<(i32, i32)>) -> (Gray, Vec<(Rect, Hit)>) {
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
    let pg = format!("{} / {}", shown + 1, info.pages);
    let pw = f.width(T_SMALL, &pg);
    f.draw(&mut g, w - PAD - pw, (TOP - 46) / 2, T_SMALL, GRAY, &pg, Rect::new(0, 0, w, TOP));
    let tw = w - 260 - pw - PAD - 30;
    let title = f.fit(T_BIG, info.title, tw);
    f.draw(&mut g, 260, (TOP - 64) / 2, T_BIG, BLACK, &title, Rect::new(260, 0, tw, TOP));
    // Bottom panel: progress bar, then chapter and light buttons.
    let py = h - PANEL;
    ui::fill(&mut g, Rect::new(0, py, w, PANEL), WHITE);
    ui::fill(&mut g, Rect::new(0, py, w, 4), BLACK);
    let label = format!("第 {} 页，共 {} 页{}", shown + 1, info.pages, if info.rtl { "（从右往左）" } else { "" });
    f.draw(&mut g, PAD, py + 22, T_SMALL, GRAY, &label, Rect::new(0, py, w, PANEL));
    let bar = bar_rect(w, h);
    let line_y = bar.y + bar.h / 2;
    ui::fill(&mut g, Rect::new(bar.x, line_y - 3, bar.w, 6), LIGHT);
    let (x0, xc) = (x_of(0, bar, info), x_of(shown, bar, info));
    let (a, b) = (x0.min(xc), x0.max(xc));
    ui::fill(&mut g, Rect::new(a, line_y - 5, b - a + 1, 10), BLACK);
    let knob = Rect::new(xc.saturating_sub(18).min(w - 36), line_y - 30, 36, 60);
    ui::fill(&mut g, knob, BLACK);
    hits.push((Rect::new(0, bar.y, w, bar.h), Hit::Bar));
    let by = h - 210;
    let bw = (w - 2 * PAD - 4 * 20) / 5;
    let light_label = light.map_or("—".to_string(), |(v, m)| if v == 0 { "灯 关".into() } else { format!("灯 {v}/{m}") });
    let buttons: [(&str, Option<Hit>); 5] = [
        ("上一话", info.prev_chapter.then_some(Hit::Chapter(false))),
        ("暗", light.filter(|l| l.0 > 0).map(|_| Hit::Light(-1))),
        (&light_label, None),
        ("亮", light.filter(|l| l.0 < l.1).map(|_| Hit::Light(1))),
        ("下一话", info.next_chapter.then_some(Hit::Chapter(true))),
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
    hits.push((Rect::new(0, TOP, w, py - TOP), Hit::Close));
    (g, hits)
}

/// Under test (synthetic taps), say where the buttons are, like pica ui's screens.
fn print_hits(hits: &[(Rect, Hit)]) {
    if std::env::var_os("KPW6_TAP_FIFO").is_some() {
        for (r, h) in hits {
            println!("menu-hit {h:?} {} {} {} {}", r.x, r.y, r.w, r.h);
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
pub fn run(d: &mut Display, t: &mut TouchDevice, f: &Fonts, info: &Info, last_input: &mut Instant, idle: Duration) -> Result<Out, String> {
    // The whole screen (the page centred on white), not the page: the bars span the width.
    let page = &d.snapshot();
    let mut lt = light();
    let mut shown = info.page;
    let (g, mut hits) = draw(f, page, info, shown, lt);
    show(d, &g, false)?;
    println!("menu page {}/{} light {lt:?}", info.page + 1, info.pages);
    print_hits(&hits);
    let bar = bar_rect(d.w(), d.h());
    let mut down: Option<(usize, usize, Option<Hit>)> = None;
    while last_input.elapsed() < idle {
        for ev in t.poll(Duration::from_millis(250)).map_err(|e| e.to_string())? {
            let (x, y) = crate::map_touch(t, d, &ev);
            let at = hits.iter().find(|(r, _)| r.contains(x, y)).map(|(_, h)| *h);
            match ev.phase {
                Phase::Down => down = Some((x, y, at)),
                // Dragging along the bar moves the marker (DU: fast enough to follow a finger).
                Phase::Move if matches!(down, Some((_, _, Some(Hit::Bar)))) => {
                    let p = page_at(x, bar, info);
                    if p != shown {
                        shown = p;
                        let (g, h) = draw(f, page, info, shown, lt);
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
                        Some(Hit::Bar) => {
                            let p = page_at(x, bar, info);
                            return Ok(if p == info.page { Out::Close } else { Out::Jump(p) });
                        }
                        Some(Hit::Light(dv)) if at == first => {
                            if let Some((v, m)) = lt {
                                let nv = (v + dv * if v + dv > 8 || v > 8 { 2 } else { 1 }).clamp(0, m);
                                if set_light(nv) {
                                    lt = light().or(Some((nv, m)));
                                }
                                let (g, h) = draw(f, page, info, shown, lt);
                                hits = h;
                                show(d, &g, true)?;
                                // Printed after the redraw: a test waits for this line, then taps.
                                print_hits(&hits);
                                println!("light {v} -> {}", lt.map_or(v, |l| l.0));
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
            let info = Info { title: "t", page: 0, pages: 37, prev_chapter: false, next_chapter: true, rtl };
            for p in 0..37 {
                assert_eq!(page_at(x_of(p, bar, &info), bar, &info), p);
            }
            let left = page_at(0, bar, &info);
            assert_eq!(left, if rtl { 36 } else { 0 });
        }
        let one = Info { title: "t", page: 0, pages: 1, prev_chapter: false, next_chapter: false, rtl: true };
        assert_eq!(page_at(700, bar, &one), 0);
    }

    #[test]
    fn menu_draws_inside_the_page() {
        let Ok(f) = Fonts::load() else { return };
        let page = Gray::new(1272, 1696, 0x88);
        let info = Info { title: "第 3 话 · 一个很长很长很长很长很长很长很长很长很长很长的标题", page: 5, pages: 20, prev_chapter: true, next_chapter: false, rtl: true };
        let (g, hits) = draw(&f, &page, &info, 5, Some((0, 24)));
        assert_eq!((g.w, g.h), (1272, 1696));
        for (r, _) in &hits {
            assert!(r.x + r.w <= 1272 && r.y + r.h <= 1696, "{r:?}");
        }
        let has = |h: Hit| hits.iter().any(|(_, x)| *x == h);
        assert!(has(Hit::Chapter(false)) && !has(Hit::Chapter(true)) && has(Hit::Light(1)) && !has(Hit::Light(-1)));
        // The page shows between the bars.
        assert_eq!(g.px[800 * 1272 + 600], 0x88);
    }
}
