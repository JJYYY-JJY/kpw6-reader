//! How long was read, a day at a time, for a line on the home screen: the time between page
//! turns, each gap capped, kept in reading-time.tsv beside the app's other files.
//!
//! The gaps are measured on the monotonic clock, which neither jumps when the time is set nor
//! runs while the Kindle sleeps; the wall clock only names the local day. Nothing is written on
//! a page turn: the recorder writes when reading ends, and at most every [`FLUSH_EVERY`] while
//! it goes on.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The file, in the app's folder.
pub const FILE: &str = "reading-time.tsv";
/// A gap between two pages counts up to this many seconds.
pub const CAP: u64 = 180;
/// Days kept, the newest.
pub const KEPT_DAYS: usize = 400;
/// While reading goes on, what was read is written this often (a power cut loses no more).
const FLUSH_EVERY: Duration = Duration::from_secs(600);

/// A local day: year, month, day.
pub type Day = (i32, u32, u32);

/// Seconds read on each day.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tally(BTreeMap<Day, u64>);

impl Tally {
    pub fn load(path: &Path) -> Tally {
        let text = crate::atomic::read_text(path).unwrap_or_default();
        Tally(
            text.lines()
                .filter_map(|l| {
                    let (d, n) = l.split_once('\t')?;
                    let mut p = d.splitn(3, '-').map(|x| x.parse::<u32>().ok());
                    let (y, m, dd) = (p.next()??, p.next()??, p.next()??);
                    ((1..=12).contains(&m) && (1..=31).contains(&dd)).then_some(())?;
                    Some(((y as i32, m, dd), n.trim().parse().ok()?))
                })
                .collect(),
        )
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let skip = self.0.len().saturating_sub(KEPT_DAYS);
        let text: String =
            self.0.iter().skip(skip).map(|((y, m, d), n)| format!("{y:04}-{m:02}-{d:02}\t{n}\n")).collect();
        crate::atomic::write(path, text.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn secs(&self, d: Day) -> u64 {
        self.0.get(&d).copied().unwrap_or(0)
    }

    fn put(&mut self, d: Day, secs: u64) {
        if secs > 0 {
            *self.0.entry(d).or_default() += secs;
        }
    }

    /// A gap of `gap` seconds that ended `since` seconds after the local midnight of `day`:
    /// up to [`CAP`] of it, split at midnight.
    pub fn add(&mut self, day: Day, since: u64, gap: u64) {
        self.add_split(day, since, Some(day_after(day, -1)), gap.min(CAP));
    }

    /// `secs` that ended `since` seconds into `day`: the part before midnight to `before`.
    fn add_split(&mut self, day: Day, since: u64, before: Option<Day>, secs: u64) {
        let today = if before.is_some() { secs.min(since) } else { secs };
        self.put(day, today);
        if let Some(b) = before {
            self.put(b, secs - today);
        }
    }

    fn merge(&mut self, other: &Tally) {
        for (&d, &n) in &other.0 {
            self.put(d, n);
        }
    }

    /// "今天读了 12 分钟 · 近 7 天 3 小时 5 分钟" on `today`; None with nothing read in those 7 days.
    pub fn line(&self, today: Day) -> Option<String> {
        let now = self.secs(today);
        let week: u64 = (0..7).map(|k| self.secs(day_after(today, -k))).sum();
        (week > 0).then(|| {
            let first = if now == 0 { "今天还没读".to_string() } else { format!("今天读了 {}", span(now)) };
            format!("{first} · 近 7 天{}{}", if week < 60 { "" } else { " " }, span(week))
        })
    }
}

/// "不到 1 分钟", "12 分钟", "3 小时 5 分钟".
fn span(secs: u64) -> String {
    let (h, m) = (secs / 3600, secs % 3600 / 60);
    match (h, m) {
        (0, 0) => "不到 1 分钟".into(),
        (0, m) => format!("{m} 分钟"),
        (h, 0) => format!("{h} 小时"),
        (h, m) => format!("{h} 小时 {m} 分钟"),
    }
}

/// The day `k` days after `d` (before, with `k` negative).
pub fn day_after(d: Day, k: i64) -> Day {
    civil(days(d) + k)
}

// Days from 1970-01-01 and back (Howard Hinnant's days_from_civil / civil_from_days).
fn days((y, m, d): Day) -> i64 {
    let y = i64::from(y) - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (i64::from(m) + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

fn civil(z: i64) -> Day {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    ((yoe + era * 400 + i64::from(m <= 2)) as i32, m, d)
}

/// The local day now, and the seconds since its midnight (the Kindle's time zone).
pub fn today() -> Option<(Day, u64)> {
    // SAFETY: time(NULL) only returns; localtime_r writes the tm we pass and nothing else.
    let t = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return None;
    }
    let since = (tm.tm_hour * 3600 + tm.tm_min * 60 + tm.tm_sec).max(0) as u64;
    Some(((tm.tm_year + 1900, tm.tm_mon as u32 + 1, tm.tm_mday as u32), since))
}

/// The reader's side: told of each page shown, it credits the gap since the one before, and
/// adds it to the file when dropped (reading ended), or every [`FLUSH_EVERY`].
pub struct Recorder {
    path: Option<PathBuf>,
    last: Option<Instant>,
    new: Tally,
    flushed: Instant,
}

impl Recorder {
    /// `path`: the file (None: not kept, as outside the app).
    pub fn new(path: Option<PathBuf>) -> Recorder {
        Recorder { path, last: None, new: Tally::default(), flushed: Instant::now() }
    }

    /// A page was shown now.
    pub fn shown(&mut self) {
        if self.path.is_none() {
            return;
        }
        if let Some((day, since)) = today() {
            self.shown_at(Instant::now(), day, since);
        }
    }

    pub fn shown_at(&mut self, now: Instant, day: Day, since: u64) {
        if let Some(last) = self.last {
            self.new.add(day, since, now.saturating_duration_since(last).as_secs());
        }
        self.last = Some(now);
        if now.saturating_duration_since(self.flushed) >= FLUSH_EVERY {
            self.flush();
            self.flushed = now;
        }
    }

    fn flush(&mut self) {
        let Some(path) = &self.path else { return };
        if self.new.0.is_empty() {
            return;
        }
        let mut all = Tally::load(path);
        all.merge(&self.new);
        match all.save(path) {
            Ok(()) => self.new = Tally::default(),
            Err(e) => elog!("reading time: {e}"),
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // The last page, up to now (capped like any gap).
        if let (Some(last), true) = (self.last, self.path.is_some()) {
            if let Some((day, since)) = today() {
                self.new.add(day, since, Instant::now().saturating_duration_since(last).as_secs());
            }
        }
        self.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D25: Day = (2026, 12, 25);
    const D26: Day = (2026, 12, 26);

    /// A gap between two pages counts up to [`CAP`]: a book left open does not keep adding.
    #[test]
    fn a_gap_counts_up_to_the_cap() {
        let mut t = Tally::default();
        t.add(D26, 50_000, 40);
        t.add(D26, 50_100, 3600);
        assert_eq!(t.secs(D26), 40 + CAP);
    }

    /// A gap across local midnight goes to both days, by the time since midnight; a clock set
    /// back (now earlier in the day than the gap) puts it all on the day it is now.
    #[test]
    fn a_gap_across_midnight_is_split() {
        let mut t = Tally::default();
        t.add_split(D26, 20, Some(D25), 60);
        assert_eq!((t.secs(D25), t.secs(D26)), (40, 20));
        let mut t = Tally::default();
        t.add_split(D26, 20, None, 60);
        assert_eq!(t.secs(D26), 60, "the day before not known");
        let mut t = Tally::default();
        t.add_split(D26, 500, Some(D25), 60);
        assert_eq!((t.secs(D25), t.secs(D26)), (0, 60), "after midnight by more than the gap");
    }

    /// Kept as text, the newest [`KEPT_DAYS`] days; damaged lines are skipped.
    #[test]
    fn the_record_is_kept_and_capped() {
        let dir = std::env::temp_dir().join(format!("kpw6-readtime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join(FILE);
        assert_eq!(Tally::load(&f).secs(D26), 0, "no file");
        let mut t = Tally::default();
        for k in 0..KEPT_DAYS + 30 {
            t.add(day_after((2025, 1, 1), k as i64), 50_000, 60);
        }
        t.add(D26, 50_000, 61);
        t.save(&f).unwrap();
        let text = std::fs::read_to_string(&f).unwrap();
        assert_eq!(text.lines().count(), KEPT_DAYS);
        std::fs::write(&f, text + "junk\n2026-13-01\t5\n2026-12-25\tx\n").unwrap();
        let back = Tally::load(&f);
        assert_eq!(back.secs(D26), 61);
        assert_eq!(back.secs((2025, 1, 1)), 0, "the oldest let go");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The home screen's line: today, and the 7 days up to today; nothing when nothing was read
    /// in them.
    #[test]
    fn what_the_home_screen_says() {
        let mut t = Tally::default();
        assert_eq!(t.line(D26), None);
        t.add(day_after(D26, -7), 50_000, 600);
        assert_eq!(t.line(D26), None, "8 days ago");
        t.add(day_after(D26, -6), 50_000, 30);
        assert_eq!(t.line(D26).as_deref(), Some("今天还没读 · 近 7 天不到 1 分钟"));
        t.add(D26, 50_000, 125);
        assert_eq!(t.line(D26).as_deref(), Some("今天读了 2 分钟 · 近 7 天 2 分钟"));
        for k in 1..=5 {
            t.add_split(day_after(D26, -k), 50_000, None, 2400);
        }
        assert_eq!(t.line(D26).as_deref(), Some("今天读了 2 分钟 · 近 7 天 3 小时 22 分钟"));
        assert_eq!(day_after((2024, 2, 28), 1), (2024, 2, 29));
        assert_eq!(day_after((2025, 1, 1), -1), (2024, 12, 31));
    }

    /// The reader's recorder: each page shown credits the gap since the one before; written
    /// when it ends (dropped), not on every turn.
    #[test]
    fn the_recorder_writes_when_reading_ends() {
        let dir = std::env::temp_dir().join(format!("kpw6-readtime-rec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join(FILE);
        let t0 = std::time::Instant::now();
        {
            let mut r = Recorder::new(Some(f.clone()));
            r.shown_at(t0, D26, 50_000);
            r.shown_at(t0 + std::time::Duration::from_secs(30), D26, 50_030);
            r.shown_at(t0 + std::time::Duration::from_secs(70), D26, 50_070);
            assert!(!f.exists(), "not on a page turn");
        }
        assert_eq!(Tally::load(&f).secs(D26), 70);
        // Reading on later, the next day: added to what is there.
        {
            let mut r = Recorder::new(Some(f.clone()));
            r.shown_at(t0, D26, 86_390);
            r.shown_at(t0 + std::time::Duration::from_secs(30), (2026, 12, 27), 20);
        }
        let t = Tally::load(&f);
        assert_eq!((t.secs(D26), t.secs((2026, 12, 27))), (80, 20));
        // The last page, up to when reading ends (capped like any gap), counts too.
        let (today, _) = today().unwrap();
        if let Some(before) = std::time::Instant::now().checked_sub(std::time::Duration::from_secs(40)) {
            let had = Tally::load(&f).secs(today);
            {
                let mut r = Recorder::new(Some(f.clone()));
                r.shown_at(before, today, 50_000);
            }
            let got = Tally::load(&f).secs(today) - had;
            assert!((40..=42).contains(&got), "{got}");
        }
        // Nowhere to keep it: nothing written.
        let mut r = Recorder::new(None);
        r.shown_at(t0, D26, 50_000);
        r.shown_at(t0 + std::time::Duration::from_secs(5), D26, 50_005);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
