//! The battery and the clock, for the reading menu and the home screen: read when those are
//! drawn, never on a timer of their own; only read, nothing here writes a system file.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Where the PW6 has its battery: KOReader reads capacity, charging and status there
/// (frontend/device/kindle/device.lua, KindlePaperWhite6).
const PW6_BATTERY: &str = "bd71827_bat";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Battery {
    /// Percent, 0 to 100.
    pub level: u32,
    /// On the charger (charging, or full).
    pub charging: bool,
    /// The capacity file as read (trimmed), and which file it was.
    pub raw: String,
    pub source: PathBuf,
}

/// The battery, from /sys/class/power_supply.
pub fn battery() -> Option<Battery> {
    #[cfg(test)]
    if let Some(root) = TEST_ROOT.with(|r| r.borrow().clone()) {
        return battery_in(&root);
    }
    battery_in(Path::new("/sys/class/power_supply"))
}

#[cfg(test)]
thread_local! {
    /// A power_supply folder of a test's own, in place of the machine's.
    pub static TEST_ROOT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// The battery under the power_supply folder `root`: the PW6's own first, else the first
/// supply of type Battery (by name) whose capacity is a percentage.
pub fn battery_in(root: &Path) -> Option<Battery> {
    let mut others: Vec<PathBuf> = std::fs::read_dir(root)
        .map(|d| d.flatten().map(|e| e.path()).filter(|p| !p.ends_with(PW6_BATTERY)).collect())
        .unwrap_or_default();
    others.sort();
    let read = |d: &Path, f: &str| std::fs::read_to_string(d.join(f)).ok().map(|s| s.trim().to_string());
    let one = |d: &Path| {
        let raw = read(d, "capacity")?;
        let level = raw.parse::<u32>().ok().filter(|&l| l <= 100)?;
        let charging = read(d, "charging").as_deref() == Some("1")
            || matches!(read(d, "status").as_deref(), Some("Charging" | "Full"));
        Some(Battery { level, charging, raw, source: d.join("capacity") })
    };
    one(&root.join(PW6_BATTERY))
        .or_else(|| others.iter().filter(|d| read(d, "type").as_deref() == Some("Battery")).find_map(|d| one(d)))
}

/// Levels at which the low battery note is said, once each as the level drops to them.
const LOW: [u32; 3] = [20, 10, 5];

/// Whether to say the battery is low now (`b`: level and charging): true once as the level
/// drops to each of [`LOW`]; `warned` keeps the lowest one said since the last charge.
fn low_step(warned: &mut Option<u32>, b: Option<(u32, bool)>) -> bool {
    let Some((level, charging)) = b else { return false };
    let Some(t) = LOW.iter().copied().filter(|&t| level <= t).min() else {
        *warned = None;
        return false;
    };
    if charging {
        *warned = None;
        return false;
    }
    if warned.is_some_and(|w| w <= t) {
        return false;
    }
    *warned = Some(t);
    true
}

#[cfg(not(test))]
static WARNED: Mutex<Option<u32>> = Mutex::new(None);
/// The battery as last logged (None: not read yet).
static LOGGED: Mutex<Option<Option<Battery>>> = Mutex::new(None);

/// [`low_step`]'s memory: the app's (one per thread under test, so tests do not share it).
fn with_warned<R>(f: impl FnOnce(&mut Option<u32>) -> R) -> R {
    #[cfg(test)]
    {
        thread_local! {
            static W: std::cell::RefCell<Option<u32>> = const { std::cell::RefCell::new(None) };
        }
        W.with(|w| f(&mut w.borrow_mut()))
    }
    #[cfg(not(test))]
    {
        f(&mut WARNED.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// The battery, to the log when it is not what was logged last (once for none either).
fn read_logged() -> Option<Battery> {
    let b = battery();
    let mut last = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref() != Some(&b) {
        match &b {
            Some(b) => outln!(
                "battery {}% raw {:?} from {} {}",
                b.level,
                b.raw,
                b.source.display(),
                if b.charging { "charging" } else { "not charging" }
            ),
            None => outln!("battery none"),
        }
        *last = Some(b.clone());
    }
    b
}

/// The status line alone ("21:05 · 电量 87%"), for a screen's header: no note.
pub fn line() -> String {
    status_text(clock(), read_logged().map(|b| (b.level, b.charging)))
}

/// The status line and, once per drop ([`low_step`]), the low battery note for it.
pub fn status() -> (String, Option<String>) {
    let b = read_logged();
    let low = with_warned(|w| low_step(w, b.as_ref().map(|b| (b.level, b.charging))));
    let note = low.then(|| format!("电量只剩 {}%，记得充电", b.as_ref().map_or(0, |b| b.level)));
    (status_text(clock(), b.map(|b| (b.level, b.charging))), note)
}

/// Local hour and minute (the Kindle's time zone: /etc/localtime, or $TZ).
pub fn clock() -> Option<(u32, u32)> {
    // SAFETY: time(NULL) only returns; localtime_r writes the tm we pass and nothing else.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let t = unsafe { libc::time(std::ptr::null_mut()) };
    (!unsafe { libc::localtime_r(&t, &mut tm) }.is_null()).then_some((tm.tm_hour as u32, tm.tm_min as u32))
}

/// "21:05 · 电量 87%" ("充电 87%" while charging); parts that are unknown are left out.
pub fn status_text(clock: Option<(u32, u32)>, battery: Option<(u32, bool)>) -> String {
    let mut parts = Vec::new();
    if let Some((h, m)) = clock {
        parts.push(format!("{h}:{m:02}"));
    }
    if let Some((level, charging)) = battery {
        parts.push(format!("{} {level}%", if charging { "充电" } else { "电量" }));
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn supply(root: &Path, name: &str, files: &[(&str, &str)]) {
        let d = root.join(name);
        std::fs::create_dir_all(&d).unwrap();
        for (f, v) in files {
            std::fs::write(d.join(f), v).unwrap();
        }
    }

    /// PW6's battery where KOReader reads it (bd71827_bat: capacity, charging, status), else
    /// any supply of type Battery; a value that is not a percentage is no value.
    #[test]
    fn the_battery_is_read_where_the_pw6_has_it() {
        let root = std::env::temp_dir().join(format!("kpw6-power-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(battery_in(&root), None, "no power_supply at all");
        supply(&root, "bd71827_bat", &[("capacity", "87\n"), ("charging", "0\n"), ("status", "Discharging\n")]);
        let b = battery_in(&root).unwrap();
        assert_eq!((b.level, b.charging, b.raw.as_str()), (87, false, "87"));
        assert_eq!(b.source, root.join("bd71827_bat/capacity"));
        std::fs::write(root.join("bd71827_bat/charging"), "1\n").unwrap();
        assert!(battery_in(&root).unwrap().charging);
        std::fs::write(root.join("bd71827_bat/charging"), "0\n").unwrap();
        std::fs::write(root.join("bd71827_bat/status"), "Full\n").unwrap();
        assert!(battery_in(&root).unwrap().charging, "full: on the charger");
        // Not a percentage there: another battery, or nothing.
        std::fs::write(root.join("bd71827_bat/capacity"), "250\n").unwrap();
        assert_eq!(battery_in(&root), None);
        supply(&root, "ac", &[("type", "Mains"), ("capacity", "50")]);
        supply(&root, "other_bat", &[("type", "Battery"), ("capacity", "41"), ("status", "Charging")]);
        let b = battery_in(&root).unwrap();
        assert_eq!((b.level, b.charging), (41, true));
        assert_eq!(b.source, root.join("other_bat/capacity"));
        std::fs::write(root.join("other_bat/capacity"), "x").unwrap();
        assert_eq!(battery_in(&root), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The note comes once as the level drops to 20%, once at 10%, once at 5%; never while
    /// charging; again after a charge.
    #[test]
    fn low_battery_is_said_once_per_drop() {
        let mut warned = None;
        let mut at = |level, charging| low_step(&mut warned, Some((level, charging)));
        assert!(!at(50, false));
        assert!(at(20, false));
        assert!(!at(19, false));
        assert!(!at(12, false));
        assert!(at(10, false));
        assert!(at(4, false));
        assert!(!at(3, false));
        assert!(!at(3, true), "charging");
        assert!(!at(8, true));
        assert!(at(8, false), "a new drop after the charge");
        assert!(!at(60, false));
        assert!(at(18, false));
        assert!(!low_step(&mut warned, None));
    }

    #[test]
    fn status_line() {
        assert_eq!(status_text(Some((9, 5)), Some((87, false))), "9:05 · 电量 87%");
        assert_eq!(status_text(Some((21, 30)), Some((100, true))), "21:30 · 充电 100%");
        assert_eq!(status_text(None, Some((5, false))), "电量 5%");
        assert_eq!(status_text(Some((0, 0)), None), "0:00");
        let (h, m) = clock().expect("a clock");
        assert!(h < 24 && m < 60);
    }
}
