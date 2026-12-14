//! Raw evdev touch input (Linux multitouch protocol B).
//!
//! The kernel's `struct input_event` is `__kernel_ulong_t sec, usec; u16 type, code; s32 value`
//! (16 bytes for our 32-bit userspace, 24 on a 64-bit host). We parse raw records ourselves
//! instead of trusting a libc binding whose `timeval` may be 64-bit under musl's time64 ABI.
//!
//! PW6 `pt_mt` (measured): EV=SYN|KEY|REL|ABS, no BTN_TOUCH, ABS = MT_SLOT, MT_TOUCH_MAJOR,
//! MT_POSITION_X/Y, MT_TOOL_TYPE, MT_TRACKING_ID. So contact state comes from TRACKING_ID only.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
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
    nslots: usize,
    slots: [Slot; MAX_SLOTS],
    cur: usize,              // slot addressed by the last ABS_MT_SLOT
    primary: Option<usize>,  // the one contact we report
    primary_moved: bool,
    wait_all_up: bool,       // primary lifted while others were down: ignore until all are up
    dropping: bool,          // SYN_DROPPED seen: discard until the next SYN_REPORT, then resync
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
            let Ok(f) = OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC).open(&p) else { continue };
            match device_name(f.as_raw_fd()) {
                Ok(n) if n == name => return Self::from_file(f, p, n),
                Ok(n) => seen.push(format!("{p}='{n}'")),
                Err(_) => {}
            }
        }
        Err(io::Error::new(io::ErrorKind::NotFound, format!("no input device named '{name}' (saw: {})", seen.join(", "))))
    }

    fn from_file(file: File, path: String, name: String) -> io::Result<Self> {
        let fd = file.as_raw_fd();
        let bad = |m: String| io::Error::new(io::ErrorKind::InvalidData, format!("{path} '{name}': {m}"));
        let abs_x = ioctl_abs(fd, ABS_MT_POSITION_X).map_err(|e| bad(format!("EVIOCGABS(MT_POSITION_X): {e}")))?;
        let abs_y = ioctl_abs(fd, ABS_MT_POSITION_Y).map_err(|e| bad(format!("EVIOCGABS(MT_POSITION_Y): {e}")))?;
        let abs_slot = ioctl_abs(fd, ABS_MT_SLOT).map_err(|e| bad(format!("not MT protocol B (EVIOCGABS(MT_SLOT): {e})")))?;
        if abs_x.maximum <= abs_x.minimum || abs_y.maximum <= abs_y.minimum {
            return Err(bad(format!("degenerate ranges x={}..{} y={}..{}", abs_x.minimum, abs_x.maximum, abs_y.minimum, abs_y.maximum)));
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
            nslots,
            slots: [Slot { id: -1, x: 0, y: 0 }; MAX_SLOTS],
            cur: 0,
            primary: None,
            primary_moved: false,
            wait_all_up: false,
            dropping: false,
        };
        t.resync()?;
        // A finger already on the glass at startup is not a fresh Down: wait for all-up.
        t.wait_all_up = t.slots[..t.nslots].iter().any(|s| s.id >= 0);
        Ok(t)
    }

    /// Re-read the kernel's per-slot state (startup, and after SYN_DROPPED). The kernel only sends
    /// ABS_MT_* values that differ from what it stored, so a fresh reader must seed from here.
    fn resync(&mut self) -> io::Result<()> {
        let fd = self.file.as_raw_fd();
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
        let mut pfd = libc::pollfd { fd: self.file.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        let r = unsafe { libc::poll(&mut pfd, 1, timeout.as_millis().min(i32::MAX as u128) as i32) };
        if r < 0 {
            let e = io::Error::last_os_error();
            return if e.kind() == io::ErrorKind::Interrupted { Ok(vec![]) } else { Err(e) };
        }
        let mut out = Vec::new();
        let mut buf = [0u8; EV_SIZE * 64];
        loop {
            match self.file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    for rec in buf[..n].chunks_exact(EV_SIZE) {
                        let sec = usize::from_ne_bytes(rec[..TV].try_into().unwrap()) as u64;
                        let usec = usize::from_ne_bytes(rec[TV..2 * TV].try_into().unwrap()).min(999_999) as u32;
                        let e = &rec[2 * TV..];
                        let ty = u16::from_ne_bytes([e[0], e[1]]);
                        let code = u16::from_ne_bytes([e[2], e[3]]);
                        let value = i32::from_ne_bytes([e[4], e[5], e[6], e[7]]);
                        let ts = Duration::new(sec, usec * 1000);
                        self.feed(ty, code, value, ts, &mut out)?;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    fn feed(&mut self, ty: u16, code: u16, value: i32, ts: Duration, out: &mut Vec<Touch>) -> io::Result<()> {
        if self.dropping {
            if (ty, code) == (EV_SYN, SYN_REPORT) {
                self.dropping = false;
                self.resync()?;
                self.primary_moved = false;
                // Whatever happened in the gap is lost: end the current contact cleanly, if any.
                if let Some(p) = self.primary {
                    if self.slots[p].id < 0 {
                        self.primary = None;
                        out.push(Touch { phase: Phase::Up, x: self.slots[p].x, y: self.slots[p].y, ts });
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
                        out.push(Touch { phase: Phase::Up, x: s.x, y: s.y, ts });
                        self.primary = None;
                        self.wait_all_up = any_down;
                    }
                    Some(p) if self.primary_moved => {
                        let s = self.slots[p];
                        out.push(Touch { phase: Phase::Move, x: s.x, y: s.y, ts });
                    }
                    Some(_) => {}
                    None if !any_down => self.wait_all_up = false,
                    None if !self.wait_all_up => {
                        let p = self.slots[..n].iter().position(|s| s.id >= 0).unwrap();
                        self.primary = Some(p);
                        let s = self.slots[p];
                        out.push(Touch { phase: Phase::Down, x: s.x, y: s.y, ts });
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

impl Drop for TouchDevice {
    fn drop(&mut self) {
        if self.grabbed {
            let _ = self.grab(false);
        }
    }
}
