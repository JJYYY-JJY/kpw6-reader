//! Raw evdev touch input (Linux multitouch protocol B).
//!
//! The kernel's `struct input_event` is `__kernel_ulong_t sec, usec; u16 type, code; s32 value`
//! (16 bytes for our 32-bit userspace, 24 on a 64-bit host). We parse raw records ourselves
//! instead of trusting a libc binding whose `timeval` may be 64-bit under musl's time64 ABI.
//!
//! PW6 `pt_mt` (measured): EV=SYN|KEY|REL|ABS, no BTN_TOUCH, ABS = MT_SLOT, MT_TOUCH_MAJOR,
//! MT_POSITION_X/Y, MT_TOOL_TYPE, MT_TRACKING_ID. So contact state comes from TRACKING_ID only.
//!
//! Synthetic taps for unattended tests: with `$KPW6_TAP_FIFO` naming a FIFO, lines written to it
//! (`tap X Y`, `swipe X0 Y0 X1 Y1`, `hold X Y MS`: a press MS long; view coordinates) arrive as
//! touches of this process only;
//! nothing is injected into the kernel, so nothing can reach the Kindle's own UI.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::OpenOptionsExt;
use std::time::Duration;

/// __kernel_ulong_t is `unsigned long`, i.e. pointer-sized on Linux.
const TV: usize = std::mem::size_of::<usize>();
const EV_SIZE: usize = 2 * TV + 8;
const EV_SYN: u16 = 0x00;
const EV_ABS: u16 = 0x03;
const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;
const ABS_MT_SLOT: u16 = 0x2f;
const ABS_MT_POSITION_X: u16 = 0x35;
const ABS_MT_POSITION_Y: u16 = 0x36;
const ABS_MT_TRACKING_ID: u16 = 0x39;
const MAX_SLOTS: usize = 16;

/// _IOW('E', 0x90, int)
const EVIOCGRAB: libc::c_ulong = 0x4004_4590;
/// _IOW('E', 0xa0, int)
const EVIOCSCLOCKID: libc::c_ulong = 0x4004_45a0;
/// _IOR('E', 0x40 + abs, struct input_absinfo /* 6 × s32 = 24 bytes */)
const fn eviocgabs(abs: u16) -> libc::c_ulong {
    0x8018_4540 + abs as libc::c_ulong
}
/// _IOC(_IOC_READ, 'E', 0x06, len) — EVIOCGNAME(len)
const fn eviocgname(len: usize) -> libc::c_ulong {
    (2 << 30) | ((len as libc::c_ulong) << 16) | (0x45 << 8) | 0x06
}
/// _IOC(_IOC_READ, 'E', 0x0a, len) — EVIOCGMTSLOTS(len)
const fn eviocgmtslots(len: usize) -> libc::c_ulong {
    (2 << 30) | ((len as libc::c_ulong) << 16) | (0x45 << 8) | 0x0a
}

#[repr(C)]
#[derive(Default, Debug, Clone, Copy)]
pub struct AbsInfo {
    pub value: i32,
    pub minimum: i32,
    pub maximum: i32,
    pub fuzz: i32,
    pub flat: i32,
    pub resolution: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Down,
    Move,
    Up,
}

/// One transition of the primary contact. `ts` is the kernel event time (CLOCK_MONOTONIC).
#[derive(Debug, Clone, Copy)]
pub struct Touch {
    pub phase: Phase,
    pub x: i32,
    pub y: i32,
    pub ts: Duration,
    /// From the tap FIFO: (x, y) are already view coordinates.
    pub view: bool,
}

impl Touch {
    fn new(phase: Phase, x: i32, y: i32, ts: Duration) -> Self {
        Touch { phase, x, y, ts, view: false }
    }
}

#[derive(Debug, Clone, Copy)]
struct Slot {
    id: i32, // tracking id, -1 = no contact
    x: i32,
    y: i32,
}

pub struct TouchDevice {
    file: File,
    grabbed: bool,
    pub path: String,
    pub name: String,
    pub abs_x: AbsInfo,
    pub abs_y: AbsInfo,
    /// Event timestamps are CLOCK_MONOTONIC (EVIOCSCLOCKID succeeded); otherwise CLOCK_REALTIME.
    pub mono_ts: bool,
    contacts: Contacts,
    taps: Option<File>, // $KPW6_TAP_FIFO
    tap_buf: Vec<u8>,
}

/// The multitouch state machine (protocol B): slots in, the primary contact's transitions out.
/// Kept apart from the device so it can be tested without one.
struct Contacts {
    nslots: usize,
    slots: [Slot; MAX_SLOTS],
    cur: usize,             // slot addressed by the last ABS_MT_SLOT
    primary: Option<usize>, // the one contact we report
    primary_moved: bool,
    wait_all_up: bool, // primary lifted while others were down: ignore until all are up
    dropping: bool,    // SYN_DROPPED seen: discard until the next SYN_REPORT, then resync
}

/// One raw `struct input_event` record (`EV_SIZE` bytes, native layout): type, code, value
/// and the kernel's timestamp.
fn parse_event(rec: &[u8]) -> (u16, u16, i32, Duration) {
    let sec = usize::from_ne_bytes(rec[..TV].try_into().unwrap()) as u64;
    let usec = usize::from_ne_bytes(rec[TV..2 * TV].try_into().unwrap()).min(999_999) as u32;
    let e = &rec[2 * TV..];
    let ty = u16::from_ne_bytes([e[0], e[1]]);
    let code = u16::from_ne_bytes([e[2], e[3]]);
    let value = i32::from_ne_bytes([e[4], e[5], e[6], e[7]]);
    (ty, code, value, Duration::new(sec, usec * 1000))
}

/// Parse one tap-FIFO line into touches (view coordinates).
fn parse_tap(line: &str, ts: Duration) -> Option<Vec<Touch>> {
    let w: Vec<&str> = line.split_whitespace().collect();
    let n: Vec<i32> = w.iter().skip(1).map(|v| v.parse().ok()).collect::<Option<_>>()?;
    let t = |phase, x, y| Touch { phase, x, y, ts, view: true };
    match (w.first().copied()?, n.as_slice()) {
        ("tap", &[x, y]) => Some(vec![t(Phase::Down, x, y), t(Phase::Up, x, y)]),
        ("swipe", &[x0, y0, x1, y1]) => {
            Some(vec![t(Phase::Down, x0, y0), t(Phase::Move, (x0 + x1) / 2, (y0 + y1) / 2), t(Phase::Up, x1, y1)])
        }
        // Pressed `ms` ago (the press's time says how long it was held).
        ("hold", &[x, y, ms]) if (0..=10_000).contains(&ms) => {
            let down = Touch { ts: ts.saturating_sub(Duration::from_millis(ms as u64)), ..t(Phase::Down, x, y) };
            Some(vec![down, t(Phase::Up, x, y)])
        }
        _ => None,
    }
}

/// The tap FIFO, if `$KPW6_TAP_FIFO` names one. Opened read-write so it never reads as EOF when
/// no writer is connected.
fn open_taps() -> Option<File> {
    let p = std::env::var_os("KPW6_TAP_FIFO")?;
    if !std::fs::metadata(&p).ok()?.file_type().is_fifo() {
        elog!("KPW6_TAP_FIFO is not a FIFO: ignored");
        return None;
    }
    OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC).open(p).ok()
}

pub fn now_monotonic() -> Duration {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: valid out-pointer.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

fn ioctl_abs(fd: i32, code: u16) -> io::Result<AbsInfo> {
    let mut a = AbsInfo::default();
    // SAFETY: AbsInfo is the 24-byte struct input_absinfo encoded in the request.
    let r = unsafe { libc::ioctl(fd, eviocgabs(code) as _, &mut a as *mut AbsInfo) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(a)
}

fn device_name(fd: i32) -> io::Result<String> {
    let mut name = [0u8; 128];
    // SAFETY: buffer length matches the length encoded in the request.
    let n = unsafe { libc::ioctl(fd, eviocgname(name.len()) as _, name.as_mut_ptr()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(String::from_utf8_lossy(&name[..(n as usize).saturating_sub(1)]).into_owned())
}

impl TouchDevice {
    /// Scan /dev/input/event* for the device called `name` (never trust event numbering).
    pub fn find(name: &str) -> io::Result<Self> {
        let mut seen = Vec::new();
        for i in 0..32 {
            let p = format!("/dev/input/event{i}");
            let Ok(f) = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC).open(&p) else {
                continue;
            };
            match device_name(f.as_raw_fd()) {
                Ok(n) if n == name => return Self::from_file(f, p, n),
                Ok(n) => seen.push(format!("{p}='{n}'")),
                Err(_) => {}
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no input device named '{name}' (saw: {})", seen.join(", ")),
        ))
    }

    fn from_file(file: File, path: String, name: String) -> io::Result<Self> {
        let fd = file.as_raw_fd();
        let bad = |m: String| io::Error::new(io::ErrorKind::InvalidData, format!("{path} '{name}': {m}"));
        let abs_x = ioctl_abs(fd, ABS_MT_POSITION_X).map_err(|e| bad(format!("EVIOCGABS(MT_POSITION_X): {e}")))?;
        let abs_y = ioctl_abs(fd, ABS_MT_POSITION_Y).map_err(|e| bad(format!("EVIOCGABS(MT_POSITION_Y): {e}")))?;
        let abs_slot =
            ioctl_abs(fd, ABS_MT_SLOT).map_err(|e| bad(format!("not MT protocol B (EVIOCGABS(MT_SLOT): {e})")))?;
        if abs_x.maximum <= abs_x.minimum || abs_y.maximum <= abs_y.minimum {
            return Err(bad(format!(
                "degenerate ranges x={}..{} y={}..{}",
                abs_x.minimum, abs_x.maximum, abs_y.minimum, abs_y.maximum
            )));
        }
        let nslots = ((abs_slot.maximum.max(0) as usize) + 1).min(MAX_SLOTS);
        // Kernel timestamps on the monotonic clock, so latency can be measured against clock_gettime.
        let clk: libc::c_int = libc::CLOCK_MONOTONIC;
        // SAFETY: EVIOCSCLOCKID reads an int through the pointer.
        let mono_ts = unsafe { libc::ioctl(fd, EVIOCSCLOCKID as _, &clk as *const libc::c_int) } == 0;
        let mut t = TouchDevice {
            file,
            grabbed: false,
            path,
            name,
            abs_x,
            abs_y,
            mono_ts,
            contacts: Contacts::new(nslots),
            taps: open_taps(),
            tap_buf: Vec::new(),
        };
        t.contacts.resync_from(fd)?;
        // A finger already on the glass at startup is not a fresh Down: wait for all-up.
        t.contacts.wait_all_up = t.contacts.any_down();
        Ok(t)
    }

    /// Exclusive grab: the framework stops receiving touches until ungrab or until our fd closes
    /// (the kernel releases the grab automatically when the process exits, even on a crash).
    pub fn grab(&mut self, on: bool) -> io::Result<()> {
        // SAFETY: EVIOCGRAB takes an int argument by value.
        let r = unsafe { libc::ioctl(self.file.as_raw_fd(), EVIOCGRAB as _, on as libc::c_int) };
        if r < 0 {
            return Err(io::Error::last_os_error());
        }
        self.grabbed = on;
        Ok(())
    }

    /// Wait up to `timeout` for input; returns the primary-contact transitions decoded from it.
    pub fn poll(&mut self, timeout: Duration) -> io::Result<Vec<Touch>> {
        let mut pfd = [
            libc::pollfd { fd: self.file.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: self.taps.as_ref().map_or(-1, |f| f.as_raw_fd()), events: libc::POLLIN, revents: 0 },
        ];
        // SAFETY: two valid pollfds (a negative fd is ignored by poll).
        let r = unsafe { libc::poll(pfd.as_mut_ptr(), 2, timeout.as_millis().min(i32::MAX as u128) as i32) };
        if r < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted { Ok(vec![]) } else { Err(e) };
        }
        let mut out = Vec::new();
        self.read_taps(&mut out);
        let mut buf = [0u8; EV_SIZE * 64];
        loop {
            match self.file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let fd = self.file.as_raw_fd();
                    for rec in buf[..n].as_chunks::<EV_SIZE>().0 {
                        let (ty, code, value, ts) = parse_event(rec);
                        self.contacts.feed(ty, code, value, ts, &mut out, |c| c.resync_from(fd))?;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    fn read_taps(&mut self, out: &mut Vec<Touch>) {
        let Some(f) = self.taps.as_mut() else { return };
        let mut buf = [0u8; 512];
        while let Ok(n) = f.read(&mut buf) {
            if n == 0 {
                break;
            }
            self.tap_buf.extend_from_slice(&buf[..n]);
        }
        while let Some(i) = self.tap_buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.tap_buf.drain(..=i).collect();
            let line = String::from_utf8_lossy(&line);
            match parse_tap(&line, now_monotonic()) {
                Some(t) => out.extend(t),
                None => elog!("tap fifo: bad line {:?}", line.trim()),
            }
        }
    }
}

impl Drop for TouchDevice {
    fn drop(&mut self) {
        if self.grabbed {
            let _ = self.grab(false);
        }
    }
}

impl Contacts {
    fn new(nslots: usize) -> Self {
        Contacts {
            nslots: nslots.clamp(1, MAX_SLOTS),
            slots: [Slot { id: -1, x: 0, y: 0 }; MAX_SLOTS],
            cur: 0,
            primary: None,
            primary_moved: false,
            wait_all_up: false,
            dropping: false,
        }
    }

    fn any_down(&self) -> bool {
        self.slots[..self.nslots].iter().any(|s| s.id >= 0)
    }

    /// Re-read the kernel's per-slot state (startup, and after SYN_DROPPED). The kernel only sends
    /// ABS_MT_* values that differ from what it stored, so a fresh reader must seed from here.
    fn resync_from(&mut self, fd: i32) -> io::Result<()> {
        self.cur = ioctl_abs(fd, ABS_MT_SLOT)?.value.clamp(0, self.nslots as i32 - 1) as usize;
        for (code, which) in [(ABS_MT_TRACKING_ID, 0), (ABS_MT_POSITION_X, 1), (ABS_MT_POSITION_Y, 2)] {
            let mut buf = [0i32; 1 + MAX_SLOTS];
            buf[0] = code as i32;
            let len = 4 * (1 + self.nslots);
            // SAFETY: buf holds `len` bytes: u32 code followed by nslots s32 values.
            let r = unsafe { libc::ioctl(fd, eviocgmtslots(len) as _, buf.as_mut_ptr()) };
            if r < 0 {
                return Err(io::Error::last_os_error());
            }
            for (s, &v) in self.slots[..self.nslots].iter_mut().zip(&buf[1..=self.nslots]) {
                match which {
                    0 => s.id = v,
                    1 => s.x = v,
                    _ => s.y = v,
                }
            }
        }
        Ok(())
    }

    /// One event; transitions of the primary contact go to `out`. `resync` re-reads the kernel's
    /// slot state after SYN_DROPPED (`resync_from` on a device).
    fn feed(
        &mut self,
        ty: u16,
        code: u16,
        value: i32,
        ts: Duration,
        out: &mut Vec<Touch>,
        resync: impl FnOnce(&mut Self) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.dropping {
            if (ty, code) == (EV_SYN, SYN_REPORT) {
                self.dropping = false;
                resync(self)?;
                self.primary_moved = false;
                // Whatever happened in the gap is lost: end the current contact cleanly, if any.
                if let Some(p) = self.primary {
                    if self.slots[p].id < 0 {
                        self.primary = None;
                        out.push(Touch::new(Phase::Up, self.slots[p].x, self.slots[p].y, ts));
                    }
                }
                self.wait_all_up |= self.primary.is_none() && self.slots[..self.nslots].iter().any(|s| s.id >= 0);
            }
            return Ok(());
        }
        let n = self.nslots;
        match (ty, code) {
            (EV_SYN, SYN_DROPPED) => self.dropping = true,
            (EV_ABS, ABS_MT_SLOT) => self.cur = value.clamp(0, n as i32 - 1) as usize,
            (EV_ABS, ABS_MT_POSITION_X) => {
                self.slots[self.cur].x = value;
                self.primary_moved |= self.primary == Some(self.cur);
            }
            (EV_ABS, ABS_MT_POSITION_Y) => {
                self.slots[self.cur].y = value;
                self.primary_moved |= self.primary == Some(self.cur);
            }
            (EV_ABS, ABS_MT_TRACKING_ID) => self.slots[self.cur].id = value,
            (EV_SYN, SYN_REPORT) => {
                let any_down = self.slots[..n].iter().any(|s| s.id >= 0);
                match self.primary {
                    Some(p) if self.slots[p].id < 0 => {
                        let s = self.slots[p];
                        out.push(Touch::new(Phase::Up, s.x, s.y, ts));
                        self.primary = None;
                        self.wait_all_up = any_down;
                    }
                    Some(p) if self.primary_moved => {
                        let s = self.slots[p];
                        out.push(Touch::new(Phase::Move, s.x, s.y, ts));
                    }
                    Some(_) => {}
                    None if !any_down => self.wait_all_up = false,
                    None if !self.wait_all_up => {
                        let p = self.slots[..n].iter().position(|s| s.id >= 0).unwrap();
                        self.primary = Some(p);
                        let s = self.slots[p];
                        out.push(Touch::new(Phase::Down, s.x, s.y, ts));
                    }
                    None => {}
                }
                self.primary_moved = false;
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tap_lines() {
        let ts = Duration::ZERO;
        let t = parse_tap("tap 10 20\n", ts).unwrap();
        assert_eq!(
            t.iter().map(|e| (e.phase, e.x, e.y, e.view)).collect::<Vec<_>>(),
            [(Phase::Down, 10, 20, true), (Phase::Up, 10, 20, true)]
        );
        let s = parse_tap("swipe 900 500 100 520", ts).unwrap();
        assert_eq!(s.iter().map(|e| e.phase).collect::<Vec<_>>(), [Phase::Down, Phase::Move, Phase::Up]);
        assert_eq!((s[2].x, s[2].y), (100, 520));
        let h = parse_tap("hold 300 400 800", Duration::from_secs(5)).unwrap();
        assert_eq!(
            h.iter().map(|e| (e.phase, e.x, e.ts.as_millis())).collect::<Vec<_>>(),
            [(Phase::Down, 300, 4200), (Phase::Up, 300, 5000)]
        );
        for bad in ["", "tap 1", "tap a b", "poke 1 2", "swipe 1 2 3", "hold 1 2", "hold 1 2 -5"] {
            assert!(parse_tap(bad, ts).is_none(), "{bad}");
        }
    }

    /// The kernel's record is two `unsigned long`s and 8 bytes: 16 bytes on the Kindle's 32-bit
    /// userspace, 24 on a 64-bit host. Built field by field as the kernel lays it out.
    #[test]
    fn input_event_layout() {
        assert_eq!(EV_SIZE, if cfg!(target_pointer_width = "32") { 16 } else { 24 });
        let mut rec = Vec::new();
        rec.extend_from_slice(&1_234usize.to_ne_bytes());
        rec.extend_from_slice(&567_890usize.to_ne_bytes());
        rec.extend_from_slice(&EV_ABS.to_ne_bytes());
        rec.extend_from_slice(&ABS_MT_POSITION_X.to_ne_bytes());
        rec.extend_from_slice(&(-7i32).to_ne_bytes());
        assert_eq!(rec.len(), EV_SIZE);
        let (ty, code, value, ts) = parse_event(&rec);
        assert_eq!((ty, code, value), (EV_ABS, ABS_MT_POSITION_X, -7));
        assert_eq!(ts, Duration::new(1_234, 567_890_000));
    }

    /// Feeds `(type, code, value)` events and returns the phases and positions reported. A
    /// SYN_DROPPED resync sets the slots to `kernel` (tracking id, x, y per slot).
    fn run(c: &mut Contacts, events: &[(u16, u16, i32)], kernel: &[(i32, i32, i32)]) -> Vec<(Phase, i32, i32)> {
        let mut out = Vec::new();
        for &(ty, code, value) in events {
            c.feed(ty, code, value, Duration::ZERO, &mut out, |c| {
                for (s, &(id, x, y)) in c.slots.iter_mut().zip(kernel) {
                    *s = Slot { id, x, y };
                }
                Ok(())
            })
            .unwrap();
        }
        out.iter().map(|t| (t.phase, t.x, t.y)).collect()
    }

    const SYN: (u16, u16, i32) = (EV_SYN, SYN_REPORT, 0);
    fn slot(n: i32) -> (u16, u16, i32) {
        (EV_ABS, ABS_MT_SLOT, n)
    }
    fn id(n: i32) -> (u16, u16, i32) {
        (EV_ABS, ABS_MT_TRACKING_ID, n)
    }
    fn x(v: i32) -> (u16, u16, i32) {
        (EV_ABS, ABS_MT_POSITION_X, v)
    }
    fn y(v: i32) -> (u16, u16, i32) {
        (EV_ABS, ABS_MT_POSITION_Y, v)
    }

    #[test]
    fn one_finger_down_move_up() {
        let mut c = Contacts::new(5);
        let ev = [slot(0), id(10), x(100), y(200), SYN, x(110), SYN, y(220), SYN, id(-1), SYN];
        assert_eq!(
            run(&mut c, &ev, &[]),
            [(Phase::Down, 100, 200), (Phase::Move, 110, 200), (Phase::Move, 110, 220), (Phase::Up, 110, 220)]
        );
    }

    #[test]
    fn a_second_finger_is_ignored() {
        let mut c = Contacts::new(5);
        let ev = [
            slot(0),
            id(1),
            x(100),
            y(100),
            SYN,
            slot(1),
            id(2),
            x(500),
            y(500),
            SYN, // second finger down: nothing
            x(520),
            SYN, // second finger moves: nothing
            slot(0),
            x(130),
            SYN, // primary moves
            slot(1),
            id(-1),
            SYN, // second finger up: nothing
            slot(0),
            id(-1),
            SYN,
        ];
        assert_eq!(run(&mut c, &ev, &[]), [(Phase::Down, 100, 100), (Phase::Move, 130, 100), (Phase::Up, 130, 100)]);
    }

    #[test]
    fn primary_lifted_while_another_is_down_waits_for_all_up() {
        let mut c = Contacts::new(5);
        let ev = [
            slot(0),
            id(1),
            x(100),
            y(100),
            SYN,
            slot(1),
            id(2),
            x(500),
            y(500),
            SYN,
            slot(0),
            id(-1),
            SYN, // primary up while slot 1 is still down: Up, then nothing from slot 1
            slot(1),
            x(560),
            SYN,
            id(-1),
            SYN, // all up
            slot(2),
            id(3),
            x(300),
            y(400),
            SYN, // a fresh touch is a Down again
            id(-1),
            SYN,
        ];
        assert_eq!(
            run(&mut c, &ev, &[]),
            [(Phase::Down, 100, 100), (Phase::Up, 100, 100), (Phase::Down, 300, 400), (Phase::Up, 300, 400)]
        );
    }

    #[test]
    fn dropped_events_resync_from_the_kernel() {
        // Contact lifted while events were dropped: one Up at the last known place, from the resync.
        let mut c = Contacts::new(5);
        let ev = [slot(0), id(1), x(100), y(100), SYN, (EV_SYN, SYN_DROPPED, 0), x(900), id(-1), SYN];
        assert_eq!(run(&mut c, &ev, &[(-1, 150, 160)]), [(Phase::Down, 100, 100), (Phase::Up, 150, 160)]);
        // Still down after the gap: no Up, and it goes on moving from the kernel's position.
        let mut c = Contacts::new(5);
        let ev = [slot(0), id(1), x(100), y(100), SYN, (EV_SYN, SYN_DROPPED, 0), SYN, x(170), SYN, id(-1), SYN];
        assert_eq!(
            run(&mut c, &ev, &[(1, 150, 160)]),
            [(Phase::Down, 100, 100), (Phase::Move, 170, 160), (Phase::Up, 170, 160)]
        );
        // Primary gone but another finger down after the gap: Up, then wait for all-up.
        let mut c = Contacts::new(5);
        let ev = [slot(0), id(1), x(100), y(100), SYN, (EV_SYN, SYN_DROPPED, 0), SYN, slot(1), x(40), SYN];
        assert_eq!(run(&mut c, &ev, &[(-1, 100, 100), (7, 30, 30)]), [(Phase::Down, 100, 100), (Phase::Up, 100, 100)]);
        assert!(c.wait_all_up);
    }
}
