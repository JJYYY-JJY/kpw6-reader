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
//!                                      exits after --secs (min 30) without input; SIGUSR1 = redraw
//!   kpw6 cls                           clear to white (GC16 flash)
//!
//! Pipeline opts: --dither bn|bayer|none  --filter tent|box  --gamma G  --no-crop
//!                --webp-ref (decode WebP with pure-Rust image-webp instead of libwebp)
//! Refresh opts:  --wfm NAME  --flash  --hwdither  --flash-every N  --ltr

mod hal;
mod img;

use std::path::Path;
use std::time::{Duration, Instant};

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use hal::display::{wfm_by_name, Display};
use hal::input::{now_monotonic, Phase, TouchDevice};
use img::decode::WebpDecoder;
use img::pipeline::{self, Dither, Filter, Gray, Timings};

/// Touchscreen, found by name (never by event number; never grab bd71828-pwrkey).
const TOUCH_NAME: &str = "pt_mt";

#[derive(Clone)]
struct Opts {
    files: Vec<String>,
    dither: Dither,
    filter: Filter,
    gamma: f32,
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
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        files: vec![],
        dither: Dither::BlueNoise,
        filter: Filter::Tent,
        gamma: 1.0,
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
                    v => return Err(format!("unknown dither {v}")),
                }
            }
            "--filter" => {
                o.filter = match val(&mut it, a)?.as_str() {
                    "tent" => Filter::Tent,
                    "box" => Filter::Box,
                    v => return Err(format!("unknown filter {v}")),
                }
            }
            "--gamma" => o.gamma = val(&mut it, a)?.parse().map_err(|_| "bad --gamma")?,
            "--no-crop" => o.crop = false,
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
            s if s.starts_with("--") => return Err(format!("unknown option {s}")),
            f => o.files.push(f.to_string()),
        }
    }
    Ok(o)
}

/// Read + decode + crop + resample + tone + quantize one page for a (w, h) target.
fn prepare(path: &str, w: usize, h: usize, o: &Opts, t: &mut Timings) -> Result<Gray, String> {
    let mut lap = Instant::now();
    let data = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
    t.lap("read", &mut lap);
    let mut g = img::decode::decode_gray(&data, o.webp)?;
    drop(data);
    t.lap("decode", &mut lap);
    if o.crop {
        let r = pipeline::autocrop(&g, 235, 5, 12);
        if (r.w, r.h) != (g.w, g.h) {
            g = pipeline::crop(&g, r);
        }
        t.lap("crop", &mut lap);
    }
    let (dw, dh) = pipeline::fit(g.w, g.h, w, h);
    let mut s = pipeline::resample(&g, dw, dh, o.filter);
    drop(g);
    t.lap("resample", &mut lap);
    if (o.gamma - 1.0).abs() > 1e-3 {
        pipeline::apply_lut(&mut s, &pipeline::gamma_lut(o.gamma));
        t.lap("gamma", &mut lap);
    }
    pipeline::quantize16(&mut s, o.dither);
    t.lap("quantize", &mut lap);
    Ok(s)
}

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("VmHWM:")).and_then(|l| l.split_whitespace().nth(1)?.parse().ok()))
        .unwrap_or(0)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let cmd = args.get(1).map(String::as_str).unwrap_or("help");
    let opts = match parse(&args[2.min(args.len())..]) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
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
        _ => {
            eprintln!("{}", include_str!("main.rs").lines().take_while(|l| l.starts_with("//!")).map(|l| l.trim_start_matches("//!")).collect::<Vec<_>>().join("\n"));
            Ok(())
        }
    };
    if let Err(e) = rc {
        eprintln!("error: {e}");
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
    println!("{}", d.describe());
    match TouchDevice::find(TOUCH_NAME) {
        Ok(t) => println!("touch {} '{}' x={}..{} y={}..{} monotonic_ts={}", t.path, t.name, t.abs_x.minimum, t.abs_x.maximum, t.abs_y.minimum, t.abs_y.maximum, t.mono_ts),
        Err(e) => println!("touch: {e}"),
    }
    Ok(())
}

fn cmd_bench(o: &Opts) -> Result<(), String> {
    // PW6 view is 1272x1696; the fallback only matters when run without a framebuffer.
    let (w, h) = Display::open(false).map(|d| (d.w(), d.h())).unwrap_or((1272, 1696));
    for f in &o.files {
        let mut best: Option<Timings> = None;
        let mut best_total = f64::MAX;
        for _ in 0..o.n.max(1) {
            let mut t = Timings::default();
            let g = prepare(f, w, h, o, &mut t)?;
            let total: f64 = t.steps.iter().map(|s| s.1).sum();
            if total < best_total {
                best_total = total;
                best = Some(t);
            }
            std::hint::black_box(&g);
        }
        println!("{} → {}x{} best of {}: {}  peakRSS={}KB", Path::new(f).file_name().unwrap_or_default().to_string_lossy(), w, h, o.n.max(1), best.unwrap().report(), rss_kb());
        if o.hash {
            // Hash the decoder output itself (before crop/resample/quantize can hide a ±1), so
            // decoders and builds can be compared across machines.
            let data = std::fs::read(f).map_err(|e| format!("{f}: {e}"))?;
            let g = img::decode::decode_gray(&data, o.webp)?;
            println!("  decoded {}x{} fnv1a={:016x}", g.w, g.h, fnv1a(&g.px));
        }
    }
    Ok(())
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3))
}

fn cmd_show(o: &Opts) -> Result<(), String> {
    let f = o.files.first().ok_or("show needs a file")?;
    let mut d = Display::open(false)?;
    let mut t = Timings::default();
    let g = prepare(f, d.w(), d.h(), o, &mut t)?;
    let mut lap = Instant::now();
    d.show_centered(&g);
    t.lap("blit", &mut lap);
    let r = d.refresh(0, 0, 0, 0, wfm_by_name(&o.wfm).unwrap(), o.flash, o.hw_dither)?;
    println!("{}  | {} flash={} submit={:.1}ms complete={:.1}ms  page={}x{} dark={}‰ peakRSS={}KB",
        t.report(), o.wfm, o.flash, r.submit_ms, r.complete_ms, g.w, g.h, pipeline::dark_permille(&g), rss_kb());
    if o.hold > 0.0 {
        std::thread::sleep(Duration::from_secs_f64(o.hold));
    }
    Ok(())
}

fn cmd_sweep(o: &Opts) -> Result<(), String> {
    let f = o.files.first().ok_or("sweep needs a file")?;
    let mut d = Display::open(false)?;
    let g = prepare(f, d.w(), d.h(), o, &mut Timings::default())?;
    let (w, h) = (d.w(), d.h());
    // Full view, and a centred region below the MTK auto-REAGL threshold (1/3 width × 1/4 height).
    let regions = [("full", 0, 0, 0, 0), ("small", w * 3 / 8, h * 3 / 8, w / 4, h / 5)];
    let modes = ["GC16", "GL16", "REAGL", "REAGLD", "GCK16", "DU4", "DU", "A2", "DUNM", "AUTO"];
    let hold = Duration::from_secs_f64(o.hold.max(1.5));
    println!("{:<6} {:<8} {:>6} {:>11} {:>13}", "area", "wfm", "flash", "submit(ms)", "complete(ms)");
    for (area, x, y, rw, rh) in regions {
        for (i, m) in modes.iter().chain(["GC16"].iter()).enumerate() {
            let flash = i == modes.len(); // last pass: GC16 with flash
            // Start every pass from white so each mode does the same white→page transition.
            d.fill(0xFF);
            d.refresh(0, 0, 0, 0, wfm_by_name("GC16").unwrap(), true, false)?;
            d.show_centered(&g);
            match d.refresh(x, y, rw, rh, wfm_by_name(m).unwrap(), flash, o.hw_dither) {
                Ok(r) => println!("{area:<6} {m:<8} {flash:>6} {:>11.1} {:>13.1}", r.submit_ms, r.complete_ms),
                Err(e) => println!("{area:<6} {m:<8} {flash:>6} error: {e}"),
            }
            std::thread::sleep(hold);
        }
    }
    println!("note: on MTK the kernel may upgrade large non-flash DU/GL16/GC16 updates to REAGL (day mode); REAGL/REAGLD are always sent as FULL");
    Ok(())
}

/// Touch → view coordinates (validated on device with `kpw6 touch`).
fn map_touch(t: &TouchDevice, d: &Display, x: i32, y: i32) -> (usize, usize) {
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
    println!("touch {} '{}' x={}..{} y={}..{} grab={} monotonic_ts={} — tap around for {}s (corners help verify mapping)",
        t.path, t.name, t.abs_x.minimum, t.abs_x.maximum, t.abs_y.minimum, t.abs_y.maximum, o.grab, t.mono_ts, o.secs);
    d.fill(0xFF);
    d.refresh(0, 0, 0, 0, wfm_by_name("GC16").unwrap(), true, false)?;
    let end = Instant::now() + Duration::from_secs(o.secs);
    while Instant::now() < end {
        for ev in t.poll(Duration::from_millis(200)).map_err(|e| e.to_string())? {
            if ev.phase != Phase::Down {
                println!("{:?} raw=({},{})", ev.phase, ev.x, ev.y);
                continue;
            }
            let (mx, my) = map_touch(&t, &d, ev.x, ev.y);
            let s = 24usize;
            let (rx, ry) = (mx.saturating_sub(s / 2).min(d.w() - s), my.saturating_sub(s / 2).min(d.h() - s));
            d.fill_rect(rx, ry, s, s, 0x00);
            let r = d.refresh(rx, ry, s, s, wfm_by_name("DU").unwrap(), false, false)?;
            let lat = if t.mono_ts { format!("{:.1}ms", now_monotonic().saturating_sub(ev.ts).as_secs_f64() * 1000.0) } else { "n/a".into() };
            println!("Down raw=({},{}) view=({mx},{my}) refresh={:.1}ms touch→complete={lat}", ev.x, ev.y, r.complete_ms);
        }
    }
    Ok(())
}

fn cmd_cls() -> Result<(), String> {
    let mut d = Display::open(false)?;
    d.fill(0xFF);
    d.refresh(0, 0, 0, 0, wfm_by_name("GC16").unwrap(), true, false)?;
    Ok(())
}

static REDRAW: AtomicBool = AtomicBool::new(false);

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

type Job = (usize, JoinHandle<Result<Gray, String>>);

fn join(j: Job) -> Result<Gray, String> {
    j.1.join().unwrap_or_else(|_| Err("worker panicked".into()))
}

/// Page cache (current ±1) with one prefetch in the direction of travel. A prefetch that turns
/// out to be unneeded is parked as `stale` and reaped when finished, never waited for on the
/// critical path; at most two decodes are ever in flight.
struct Reader<'a> {
    o: &'a Opts,
    w: usize,
    h: usize,
    wfm: u8,
    cache: HashMap<usize, Gray>,
    pending: Option<Job>,
    stale: Option<Job>,
    since_flash: u32,
    prev_dark: u32,
}

impl<'a> Reader<'a> {
    fn spawn(&self, i: usize) -> Job {
        let (f, o, w, h) = (self.o.files[i].clone(), self.o.clone(), self.w, self.h);
        (i, std::thread::spawn(move || prepare(&f, w, h, &o, &mut Timings::default())))
    }

    fn in_window(i: usize, k: usize) -> bool {
        k + 1 >= i && k <= i + 1
    }

    /// Move finished jobs into the cache (if still useful).
    fn reap(&mut self, i: usize) {
        for slot in [&mut self.pending, &mut self.stale] {
            if slot.as_ref().is_some_and(|j| j.1.is_finished()) {
                let j = slot.take().unwrap();
                let k = j.0;
                match join(j) {
                    Ok(g) if Self::in_window(i, k) => {
                        self.cache.insert(k, g);
                    }
                    Ok(_) => {}
                    Err(e) => eprintln!("prefetch page {}: {e}", k + 1),
                }
            }
        }
    }

    fn get(&mut self, i: usize) -> Result<&'static str, String> {
        self.reap(i);
        if self.cache.contains_key(&i) {
            return Ok("cache");
        }
        for slot in [&mut self.pending, &mut self.stale] {
            if slot.as_ref().is_some_and(|j| j.0 == i) {
                let g = join(slot.take().unwrap())?;
                self.cache.insert(i, g);
                return Ok("prefetch");
            }
        }
        // Park the unneeded prefetch; if a stale one is still running too, wait for that one
        // first so no more than two decodes run at once.
        if let Some(p) = self.pending.take() {
            if let Some(s) = self.stale.take() {
                let k = s.0;
                if let Ok(g) = join(s) {
                    if Self::in_window(i, k) {
                        self.cache.insert(k, g);
                    }
                }
            }
            self.stale = Some(p);
        }
        let g = prepare(&self.o.files[i], self.w, self.h, self.o, &mut Timings::default())?;
        self.cache.insert(i, g);
        Ok("cold")
    }

    fn show(&mut self, d: &mut Display, i: usize, fwd: bool, force_flash: bool) -> Result<(), String> {
        let o = self.o;
        let t0 = Instant::now();
        let hit = self.get(i)?;
        let ready_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let g = &self.cache[&i];
        let dark = pipeline::dark_permille(g);
        // Flash every N pages, or when leaving a heavy-black page for a much lighter one (ghosting).
        let flash = force_flash
            || self.since_flash.saturating_add(1) >= o.flash_every
            || (self.prev_dark > 200 && dark + 150 < self.prev_dark);
        d.show_centered(g);
        let r = d.refresh(0, 0, 0, 0, if flash { wfm_by_name("GC16").unwrap() } else { self.wfm }, flash, o.hw_dither)?;
        self.since_flash = if flash { 0 } else { self.since_flash.saturating_add(1) };
        self.prev_dark = dark;
        println!("page {}/{} [{hit}] ready={ready_ms:.1}ms refresh={:.1}ms flash={flash} dark={dark}‰ total={:.1}ms rss={}KB",
            i + 1, o.files.len(), r.complete_ms, t0.elapsed().as_secs_f64() * 1000.0, rss_kb());
        self.cache.retain(|&k, _| Self::in_window(i, k));
        let next = if fwd { Some(i + 1).filter(|&n| n < o.files.len()) } else { i.checked_sub(1) };
        if let Some(n) = next {
            if !self.cache.contains_key(&n) && self.pending.is_none() && self.stale.is_none() {
                self.pending = Some(self.spawn(n));
            }
        }
        Ok(())
    }
}

/// Minimal reader loop.
fn cmd_flip(o: &Opts) -> Result<(), String> {
    if o.files.is_empty() {
        return Err("flip needs files".into());
    }
    install_redraw_handler();
    let mut d = Display::open(false)?;
    let mut t = open_touch(o)?;
    let (w, h) = (d.w(), d.h());
    let mut r = Reader {
        o,
        w,
        h,
        wfm: wfm_by_name(&o.wfm).unwrap(),
        cache: HashMap::new(),
        pending: None,
        stale: None,
        since_flash: u32::MAX,
        prev_dark: 0,
    };
    let mut cur = 0usize;
    r.show(&mut d, cur, true, false)?;
    let idle = Duration::from_secs(o.secs.max(30));
    let mut last_input = Instant::now();
    let mut down_at: Option<(usize, usize)> = None;
    while last_input.elapsed() < idle {
        let evs = t.poll(Duration::from_millis(250)).map_err(|e| e.to_string())?;
        if REDRAW.swap(false, Ordering::Relaxed) {
            println!("redraw (SIGUSR1)");
            r.show(&mut d, cur, true, true)?;
        }
        for ev in evs {
            last_input = Instant::now();
            let (mx, my) = map_touch(&t, &d, ev.x, ev.y);
            match ev.phase {
                Phase::Down => {
                    down_at = Some((mx, my));
                    continue;
                }
                Phase::Move => continue,
                Phase::Up => {}
            }
            let Some((dx0, dy0)) = down_at.take() else { continue };
            let dx = mx as i64 - dx0 as i64;
            let dy = my as i64 - dy0 as i64;
            let swipe = dx.abs() > (w / 8) as i64 && dx.abs() > 2 * dy.abs();
            if !swipe && my < h / 10 && mx > w * 3 / 10 && mx < w * 7 / 10 {
                println!("quit");
                return Ok(());
            }
            // Manga (RTL): tap left / swipe right advances. LTR mirrors both.
            let (fwd, back) = if swipe {
                let right = dx > 0;
                (right != o.ltr, right == o.ltr)
            } else {
                let (left, right) = (mx < w * 2 / 5, mx > w * 3 / 5);
                if o.ltr { (right, left) } else { (left, right) }
            };
            let target = if fwd && cur + 1 < o.files.len() { cur + 1 } else if back && cur > 0 { cur - 1 } else { continue };
            match r.show(&mut d, target, target > cur, false) {
                Ok(()) => cur = target,
                Err(e) => eprintln!("page {}: {e}", target + 1),
            }
        }
    }
    println!("idle timeout ({}s)", idle.as_secs());
    Ok(())
}
