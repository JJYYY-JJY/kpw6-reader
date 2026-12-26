//! Replacing a small state file whole: written to a temporary file of its own in the same
//! directory, synced, renamed over the old one, and the directory synced, so other writers of
//! the same file never trip over each other's temporary file, and a power cut leaves either the
//! old file or the new one, never a torn or empty one.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

/// Makes every temporary name in this process its own.
static SEQ: AtomicU64 = AtomicU64::new(0);

/// A state file as text. A byte that is not UTF-8 (a flash or FAT error, a bad copy) becomes
/// U+FFFD instead of failing the whole read, so it costs the line it is in, which the parsers
/// skip, and not every line at the next save.
pub fn read_text(path: &Path) -> std::io::Result<String> {
    let raw = fs::read(path)?;
    Ok(String::from_utf8(raw).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned()))
}

/// Tests: writes under these folders fail as on a filesystem gone read-only (EROFS), as the
/// Kindle's user storage does when it turns read-only after an error, or is lent to a computer.
#[cfg(test)]
pub static READ_ONLY: std::sync::Mutex<Vec<std::path::PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Replace `path` with `data` (its directory is made if missing).
///
/// The temporary file is `.NAME.N.PID.tmp`: the process id comes last, which is what
/// `pica_cli::clean_stale_tmp` reads to tell one left by a process that is gone.
pub fn write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    #[cfg(test)]
    if READ_ONLY.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|d| path.starts_with(d)) {
        return Err(std::io::Error::from_raw_os_error(30));
    }
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let base = path.file_name().unwrap_or_default().to_string_lossy();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{base}.{n}.{}.tmp", std::process::id()));
    let put = || -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    };
    if let Err(e) = put() {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    // The rename lasts a power cut only once the directory is on disk too. (Some filesystems
    // cannot sync a directory; the file itself is already safe then.)
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Add `data` to the end of `path` (made if missing) and wait for it to be on disk. A power cut
/// or a full disk can leave part of it there, so what reads it back must know a whole record
/// (`progress` takes a line once its newline is there and its check sum matches).
pub fn append(path: &Path, data: &[u8]) -> std::io::Result<()> {
    #[cfg(test)]
    if READ_ONLY.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|d| path.starts_with(d)) {
        return Err(std::io::Error::from_raw_os_error(30));
    }
    let new = !path.exists();
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path)?;
    f.write_all(data)?;
    f.sync_all()?;
    if new {
        let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
        if let Ok(d) = File::open(dir) {
            let _ = d.sync_all();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_whole_and_leaves_nothing_behind() {
        let d = std::env::temp_dir().join(format!("kpw6-atomic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let p = d.join("sub").join("state.txt");
        write(&p, b"one\n").unwrap();
        write(&p, b"two\n").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "two\n");
        assert_eq!(fs::read_dir(p.parent().unwrap()).unwrap().count(), 1);
        // A failed write (the target is a directory) cleans up its temporary file.
        fs::create_dir_all(d.join("sub").join("busy")).unwrap();
        assert!(write(&d.join("sub").join("busy"), b"x").is_err());
        assert_eq!(fs::read_dir(p.parent().unwrap()).unwrap().count(), 2);
        fs::remove_dir_all(&d).unwrap();
    }
}
