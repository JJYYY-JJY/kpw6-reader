//! A book: the ordered list of page images the reader walks through.
//!
//! Each command-line argument is an image file, a directory of images, or a `.cbz` / `.zip`
//! archive. Directory and archive pages are ordered by natural sort ("p2" before "p10"). An
//! `.epub` (a ZIP too) is read in its spine's order, each page's images as the page names them;
//! one whose package cannot be made sense of falls back to natural order.
//! Archive pages are read on demand (one pread per page, stored or deflate entries), so opening
//! a big archive only reads its central directory.
//!
//! A remote page (an online chapter) is downloaded the first time it is read and kept in a disk
//! cache; whoever reads it next (the reader, a prefetch thread, a background downloader) gets the
//! cached file, and concurrent readers of the same page share one download.

use std::cmp::Ordering;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

/// Largest page we will read or inflate (a 40 Mpx JPEG is far below this).
pub(crate) const MAX_PAGE_BYTES: u64 = 64 << 20;
/// Size of an archive's list of files (its central directory) that is read at all.
const MAX_CENTRAL_DIRECTORY: u64 = 16 << 20;
/// Bytes of an EPUB's documents (container, package, spine pages) read to find its pages in order.
const EPUB_TEXT_BUDGET: u64 = 32 << 20;

/// Image types the decoder understands (by extension; the decoder checks the magic bytes).
/// .jfif is how Windows browsers often save a JPEG, .jpe an old JPEG name.
const IMAGE_EXT: [&str; 7] = ["jpg", "jpeg", "jfif", "jpe", "webp", "png", "gif"];

#[derive(Clone, Debug)]
pub struct Entry {
    name: String,
    /// Encrypted (a password): listed, never read.
    locked: bool,
    method: u16,
    crc: u32,
    csize: u64,
    usize: u64,
    local_offset: u64,
}

/// What a book is made of, for knowing it again after it was moved or renamed: its pages' names
/// (in an archive, without the archive's own name) and contents (an archive's checksums, a
/// file's size). Empty for pages read online, which never move.
pub fn identity(pages: &[Page]) -> String {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut eat = |b: &[u8]| {
        for &x in b {
            h = (h ^ x as u64).wrapping_mul(0x0100_0000_01b3);
        }
    };
    for p in pages {
        match p {
            Page::File(f) => {
                eat(f.file_name().unwrap_or_default().as_encoded_bytes());
                eat(&std::fs::metadata(f).map_or(0, |m| m.len()).to_le_bytes());
            }
            Page::Zip(_, e) => {
                eat(e.name.as_bytes());
                eat(&e.crc.to_le_bytes());
                eat(&e.usize.to_le_bytes());
            }
            Page::SevenZ(_, e) => {
                eat(e.name.as_bytes());
                eat(&e.crc.to_le_bytes());
                eat(&e.size.to_le_bytes());
            }
            Page::Tar(_, e) => {
                eat(e.name.as_bytes());
                eat(&e.size.to_le_bytes());
            }
            Page::Remote(_) => return String::new(),
        }
        eat(b"\0");
    }
    format!("{}-{h:016x}", pages.len())
}

/// One page: cheap to clone and `Send`, so prefetch threads can read it themselves.
#[derive(Clone, Debug)]
pub enum Page {
    File(PathBuf),
    Zip(Arc<PathBuf>, Arc<Entry>),
    /// A page of a 7z book (src/sevenz.rs).
    SevenZ(Arc<crate::sevenz::Book>, Arc<crate::sevenz::Entry>),
    /// A page of a TAR book (src/tar.rs).
    Tar(Arc<PathBuf>, Arc<crate::tar::Entry>),
    Remote(Arc<Remote>),
}

/// Where remote pages come from (the PicACG client); kept behind a trait so this module does not
/// know about HTTP.
pub trait Fetch: Send + Sync {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, String>;
}

/// Where `Remote::read_noting`'s bytes came from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Got {
    /// Downloaded just now.
    Downloaded,
    /// An earlier download that looks whole.
    Kept,
    /// A cut-short copy, read because downloading it whole failed.
    CutShort,
}

/// A page downloaded on first use into `cache` (written to a temporary name, then renamed, so the
/// cache path only ever holds a whole file).
pub struct Remote {
    /// Stable name (progress files find the page again by it).
    pub name: String,
    pub url: String,
    pub cache: PathBuf,
    pub fetch: Arc<dyn Fetch>,
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Remote({})", self.name)
    }
}

/// Cache paths being downloaded right now, the last error of each download that failed (until
/// it is downloaded), and the signal that one finished.
struct Downloads {
    running: Vec<PathBuf>,
    failed: Vec<(PathBuf, String)>,
}
static BUSY: Mutex<Downloads> = Mutex::new(Downloads { running: Vec::new(), failed: Vec::new() });
static DONE: Condvar = Condvar::new();
/// Pages that calls are waiting for another thread to download (tests watch it).
#[cfg(test)]
static WAITING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// Pages downloaded again this run for data that ended early (see `Remote::short_seen`).
static SHORT: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// Failed downloads remembered for the threads that waited on them: a page or two per thread.
const FAILED_KEPT: usize = 32;

impl Remote {
    /// Download into the cache unless it is there already (or another thread is downloading it,
    /// in which case wait for that). Returns the bytes when this call downloaded them.
    pub fn ensure_cached(&self) -> Result<Option<Vec<u8>>, String> {
        let mut busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
        let mut waited = false;
        loop {
            if cached_whole(&self.cache) {
                return Ok(None);
            }
            if !busy.running.contains(&self.cache) {
                break;
            }
            waited = true;
            #[cfg(test)]
            WAITING.lock().unwrap().push(self.cache.clone());
            busy = DONE.wait(busy).unwrap_or_else(|e| e.into_inner());
            #[cfg(test)]
            {
                let mut w = WAITING.lock().unwrap();
                if let Some(k) = w.iter().position(|p| p == &self.cache) {
                    w.remove(k);
                }
            }
        }
        // Waited for a download of this page that has just failed (a prefetch thread's, with no
        // network): its error, rather than the same wait once more (connect timeouts and retries
        // twice over before a page turn shows anything). The next call tries again.
        if waited {
            if let Some((_, e)) = busy.failed.iter().find(|(p, _)| p == &self.cache) {
                // As the download that failed answers: a cut-short copy here still reads.
                if self.cache.metadata().is_ok_and(|m| m.is_file() && m.len() > 0) {
                    return Ok(None);
                }
                return Err(e.clone());
            }
        }
        busy.running.push(self.cache.clone());
        drop(busy);
        let got = self.fetch.fetch(&self.url).and_then(|b| {
            if b.len() as u64 > MAX_PAGE_BYTES {
                return Err(format!("{} bytes is too large", b.len()));
            }
            if b.is_empty() {
                return Err("the server sent no bytes".into());
            }
            crate::atomic::write(&self.cache, &b).map_err(|e| format!("{}: {e}", self.cache.display()))?;
            Ok(b)
        });
        {
            let mut busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
            busy.running.retain(|p| p != &self.cache);
            busy.failed.retain(|(p, _)| p != &self.cache);
            if let Err(e) = &got {
                if busy.failed.len() >= FAILED_KEPT {
                    busy.failed.remove(0);
                }
                busy.failed.push((self.cache.clone(), format!("{}: {e}", self.name)));
            }
        }
        DONE.notify_all();
        match got {
            Ok(b) => Ok(Some(b)),
            // A cut-short page already here (no way to download it whole now) still reads.
            Err(e) if self.cache.metadata().is_ok_and(|m| m.is_file() && m.len() > 0) => {
                elog!("{}: {e}; using the cut-short copy", self.name);
                Ok(None)
            }
            Err(e) => Err(format!("{}: {e}", self.name)),
        }
    }

    /// Drop the cached copy (it did not decode): the next read downloads it again.
    pub fn discard(&self) {
        if std::fs::remove_file(&self.cache).is_ok() {
            elog!("{}: dropped from the cache", self.name);
        }
    }

    pub fn read(&self) -> Result<Vec<u8>, String> {
        Ok(self.read_noting()?.0)
    }

    /// `read`, and where the bytes came from.
    pub fn read_noting(&self) -> Result<(Vec<u8>, Got), String> {
        match self.ensure_cached()? {
            Some(b) => Ok((b, Got::Downloaded)),
            None => {
                let got = if cached_whole(&self.cache) { Got::Kept } else { Got::CutShort };
                Ok((read_file(&self.cache)?, got))
            }
        }
    }

    /// `ensure_cached` for a download kept for reading offline: a JPEG whose data ends early (a
    /// piece missing, which the reader would only find when the page is shown, maybe with no
    /// network then) is downloaded once more while the network is up. The check reads all of the
    /// JPEG's data (about 70% of decoding it), so only downloads made ahead use it.
    pub fn ensure_whole(&self) -> Result<Option<Vec<u8>>, String> {
        match self.ensure_cached()? {
            Some(b) if !self.short_seen() && crate::img::decode::jpeg_short(&b) => {
                elog!("{}: data ends early; downloading it again", self.name);
                match self.redownload() {
                    Ok(again) => Ok(Some(again)),
                    Err(e) => {
                        elog!("{e}");
                        Ok(Some(b))
                    }
                }
            }
            got => Ok(got),
        }
    }

    /// Whether this page was downloaded again this run for data that ended early
    /// (`redownload`). Once is enough: if it is still like that, the server's own copy is, and
    /// it is not fetched again on every view.
    pub fn short_seen(&self) -> bool {
        SHORT.lock().unwrap_or_else(|e| e.into_inner()).contains(&self.cache)
    }

    /// Download again a page whose data ends early inside (a piece is missing, so the end
    /// marker is there and `cached_whole` cannot tell). The copy is replaced only by a download
    /// that worked, so with no network it still reads; once one worked, `short_seen` says so.
    pub fn redownload(&self) -> Result<Vec<u8>, String> {
        let b = self.fetch.fetch(&self.url).map_err(|e| format!("{}: {e}", self.name))?;
        if b.is_empty() || b.len() as u64 > MAX_PAGE_BYTES || !bytes_whole(&b) {
            return Err(format!("{}: the server sent no whole picture", self.name));
        }
        crate::atomic::write(&self.cache, &b).map_err(|e| format!("{}: {e}", self.cache.display()))?;
        let mut seen = SHORT.lock().unwrap_or_else(|e| e.into_inner());
        if !seen.contains(&self.cache) {
            seen.push(self.cache.clone());
        }
        Ok(b)
    }
}

/// Whether a cached page is there whole: not empty, and a JPEG, PNG or WebP not cut short (one
/// cut short by a power cut otherwise decodes with its missing rows filled in gray). JPEG and PNG
/// must have their end marker in the last KB (some files have a little padding after it); a
/// WebP must be as long as its header says. Other files only need to be there and not empty.
pub fn cached_whole(p: &Path) -> bool {
    let Ok(f) = File::open(p) else { return false };
    let len = match f.metadata() {
        Ok(m) if m.is_file() && m.len() > 0 => m.len(),
        _ => return false,
    };
    let mut head = [0u8; 64];
    let got = f.read_at(&mut head, 0).unwrap_or(0);
    if not_a_picture(&head[..got]) {
        return false;
    }
    let head = &head[..got.min(12)];
    let tail = || {
        let n = len.min(TAIL);
        let mut t = vec![0u8; n as usize];
        f.read_exact_at(&mut t, len - n).map(|_| t).unwrap_or_default()
    };
    whole(head, tail, len)
}

/// How far from the end a JPEG's or PNG's end marker may be.
const TAIL: u64 = 1024;

/// An error page (HTML, XML or JSON) where a picture should be, as a proxy or a CDN sends one
/// with a 200: text whose first character, after spaces and a byte-order mark, is `<` or `{`.
/// No picture format starts that way.
pub fn not_a_picture(head: &[u8]) -> bool {
    let b = head.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(head);
    matches!(b.iter().find(|c| !c.is_ascii_whitespace()), Some(b'<' | b'{'))
}

/// `cached_whole` for a picture in memory, such as one just downloaded.
pub fn bytes_whole(b: &[u8]) -> bool {
    let len = b.len() as u64;
    len > 0
        && !not_a_picture(&b[..b.len().min(64)])
        && whole(&b[..b.len().min(12)], || b[b.len() - len.min(TAIL) as usize..].to_vec(), len)
}

/// Whether a picture of `len` bytes starting with `head` (its first 12) is whole; `tail` gives
/// its last KB.
fn whole(head: &[u8], tail: impl FnOnce() -> Vec<u8>, len: u64) -> bool {
    if head.starts_with(&[0xFF, 0xD8]) {
        tail().windows(2).any(|w| w == [0xFF, 0xD9])
    } else if head.starts_with(b"\x89PNG") {
        tail().windows(4).any(|w| w == b"IEND")
    } else if head.starts_with(b"GIF8") {
        // The trailer byte ends the file (some encoders pad it with zeros).
        tail().iter().rev().find(|&&b| b != 0) == Some(&0x3B)
    } else if head.len() == 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as u64 + 8 <= len
    } else {
        true
    }
}

fn read_file(p: &Path) -> Result<Vec<u8>, String> {
    let f = File::open(p).map_err(|e| format!("{}: {e}", p.display()))?;
    let len = f.metadata().map_err(|e| format!("{}: {e}", p.display()))?.len();
    if len > MAX_PAGE_BYTES {
        return Err(format!("{}: {len} bytes is too large", p.display()));
    }
    let mut buf = vec![0; len as usize];
    f.read_exact_at(&mut buf, 0).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(buf)
}

impl Page {
    /// What tells this page from every other: its file, archive and entry, or remote name.
    pub fn key(&self) -> String {
        match self {
            Page::File(p) => p.to_string_lossy().into_owned(),
            Page::Zip(z, e) => format!("{}:{}", z.to_string_lossy(), e.name),
            Page::SevenZ(b, e) => format!("{}:{}", b.path().to_string_lossy(), e.name),
            Page::Tar(z, e) => format!("{}:{}", z.to_string_lossy(), e.name),
            Page::Remote(r) => r.name.clone(),
        }
    }

    /// Short name for logs.
    pub fn name(&self) -> String {
        match self {
            Page::File(p) => p.file_name().unwrap_or(p.as_os_str()).to_string_lossy().into_owned(),
            Page::Zip(z, e) => format!("{}:{}", z.file_name().unwrap_or(z.as_os_str()).to_string_lossy(), e.name),
            Page::SevenZ(b, e) => {
                let z = b.path();
                format!("{}:{}", z.file_name().unwrap_or(z.as_os_str()).to_string_lossy(), e.name)
            }
            Page::Tar(z, e) => format!("{}:{}", z.file_name().unwrap_or(z.as_os_str()).to_string_lossy(), e.name),
            Page::Remote(r) => r.name.clone(),
        }
    }

    /// The page's compressed image bytes.
    pub fn read(&self) -> Result<Vec<u8>, String> {
        match self {
            Page::File(p) => read_file(p),
            Page::Zip(z, e) => read_entry(z, e).map_err(|m| format!("{}: {m}", self.name())),
            Page::SevenZ(b, e) => b.read(e).map_err(|m| format!("{}: {m}", self.name())),
            Page::Tar(z, e) => crate::tar::read(z, e).map_err(|m| format!("{}: {m}", self.name())),
            Page::Remote(r) => r.read(),
        }
    }
}

/// Pages from every argument, in order.
pub fn open(args: &[String]) -> Result<Vec<Page>, String> {
    open_noting(args).map(|o| o.0)
}

/// As [`open`], and whether any of the books is an EPUB that opens as its pictures though it is
/// mostly text (a light novel with many illustrations, [`Spine::is_illustrated`]): its text is
/// not shown. Found from the same reading of its spine.
pub fn open_noting(args: &[String]) -> Result<(Vec<Page>, bool), String> {
    let mut text = false;
    let mut pages = Vec::new();
    for a in args {
        let p = Path::new(a);
        let md = std::fs::metadata(p).map_err(|e| format!("{a}: {e}"))?;
        let n0 = pages.len();
        if md.is_dir() {
            let mut files: Vec<PathBuf> = std::fs::read_dir(p)
                .map_err(|e| format!("{a}: {e}"))?
                .filter_map(|d| d.ok().map(|d| d.path()))
                .filter(|f| is_image(&f.to_string_lossy()) && f.is_file())
                .collect();
            if files.is_empty() {
                if let Some(why) = empty(p) {
                    return Err(format!("{a}: {}", why.note()));
                }
            }
            files.sort_by(|x, y| page_cmp(&x.to_string_lossy(), &y.to_string_lossy()));
            pages.extend(files.into_iter().map(Page::File));
        } else if has_ext(a, &ARCHIVE_EXT) || has_ext(a, &OTHER_ARCHIVE_EXT) {
            if is_7z_file(p) {
                let (book, entries) = crate::sevenz::open(p).map_err(|e| format!("{a}: {e}"))?;
                pages.extend(entries.into_iter().map(|e| Page::SevenZ(book.clone(), Arc::new(e))));
                if pages.len() == n0 {
                    return Err(format!("{a}: no JPEG, WebP, PNG or GIF pages"));
                }
                continue;
            }
            if other_format(p) == Some("TAR") {
                let all = crate::tar::list(p).map_err(|e| format!("{a}: {e}"))?;
                if let Some(why) = empty_in(all.iter().map(|e| e.name.as_str())) {
                    return Err(format!("{a}: {}", why.note()));
                }
                let mut entries: Vec<crate::tar::Entry> = all.into_iter().filter(|e| is_image(&e.name)).collect();
                entries.sort_by(|x, y| page_cmp(&x.name, &y.name));
                let z = Arc::new(p.to_path_buf());
                pages.extend(entries.into_iter().map(|e| Page::Tar(z.clone(), Arc::new(e))));
                if pages.len() == n0 {
                    return Err(format!("{a}: no JPEG, WebP, PNG or GIF pages"));
                }
                continue;
            }
            let z = Arc::new(p.to_path_buf());
            // A RAR or 7z (a CBR as it says, or one named .cbz): said so, rather than as a ZIP
            // that is broken.
            let other =
                || other_format(p).filter(|_| has_ext(a, &OTHER_ARCHIVE_EXT) || read_central_directory(p).is_err());
            if let Some(f) = other() {
                return Err(format!("{a}: {}", format_note(p, f)));
            }
            let all = read_central_directory(p).map_err(|e| format!("{a}: {e}"))?;
            if let Some(why) = unreadable_why(&all) {
                return Err(format!("{a}: {why}"));
            }
            if copy_protected(p, &all) {
                return Err(format!("{a}: {DRM_NOTE}"));
            }
            let all: Vec<Entry> = all.into_iter().filter(|e| !e.locked).collect();
            let spine = if has_ext(a, &["epub"]) { epub_order(p, &all) } else { None };
            if spine.as_ref().is_some_and(Spine::is_text) {
                return Err(format!("{a}: {TEXT_EPUB_NOTE}"));
            }
            text |= spine.as_ref().is_some_and(Spine::is_illustrated);
            let entries = match spine.map(|s| s.pages).filter(|p| !p.is_empty()) {
                Some(names) => {
                    let mut by_name: std::collections::HashMap<String, Entry> =
                        all.into_iter().map(|e| (e.name.clone(), e)).collect();
                    names.iter().filter_map(|n| by_name.remove(n)).collect()
                }
                None => {
                    let mut entries: Vec<Entry> = all.into_iter().filter(|e| is_image(&e.name)).collect();
                    entries.sort_by(|x, y| page_cmp(&x.name, &y.name));
                    entries
                }
            };
            pages.extend(entries.into_iter().map(|e| Page::Zip(z.clone(), Arc::new(e))));
        } else {
            pages.push(Page::File(p.to_path_buf()));
        }
        if pages.len() == n0 {
            return Err(format!("{a}: no JPEG, WebP, PNG or GIF pages"));
        }
    }
    Ok((pages, text))
}

/// Why none of an archive's pictures can be read here, in plain words with what to do: they are
/// packed with a compression other than stored, deflate or LZMA (Deflate64, BZip2, PPMd and the
/// like), or have a password. None when some picture can be read, or there is no picture at all (the shelf
/// says that itself).
fn unreadable_why(entries: &[Entry]) -> Option<String> {
    let pictures: Vec<&Entry> = entries.iter().filter(|e| is_image(&e.name)).collect();
    if pictures.is_empty() {
        return empty_in(entries.iter().map(|e| e.name.as_str())).map(Empty::note);
    }
    if pictures.iter().any(|e| !e.locked && matches!(e.method, 0 | 8 | 14)) {
        return None;
    }
    Some(match pictures.iter().find(|e| !e.locked) {
        Some(e) => method_note(e.method),
        None => LOCKED_NOTE.into(),
    })
}

/// [`unreadable_why`] for the archive at `path`, for the shelf to say why a book it lists as
/// not opening does not.
pub fn unreadable(path: &Path) -> Option<String> {
    if path.is_dir() {
        return empty(path).map(Empty::note);
    }
    let name = path.to_string_lossy();
    if !has_ext(&name, &ARCHIVE_EXT) && !has_ext(&name, &OTHER_ARCHIVE_EXT) {
        return None;
    }
    if is_7z_file(path) {
        return crate::sevenz::open(path).err();
    }
    if other_format(path) == Some("TAR") {
        return match crate::tar::list(path) {
            Ok(all) => empty_in(all.iter().map(|e| e.name.as_str())).map(Empty::note),
            Err(e) => Some(e),
        };
    }
    match read_central_directory(path) {
        Ok(all) if copy_protected(path, &all) => Some(DRM_NOTE.into()),
        Ok(all) if has_ext(&name, &["epub"]) && epub_order(path, &all).is_some_and(|s| s.is_text()) => {
            Some(TEXT_EPUB_NOTE.into())
        }
        Ok(all) => unreadable_why(&all),
        Err(_) => {
            other_format(path).map(|f| format_note(path, f)).or_else(|| is_cut_short(path).then(|| CUT_NOTE.into()))
        }
    }
}

/// Picture formats that comics come in and the decoder does not read, by extension, and the
/// name to say for each: HEIC/HEIF (how iPhones save photos), AVIF, JPEG XL, BMP, TIFF.
const UNREAD_IMAGE_EXT: [(&str, &str); 7] = [
    ("heic", "HEIC"),
    ("heif", "HEIF"),
    ("avif", "AVIF"),
    ("jxl", "JPEG XL"),
    ("bmp", "BMP"),
    ("tif", "TIFF"),
    ("tiff", "TIFF"),
];

/// Why a book with no picture read here has none, as its files show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Empty {
    /// Its pictures are in a format read nowhere here ([`UNREAD_IMAGE_EXT`]), named so.
    Format(&'static str),
    /// It holds this many other books (CBZ, CB7, EPUB and the like): a set packed together.
    Books(usize),
}

impl Empty {
    /// What to do, in plain words, for the note shown when it is tapped.
    pub fn note(self) -> String {
        match self {
            Empty::Format(f) => {
                format!("图片是 {f} 格式，这里读不了：在电脑上把图片转成 JPEG 或 PNG，再拷过来（打包成 .cbz 也行）")
            }
            Empty::Books(n) => {
                format!("里面是 {n} 本书打包在一起，这里一次读一本：在电脑上解开，把里面的书拷进 comics（一套可以放进一个文件夹）")
            }
        }
    }

    /// What it is, short, for its line on the shelf.
    pub fn label(self) -> String {
        match self {
            Empty::Format(f) => format!("图片是 {f} 格式"),
            Empty::Books(n) => format!("里面是 {n} 本书"),
        }
    }
}

/// [`Empty`] from a book's files' `names`, when none of them is a picture read here; dotfiles
/// and macOS forks aside. Pictures in an unread format come first.
pub(crate) fn empty_in<'a>(names: impl IntoIterator<Item = &'a str>) -> Option<Empty> {
    let (mut format, mut books) = (None, 0);
    for n in names {
        let n = n.replace('\\', "/");
        if is_image(&n) {
            return None;
        }
        let base = n.rsplit('/').next().unwrap_or(&n);
        if base.starts_with('.') || n.contains("__MACOSX/") || n.ends_with('/') {
            continue;
        }
        if format.is_none() {
            format = UNREAD_IMAGE_EXT.iter().find(|(e, _)| has_ext(base, &[e])).map(|(_, f)| *f);
        }
        if has_ext(base, &ARCHIVE_EXT) || has_ext(base, &OTHER_ARCHIVE_EXT) {
            books += 1;
        }
    }
    format.map(Empty::Format).or((books > 0).then_some(Empty::Books(books)))
}

/// [`empty_in`] for the book at `path` (a folder, ZIP/EPUB, 7z or TAR), for the shelf to say
/// what a book that does not open is made of.
pub fn empty(path: &Path) -> Option<Empty> {
    if path.is_dir() {
        let names: Vec<String> = std::fs::read_dir(path)
            .ok()?
            .flatten()
            .filter(|e| e.path().is_file())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        return empty_in(names.iter().map(String::as_str));
    }
    if is_7z_file(path) {
        return empty_in(crate::sevenz::names(path).ok()?.iter().map(String::as_str));
    }
    if other_format(path) == Some("TAR") {
        return empty_in(crate::tar::list(path).ok()?.iter().map(|e| e.name.as_str()));
    }
    empty_in(read_central_directory(path).ok()?.iter().map(|e| e.name.as_str()))
}

/// The file at `path` is a 7z (by its first bytes, whatever its name).
fn is_7z_file(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 6];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && crate::sevenz::is_7z(&head)
}

/// A PDF: the Kindle's own reader opens it from documents/ (comics/ is not looked in there).
const PDF_NOTE: &str =
    "PDF 格式这里读不了：拷到 Kindle 的 documents 文件夹，用 Kindle 自带的阅读器看；或者在电脑上把每页存成图片，打包成 ZIP，扩展名改成 .cbz";

/// Whether the ZIP at `path` (its `entries`) is an EPUB whose content is encrypted for copy
/// protection: its META-INF/encryption.xml names an algorithm other than the two ways fonts
/// are obfuscated (IDPF's and Adobe's), which EPUBs anyone may read use too. Its pages could
/// only show as broken.
fn copy_protected(path: &Path, entries: &[Entry]) -> bool {
    const FONTS: [&str; 2] = ["http://www.idpf.org/2008/embedding", "http://ns.adobe.com/pdf/enc#RC"];
    let Some(e) = entries.iter().find(|e| e.name == "META-INF/encryption.xml") else { return false };
    if e.usize > 4 << 20 {
        return true;
    }
    let Some(xml) = File::open(path).ok().and_then(|f| read_entry_from(&f, e).ok()) else { return false };
    let xml = xml_text(&xml);
    tags(&xml, "EncryptionMethod").into_iter().filter_map(|t| attr(t, "Algorithm")).any(|a| !FONTS.contains(&a.trim()))
}

/// [`copy_protected`] for the book file at `path`, for the shelf's line.
pub fn is_copy_protected(path: &Path) -> bool {
    has_ext(&path.to_string_lossy(), &ARCHIVE_EXT)
        && read_central_directory(path).is_ok_and(|all| copy_protected(path, &all))
}

/// An EPUB whose pages are encrypted for copy protection ([`copy_protected`]).
pub(crate) const DRM_NOTE: &str = "这本 EPUB 有版权保护（DRM），这里读不了";

/// A book in Kindle's own formats (MOBI, AZW3, KFX, as KCC makes them): the Kindle's own reader
/// opens it from documents/.
const KINDLE_NOTE: &str =
    "Kindle 格式（MOBI、AZW3、KFX）这里读不了：拷到 Kindle 的 documents 文件夹，用 Kindle 自带的阅读器看";

/// Whether the file at `path` is a ZIP cut short (a copy stopped part way): it starts as a
/// ZIP does, with a file's header, but its directory at the end cannot be read.
pub fn is_cut_short(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 4];
    let zip_start = File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && head == *b"PK\x03\x04";
    zip_start && read_central_directory(path).is_err()
}

/// An EPUB of text, a novel ([`epub_order`] finds most of its spine is prose).
pub(crate) const TEXT_EPUB_NOTE: &str =
    "这本 EPUB 是文字书，这里只看漫画：拷到 Kindle 的 documents 文件夹，用 Kindle 自带的阅读器看";

/// A ZIP cut short, as when a copy stops part way ([`is_cut_short`]).
pub(crate) const CUT_NOTE: &str = "文件不完整，可能没拷完：在电脑上重新拷一次";

pub(crate) const LOCKED_NOTE: &str = "图片加了密码，这里读不了：在电脑上解压后重新打包，不要设密码";

/// A page packed with compression method `m` (not stored or deflate), and what to do.
fn method_note(m: u16) -> String {
    let name = match m {
        9 => "Deflate64".to_string(),
        12 => "bzip2".into(),
        14 => "LZMA".into(),
        93 => "Zstandard".into(),
        95 => "XZ".into(),
        98 => "PPMd".into(),
        m => format!("编号 {m} 的方式"),
    };
    format!("{METHOD_NOTE_START}{name} 压缩，这里读不了：在电脑上重新打包，压缩方式选“存储”或“标准（Deflate）”")
}

/// How every [`method_note`] starts, for the shelf to tell one apart.
pub(crate) const METHOD_NOTE_START: &str = "图片用 ";

/// How many times the reader is waiting, now, for a page it has to download to show.
static READER_WAITS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Held while the reader waits for a page it has to download: background downloads give way
/// (see [`give_way`]) until it is dropped.
pub struct ReaderWaits(());

pub fn reader_waits() -> ReaderWaits {
    READER_WAITS.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    ReaderWaits(())
}

impl Drop for ReaderWaits {
    fn drop(&mut self) {
        READER_WAITS.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// How many waits [`reader_waits`] has open now (tests).
#[cfg(test)]
pub fn readers_waiting() -> usize {
    READER_WAITS.load(std::sync::atomic::Ordering::Acquire)
}

/// Called by background downloads (a chapter's pages ahead, the download queue, the next
/// chapter's first pages) before they start a page: while the reader waits for a page it has to
/// download, they start none, so on a slow network that page has the link to itself instead of
/// a fifth of it (downloads already running finish). Returns at once otherwise, or when `stop`
/// is set.
pub fn give_way(stop: &std::sync::atomic::AtomicBool) {
    while READER_WAITS.load(std::sync::atomic::Ordering::Acquire) > 0
        && !stop.load(std::sync::atomic::Ordering::Relaxed)
    {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// Archives read as books.
pub const ARCHIVE_EXT: [&str; 3] = ["cbz", "zip", "epub"];

/// Archives named as RAR, 7-Zip or TAR (CBR, CB7, CBT), and PDFs and Kindle books. Listed on the shelf all the
/// same: one that is a ZIP inside (often the case) opens as one, and so do a 7z (src/sevenz.rs)
/// and a TAR (src/tar.rs); a RAR or a PDF says why it does not, and where it can be read.
pub const OTHER_ARCHIVE_EXT: [&str; 11] =
    ["cbr", "rar", "cb7", "7z", "cbt", "tar", "pdf", "mobi", "azw3", "azw", "kfx"];

/// The format of an archive read nowhere here (RAR, 7z, TAR, PDF or Kindle's), by its first bytes; for one too
/// short to tell, by its name. None for a ZIP, whatever its name.
pub fn other_format(path: &Path) -> Option<&'static str> {
    use std::io::Read;
    let mut head = [0u8; 512];
    let n = std::fs::File::open(path).and_then(|f| f.take(512).read(&mut head)).unwrap_or(0);
    let h = &head[..n];
    if h.starts_with(b"PK") {
        None
    } else if h.starts_with(b"Rar!\x1a\x07") {
        Some("RAR")
    } else if h.starts_with(b"7z\xbc\xaf\x27\x1c") {
        Some("7z")
    } else if crate::tar::is_tar(h) {
        Some("TAR")
    } else if h.starts_with(b"%PDF-") {
        Some("PDF")
    } else if h.get(60..68) == Some(b"BOOKMOBI") || h.starts_with(b"\xeaDRMION\xee") {
        // MOBI, AZW, AZW3 (a PalmDB of type BOOKMOBI), KFX (Amazon's ION container).
        Some("Kindle")
    } else {
        let name = path.to_string_lossy();
        if has_ext(&name, &["cbr", "rar"]) {
            Some("RAR")
        } else if has_ext(&name, &["cb7", "7z"]) {
            Some("7z")
        } else if has_ext(&name, &["cbt", "tar"]) {
            Some("TAR")
        } else if has_ext(&name, &["pdf"]) {
            Some("PDF")
        } else if has_ext(&name, &["mobi", "azw3", "azw", "kfx"]) {
            Some("Kindle")
        } else {
            None
        }
    }
}

/// An archive at `path` in format `f` (from [`other_format`]), and what to do. A file named
/// as a 7z that does not start as one is a 7z cut short or broken: 7z is read here.
fn format_note(path: &Path, f: &str) -> String {
    if f == "7z" && !is_7z_file(path) {
        return crate::sevenz::broken_note();
    }
    if f == "PDF" {
        return PDF_NOTE.into();
    }
    if f == "Kindle" {
        return KINDLE_NOTE.into();
    }
    format!("{f} 格式这里读不了：在电脑上解压后打包成 ZIP，扩展名改成 .cbz")
}

/// The page order a book says it has: Some(true) left to right, Some(false) right to left
/// (manga), None when it does not say. EPUB: the spine's page-progression-direction (KCC writes
/// it); CBZ/ZIP and 7z (src/sevenz.rs): ComicInfo.xml's <Manga> (YesAndRightToLeft, or No).
pub fn direction(path: &Path) -> Option<bool> {
    let a = path.to_string_lossy();
    if is_7z_file(path) {
        return manga_direction(&crate::sevenz::comic_info(path)?);
    }
    if other_format(path) == Some("TAR") {
        let e = crate::tar::list(path).ok()?.into_iter().find(|e| {
            e.size <= 4 << 20 && e.name.rsplit('/').next().is_some_and(|b| b.eq_ignore_ascii_case("ComicInfo.xml"))
        })?;
        return manga_direction(&xml_text(&crate::tar::read(path, &e).ok()?));
    }
    if !has_ext(&a, &ARCHIVE_EXT) {
        return None;
    }
    let entries = read_central_directory(path).ok()?;
    let f = File::open(path).ok()?;
    let read = |pick: &dyn Fn(&str) -> bool| -> Option<String> {
        let e = entries.iter().find(|e| pick(&e.name))?;
        (e.usize <= 4 << 20).then(|| read_entry_from(&f, e).ok()).flatten().map(|b| xml_text(&b))
    };
    if has_ext(&a, &["epub"]) {
        let container = read(&|n| n == "META-INF/container.xml")?;
        let opf_path = tags(&container, "rootfile").into_iter().find_map(|t| attr(t, "full-path"))?;
        let opf = read(&|n| n == opf_path)?;
        return match tags(&opf, "spine")
            .first()
            .and_then(|t| attr(t, "page-progression-direction"))
            .map(|v| v.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("rtl") => Some(false),
            Some("ltr") => Some(true),
            _ => None,
        };
    }
    let info = read(&|n| n.rsplit('/').next().is_some_and(|b| b.eq_ignore_ascii_case("ComicInfo.xml")))?;
    manga_direction(&info)
}

/// ComicInfo.xml's <Manga>: YesAndRightToLeft is right to left (Some(false)), No left to right;
/// Yes (manga, but no direction) and anything else say nothing. The tag in any case and with
/// any namespace prefix, the value in any case.
pub(crate) fn manga_direction(info: &str) -> Option<bool> {
    let (_, inner) = tags_at(info, "Manga").into_iter().next()?;
    // The text after the tag's `>` (just past its inside), up to the next tag.
    let end = inner.as_ptr() as usize - info.as_ptr() as usize + inner.len();
    let text = info[end..].strip_prefix('>')?;
    let manga = text[..text.find('<')?].trim().to_ascii_lowercase();
    match manga.as_str() {
        "yesandrighttoleft" => Some(false),
        "no" => Some(true),
        _ => None,
    }
}

/// The text of a small XML file (ComicInfo.xml) as tools write it: UTF-8 (a BOM dropped), or
/// UTF-16 either way round, told by its BOM or, with none, by a `<` next to a zero byte.
pub(crate) fn xml_text(b: &[u8]) -> String {
    let utf16 = |b: &[u8], le: bool| -> String {
        let units =
            b.as_chunks::<2>().0.iter().map(|&c| if le { u16::from_le_bytes(c) } else { u16::from_be_bytes(c) });
        char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect()
    };
    match b {
        [0xef, 0xbb, 0xbf, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        [0xff, 0xfe, rest @ ..] => utf16(rest, true),
        [0xfe, 0xff, rest @ ..] => utf16(rest, false),
        [b'<', 0, ..] => utf16(b, true),
        [0, b'<', ..] => utf16(b, false),
        _ => String::from_utf8_lossy(b).into_owned(),
    }
}

/// The images of an EPUB in reading order: the spine's documents in turn, each one's images in
/// the order it shows them (an image item in the spine is a page itself). None when the
/// container or the package cannot be read, or they name no image that is in the archive.
fn epub_order(path: &Path, entries: &[Entry]) -> Option<Spine> {
    let f = File::open(path).ok()?;
    let by_name: std::collections::HashMap<&str, &Entry> = entries.iter().map(|e| (e.name.as_str(), e)).collect();
    // Tools made on Windows or macOS can write a name in another case than the file has: such a
    // name finds the file it can only mean (one file of that name, whatever the case).
    let mut folded: std::collections::HashMap<String, Option<&str>> = std::collections::HashMap::new();
    for e in entries {
        folded.entry(e.name.to_lowercase()).and_modify(|n| *n = None).or_insert(Some(e.name.as_str()));
    }
    let find = |name: &str| -> Option<&str> {
        by_name.get_key_value(name).map(|(k, _)| *k).or_else(|| folded.get(&name.to_lowercase()).copied().flatten())
    };
    // A small file can hold thousands of big, highly compressed documents: past this many bytes
    // read in all, give up on the spine (the pages then go in name order, as for a CBZ).
    let budget = std::cell::Cell::new(EPUB_TEXT_BUDGET);
    let over = std::cell::Cell::new(false);
    let read = |name: &str| -> Option<String> {
        let e = by_name.get(find(name)?)?;
        if e.usize > 4 << 20 {
            return None;
        }
        let Some(left) = budget.get().checked_sub(e.usize) else {
            over.set(true);
            return None;
        };
        budget.set(left);
        read_entry_from(&f, e).ok().map(|b| String::from_utf8_lossy(&b).into_owned())
    };
    let container = read("META-INF/container.xml")?;
    let opf_path = tags(&container, "rootfile").into_iter().find_map(|t| attr(t, "full-path"))?;
    let opf = read(&opf_path)?;
    let opf_dir = parent_of(&opf_path);
    let items: Vec<(String, String, String)> = tags(&opf, "item")
        .into_iter()
        .filter_map(|t| {
            Some((attr(t, "id")?, join_href(&opf_dir, &attr(t, "href")?), attr(t, "media-type").unwrap_or_default()))
        })
        .collect();
    // The first item of each id, as a search from the start would find it.
    let mut by_id: std::collections::HashMap<&str, (&str, &str)> = std::collections::HashMap::new();
    for (id, href, media) in &items {
        by_id.entry(id.as_str()).or_insert((href.as_str(), media.as_str()));
    }
    let mut out: Vec<String> = Vec::new();
    let (mut text, mut docs) = (0, 0);
    // A document named again in the spine adds no page that is not already listed.
    let mut done = std::collections::HashSet::new();
    for idref in tags(&opf, "itemref").into_iter().filter_map(|t| attr(t, "idref")) {
        let Some(&(href, media)) = by_id.get(idref.as_str()) else { continue };
        if media.starts_with("image/") || is_image(href) {
            out.push(href.to_string());
            docs += 1;
            continue;
        }
        if !done.insert(href) {
            continue;
        }
        docs += 1;
        let Some(doc) = read(href) else {
            if over.get() {
                return None;
            }
            continue;
        };
        let dir = parent_of(href);
        let refs = tags_at(&doc, "img").into_iter().filter_map(|(at, t)| Some((at, attr(t, "src")?)));
        let refs = refs.chain(
            tags_at(&doc, "image")
                .into_iter()
                .filter_map(|(at, t)| Some((at, attr(t, "xlink:href").or_else(|| attr(t, "href"))?))),
        );
        // In document order, by where each tag starts (an <img> and an SVG <image> could both be
        // there), not by where its address is first written: that may be in a title or an alt
        // first, and an escaped `&amp;` is never found as written.
        let mut found: Vec<(usize, String)> = refs.map(|(at, r)| (at, join_href(&dir, &r))).collect();
        found.sort_by_key(|f| f.0);
        out.extend(found.into_iter().map(|f| f.1).filter(|n| is_image(n)));
        // Prose, whatever small pictures it has (an ornament, a character drawn as a picture).
        if is_prose(&doc) {
            text += 1;
        }
    }
    let mut seen = std::collections::HashSet::new();
    let pages: Vec<String> = out.iter().filter_map(|n| find(n)).filter(|n| seen.insert(*n)).map(String::from).collect();
    (!pages.is_empty() || text > 0).then_some(Spine { pages, text, docs })
}

/// What [`epub_order`] finds in an EPUB's spine: its pictures in reading order, how many of its
/// items it read, and how many of those are prose (chapters of text, with or without a small
/// picture in them).
struct Spine {
    pages: Vec<String>,
    text: usize,
    docs: usize,
}

impl Spine {
    /// A text book, a novel: most of its spine is prose, a few chapters of it at least. A
    /// comic's contents page or afterword is not enough.
    fn is_text(&self) -> bool {
        self.text >= 3 && self.text * 2 > self.docs
    }

    /// A light novel with many illustrations: not a text book (it opens, as its pictures), but a
    /// quarter of its spine or more is prose, a few chapters at least. A comic's few pages of
    /// text are not.
    fn is_illustrated(&self) -> bool {
        !self.is_text() && self.text >= 3 && self.text * 4 > self.docs
    }
}

/// Whether an XHTML document holds prose: some hundreds of letters outside its tags.
fn is_prose(doc: &str) -> bool {
    let (mut inside, mut n) = (false, 0);
    for c in doc.chars() {
        match c {
            '<' => inside = true,
            '>' => inside = false,
            c if !inside && !c.is_whitespace() => {
                n += 1;
                if n >= 300 {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// The inside of every `<name ...>` tag (its attributes), in document order.
fn tags<'a>(xml: &'a str, name: &str) -> Vec<&'a str> {
    tags_at(xml, name).into_iter().map(|t| t.1).collect()
}

/// As [`tags`], with the byte offset where each tag starts. The name is matched in any case and
/// with any namespace prefix (`<svg:image>`, `<opf:item>`, `<IMG>`), as EPUB makers write them.
fn tags_at<'a>(xml: &'a str, name: &str) -> Vec<(usize, &'a str)> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(i) = xml[at..].find('<') {
        let start = at + i;
        let s = start + 1;
        // The whole name: `<item` is not `<itemref`.
        let len = xml[s..].find(|c: char| c.is_whitespace() || c == '/' || c == '>').unwrap_or(xml.len() - s);
        let tag = &xml[s..s + len];
        let local = tag.rsplit(':').next().unwrap_or(tag);
        at = s + len;
        if len == 0 || !local.eq_ignore_ascii_case(name) {
            continue;
        }
        let Some(e) = xml[at..].find('>') else { break };
        out.push((start, &xml[at..at + e]));
        at += e;
    }
    out
}

/// The value of attribute `name` in a tag's inside, unescaped (either quote), its name in any case.
fn attr(tag: &str, name: &str) -> Option<String> {
    // Names in any case (`SRC`); ASCII lowering keeps every byte where it was.
    let (lower, name) = (tag.to_ascii_lowercase(), name.to_ascii_lowercase());
    let mut at = 0;
    while let Some(i) = lower[at..].find(&name) {
        let s = at + i;
        at = s + name.len();
        let before_ok = s == 0 || tag[..s].ends_with(|c: char| c.is_whitespace());
        let rest = tag[at..].trim_start();
        if !before_ok || !rest.starts_with('=') {
            continue;
        }
        let rest = rest[1..].trim_start();
        let q = rest.chars().next().filter(|c| *c == '"' || *c == '\'')?;
        let end = rest[1..].find(q)?;
        return Some(unescape(&rest[1..1 + end]));
    }
    None
}

/// The folder part of an archive path ("OEBPS/Text/p1.xhtml" → "OEBPS/Text"; "" at the top).
/// XML character references in an attribute's value, each read once, left to right: the five
/// named ones and numeric ones (`&#x7B2C;`, `&#31532;`), which some tools write for every
/// non-ASCII character of an address. Anything else (an unknown name, a number that is no
/// character) is kept as written.
fn unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut rest = v;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let c = rest.find(';').filter(|&e| e <= 12).and_then(|e| {
            let c = match &rest[1..e] {
                "amp" => Some('&'),
                "apos" => Some('\''),
                "quot" => Some('"'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                n => n
                    .strip_prefix('#')
                    .and_then(|n| match n.strip_prefix(['x', 'X']) {
                        Some(h) => u32::from_str_radix(h, 16).ok(),
                        None => n.parse().ok(),
                    })
                    .filter(|&u| u != 0)
                    .and_then(char::from_u32),
            };
            c.map(|c| (c, e))
        });
        match c {
            Some((c, e)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn parent_of(p: &str) -> String {
    p.rsplit_once('/').map_or(String::new(), |(d, _)| d.to_string())
}

/// `href` (relative, %-escaped, maybe with a #fragment) from folder `dir`, as an archive path.
fn join_href(dir: &str, href: &str) -> String {
    let href = href.split(['#', '?']).next().unwrap_or("");
    let href = percent_decode(href);
    let mut parts: Vec<&str> =
        if href.starts_with('/') { Vec::new() } else { dir.split('/').filter(|s| !s.is_empty()).collect() };
    for seg in href.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    parts.join("/")
}

pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn has_ext(name: &str, exts: &[&str]) -> bool {
    name.rsplit_once('.').is_some_and(|(_, e)| exts.iter().any(|x| e.eq_ignore_ascii_case(x)))
}

pub fn is_image(name: &str) -> bool {
    // Skip macOS resource forks and dotfiles that archives often carry.
    let base = name.rsplit('/').next().unwrap_or(name);
    !base.starts_with('.') && !name.contains("__MACOSX/") && has_ext(name, &IMAGE_EXT)
}

/// Natural order: digit runs compare by value ("p2" < "p10"), the rest by case-folded text.
/// Full-width digits ("第１０話") are digits too, and so is a number in Chinese numerals right
/// after 第, 卷 or 册 ("第十话" comes after "第九话" and level with "第10话"; "卷十" after "卷二"). 上, 中 and 下 ending a
/// volume's name ("上卷", "(中)", "下") come in that order, not in code-point order (上 < 下 < 中).
/// The order of a book's pages by name: natural order ([`natural_cmp`]), but a page named as
/// the cover (cover, front, 封面 or 表紙, in any case, whatever its extension) first in its own
/// folder, where numbered pages would come before it (001.jpg before cover.jpg), and one named
/// as the back cover (back, backcover, back cover, back-cover, back_cover, 封底 or 裏表紙) last there,
/// where its name may sort before the pages (page001.jpg). The cover's name is read as if it
/// began with the lowest character, the back cover's with the highest, so the order stays a
/// total one whatever folders the book has.
pub(crate) fn page_cmp(a: &str, b: &str) -> Ordering {
    const COVER: [&str; 4] = ["cover", "front", "封面", "表紙"];
    const BACK: [&str; 7] = ["back", "backcover", "back cover", "back-cover", "back_cover", "封底", "裏表紙"];
    fn key(n: &str) -> std::borrow::Cow<'_, str> {
        let at = n.rfind(['/', '\\']).map_or(0, |i| i + 1);
        let stem = n[at..].rsplit_once('.').map_or(&n[at..], |(s, _)| s);
        let named = |names: &[&str]| names.iter().any(|c| stem.eq_ignore_ascii_case(c));
        if named(&COVER) {
            format!("{}\u{0}{}", &n[..at], &n[at..]).into()
        } else if named(&BACK) {
            format!("{}\u{10FFFF}{}", &n[..at], &n[at..]).into()
        } else {
            n.into()
        }
    }
    natural_cmp(&key(a), &key(b))
}

pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    // Names on a shelf share long prefixes ("进击的巨人 第"), so start where they differ. Back up
    // over any character that changes how what follows reads: a digit or Chinese numeral (part of
    // the number that may differ), 第/卷/册/冊 (whether the next numerals count), and 上/中/下
    // (whether it is a part depends on the next character).
    let mut at = a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    while !a.is_char_boundary(at) {
        at -= 1;
    }
    while let Some(c) = a[..at].chars().next_back() {
        if digit(c).is_none() && chinese_numeral(c).is_none() && !"第卷册冊上中下".contains(c) {
            break;
        }
        at -= c.len_utf8();
    }
    from_start(&a[at..], &b[at..])
}

/// `natural_cmp` reading both names from their first character.
fn from_start(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (Tokens::new(a), Tokens::new(b));
    // Case and leading zeros only break ties ("Vol 2" < "vol 10"; "p01" next to "p1").
    let mut tie = Ordering::Equal;
    loop {
        match (a.next(), b.next()) {
            (None, None) => return tie,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(Tok::Num(na, la)), Some(Tok::Num(nb, lb))) => {
                let o = na.cmp_value(&nb);
                if o != Ordering::Equal {
                    return o;
                }
                tie = tie.then(la.cmp(&lb));
            }
            (x, y) => {
                let (x, y) = (x.unwrap(), y.unwrap());
                let o = x.key().cmp(&y.key());
                if o != Ordering::Equal {
                    return o;
                }
                tie = tie.then(x.ch().cmp(&y.ch()));
            }
        }
    }
}

/// What `natural_cmp` compares: a number (and how many characters it was written with), or any
/// other character. Nothing here allocates: a shelf of thousands of books is sorted with tens of
/// thousands of comparisons.
enum Tok<'a> {
    Num(Number<'a>, usize),
    Ch(char),
    /// 上 (0), 中 (1) or 下 (2) marking a part of a volume.
    Part(u32),
}

impl Tok<'_> {
    /// The character it was written with: a number counts as the digit 0.
    fn ch(&self) -> char {
        match self {
            Tok::Num(..) => '0',
            Tok::Ch(c) => *c,
            Tok::Part(n) => ['上', '中', '下'][*n as usize],
        }
    }

    /// What it sorts by against anything but another number: case-folded, and the three parts
    /// together, in order, where 上 would be.
    fn key(&self) -> u32 {
        match self {
            Tok::Part(n) => '上' as u32 * 4 + n,
            t => t.ch().to_ascii_lowercase() as u32 * 4 + 3,
        }
    }
}

/// A number in a name: its run of (ASCII or full-width) digits as written, or the value of
/// Chinese numerals.
#[derive(Clone, Copy)]
enum Number<'a> {
    Digits(&'a str),
    Value(u64),
}

impl Number<'_> {
    /// Its digits without leading zeros ("0" for zero), in `buf` for a value.
    fn significant<'b>(&'b self, buf: &'b mut [u8; 20]) -> &'b str {
        let s = match *self {
            Number::Digits(s) => s,
            Number::Value(mut v) => {
                let mut i = buf.len();
                loop {
                    i -= 1;
                    buf[i] = b'0' + (v % 10) as u8;
                    v /= 10;
                    if v == 0 {
                        break;
                    }
                }
                std::str::from_utf8(&buf[i..]).unwrap()
            }
        };
        match s.trim_start_matches(|c| digit(c) == Some(0)) {
            "" => "0",
            s => s,
        }
    }

    /// By value: more digits is bigger, then digit by digit.
    fn cmp_value(&self, other: &Self) -> Ordering {
        let (mut ba, mut bb) = ([0u8; 20], [0u8; 20]);
        let (a, b) = (self.significant(&mut ba), other.significant(&mut bb));
        a.chars().count().cmp(&b.chars().count()).then_with(|| a.chars().map(digit).cmp(b.chars().map(digit)))
    }
}

struct Tokens<'a> {
    s: &'a str,
    after_marker: bool,
}

impl<'a> Tokens<'a> {
    fn new(s: &'a str) -> Self {
        Tokens { s, after_marker: false }
    }

    fn peek(&self) -> Option<char> {
        self.s.chars().next()
    }

    fn bump(&mut self) {
        let mut c = self.s.chars();
        c.next();
        self.s = c.as_str();
    }
}

/// An ASCII or full-width digit's value.
fn digit(c: char) -> Option<u32> {
    match c {
        '0'..='9' => Some(c as u32 - '0' as u32),
        '０'..='９' => Some(c as u32 - '０' as u32),
        _ => None,
    }
}

/// A Chinese numeral: Ok(digit) or Err(unit).
fn chinese_numeral(c: char) -> Option<Result<u64, u64>> {
    Some(match c {
        '零' | '〇' => Ok(0),
        '一' => Ok(1),
        '二' | '两' => Ok(2),
        '三' => Ok(3),
        '四' => Ok(4),
        '五' => Ok(5),
        '六' => Ok(6),
        '七' => Ok(7),
        '八' => Ok(8),
        '九' => Ok(9),
        '十' => Err(10),
        '百' => Err(100),
        '千' => Err(1000),
        _ => return None,
    })
}

impl<'a> Iterator for Tokens<'a> {
    type Item = Tok<'a>;

    fn next(&mut self) -> Option<Tok<'a>> {
        let c = self.peek()?;
        let after_marker = std::mem::replace(&mut self.after_marker, matches!(c, '第' | '卷' | '册' | '冊'));
        if digit(c).is_some() {
            let run = self.s.find(|c| digit(c).is_none()).unwrap_or(self.s.len());
            let (d, rest) = self.s.split_at(run);
            self.s = rest;
            return Some(Tok::Num(Number::Digits(d), d.chars().count()));
        }
        if after_marker && chinese_numeral(c).is_some() {
            // 十二 = 12, 二十 = 20, 一百零五 = 105; digits alone read one by one (二〇二三 = 2023).
            let (mut total, mut cur, mut digits, mut units, mut n) = (0u64, 0u64, 0u64, false, 0);
            while let Some(v) = self.peek().and_then(chinese_numeral) {
                self.bump();
                n += 1;
                match v {
                    Ok(d) => {
                        cur = d;
                        digits = digits.saturating_mul(10).saturating_add(d);
                    }
                    Err(u) => {
                        units = true;
                        total = total.saturating_add(if cur == 0 { 1 } else { cur }.saturating_mul(u));
                        cur = 0;
                    }
                }
            }
            let v = if units { total.saturating_add(cur) } else { digits };
            return Some(Tok::Num(Number::Value(v), n));
        }
        self.bump();
        if let Some(n) = ['上', '中', '下'].iter().position(|&p| p == c) {
            // Only where it ends the name or comes right before 卷/册/部/篇/集, a closing bracket or
            // the extension: 上海 and 中国 stay words.
            let ends = |c: Option<&char>| c.is_none_or(|c| "卷册冊部篇集)）]】」』.".contains(*c) || c.is_whitespace());
            if ends(self.peek().as_ref()) {
                return Some(Tok::Part(n as u32));
            }
        }
        Some(Tok::Ch(c))
    }
}

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn u64le(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// The ZIP64 end of central directory that a locator right before the end record at `eocd` (an
/// offset in the file) points to: (entries, directory size, directory offset). None when there
/// is no locator (an ordinary archive, even one with exactly 65535 entries).
fn zip64_end(f: &File, eocd: u64) -> Result<Option<(u64, u64, u64)>, String> {
    let Some(at) = eocd.checked_sub(20) else { return Ok(None) };
    let mut loc = [0u8; 20];
    f.read_exact_at(&mut loc, at).map_err(|e| e.to_string())?;
    if u32le(&loc, 0) != 0x0706_4b50 {
        return Ok(None);
    }
    let off = u64le(&loc, 8);
    let mut r = [0u8; 56];
    if off.checked_add(56).is_none_or(|end| end > at) {
        return Err("corrupt ZIP (ZIP64 end of central directory out of range)".into());
    }
    f.read_exact_at(&mut r, off).map_err(|e| e.to_string())?;
    if u32le(&r, 0) != 0x0606_4b50 {
        return Err("corrupt ZIP (bad ZIP64 end of central directory)".into());
    }
    Ok(Some((u64le(&r, 32), u64le(&r, 40), u64le(&r, 48))))
}

/// Fill in from a ZIP64 extra field (id 1) the fields the central directory left at 0xFFFFFFFF;
/// they come in this order, each only if needed: size, compressed size, local header offset.
fn zip64_extra(extra: &[u8], e: &mut Entry) -> Result<(), String> {
    let mut i = 0;
    while i + 4 <= extra.len() {
        let (id, n) = (u16le(extra, i), u16le(extra, i + 2) as usize);
        let field = extra.get(i + 4..i + 4 + n).ok_or("corrupt ZIP (extra field runs past its entry)")?;
        if id == 1 {
            let mut at = 0;
            for v in [&mut e.usize, &mut e.csize, &mut e.local_offset] {
                if *v == 0xFFFF_FFFF {
                    *v = u64le(field.get(at..at + 8).ok_or("corrupt ZIP (short ZIP64 extra field)")?, 0);
                    at += 8;
                }
            }
            return Ok(());
        }
        i += 4 + n;
    }
    Ok(())
}

/// Entries of a ZIP archive's central directory (ZIP64 too: some tools write its records even
/// for small archives).
fn read_central_directory(path: &Path) -> Result<Vec<Entry>, String> {
    let f = File::open(path).map_err(|e| e.to_string())?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    // End of central directory: 22 bytes + a comment of up to 65535 bytes, at the very end.
    let tail_len = len.min(22 + 65535);
    let mut tail = vec![0; tail_len as usize];
    f.read_exact_at(&mut tail, len - tail_len).map_err(|e| e.to_string())?;
    let eocd = (0..tail.len().saturating_sub(21))
        .rev()
        .find(|&i| u32le(&tail, i) == 0x0605_4b50 && i + 22 + u16le(&tail, i + 20) as usize <= tail.len())
        .ok_or("not a ZIP archive (no end of central directory)")?;
    let e = &tail[eocd..];
    let (count, cd_size, cd_off) = match zip64_end(&f, len - tail_len + eocd as u64)? {
        Some(z) => z,
        None => (u16le(e, 10) as u64, u32le(e, 12) as u64, u32le(e, 16) as u64),
    };
    if cd_off.checked_add(cd_size).is_none_or(|end| end > len) {
        return Err("corrupt ZIP (central directory out of range)".into());
    }
    // A few bytes an entry, so a file of no real size can list a million empty ones: every one
    // is kept in memory (and on the shelf, read to count pages). A real book of 10,000 pages
    // needs a megabyte or two.
    if cd_size > MAX_CENTRAL_DIRECTORY {
        return Err(format!("too many files in the archive ({} MB of file list)", cd_size >> 20));
    }
    let mut cd = vec![0; cd_size as usize];
    f.read_exact_at(&mut cd, cd_off).map_err(|e| e.to_string())?;
    // Each entry takes at least 46 bytes, whatever the count says.
    let mut out = Vec::with_capacity(count.min(cd_size / 46) as usize);
    let mut p = 0usize;
    for _ in 0..count {
        if p + 46 > cd.len() || u32le(&cd, p) != 0x0201_4b50 {
            return Err("corrupt ZIP (bad central directory entry)".into());
        }
        let (flags, method) = (u16le(&cd, p + 8), u16le(&cd, p + 10));
        let (nlen, xlen, clen) =
            (u16le(&cd, p + 28) as usize, u16le(&cd, p + 30) as usize, u16le(&cd, p + 32) as usize);
        if p + 46 + nlen + xlen + clen > cd.len() {
            return Err("corrupt ZIP (entry runs past the central directory)".into());
        }
        let name = entry_name(&cd[p + 46..p + 46 + nlen], flags, &cd[p + 46 + nlen..p + 46 + nlen + xlen]);
        let mut e = Entry {
            name,
            locked: flags & 1 != 0,
            method,
            crc: u32le(&cd, p + 16),
            csize: u32le(&cd, p + 20) as u64,
            usize: u32le(&cd, p + 24) as u64,
            local_offset: u32le(&cd, p + 42) as u64,
        };
        zip64_extra(&cd[p + 46 + nlen..p + 46 + nlen + xlen], &mut e).map_err(|m| format!("{}: {m}", e.name))?;
        p += 46 + nlen + xlen + clen;
        if e.name.ends_with('/') {
            continue;
        }
        out.push(e);
    }
    Ok(out)
}

/// An entry's name from its bytes as the archive meant them: UTF-8 when the "UTF-8" flag (bit
/// 11) says so, when an Info-ZIP Unicode Path field gives the UTF-8 name of these very bytes, or
/// when they are UTF-8 anyway (macOS and Info-ZIP write it without the flag); otherwise GBK,
/// as Chinese Windows writes names (Explorer's compressed folders, older WinRAR), where a
/// UTF-8 read would make every character a replacement character: chapters would lose their
/// numbers and their order, and two names could become one (progress is kept by name).
fn entry_name(raw: &[u8], flags: u16, extra: &[u8]) -> String {
    if flags & 0x800 != 0 {
        return String::from_utf8_lossy(raw).into_owned();
    }
    if let Some(name) = unicode_path(extra, raw) {
        return name;
    }
    match std::str::from_utf8(raw) {
        Ok(s) => s.to_string(),
        Err(_) => gbk_decode(raw),
    }
}

/// The Info-ZIP Unicode Path extra field (0x7075): version 1, the CRC-32 of the name it stands
/// for, then that name in UTF-8. A field for other bytes (the entry renamed since) is ignored.
fn unicode_path(mut extra: &[u8], raw: &[u8]) -> Option<String> {
    while extra.len() >= 4 {
        let (id, len) = (u16le(extra, 0), u16le(extra, 2) as usize);
        let body = extra.get(4..4 + len)?;
        if id == 0x7075 && len >= 5 && body[0] == 1 && u32le(body, 1) == crc32(raw) {
            return std::str::from_utf8(&body[5..]).ok().map(String::from);
        }
        extra = &extra[4 + len..];
    }
    None
}

/// GBK (code page 936) to text. A byte that starts no GBK character is kept as its own
/// private-use character (U+F700 + byte), so different names stay different.
pub(crate) fn gbk_decode(b: &[u8]) -> String {
    static TABLE: &[u8] = include_bytes!("../assets/gbk.bin");
    let keep = |x: u8| char::from_u32(0xF700 + x as u32).unwrap_or('\u{FFFD}');
    let mut out = String::with_capacity(b.len() * 3 / 2);
    let mut i = 0;
    while i < b.len() {
        let x = b[i];
        if x < 0x80 {
            out.push(x as char);
        } else if x == 0x80 {
            out.push('€');
        } else {
            let c = b
                .get(i + 1)
                .filter(|&&t| (0x40..=0xFE).contains(&t) && x != 0xFF)
                .map(|&t| (x as usize - 0x81) * 191 + (t as usize - 0x40))
                .map(|k| u16::from_le_bytes([TABLE[2 * k], TABLE[2 * k + 1]]))
                .filter(|&u| u != 0)
                .and_then(|u| char::from_u32(u as u32));
            match c {
                Some(c) => {
                    out.push(c);
                    i += 1;
                }
                None => out.push(keep(x)),
            }
        }
        i += 1;
    }
    out
}

fn read_entry(path: &Path, e: &Entry) -> Result<Vec<u8>, String> {
    let open = || File::open(path).map_err(|e| e.to_string());
    read_entry_from(&open()?, e).or_else(|m| match moved(path, e) {
        // The book was replaced while open (a new version copied over USB): its pages are
        // somewhere else now, so look the page up by name in the archive as it is.
        Some(now) => read_entry_from(&open()?, &now),
        None => Err(m),
    })
}

/// The entry named like `e` in the archive at `path` now, if the archive no longer has it where
/// `e` says (None when it does, or has no such page).
fn moved(path: &Path, e: &Entry) -> Option<Entry> {
    let key = |e: &Entry| (e.local_offset, e.csize, e.usize, e.crc, e.method);
    read_central_directory(path).ok()?.into_iter().find(|n| n.name == e.name && key(n) != key(e))
}

/// `read_entry` on an archive already open (to read many entries of it).
fn read_entry_from(f: &File, e: &Entry) -> Result<Vec<u8>, String> {
    if e.usize > MAX_PAGE_BYTES || e.csize > MAX_PAGE_BYTES {
        return Err(format!("{} bytes is too large", e.usize.max(e.csize)));
    }
    let mut lh = [0u8; 30];
    f.read_exact_at(&mut lh, e.local_offset).map_err(|e| e.to_string())?;
    if u32le(&lh, 0) != 0x0403_4b50 {
        return Err("corrupt ZIP (bad local header)".into());
    }
    // The local header's name/extra lengths can differ from the central directory's.
    let data_off = e.local_offset + 30 + u16le(&lh, 26) as u64 + u16le(&lh, 28) as u64;
    let mut comp = vec![0; e.csize as usize];
    f.read_exact_at(&mut comp, data_off).map_err(|e| e.to_string())?;
    if e.locked {
        return Err(LOCKED_NOTE.into());
    }
    let data = match e.method {
        0 => comp,
        8 => {
            let out = miniz_oxide::inflate::decompress_to_vec_with_limit(&comp, e.usize as usize)
                .map_err(|d| format!("inflate failed: {:?}", d.status))?;
            if out.len() as u64 != e.usize {
                return Err(format!("inflated to {} bytes, expected {}", out.len(), e.usize));
            }
            out
        }
        14 => lzma_entry(&comp, e.usize)?,
        m => return Err(method_note(m)),
    };
    if crc32(&data) != e.crc {
        return Err("CRC mismatch (corrupt archive)".into());
    }
    Ok(data)
}

/// A ZIP entry packed with LZMA (method 14): a 2-byte version, a 2-byte properties size (5),
/// the properties (lc/lp/pb, dictionary size), then the raw stream, `size` bytes once decoded.
/// The decoder's window grows only with what it writes, so it never takes more than the page
/// (capped at MAX_PAGE_BYTES) whatever dictionary the entry names: it is cut to the page's size.
fn lzma_entry(comp: &[u8], size: u64) -> Result<Vec<u8>, String> {
    if comp.len() < 9 || u16le(comp, 2) != 5 {
        return Err("corrupt LZMA entry (bad header)".into());
    }
    let dict = u32le(comp, 5).min(size.max(4096).min(u32::MAX as u64) as u32);
    let mut r = lzma_rust2::LzmaReader::new_with_props(&comp[9..], size, comp[4], dict, None)
        .map_err(|e| format!("LZMA: {e}"))?;
    let mut out = Vec::with_capacity(size as usize);
    std::io::Read::read_to_end(&mut std::io::Read::take(&mut r, size + 1), &mut out)
        .map_err(|e| format!("LZMA: {e}"))?;
    if out.len() as u64 != size {
        return Err(format!("LZMA decoded to {} bytes, expected {size}", out.len()));
    }
    Ok(out)
}

unsafe extern "C" {
    fn kpw6_crc32(crc: u32, p: *const u8, n: usize) -> u32;
}

/// CRC-32 (IEEE, as used by ZIP); hardware crc32 instructions on the A53 (src/img/simd.c).
pub(crate) fn crc32(data: &[u8]) -> u32 {
    // SAFETY: reads exactly data.len() bytes from data.
    unsafe { kpw6_crc32(0, data.as_ptr(), data.len()) }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A page source that counts its downloads.
    struct Counted(std::sync::atomic::AtomicUsize, Result<Vec<u8>, String>);

    impl Fetch for Counted {
        fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.1.clone()
        }
    }

    /// A cached page that is empty or cut short (a power cut before it reached the disk) is
    /// downloaded again; with no way to download it, what there is still reads.
    #[test]
    fn a_wait_for_a_download_that_fails_does_not_download_again() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        // A download that takes its time and fails (a connect timeout with no network), and
        // waits for the test before it answers.
        struct Slow(AtomicUsize, AtomicBool, AtomicBool);
        impl Fetch for Slow {
            fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
                self.0.fetch_add(1, Ordering::SeqCst);
                self.1.store(true, Ordering::SeqCst);
                while !self.2.load(Ordering::SeqCst) {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err("network is unreachable".into())
            }
        }
        let dir = std::env::temp_dir().join(format!("kpw6-wait-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let net = Arc::new(Slow(AtomicUsize::new(0), AtomicBool::new(false), AtomicBool::new(false)));
        let page = Arc::new(Remote {
            name: "c/1/0001.jpg".into(),
            url: "http://x/1.jpg".into(),
            cache: dir.join("0001.jpg"),
            fetch: net.clone(),
        });
        // A prefetch thread starts the download; the reader wants the same page meanwhile.
        let bg = {
            let p = page.clone();
            std::thread::spawn(move || p.ensure_cached())
        };
        while !net.1.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        let reader = {
            let p = page.clone();
            std::thread::spawn(move || p.ensure_cached())
        };
        while !WAITING.lock().unwrap().contains(&page.cache) {
            std::thread::yield_now();
        }
        net.2.store(true, Ordering::SeqCst);
        assert!(bg.join().unwrap().is_err());
        // The reader gets that failure, not a second download after the first.
        let e = reader.join().unwrap().unwrap_err();
        assert!(e.contains("network is unreachable"), "{e}");
        assert_eq!(net.0.load(Ordering::SeqCst), 1, "downloaded again after waiting for a failed download");
        // A later try (the retry after the error page) downloads again.
        assert!(page.ensure_cached().is_err());
        assert_eq!(net.0.load(Ordering::SeqCst), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_or_cut_short_pages_are_fetched_again() {
        let dir = std::env::temp_dir().join(format!("kpw6-cutshort-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let jpg = include_bytes!("../testdata/jpeg/gray.jpg").to_vec();
        let src = Arc::new(Counted(Default::default(), Ok(jpg.clone())));
        let remote = |fetch: Arc<dyn Fetch>| Remote {
            name: "c/1/0001.jpg".into(),
            url: "http://x/1.jpg".into(),
            cache: dir.join("0001.jpg"),
            fetch,
        };
        let r = remote(src.clone());
        let n = || src.0.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(r.read().unwrap(), jpg);
        assert_eq!(r.read().unwrap(), jpg);
        assert_eq!(n(), 1);
        std::fs::write(&r.cache, b"").unwrap();
        assert_eq!(r.read().unwrap(), jpg, "an empty page was trusted");
        assert_eq!(n(), 2);
        std::fs::write(&r.cache, &jpg[..jpg.len() / 2]).unwrap();
        assert_eq!(r.read().unwrap(), jpg, "a cut-short page was trusted");
        assert_eq!((n(), std::fs::read(&r.cache).unwrap()), (3, jpg.clone()));
        // Offline: the cut-short page is better than nothing.
        std::fs::write(&r.cache, &jpg[..jpg.len() / 2]).unwrap();
        let off = remote(Arc::new(Counted(Default::default(), Err("offline".into()))));
        assert_eq!(off.read().unwrap(), &jpg[..jpg.len() / 2]);
        // A reply of no bytes is not kept.
        std::fs::remove_file(&r.cache).unwrap();
        let empty = remote(Arc::new(Counted(Default::default(), Ok(Vec::new()))));
        assert!(empty.read().is_err() && !empty.cache.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A GIF is whole when its trailer byte ends it (padding zeros aside).
    #[test]
    fn a_gif_cut_short_is_not_whole() {
        let g = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/gif/full.gif")).unwrap();
        assert!(bytes_whole(&g));
        assert!(bytes_whole(&[&g[..], &[0, 0]].concat()));
        assert!(!bytes_whole(&g[..g.len() - 1]));
        assert!(!bytes_whole(&g[..g.len() / 2]));
    }

    #[test]
    fn natural_order() {
        let mut v = vec!["p10.jpg", "p2.jpg", "P1.jpg", "p02.jpg", "a/p1.jpg", "p1.jpg", "cover.jpg", "p1a.jpg"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["a/p1.jpg", "cover.jpg", "P1.jpg", "p1.jpg", "p1a.jpg", "p2.jpg", "p02.jpg", "p10.jpg"]);
        assert_eq!(natural_cmp("x0", "x00"), Ordering::Less);
        assert_eq!(natural_cmp("x099", "x100"), Ordering::Less);
        // Case and leading zeros only break ties: what follows decides first.
        assert_eq!(natural_cmp("vol 2", "Vol 10"), Ordering::Less);
        assert_eq!(natural_cmp("bad", "Book"), Ordering::Less);
        assert_eq!(natural_cmp("p01b", "p1a"), Ordering::Greater);
        assert_eq!(natural_cmp("abc", "ABC"), Ordering::Greater);
    }

    /// Chapters numbered in full-width digits, or in Chinese numerals after 第, in reading order;
    /// and the order stays consistent (sorting never sees a < b < c < a).
    #[test]
    fn skipping_a_shared_prefix_changes_no_order() {
        // natural_cmp starts where two names differ; it must agree with reading from the start.
        let alphabet: Vec<char> = "aA0１09第卷册冊上中下一二十百零〇)】. 海国x".chars().collect();
        let mut x: u64 = 7;
        let mut rand = |n: usize| {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (x >> 33) as usize % n
        };
        for _ in 0..20000 {
            let a: String = (0..rand(9)).map(|_| alphabet[rand(alphabet.len())]).collect();
            let mut b: Vec<char> = a.chars().collect();
            for _ in 0..1 + rand(3) {
                let c = alphabet[rand(alphabet.len())];
                match rand(3) {
                    0 if !b.is_empty() => b.truncate(rand(b.len())),
                    1 => b.insert(rand(b.len() + 1), c),
                    _ => b.push(c),
                }
            }
            let b: String = b.into_iter().collect();
            assert_eq!(natural_cmp(&a, &b), from_start(&a, &b), "{a:?} {b:?}");
            assert_eq!(natural_cmp(&b, &a), from_start(&b, &a), "{b:?} {a:?}");
        }
    }

    #[test]
    fn full_width_and_chinese_numbers_in_order() {
        let mut v = vec!["第１０話", "第２話", "第１話"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["第１話", "第２話", "第１０話"]);
        let mut v = vec!["第十一话", "第二话", "第十话", "第一百零五话", "第九话", "第二十话", "第一话", "第两百话"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["第一话", "第二话", "第九话", "第十话", "第十一话", "第二十话", "第一百零五话", "第两百话"]);
        let mut v = vec!["第11话", "第十话", "第9话", "第二〇二三期", "第2024期"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["第9话", "第十话", "第11话", "第二〇二三期", "第2024期"]);
        // After 卷 or 册 too, as volumes are often named (by code point 四 would come last).
        let names = ["卷一", "卷二", "卷三", "卷四", "卷五", "卷六", "卷七", "卷八", "卷九", "卷十", "卷十一"];
        let mut v = names.to_vec();
        v.reverse();
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, names);
        assert_eq!(natural_cmp("册四", "册十二"), Ordering::Less);
        // 上, 中 and 下 ending a volume's name; as words they are just text.
        let mut v = vec![
            "龙珠 下卷",
            "龙珠 上卷",
            "龙珠 中卷",
            "B（下）",
            "B（中）",
            "B（上）",
            "C 下.cbz",
            "C 中.cbz",
            "C 上.cbz",
        ];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(
            v,
            [
                "B（上）",
                "B（中）",
                "B（下）",
                "C 上.cbz",
                "C 中.cbz",
                "C 下.cbz",
                "龙珠 上卷",
                "龙珠 中卷",
                "龙珠 下卷"
            ]
        );
        assert_eq!(natural_cmp("在中国", "在上海"), '中'.cmp(&'上'));
        // Not after 第, Chinese numerals are just text.
        assert_eq!(natural_cmp("三体", "九州"), '三'.cmp(&'九'));
        // A total order over a mix of everything.
        let all = [
            "第十话",
            "第10话",
            "第１０话",
            "第010话",
            "第九话",
            "第9话",
            "第",
            "第话",
            "x",
            "X",
            "0",
            "00",
            "第二",
            "第十",
            "a1",
            "a01",
            "a１",
            "第一百",
            "第百",
            "上",
            "中",
            "下",
            "上海",
            "中国",
            "下卷",
            "中卷",
            "上卷",
            "上.",
            "上)",
            "卷十",
            "卷10",
            "卷二",
            "册一",
            "卷",
        ];
        for a in all {
            assert_eq!(natural_cmp(a, a), Ordering::Equal);
            for b in all {
                assert_eq!(natural_cmp(a, b), natural_cmp(b, a).reverse(), "{a} {b}");
                for c in all {
                    if natural_cmp(a, b).is_le() && natural_cmp(b, c).is_le() {
                        assert!(natural_cmp(a, c).is_le(), "{a} <= {b} <= {c}");
                    }
                }
            }
        }
    }

    /// Table-driven reference for the C/ACLE version.
    fn crc32_ref(data: &[u8]) -> u32 {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            *e = (0..8).fold(i as u32, |c, _| if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 });
        }
        !data.iter().fold(!0u32, |c, &b| t[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8))
    }

    #[test]
    fn crc_matches_known_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
        let v: Vec<u8> = (0..1000u32).map(|i| (i * 31 + i / 7) as u8).collect();
        for (a, b) in [(0, 1000), (1, 1000), (3, 20), (5, 5), (7, 999)] {
            assert_eq!(crc32(&v[a..b]), crc32_ref(&v[a..b]));
        }
    }

    /// Minimal ZIP writer for the tests: (name, data, deflate?) entries.
    pub(crate) fn zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let raw: Vec<RawEntry> = entries.iter().map(|&(n, d, z)| (n.as_bytes(), d, z, 0, &[][..])).collect();
        zip_raw(&raw)
    }

    /// (name, data, deflate?, general-purpose flags, central directory extra field).
    pub(crate) type RawEntry<'a> = (&'a [u8], &'a [u8], bool, u16, &'a [u8]);

    /// As [`zip`], with each name as bytes, its flags and its extra field.
    pub(crate) fn zip_raw(entries: &[RawEntry]) -> Vec<u8> {
        let (mut out, mut cd) = (Vec::new(), Vec::new());
        for &(name, data, deflate, flags, extra) in entries {
            let comp = if deflate { miniz_oxide::deflate::compress_to_vec(data, 6) } else { data.to_vec() };
            let off = out.len() as u32;
            let method: u16 = if deflate { 8 } else { 0 };
            let mut h = Vec::new();
            h.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            h.extend_from_slice(&[20, 0]);
            h.extend_from_slice(&flags.to_le_bytes());
            h.extend_from_slice(&method.to_le_bytes());
            h.extend_from_slice(&[0; 4]);
            h.extend_from_slice(&crc32(data).to_le_bytes());
            h.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            h.extend_from_slice(&(data.len() as u32).to_le_bytes());
            h.extend_from_slice(&(name.len() as u16).to_le_bytes());
            h.extend_from_slice(&3u16.to_le_bytes()); // 3 bytes of local extra, absent from the CD
            out.extend_from_slice(&h);
            out.extend_from_slice(name);
            out.extend_from_slice(&[0xAA; 3]);
            out.extend_from_slice(&comp);
            let mut c = Vec::new();
            c.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            c.extend_from_slice(&[20, 0, 20, 0]);
            c.extend_from_slice(&flags.to_le_bytes());
            c.extend_from_slice(&method.to_le_bytes());
            c.extend_from_slice(&[0; 4]);
            c.extend_from_slice(&crc32(data).to_le_bytes());
            c.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            c.extend_from_slice(&(data.len() as u32).to_le_bytes());
            c.extend_from_slice(&(name.len() as u16).to_le_bytes());
            c.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            c.extend_from_slice(&[0; 10]);
            c.extend_from_slice(&off.to_le_bytes());
            c.extend_from_slice(name);
            c.extend_from_slice(extra);
            cd.extend_from_slice(&c);
        }
        let cd_off = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        let n = entries.len() as u16;
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&5u16.to_le_bytes());
        out.extend_from_slice(b"hello");
        out
    }

    /// Names as Chinese Windows writes them (GBK, no UTF-8 flag) read as the characters they
    /// are: each one distinct, chapters in order, and an EPUB's spine still finds its pages.
    #[test]
    fn names_zipped_on_chinese_windows_read_as_chinese() {
        let d = tmpdir("gbk");
        let gbk = |s: &str| -> Vec<u8> {
            s.chars()
                .flat_map(|c| match c {
                    '第' => vec![0xB5, 0xDA],
                    '一' => vec![0xD2, 0xBB],
                    '二' => vec![0xB6, 0xFE],
                    '十' => vec![0xCA, 0xAE],
                    '话' => vec![0xBB, 0xB0],
                    '封' => vec![0xB7, 0xE2],
                    '面' => vec![0xC3, 0xE6],
                    c => vec![c as u8],
                })
                .collect()
        };
        // The archive lists them backwards, so only the names can put them in order.
        let names = ["第十话/001.jpg", "第二话/002.jpg", "第二话/001.jpg", "第一话/002.jpg", "第一话/001.jpg"];
        let raw: Vec<Vec<u8>> = names.iter().map(|n| gbk(n)).collect();
        let entries: Vec<RawEntry> =
            raw.iter().zip(names).map(|(r, n)| (&r[..], n.as_bytes(), false, 0, &[][..])).collect();
        let p = d.join("gbk.cbz");
        std::fs::write(&p, zip_raw(&entries)).unwrap();
        let pages = open(&[p.to_string_lossy().into_owned()]).unwrap();
        let got: Vec<String> = pages.iter().map(|p| p.name().split_once(':').unwrap().1.to_string()).collect();
        assert_eq!(got, ["第一话/001.jpg", "第一话/002.jpg", "第二话/001.jpg", "第二话/002.jpg", "第十话/001.jpg"]);
        for (page, name) in pages.iter().zip(&got) {
            assert_eq!(page.read().unwrap(), name.as_bytes());
        }

        // UTF-8 with the flag, UTF-8 without it (macOS, Info-ZIP), and GBK with an Info-ZIP
        // Unicode Path field giving the UTF-8 name (here of plain "cover.jpg"), all read as
        // the archive means them.
        let mut field = vec![0x75, 0x70];
        let up = "封面.jpg".as_bytes();
        field.extend_from_slice(&((5 + up.len()) as u16).to_le_bytes());
        field.push(1);
        field.extend_from_slice(&crc32(b"cover.jpg").to_le_bytes());
        field.extend_from_slice(up);
        // A field whose name was written for other bytes (renamed since) is not used.
        let mut stale = field.clone();
        stale[5] ^= 1;
        let (b, c, e) = (gbk("第一话.jpg"), gbk("第二话.jpg"), gbk("第十话.jpg"));
        let entries: Vec<RawEntry> = vec![
            ("1 一.jpg".as_bytes(), b"a", false, 0x800, &[][..]),
            ("2 二.jpg".as_bytes(), b"b", false, 0, &[][..]),
            (b"cover.jpg", b"c", false, 0, &field),
            (&b, b"d", false, 0, &stale),
            // Bytes that are not GBK either stay distinct, not one replacement character.
            (&[b'x', 0xFF, b'.', b'j', b'p', b'g'][..], b"e", false, 0, &[][..]),
            (&[b'x', 0x80, 0x7F, b'.', b'j', b'p', b'g'][..], b"f", false, 0, &[][..]),
            (&c, b"g", false, 0, &[][..]),
            (&e, b"h", false, 0, &[][..]),
        ];
        std::fs::write(&p, zip_raw(&entries)).unwrap();
        let pages = open(&[p.to_string_lossy().into_owned()]).unwrap();
        let got: Vec<String> = pages.iter().map(|p| p.name().split_once(':').unwrap().1.to_string()).collect();
        assert_eq!(got.len(), 8);
        // 封面 (cover) first, as a page named as the cover is.
        assert_eq!(got[..3], ["封面.jpg", "1 一.jpg", "2 二.jpg"]);
        assert!(got[3..5].iter().all(|n| n.starts_with('x') && !n.contains('\u{FFFD}')), "{got:?}");
        assert_ne!(got[3], got[4]);
        assert_eq!(got[5..], ["第一话.jpg", "第二话.jpg", "第十话.jpg"]);

        // An EPUB packed the same way: its package names the pages in UTF-8.
        let opf = r#"<package><manifest><item id="p1" href="%E7%AC%AC%E4%BA%8C%E8%AF%9D.jpg" media-type="image/jpeg"/><item id="p2" href="第一话.jpg" media-type="image/jpeg"/></manifest><spine><itemref idref="p1"/><itemref idref="p2"/></spine></package>"#;
        let container = r#"<container><rootfiles><rootfile full-path="书.opf"/></rootfiles></container>"#;
        let opf_name = [0xCA, 0xE9, b'.', b'o', b'p', b'f'];
        let entries: Vec<RawEntry> = vec![
            (b"mimetype", b"application/epub+zip", false, 0, &[][..]),
            (b"META-INF/container.xml", container.as_bytes(), true, 0, &[][..]),
            (&opf_name[..], opf.as_bytes(), true, 0, &[][..]),
            (&b, b"1", false, 0, &[][..]),
            (&c, b"2", false, 0, &[][..]),
        ];
        let p = d.join("gbk.epub");
        std::fs::write(&p, zip_raw(&entries)).unwrap();
        let pages = open(&[p.to_string_lossy().into_owned()]).unwrap();
        let read: Vec<Vec<u8>> = pages.iter().map(|p| p.read().unwrap()).collect();
        assert_eq!(read, [b"2".to_vec(), b"1".to_vec()]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kpw6-book-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A whole series packed in one archive, 20000 pages: it opens with every page, in reading
    /// order across volumes, chapters and pages (written to the archive backwards), and opening
    /// it costs in step with its size: ten times the pages take nowhere near a hundred times as
    /// long. The same for a TAR, which reads one header for each page. (Measured on the armv7
    /// build under qemu: 0.24 s for 20000 pages, 25 MB, in #292. Again with a release build,
    /// best of three: 0.13 s in a CBZ, stored or LZMA alike since only the central directory is
    /// read; 0.22 s as a TAR; 0.16 s as a 7z, whose LZMA-packed header is decoded.)
    #[test]
    fn an_archive_of_thousands_of_pages_opens_whole_and_in_order() {
        let d = tmpdir("thousands");
        let names = |n: usize| -> Vec<String> {
            (0..n)
                .map(|i| format!("Series Vol {}/Chapter {} - t/page {}.jpg", i / 1000 + 1, i / 50 + 1, i % 50 + 1))
                .collect()
        };
        let open_timed = |n: usize, ext: &str| {
            let want = names(n);
            let path = d.join(format!("{n}.{ext}"));
            if ext == "cbt" {
                let files: Vec<(&[u8], &[u8], u8)> =
                    want.iter().rev().map(|n| (n.as_bytes(), &b"x"[..], b'0')).collect();
                std::fs::write(&path, crate::tar::tests::tar(&files)).unwrap();
            } else {
                let entries: Vec<(&str, &[u8], bool)> =
                    want.iter().rev().map(|n| (n.as_str(), &b"x"[..], false)).collect();
                std::fs::write(&path, zip(&entries)).unwrap();
            }
            let arg = [path.to_string_lossy().into_owned()];
            // The quickest of three, so a busy moment elsewhere counts for little.
            let mut best = std::time::Duration::MAX;
            for _ in 0..3 {
                let t = std::time::Instant::now();
                let pages = open(&arg).unwrap();
                best = best.min(t.elapsed());
                assert_eq!(pages.len(), n);
                let got: Vec<String> = pages.iter().map(|p| p.name().split_once(':').unwrap().1.to_string()).collect();
                assert!(got == want, "{n} pages out of order");
            }
            best
        };
        let (small, big) = (open_timed(2000, "cbz"), open_timed(20000, "cbz"));
        // (Below 2 ms the timer and the machine say more than the work.)
        let floor = small.max(std::time::Duration::from_millis(2));
        assert!(big < floor * 40, "2000 pages open in {small:?}, 20000 in {big:?}");
        // The same as a TAR (one header read for each page).
        let (small, big) = (open_timed(2000, "cbt"), open_timed(20000, "cbt"));
        let floor = small.max(std::time::Duration::from_millis(2));
        assert!(big < floor * 40, "TAR: 2000 pages open in {small:?}, 20000 in {big:?}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn cbz_pages_in_natural_order_stored_and_deflated() {
        let d = tmpdir("cbz");
        let big: Vec<u8> = (0..100_000u32).map(|i| (i * 7 / 13) as u8).collect();
        let z = zip(&[
            ("ch1/p10.jpg", b"ten", true),
            ("ch1/", b"", false),
            ("ch1/p2.JPG", &big, true),
            ("ch1/notes.txt", b"x", false),
            ("__MACOSX/ch1/._p2.jpg", b"junk", false),
            ("ch1/p1.webp", b"one", false),
        ]);
        let p = d.join("book.cbz");
        std::fs::write(&p, &z).unwrap();
        let pages = open(&[p.to_string_lossy().into_owned()]).unwrap();
        let names: Vec<String> = pages.iter().map(|p| p.name().rsplit(':').next().unwrap().to_string()).collect();
        assert_eq!(names, ["ch1/p1.webp", "ch1/p2.JPG", "ch1/p10.jpg"]);
        assert_eq!(pages[0].read().unwrap(), b"one");
        assert_eq!(pages[1].read().unwrap(), big);
        assert_eq!(pages[2].read().unwrap(), b"ten");
        // Corrupt the stored entry's data: CRC must catch it.
        let mut bad = z.clone();
        let at = bad.windows(3).position(|w| w == b"one").unwrap();
        bad[at] = b'X';
        std::fs::write(&p, &bad).unwrap();
        assert!(pages[0].read().unwrap_err().contains("CRC"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// `z` (from [`zip`] or [`zip_raw`]) with every entry's compression method set to `m`.
    fn with_method(mut z: Vec<u8>, m: u16) -> Vec<u8> {
        for i in 0..z.len().saturating_sub(4) {
            match u32le(&z, i) {
                0x0403_4b50 => z[i + 8..i + 10].copy_from_slice(&m.to_le_bytes()),
                0x0201_4b50 => z[i + 10..i + 12].copy_from_slice(&m.to_le_bytes()),
                _ => {}
            }
        }
        z
    }

    /// An archive whose pictures cannot be read here (BZip2, Deflate64 and the like, or a password)
    /// says why in plain words and how to pack it again; with some pages readable it opens,
    /// and an unreadable page says the same.
    #[test]
    fn archives_packed_in_a_way_that_cannot_be_read_say_why() {
        let d = tmpdir("method");
        let p = d.join("book.cbz");
        let arg = [p.to_string_lossy().into_owned()];
        for (m, name) in [(12, "bzip2"), (9, "Deflate64"), (93, "Zstandard"), (95, "XZ"), (98, "PPMd"), (77, "77")] {
            std::fs::write(&p, with_method(zip(&[("1.jpg", b"one", false), ("2.jpg", b"two", false)]), m)).unwrap();
            let e = open(&arg).err().unwrap_or_else(|| panic!("method {m} opened"));
            assert!(e.contains(name) && e.contains("重新打包"), "{m}: {e}");
            assert_eq!(unreadable(&p).as_deref(), e.split_once(": ").map(|x| x.1), "{m}");
        }
        // Every file with a password.
        let one = (&b"1.jpg"[..], &b"one"[..], false, 1u16, &[][..]);
        let two = (&b"2.jpg"[..], &b"two"[..], false, 1u16, &[][..]);
        std::fs::write(&p, zip_raw(&[one, two])).unwrap();
        let e = open(&arg).err().unwrap();
        assert!(e.contains("密码"), "{e}");
        assert!(unreadable(&p).is_some_and(|r| r.contains("密码")));
        // Not a ZIP, or one with no pictures: nothing more to say than before.
        std::fs::write(&p, b"half a zip").unwrap();
        assert!(open(&arg).is_err() && unreadable(&p).is_none());
        std::fs::write(&p, zip(&[("a.txt", b"x", false)])).unwrap();
        assert!(open(&arg).is_err() && unreadable(&p).is_none());
        // One page packed with BZip2 among readable ones: the book opens, that page says why.
        // Only the second entry (both its headers) set to BZip2.
        let mut z2 = zip(&[("1.jpg", b"one", false), ("2.jpg", b"two", false)]);
        let mut seen = (0, 0);
        for i in 0..z2.len() - 4 {
            match u32le(&z2, i) {
                0x0403_4b50 => {
                    seen.0 += 1;
                    if seen.0 == 2 {
                        z2[i + 8..i + 10].copy_from_slice(&12u16.to_le_bytes());
                    }
                }
                0x0201_4b50 => {
                    seen.1 += 1;
                    if seen.1 == 2 {
                        z2[i + 10..i + 12].copy_from_slice(&12u16.to_le_bytes());
                    }
                }
                _ => {}
            }
        }
        std::fs::write(&p, &z2).unwrap();
        let pages = open(&arg).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].read().unwrap(), b"one");
        let e = pages[1].read().unwrap_err();
        assert!(e.contains("bzip2") && e.contains("重新打包"), "{e}");
        assert!(unreadable(&p).is_none());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// CBZs whose pages 7-Zip packed with LZMA (method 14), all or some: read whole
    /// (tools/gen_7z_fixtures.sh).
    #[test]
    fn zip_entries_packed_with_lzma_read() {
        let zdir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/zip");
        let jpeg =
            |n: &str| std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/jpeg").join(n)).unwrap();
        let want = [jpeg("gray.jpg"), jpeg("rgb.jpg"), jpeg("huff.jpg")];
        for f in ["lzma.cbz", "mixed.cbz"] {
            let pages = open(&[zdir.join(f).to_string_lossy().into_owned()]).unwrap();
            let got: Vec<Vec<u8>> = pages.iter().map(|p| p.read().unwrap()).collect();
            assert_eq!(got, want, "{f}");
            assert!(unreadable(&zdir.join(f)).is_none(), "{f}");
        }
        assert_eq!(direction(&zdir.join("lzma.cbz")), Some(false));
    }

    /// An LZMA entry naming the largest dictionary decodes all the same (the window is cut to
    /// the page), and one cut short or damaged fails, never panics.
    #[test]
    fn lzma_entries_with_odd_headers_or_data() {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/zip/lzma.cbz");
        let all = read_central_directory(&p).unwrap();
        let e = all.iter().find(|e| e.name == "p2.jpg").unwrap();
        let f = File::open(&p).unwrap();
        let mut lh = [0u8; 30];
        f.read_exact_at(&mut lh, e.local_offset).unwrap();
        let mut comp = vec![0u8; e.csize as usize];
        f.read_exact_at(&mut comp, e.local_offset + 30 + u16le(&lh, 26) as u64 + u16le(&lh, 28) as u64).unwrap();
        let page = lzma_entry(&comp, e.usize).unwrap();
        assert_eq!(crc32(&page), e.crc);
        let mut huge = comp.clone();
        huge[5..9].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(lzma_entry(&huge, e.usize).unwrap(), page);
        assert!(lzma_entry(&comp[..comp.len() / 2], e.usize).is_err());
        assert!(lzma_entry(&comp[..6], e.usize).is_err());
        let mut bad = comp.clone();
        bad[2] = 9;
        assert!(lzma_entry(&bad, e.usize).is_err());
        for i in (9..comp.len()).step_by(7) {
            let mut c = comp.clone();
            c[i] ^= 0x5a;
            // Wrong bytes out, or an error: the CRC check after it catches the first.
            if let Ok(out) = lzma_entry(&c, e.usize) {
                assert_eq!(out.len() as u64, e.usize);
            }
        }
    }

    /// ZIP64 records, as `zip -fz` (or zip reading from a pipe) writes them even for a small
    /// archive: the end record and the entries' sizes point at ZIP64 fields.
    #[test]
    fn zip64_archives_open() {
        let p = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/zip/zip64-fz.cbz"));
        let pages = open(&[p.to_string_lossy().into_owned()]).unwrap();
        let read: Vec<Vec<u8>> = pages.iter().map(|p| p.read().unwrap()).collect();
        assert_eq!(read, [b"one".to_vec(), b"twotwotwotwo".to_vec()]);
        // A ZIP64 extra field too short for the sizes it should hold is an error, not a panic.
        let mut e =
            Entry { name: "p".into(), locked: false, method: 0, crc: 0, csize: 3, usize: 0xFFFF_FFFF, local_offset: 0 };
        assert!(zip64_extra(&[1, 0, 4, 0, 1, 2, 3, 4], &mut e).is_err());
        assert!(zip64_extra(&[1, 0, 8, 0, 1, 2], &mut e).is_err());
        zip64_extra(&[9, 0, 0, 0, 1, 0, 8, 0, 5, 0, 0, 0, 0, 0, 0, 0], &mut e).unwrap();
        assert_eq!((e.usize, e.csize, e.local_offset), (5, 3, 0));
    }

    /// A book replaced while it is open (a new version copied over USB) reads its pages by name
    /// from the new archive, not from where they were in the old one; a page the new one lacks,
    /// or a book deleted, is an error, not a crash.
    #[test]
    fn a_book_replaced_while_open_reads_the_new_pages() {
        let d = tmpdir("replaced");
        let p = d.join("book.cbz");
        std::fs::write(&p, zip(&[("p1.jpg", b"one", false), ("p2.jpg", b"two", true), ("p3.jpg", b"three", false)]))
            .unwrap();
        let pages = open(&[p.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(pages[1].read().unwrap(), b"two");
        let cover: Vec<u8> = (0..5000u32).map(|i| (i * 31 / 7) as u8).collect();
        std::fs::write(&p, zip(&[("p0.jpg", &cover, false), ("p1.jpg", b"ONE!", true), ("p2.jpg", b"TWO", false)]))
            .unwrap();
        assert_eq!(pages[0].read().unwrap(), b"ONE!");
        assert_eq!(pages[1].read().unwrap(), b"TWO");
        assert!(pages[2].read().is_err(), "a page the new book does not have");
        std::fs::remove_file(&p).unwrap();
        assert!(pages[0].read().unwrap_err().contains("p1.jpg"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_epub_cannot_make_opening_it_endless() {
        // A small file can name one big, highly compressed page thousands of times in its spine,
        // or many different ones: opening it (the shelf does, to count pages) must stay
        // quick and still show its pictures.
        let d = tmpdir("epub-bomb");
        let container = br#"<container><rootfiles><rootfile full-path="c.opf"/></rootfiles></container>"#;
        let mut big = vec![b' '; 1 << 20];
        let head = b"<html><body><img src=\"a.jpg\"/>";
        big[..head.len()].copy_from_slice(head);
        // More than the budget in all, though each is read once.
        let qs: Vec<String> = (0..40).map(|i| format!("q{i}.xhtml")).collect();
        let book = |distinct: bool| {
            let n = 3000;
            let mut opf = String::from("<package><manifest><item id=\"p\" href=\"p.xhtml\"/>");
            for i in 0..n {
                opf += &format!("<item id=\"q{i}\" href=\"q{}.xhtml\"/>", i % 40);
            }
            opf += "</manifest><spine>";
            for i in 0..n {
                opf += "<itemref idref=\"p\"/>";
                if distinct {
                    opf += &format!("<itemref idref=\"q{i}\"/>");
                }
            }
            opf += "</spine></package>";
            let mut entries: Vec<(&str, &[u8], bool)> = vec![
                ("META-INF/container.xml", container, false),
                ("c.opf", opf.as_bytes(), true),
                ("p.xhtml", &big, true),
            ];
            entries.extend(qs.iter().map(|q| (q.as_str(), &big[..], true)));
            entries.extend([("a.jpg", &b"x"[..], false), ("b.jpg", b"x", false)]);
            let f = d.join(format!("bomb-{distinct}.epub"));
            std::fs::write(&f, zip(&entries)).unwrap();
            let pages = open(&[f.to_string_lossy().into_owned()]).unwrap();
            pages.iter().map(|p| p.name().rsplit(':').next().unwrap().to_string()).collect::<Vec<_>>()
        };
        // The same page named again is read once: the spine still decides (b.jpg is no page).
        assert_eq!(book(false), ["a.jpg"]);
        // Many big pages: past the budget, every picture in name order.
        assert_eq!(book(true), ["a.jpg", "b.jpg"]);
    }

    #[test]
    fn an_archive_listing_too_many_files_is_refused() {
        let d = tmpdir("zip-huge-list");
        // A file list just over the limit, all zeros (never read), ended by a valid end record.
        let n = (MAX_CENTRAL_DIRECTORY + 1) as usize;
        let mut z = vec![0u8; n];
        z.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
        z.extend_from_slice(&[0; 4]);
        z.extend_from_slice(&u16::MAX.to_le_bytes());
        z.extend_from_slice(&u16::MAX.to_le_bytes());
        z.extend_from_slice(&(n as u32).to_le_bytes());
        z.extend_from_slice(&0u32.to_le_bytes());
        z.extend_from_slice(&[0; 2]);
        let f = d.join("huge.cbz");
        std::fs::write(&f, &z).unwrap();
        let e = open(&[f.to_string_lossy().into_owned()]).err().unwrap();
        assert!(e.contains("too many files"), "{e}");
        // At the limit it is read (and here found to be no file list at all).
        let n = MAX_CENTRAL_DIRECTORY as usize;
        z.drain(..1);
        z[n + 12..n + 16].copy_from_slice(&(n as u32).to_le_bytes());
        std::fs::write(&f, &z).unwrap();
        let e = open(&[f.to_string_lossy().into_owned()]).err().unwrap();
        assert!(e.contains("bad central directory entry"), "{e}");
    }

    /// An EPUB of `chapters` documents of prose and `pictures` documents of one picture each,
    /// the pictures first.
    pub(crate) fn epub_of(chapters: usize, pictures: usize) -> Vec<u8> {
        epub_with(chapters, pictures, "")
    }

    /// As [`epub_of`], with `inline` (an `<img>` of orn.gif, say) at the top of each chapter.
    fn epub_with(chapters: usize, pictures: usize, inline: &str) -> Vec<u8> {
        let container = br#"<container><rootfiles><rootfile full-path="content.opf"/></rootfiles></container>"#;
        let mut opf = String::from("<package><manifest>");
        let mut spine = String::from("<spine>");
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        for i in 0..pictures {
            opf += &format!(r#"<item id="p{i}" href="p{i}.xhtml" media-type="application/xhtml+xml"/>"#);
            spine += &format!(r#"<itemref idref="p{i}"/>"#);
            files.push((format!("p{i}.xhtml"), format!(r#"<html><body><img src="i{i}.jpg"/></body></html>"#).into()));
            files.push((format!("i{i}.jpg"), b"jpg".to_vec()));
        }
        for i in 0..chapters {
            opf += &format!(r#"<item id="c{i}" href="c{i}.xhtml" media-type="application/xhtml+xml"/>"#);
            spine += &format!(r#"<itemref idref="c{i}"/>"#);
            let text = "<p>It was a dark and stormy night; the rain fell in torrents.</p>".repeat(20);
            files.push((format!("c{i}.xhtml"), format!("<html><body>{inline}{text}</body></html>").into()));
        }
        if !inline.is_empty() {
            files.push(("orn.gif".into(), b"gif".to_vec()));
        }
        let opf = format!("{opf}</manifest>{spine}</spine></package>");
        let mut all: Vec<(&str, &[u8], bool)> =
            vec![("META-INF/container.xml", container, false), ("content.opf", opf.as_bytes(), false)];
        all.extend(files.iter().map(|(n, b)| (n.as_str(), b.as_slice(), false)));
        zip(&all)
    }

    /// A text EPUB (a novel) in comics/: its chapters hold prose, so it is said to
    /// be a text book for the Kindle's own reader, not shown as its cover and two pictures. A
    /// comic with a page of text or two (contents, an afterword) still opens.
    #[test]
    fn a_text_epub_is_told_to_go_to_documents() {
        let d = tmpdir("text-epub");
        let novel = d.join("novel.epub");
        std::fs::write(&novel, epub_of(12, 2)).unwrap();
        let e = open(&[novel.to_string_lossy().into_owned()]).err().unwrap();
        assert!(e.ends_with(TEXT_EPUB_NOTE), "{e}");
        assert_eq!(unreadable(&novel).as_deref(), Some(TEXT_EPUB_NOTE));
        // Chapters with a small picture each (an ornament, a character drawn as a picture) are
        // still prose: no comic of those.
        let ornate = d.join("ornate.epub");
        std::fs::write(&ornate, epub_with(12, 2, r#"<img src="orn.gif"/>"#)).unwrap();
        let e = open(&[ornate.to_string_lossy().into_owned()]).err();
        assert!(e.as_deref().is_some_and(|e| e.ends_with(TEXT_EPUB_NOTE)), "{e:?}");
        let comic = d.join("comic.epub");
        std::fs::write(&comic, epub_of(2, 20)).unwrap();
        assert_eq!(open(&[comic.to_string_lossy().into_owned()]).unwrap().len(), 20);
        assert_eq!(unreadable(&comic), None);
    }

    /// A light novel with many illustrations opens as its pictures (most of its spine is not
    /// prose), but is known to be mostly text, for the shelf to say only its pictures show. A
    /// comic with a few pages of text is not.
    #[test]
    fn an_illustrated_novel_is_known_to_be_mostly_text() {
        let d = tmpdir("illustrated-epub");
        let novel = d.join("novel.epub");
        std::fs::write(&novel, epub_of(20, 30)).unwrap();
        let (pages, text) = open_noting(&[novel.to_string_lossy().into_owned()]).unwrap();
        assert_eq!((pages.len(), text), (30, true));
        let comic = d.join("comic.epub");
        std::fs::write(&comic, epub_of(4, 200)).unwrap();
        assert!(!open_noting(&[comic.to_string_lossy().into_owned()]).unwrap().1);
        let cbz = d.join("a.cbz");
        std::fs::write(&cbz, zip(&[("1.png", b"a", false)])).unwrap();
        assert!(!open_noting(&[cbz.to_string_lossy().into_owned()]).unwrap().1);
    }

    #[test]
    fn epub_pages_in_spine_order() {
        let d = tmpdir("epub");
        let container = br#"<?xml version="1.0"?><container><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
        // The spine reads p10, then p2 (natural order would be the other way), then a text page
        // with no image, an SVG page, an image item on its own, and p2 again (not repeated).
        let opf = br#"<package><manifest>
            <item id="t10" href="Text/p10.xhtml" media-type="application/xhtml+xml"/>
            <item href="Text/p%202.xhtml" id="t2" media-type="application/xhtml+xml" />
            <item id="toc" href="Text/toc.xhtml" media-type="application/xhtml+xml"/>
            <item id="svg" href="Text/svg.xhtml" media-type="application/xhtml+xml"/>
            <item id="raw" href="Images/raw.png" media-type="image/png"/>
            <item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
          </manifest><spine toc="ncx">
            <itemref idref="t10"/><itemref idref="t2" linear="yes"/><itemref idref="toc"/>
            <itemref idref="svg"/><itemref idref="raw"/><itemref idref="t2"/>
          </spine></package>"#;
        let z = zip(&[
            ("mimetype", b"application/epub+zip", false),
            ("META-INF/container.xml", container, true),
            ("OEBPS/content.opf", opf, true),
            (
                "OEBPS/Text/p10.xhtml",
                br#"<html><body><div><img alt="" src="../Images/p10.jpg"/></div></body></html>"#,
                true,
            ),
            (
                "OEBPS/Text/p 2.xhtml",
                br#"<html><body><img src='../Images/p2a.jpg'/><img src="../Images/p2b.jpg#x"/></body></html>"#,
                true,
            ),
            ("OEBPS/Text/toc.xhtml", b"<html><body><p>Contents</p></body></html>", true),
            (
                "OEBPS/Text/svg.xhtml",
                br#"<svg><image width="10" height="10" xlink:href="../Images/s.webp"/></svg>"#,
                true,
            ),
            ("OEBPS/Images/p2a.jpg", b"2a", false),
            ("OEBPS/Images/p2b.jpg", b"2b", false),
            ("OEBPS/Images/p10.jpg", b"10", false),
            ("OEBPS/Images/s.webp", b"s", false),
            ("OEBPS/Images/raw.png", b"raw", false),
            ("OEBPS/Images/unused.jpg", b"u", false),
        ]);
        let p = d.join("book.epub");
        std::fs::write(&p, &z).unwrap();
        let pages = open(&[p.to_string_lossy().into_owned()]).unwrap();
        let read: Vec<Vec<u8>> = pages.iter().map(|p| p.read().unwrap()).collect();
        assert_eq!(read, [&b"10"[..], b"2a", b"2b", b"s", b"raw"]);
        // A package it cannot read: every image, in natural order, as for a CBZ.
        let z = zip(&[
            ("META-INF/container.xml", b"<container/>", false),
            ("b/p10.jpg", b"10", false),
            ("b/p2.jpg", b"2", false),
        ]);
        std::fs::write(&p, &z).unwrap();
        let read: Vec<Vec<u8>> =
            open(&[p.to_string_lossy().into_owned()]).unwrap().iter().map(|p| p.read().unwrap()).collect();
        assert_eq!(read, [&b"2"[..], b"10"]);
        // Names written in another case than the files have still find them, unless two files
        // differ only in case.
        let z = zip(&[
            ("META-INF/container.xml", container, true),
            (
                "OEBPS/Content.opf",
                String::from_utf8_lossy(opf).replace("Images/raw.png", "images/RAW.PNG").as_bytes(),
                true,
            ),
            ("OEBPS/text/P10.xhtml", br#"<img src="../Images/P10.JPG"/>"#, true),
            ("OEBPS/Text/p 2.xhtml", br#"<img src="../Images/a.jpg"/><img src="../Images/p2b.jpg"/>"#, true),
            ("OEBPS/Images/p10.jpg", b"10", false),
            ("OEBPS/Images/A.jpg", b"A", false),
            ("OEBPS/Images/a.JPG", b"a", false),
            ("OEBPS/Images/p2b.jpg", b"2b", false),
            ("OEBPS/Images/raw.png", b"raw", false),
        ]);
        std::fs::write(&p, &z).unwrap();
        let read: Vec<Vec<u8>> =
            open(&[p.to_string_lossy().into_owned()]).unwrap().iter().map(|p| p.read().unwrap()).collect();
        assert_eq!(read, [&b"10"[..], b"2b", b"raw"]);
        assert_eq!(join_href("OEBPS/Text", "../Images/a%20b.jpg#f"), "OEBPS/Images/a b.jpg");
        assert_eq!(join_href("", "/x/./y.png"), "x/y.png");
        assert_eq!(attr(r#" id="a" xlink:href='q&amp;r' href="h""#, "href").as_deref(), Some("h"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// An EPUB whose pages are encrypted (copy protection: META-INF/encryption.xml naming
    /// another algorithm than font obfuscation) says so, opened and on the shelf, instead of
    /// showing every page as broken; one with only its fonts obfuscated (IDPF or Adobe's way,
    /// common in EPUBs anyone can read) opens.
    #[test]
    fn an_epub_with_copy_protection_says_so() {
        let d = tmpdir("drm");
        let container = br#"<container><rootfiles><rootfile full-path="c.opf"/></rootfiles></container>"#;
        let opf = br#"<package><manifest><item id="p" href="p.xhtml" media-type="application/xhtml+xml"/></manifest><spine><itemref idref="p"/></spine></package>"#;
        let book = |enc: &[u8]| {
            zip(&[
                ("META-INF/container.xml", container, false),
                ("META-INF/encryption.xml", enc, false),
                ("c.opf", opf, false),
                ("p.xhtml", br#"<html><img src="1.jpg"/></html>"#, false),
                ("1.jpg", b"\x8f\x1a encrypted bytes", false),
            ])
        };
        let aes = br#"<encryption xmlns="urn:oasis:names:tc:opendocument:xmlns:container" xmlns:enc="http://www.w3.org/2001/04/xmlenc#">
            <enc:EncryptedData><enc:EncryptionMethod Algorithm="http://www.w3.org/2001/04/xmlenc#aes128-cbc"/>
            <enc:CipherData><enc:CipherReference URI="1.jpg"/></enc:CipherData></enc:EncryptedData></encryption>"#;
        let fonts = br#"<encryption><EncryptedData><EncryptionMethod Algorithm="http://www.idpf.org/2008/embedding"/>
            <CipherData><CipherReference URI="f.otf"/></CipherData></EncryptedData>
            <EncryptedData><EncryptionMethod Algorithm="http://ns.adobe.com/pdf/enc#RC"/>
            <CipherData><CipherReference URI="g.ttf"/></CipherData></EncryptedData></encryption>"#;
        let p = d.join("locked.epub");
        std::fs::write(&p, book(aes)).unwrap();
        let arg = [p.to_string_lossy().into_owned()];
        let e = open(&arg).expect_err("does not open");
        assert!(e.ends_with(DRM_NOTE), "{e}");
        assert_eq!(unreadable(&p).as_deref(), Some(DRM_NOTE));
        let q = d.join("fonts.epub");
        std::fs::write(&q, book(fonts)).unwrap();
        assert_eq!(open(&[q.to_string_lossy().into_owned()]).unwrap().len(), 1);
        assert_eq!(unreadable(&q), None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Spine items marked linear="no" (EPUB makers mark a cover page or an appendix so): read
    /// in their place in the spine like the rest, as reading apps show them, so a cover marked
    /// so is still the first page; a picture named again by a later one is not a page twice,
    /// and one with no picture adds none.
    #[test]
    fn epub_items_off_the_linear_reading_order_stay_in_place() {
        let d = tmpdir("epub-linear");
        let container = br#"<container><rootfiles><rootfile full-path="c.opf"/></rootfiles></container>"#;
        let opf = br#"<package><manifest>
            <item id="cover" href="cover.xhtml" media-type="application/xhtml+xml"/>
            <item id="p1" href="p1.xhtml" media-type="application/xhtml+xml"/>
            <item id="p2" href="p2.xhtml" media-type="application/xhtml+xml"/>
            <item id="nav" href="nav.xhtml" media-type="application/xhtml+xml"/>
            <item id="back" href="back.xhtml" media-type="application/xhtml+xml"/>
            <item id="art" href="art.png" media-type="image/png"/>
          </manifest><spine>
            <itemref idref="cover" linear="no"/><itemref idref="p1"/><itemref idref="nav" linear = 'no'/>
            <itemref idref="p2" linear="yes"/><itemref idref="back" linear="no"/><itemref idref="art" linear="no"/>
          </spine></package>"#;
        let z = zip(&[
            ("META-INF/container.xml", container, false),
            ("c.opf", opf, false),
            ("cover.xhtml", br#"<html><img src="cover.jpg"/></html>"#, false),
            ("p1.xhtml", br#"<html><img src="1.jpg"/></html>"#, false),
            ("p2.xhtml", br#"<html><img src="2.jpg"/></html>"#, false),
            ("nav.xhtml", b"<html><p>Contents</p></html>", false),
            ("back.xhtml", br#"<html><img src="cover.jpg"/><img src="extra.jpg"/></html>"#, false),
            ("cover.jpg", b"c", false),
            ("1.jpg", b"1", false),
            ("2.jpg", b"2", false),
            ("extra.jpg", b"x", false),
            ("art.png", b"a", false),
        ]);
        let p = d.join("book.epub");
        std::fs::write(&p, &z).unwrap();
        let read: Vec<Vec<u8>> =
            open(&[p.to_string_lossy().into_owned()]).unwrap().iter().map(|p| p.read().unwrap()).collect();
        assert_eq!(read, [&b"c"[..], b"1", b"2", b"x", b"a"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Fixed-layout pages as EPUB makers write them: the picture in an SVG with the svg prefix
    /// on its tags (`<svg:image>`), attributes on lines of their own, an `<IMG SRC>` in upper
    /// case, and a page whose picture is in both an `<svg>` and an `<img>` fallback (one page).
    #[test]
    fn epub_fixed_layout_pages_are_found_however_their_tags_are_written() {
        let d = tmpdir("epub-svg");
        let container = br#"<container><rootfiles><rootfile full-path="OEBPS/c.opf"/></rootfiles></container>"#;
        let opf = br#"<package><manifest>
            <item id="a" href="Text/a.xhtml" media-type="application/xhtml+xml"/>
            <item id="b" href="Text/b.xhtml" media-type="application/xhtml+xml"/>
            <item id="c" href="Text/c.xhtml" media-type="application/xhtml+xml"/>
            <item id="e" href="Text/e.xhtml" media-type="application/xhtml+xml"/>
          </manifest><spine><itemref idref="a"/><itemref idref="b"/><itemref idref="c"/><itemref idref="e"/></spine></package>"#;
        let z = zip(&[
            ("META-INF/container.xml", container, false),
            ("OEBPS/c.opf", opf, false),
            (
                "OEBPS/Text/a.xhtml",
                br#"<html xmlns:svg="http://www.w3.org/2000/svg"><body><svg:svg viewBox="0 0 10 10">
                <svg:image width="10" height="10" xlink:href="../Images/1.jpg"/></svg:svg></body></html>"#,
                false,
            ),
            (
                "OEBPS/Text/b.xhtml",
                b"<html><body><svg>\n  <image\n    width=\"10\"\n    xlink:href = \"../Images/2.jpg\"\n  /></svg></body></html>",
                false,
            ),
            ("OEBPS/Text/c.xhtml", br#"<HTML><BODY><IMG SRC="../Images/3.jpg" ALT=""></BODY></HTML>"#, false),
            (
                "OEBPS/Text/e.xhtml",
                br#"<html><body><svg><image xlink:href="../Images/4.jpg"/></svg><img src="../Images/4.jpg"/></body></html>"#,
                false,
            ),
            ("OEBPS/Images/1.jpg", b"1", false),
            ("OEBPS/Images/2.jpg", b"2", false),
            ("OEBPS/Images/3.jpg", b"3", false),
            ("OEBPS/Images/4.jpg", b"4", false),
            ("OEBPS/Images/0cover.jpg", b"0", false),
        ]);
        let p = d.join("book.epub");
        std::fs::write(&p, &z).unwrap();
        let read: Vec<Vec<u8>> =
            open(&[p.to_string_lossy().into_owned()]).unwrap().iter().map(|p| p.read().unwrap()).collect();
        assert_eq!(read, [&b"1"[..], b"2", b"3", b"4"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn epub_images_keep_the_order_of_their_tags() {
        let d = tmpdir("epub-order");
        let container = br#"<container><rootfiles><rootfile full-path="c.opf"/></rootfiles></container>"#;
        let opf = br#"<package><manifest><item id="p" href="p.xhtml" media-type="application/xhtml+xml"/></manifest>
            <spine><itemref idref="p"/></spine></package>"#;
        // "two.jpg" is named in the title and an alt before its own tag; "a&b.jpg" is escaped in
        // its src. The tags read a&b, one, two, three.
        let page = br#"<html><head><title>two.jpg</title></head><body>
            <img src="a&amp;b.jpg"/><img alt="two.jpg" src="one.jpg"/>
            <svg><image xlink:href="two.jpg"/></svg><img src="three.jpg"/></body></html>"#;
        let z = zip(&[
            ("META-INF/container.xml", container, false),
            ("c.opf", opf, false),
            ("p.xhtml", page, false),
            ("one.jpg", b"one", false),
            ("two.jpg", b"two", false),
            ("three.jpg", b"three", false),
            ("a&b.jpg", b"ab", false),
        ]);
        let p = d.join("book.epub");
        std::fs::write(&p, &z).unwrap();
        let read: Vec<Vec<u8>> =
            open(&[p.to_string_lossy().into_owned()]).unwrap().iter().map(|p| p.read().unwrap()).collect();
        assert_eq!(read, [&b"ab"[..], b"one", b"two", b"three"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Addresses written with character references, numeric (as some tools write every
    /// non-ASCII character) or an escaped ampersand before a name, find their pictures.
    #[test]
    fn epub_addresses_with_character_references_find_their_pages() {
        let d = tmpdir("epub-refs");
        let container = br#"<container><rootfiles><rootfile full-path="&#x4E66;.opf"/></rootfiles></container>"#;
        let opf = br#"<package><manifest><item id="c" href="&#x5C01;&#38754;.jpg" media-type="image/jpeg"/>
            <item id="p" href="p.xhtml" media-type="application/xhtml+xml"/></manifest>
            <spine><itemref idref="c"/><itemref idref="p"/></spine></package>"#;
        let page = br#"<html><body><img src="&#31532;2.jpg"/><img src="a&amp;lt;b.jpg"/>
            <img src="&#X7B2C;1.jpg"/><img src="&#0;.jpg"/><img src="&#xFFFFFFFF;.jpg"/><img src="&bogus;.jpg"/>
            </body></html>"#;
        let z = zip(&[
            ("META-INF/container.xml", container, false),
            ("书.opf", opf, false),
            ("p.xhtml", page, false),
            ("第1.jpg", b"1", false),
            ("第2.jpg", b"2", false),
            ("封面.jpg", b"cover", false),
            ("a&lt;b.jpg", b"lt", false),
            ("a<b.jpg", b"wrong", false),
            ("&bogus;.jpg", b"bogus", false),
        ]);
        let p = d.join("book.epub");
        std::fs::write(&p, &z).unwrap();
        let read: Vec<Vec<u8>> =
            open(&[p.to_string_lossy().into_owned()]).unwrap().iter().map(|p| p.read().unwrap()).collect();
        assert_eq!(read, [&b"cover"[..], b"2", b"lt", b"1", b"bogus"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn books_say_which_way_they_read() {
        let d = tmpdir("direction");
        let container = br#"<container><rootfiles><rootfile full-path="c.opf"/></rootfiles></container>"#;
        // (file name, [(entry, contents, stored)], right to left?)
        type Case<'a> = (&'a str, Vec<(&'a str, &'a [u8], bool)>, Option<bool>);
        let cases: [Case; 7] = [
            (
                "rtl.epub",
                vec![
                    ("META-INF/container.xml", container, false),
                    (
                        "c.opf",
                        br#"<package><spine toc="ncx" page-progression-direction="rtl"></spine></package>"#,
                        true,
                    ),
                ],
                Some(false),
            ),
            (
                "ltr.epub",
                vec![
                    ("META-INF/container.xml", container, false),
                    ("c.opf", br#"<package><spine page-progression-direction='ltr'/></package>"#, false),
                ],
                Some(true),
            ),
            (
                "none.epub",
                vec![
                    ("META-INF/container.xml", container, false),
                    ("c.opf", b"<package><spine></spine></package>", false),
                ],
                None,
            ),
            (
                "manga.cbz",
                vec![
                    ("ComicInfo.xml", b"<ComicInfo><Manga>YesAndRightToLeft</Manga></ComicInfo>", true),
                    ("1.jpg", b"x", false),
                ],
                Some(false),
            ),
            (
                "comic.cbz",
                vec![("sub/comicinfo.xml", b"<ComicInfo><Manga> No </Manga></ComicInfo>", false)],
                Some(true),
            ),
            ("yes.cbz", vec![("ComicInfo.xml", b"<ComicInfo><Manga>Yes</Manga></ComicInfo>", false)], None),
            ("plain.zip", vec![("1.jpg", b"x", false)], None),
        ];
        for (name, entries, want) in cases {
            let p = d.join(name);
            std::fs::write(&p, zip(&entries)).unwrap();
            assert_eq!(direction(&p), want, "{name}");
        }
        assert_eq!(direction(&d), None);
        // 7z books, whatever their name: ComicInfo.xml before the pages (right to left), after
        // them (left to right), none.
        let sz = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/7z");
        for (from, name, want) in
            [("book.cb7", "a.cb7", Some(false)), ("infolast.cb7", "b.cbz", Some(true)), ("other1.cb7", "c.7z", None)]
        {
            let p = d.join(name);
            std::fs::copy(sz.join(from), &p).unwrap();
            assert_eq!(direction(&p), want, "{name}");
        }
        // TAR books: ComicInfo.xml in a folder, saying right to left; none.
        let t = crate::tar::tests::tar(&[
            (b"1.jpg", b"x", b'0'),
            (b"meta/ComicInfo.xml", b"<ComicInfo><Manga>YesAndRightToLeft</Manga></ComicInfo>", b'0'),
        ]);
        std::fs::write(d.join("d.cbt"), t).unwrap();
        assert_eq!(direction(&d.join("d.cbt")), Some(false));
        std::fs::write(d.join("e.tar"), crate::tar::tests::tar(&[(b"1.jpg", b"x", b'0')])).unwrap();
        assert_eq!(direction(&d.join("e.tar")), None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// EPUB packages with mutated text (stored, so the bytes land in the XML; CJK names, so
    /// they split characters) open or fail, never panic.
    #[test]
    fn corrupt_epubs_never_panic() {
        let d = tmpdir("epubfuzz");
        let opf = r#"<package><manifest><item id="a" href="文/第1页.xhtml" media-type="application/xhtml+xml"/><item id='b' href="图/二.png" media-type="image/png"/></manifest><spine><itemref idref="a"/><itemref idref="b"/></spine></package>"#;
        let z = zip(&[
            (
                "META-INF/container.xml",
                r#"<container><rootfile full-path="O/内容.opf"/></container>"#.as_bytes(),
                false,
            ),
            ("O/内容.opf", opf.as_bytes(), false),
            (
                "O/文/第1页.xhtml",
                r#"<html><img src="../图/一.jpg"/><image xlink:href='../图/%E4%BA%8C.png'/></html>"#.as_bytes(),
                false,
            ),
            ("O/图/一.jpg", b"1", false),
            ("O/图/二.png", b"2", false),
        ]);
        let p = d.join("f.epub");
        let arg = [p.to_string_lossy().into_owned()];
        std::fs::write(&p, &z).unwrap();
        assert_eq!(open(&arg).unwrap().iter().map(|p| p.read().unwrap()).collect::<Vec<_>>(), [b"1", b"2"]);
        let mut st = 0x1234_5678u32;
        let mut rnd = |n: usize| {
            st ^= st << 13;
            st ^= st >> 17;
            st ^= st << 5;
            st as usize % n.max(1)
        };
        let mut opened = 0;
        for _ in 0..3000 {
            let mut m = z.clone();
            for _ in 0..1 + rnd(4) {
                let at = rnd(m.len());
                m[at] = rnd(256) as u8;
            }
            std::fs::write(&p, &m).unwrap();
            opened += open(&arg).is_ok() as usize;
        }
        assert!(opened > 1000, "{opened}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Mutated and truncated archives must fail with errors, never panic (release builds abort
    /// on panic, and prefetch threads parse archives).
    #[test]
    fn corrupt_archives_never_panic() {
        let d = tmpdir("fuzz");
        let big: Vec<u8> = (0..5000u32).map(|i| (i * 7 / 13) as u8).collect();
        let z = zip(&[("a/p1.jpg", b"first page", false), ("a/p2.jpg", &big, true), ("a/p3.webp", b"x", true)]);
        let p = d.join("f.cbz");
        let arg = [p.to_string_lossy().into_owned()];
        let mut st = 0x2545_F491u32;
        let mut rnd = |n: usize| {
            st ^= st << 13;
            st ^= st >> 17;
            st ^= st << 5;
            st as usize % n.max(1)
        };
        let (mut opened, mut read_ok) = (0, 0);
        for i in 0..3000 {
            let mut m = z.clone();
            if i % 10 == 0 {
                m.truncate(rnd(m.len()));
            } else {
                for _ in 0..1 + rnd(8) {
                    let at = if rnd(2) == 0 { m.len() - 1 - rnd(120) } else { rnd(m.len()) }; // favour the directories at the end
                    m[at] = rnd(256) as u8;
                }
            }
            std::fs::write(&p, &m).unwrap();
            if let Ok(pages) = open(&arg) {
                opened += 1;
                read_ok += pages.iter().filter(|pg| pg.read().is_ok()).count();
            }
        }
        assert!(opened > 100 && read_ok > 100, "mutations too destructive to exercise reads: {opened} {read_ok}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Seeded xorshift for the mutation tests: the same mutations every run.
    fn xorshift(seed: u32) -> impl FnMut(usize) -> usize {
        let mut st = seed;
        move |n: usize| {
            st ^= st << 13;
            st ^= st >> 17;
            st ^= st << 5;
            st as usize % n.max(1)
        }
    }

    /// `book` mutated `tries` times (bytes changed, or cut short every tenth), each written to
    /// `p` and opened as a book, every page read and its direction asked: each ends in an
    /// answer (a panic fails the test, and none may take seconds). Books opened, pages read.
    fn mutate_and_open(book: &[u8], p: &Path, tries: usize, seed: u32, tail: usize) -> (usize, usize) {
        let arg = [p.to_string_lossy().into_owned()];
        let mut rnd = xorshift(seed);
        let (mut opened, mut read_ok) = (0, 0);
        for i in 0..tries {
            let mut m = book.to_vec();
            if i % 10 == 0 {
                m.truncate(rnd(m.len()));
            } else {
                for _ in 0..1 + rnd(6) {
                    // Some near the end, where 7z and ZIP keep their directories.
                    let at = if tail > 0 && rnd(3) == 0 { m.len() - 1 - rnd(tail.min(m.len())) } else { rnd(m.len()) };
                    m[at] = rnd(256) as u8;
                }
            }
            std::fs::write(p, &m).unwrap();
            let t = std::time::Instant::now();
            let _ = unreadable(p);
            let _ = direction(p);
            if let Ok(pages) = open(&arg) {
                opened += 1;
                read_ok += pages.iter().filter(|pg| pg.read().is_ok()).count();
            }
            assert!(t.elapsed() < std::time::Duration::from_secs(5), "try {i} took {:?}", t.elapsed());
        }
        (opened, read_ok)
    }

    /// The tag lookup of #386 and the ComicInfo reading of #388, mutated: an EPUB with prefixed
    /// and upper-case tags, Chinese names and an RTL spine, a CBZ with a UTF-16 ComicInfo.xml,
    /// and random text (UTF-16 of odd length, `<` and multibyte characters mixed) straight
    /// through xml_text, manga_direction and tags_at.
    #[test]
    fn corrupt_tags_and_comic_infos_never_panic() {
        let d = tmpdir("tagfuzz");
        let opf = r#"<opf:package><opf:manifest><opf:item id="a" href="文/第1页.xhtml" media-type="application/xhtml+xml"/></opf:manifest><opf:spine page-progression-direction="RTL"><opf:itemref idref="a"/></opf:spine></opf:package>"#;
        let page = r#"<HTML><svg:svg><svg:image xlink:href="../图/一.jpg"/></svg:svg><IMG SRC="../图/二.jpg" ALT="二"></HTML>"#;
        let epub = zip(&[
            (
                "META-INF/container.xml",
                r#"<container><rootfile full-path="O/内容.opf"/></container>"#.as_bytes(),
                false,
            ),
            ("O/内容.opf", opf.as_bytes(), false),
            ("O/文/第1页.xhtml", page.as_bytes(), false),
            ("O/图/一.jpg", b"1", false),
            ("O/图/二.jpg", b"2", false),
        ]);
        let p = d.join("f.epub");
        std::fs::write(&p, &epub).unwrap();
        assert_eq!(direction(&p), Some(false));
        assert_eq!(open(&[p.to_string_lossy().into_owned()]).unwrap().len(), 2);
        let (opened, _) = mutate_and_open(&epub, &p, 1500, 0x5eed_0386, 200);
        assert!(opened > 300, "{opened}");
        let info: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain(
                "<ComicInfo><Title>第一卷</Title><Manga>YesAndRightToLeft</Manga></ComicInfo>"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes),
            )
            .collect();
        let cbz = zip(&[("1.jpg", b"1", false), ("ComicInfo.xml", &info, false)]);
        let p = d.join("f.cbz");
        std::fs::write(&p, &cbz).unwrap();
        assert_eq!(direction(&p), Some(false));
        let (opened, _) = mutate_and_open(&cbz, &p, 1500, 0x5eed_0388, 100);
        assert!(opened > 300, "{opened}");
        let mut rnd = xorshift(0x0388_0386);
        let alphabet = [
            "<", ">", "/", ":", "=", "\"", "'", " ", "Manga", "manga", "image", "img", "src", "第", "页", "\u{0}", "x",
        ];
        for _ in 0..20000 {
            let raw: Vec<u8> =
                (0..rnd(64)).map(|_| [0u8, b'<', 0xff, 0xfe, 0xef, 0xbb, 0xbf, b'M', 0xd8, 0xdc][rnd(10)]).collect();
            let _ = manga_direction(&xml_text(&raw));
            let text: String = (0..rnd(40)).map(|_| alphabet[rnd(alphabet.len())]).collect();
            let _ = manga_direction(&text);
            for (_, t) in tags_at(&text, "image").into_iter().chain(tags_at(&text, "img")) {
                let _ = (attr(t, "xlink:href"), attr(t, "src"));
            }
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// TARs (GNU, pax, and one with a ComicInfo.xml), mutated and cut short.
    #[test]
    fn corrupt_tars_never_panic() {
        let d = tmpdir("tarfuzz");
        let p = d.join("f.cbt");
        let made = crate::tar::tests::tar(&[
            (b"p1.jpg", b"first page", b'0'),
            (b"ComicInfo.xml", b"<ComicInfo><Manga>YesAndRightToLeft</Manga></ComicInfo>", b'0'),
            (b"p2.jpg", &[7u8; 1500], b'0'),
        ]);
        let tdir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/tar");
        let mut total = (0, 0);
        for (k, book) in
            [made, std::fs::read(tdir.join("gnu.cbt")).unwrap(), std::fs::read(tdir.join("pax.cbt")).unwrap()]
                .iter()
                .enumerate()
        {
            let (o, r) = mutate_and_open(book, &p, 1500, 0x9E37_79B9 + k as u32, 0);
            total = (total.0 + o, total.1 + r);
        }
        assert!(total.0 > 500 && total.1 > 500, "mutations too destructive to exercise reads: {total:?}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// 7z books (solid, a block a file, ComicInfo.xml after the pages), mutated and cut short.
    /// Each try's pages go to a folder of its own (the folder is named from what the header
    /// lists, so a mutation of the data alone would otherwise read the pages extracted before).
    #[test]
    fn corrupt_7z_books_never_panic() {
        let d = tmpdir("7zfuzz");
        let sz = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/7z");
        let mut total = (0, 0);
        for (k, f) in ["book.cb7", "nonsolid.cb7", "infolast.cb7"].iter().enumerate() {
            let book = std::fs::read(sz.join(f)).unwrap();
            let mut rnd = xorshift(0x85EB_CA6B + k as u32);
            for i in 0..600 {
                let mut m = book.clone();
                if i % 10 == 0 {
                    m.truncate(rnd(m.len()));
                } else {
                    for _ in 0..1 + rnd(4) {
                        let at = rnd(m.len());
                        m[at] = rnd(256) as u8;
                    }
                }
                let p = d.join(format!("{k}-{i}.cb7"));
                std::fs::write(&p, &m).unwrap();
                let root = d.join(format!("x{k}-{i}"));
                let t = std::time::Instant::now();
                let _ = crate::sevenz::comic_info_in_for_tests(&p, &root);
                if let Ok((b, pages)) = crate::sevenz::open_in(&p, &root) {
                    total.0 += 1;
                    total.1 += pages.iter().filter(|e| b.read(e).is_ok()).count();
                }
                assert!(t.elapsed() < std::time::Duration::from_secs(5), "{f} try {i} took {:?}", t.elapsed());
                let _ = std::fs::remove_file(&p);
                let _ = std::fs::remove_dir_all(&root);
            }
        }
        // The headers carry CRCs, so most mutations of them fail at open; those of the packed
        // data open, and their pages fail their CRC.
        assert!(total.0 > 300, "mutations too destructive to exercise reads: {total:?}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// CBZs with LZMA pages (7-Zip's), mutated and cut short.
    #[test]
    fn corrupt_lzma_cbzs_never_panic() {
        let d = tmpdir("lzmafuzz");
        let p = d.join("f.cbz");
        let zdir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/zip");
        let mut total = (0, 0);
        for (k, f) in ["lzma.cbz", "mixed.cbz"].iter().enumerate() {
            let (o, r) = mutate_and_open(&std::fs::read(zdir.join(f)).unwrap(), &p, 1500, 0xC2B2_AE35 + k as u32, 400);
            total = (total.0 + o, total.1 + r);
        }
        assert!(total.0 > 500 && total.1 > 500, "mutations too destructive to exercise reads: {total:?}");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn directories_and_plain_files() {
        let d = tmpdir("dir");
        for n in ["p10.jpg", "p9.webp", "p1.jpeg", "readme.md", ".hidden.jpg"] {
            std::fs::write(d.join(n), n).unwrap();
        }
        let pages =
            open(&[d.to_string_lossy().into_owned(), d.join("p10.jpg").to_string_lossy().into_owned()]).unwrap();
        let names: Vec<String> = pages.iter().map(Page::name).collect();
        assert_eq!(names, ["p1.jpeg", "p9.webp", "p10.jpg", "p10.jpg"]);
        assert_eq!(pages[1].read().unwrap(), b"p9.webp");
        assert!(open(&[d.join("readme.md").to_string_lossy().into_owned()]).is_ok()); // explicit file: trusted
        let empty = d.join("empty");
        std::fs::create_dir(&empty).unwrap();
        assert!(open(&[empty.to_string_lossy().into_owned()]).unwrap_err().contains("no JPEG"));
        std::fs::write(d.join("x.cbz"), b"not a zip at all, definitely not").unwrap();
        assert!(open(&[d.join("x.cbz").to_string_lossy().into_owned()]).unwrap_err().contains("not a ZIP"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// ComicInfo.xml as tools write it: UTF-8 with a BOM, UTF-16 either way round (with or
    /// without a BOM), the tag or its value in another case, the tag with attributes or a
    /// namespace prefix. Each gives the direction it says; Yes, unknown values and a ComicInfo
    /// with no Manga give none.
    #[test]
    fn comic_info_direction_is_read_whatever_its_encoding_or_case() {
        let utf16 = |s: &str, le: bool, bom: bool| -> Vec<u8> {
            let mut v: Vec<u8> = if bom {
                if le {
                    vec![0xff, 0xfe]
                } else {
                    vec![0xfe, 0xff]
                }
            } else {
                Vec::new()
            };
            for u in s.encode_utf16() {
                v.extend(if le { u.to_le_bytes() } else { u.to_be_bytes() });
            }
            v
        };
        let rtl = r#"<?xml version="1.0" encoding="utf-16"?><ComicInfo><Title>第一卷</Title><Manga>YesAndRightToLeft</Manga></ComicInfo>"#;
        let cases: Vec<(Vec<u8>, Option<bool>)> = vec![
            ([&b"\xef\xbb\xbf"[..], rtl.as_bytes()].concat(), Some(false)),
            (utf16(rtl, true, true), Some(false)),
            (utf16(rtl, false, true), Some(false)),
            (utf16(rtl, true, false), Some(false)),
            (utf16("<ComicInfo><Manga>No</Manga></ComicInfo>", false, false), Some(true)),
            (b"<comicinfo><manga> yesandrighttoleft </manga></comicinfo>".to_vec(), Some(false)),
            (b"<ComicInfo><MANGA>NO</MANGA></ComicInfo>".to_vec(), Some(true)),
            (
                b"<ci:ComicInfo><ci:Manga xml:space=\"preserve\">YesAndRightToLeft</ci:Manga></ci:ComicInfo>".to_vec(),
                Some(false),
            ),
            (b"<ComicInfo><MangaNotes>No</MangaNotes><Manga>Yes</Manga></ComicInfo>".to_vec(), None),
            (b"<ComicInfo><Title>x</Title></ComicInfo>".to_vec(), None),
        ];
        let d = tmpdir("comicinfo");
        for (k, (info, want)) in cases.iter().enumerate() {
            let p = d.join(format!("{k}.cbz"));
            std::fs::write(&p, zip(&[("1.jpg", b"x", false), ("ComicInfo.xml", info, true)])).unwrap();
            assert_eq!(direction(&p), *want, "case {k}");
            let t = d.join(format!("{k}.cbt"));
            std::fs::write(&t, crate::tar::tests::tar(&[(b"1.jpg", b"x", b'0'), (b"ComicInfo.xml", info, b'0')]))
                .unwrap();
            assert_eq!(direction(&t), *want, "tar case {k}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A book's unread picture format, or the books packed in it, is said only when it has no
    /// picture read here, whatever the case of the name or a Windows path, and never for
    /// dotfiles, macOS forks or folders.
    #[test]
    fn why_a_book_is_empty_is_said_only_with_no_readable_picture() {
        assert_eq!(empty_in(["ComicInfo.xml", "a\\b\\1.HEIF", "2.heic"]), Some(Empty::Format("HEIF")));
        assert_eq!(empty_in(["1.jxl", "v1.cbz"]), Some(Empty::Format("JPEG XL")));
        assert_eq!(empty_in(["1.bmp", "2.jpeg"]), None);
        assert_eq!(empty_in(["v1.cbz", "v2.zip", "x/v3.epub", "notes.txt"]), Some(Empty::Books(3)));
        assert_eq!(empty_in(["v1.cbz", "cover.jpg"]), None);
        assert_eq!(empty_in(["__MACOSX/._1.png.avif", ".x.tiff", "._v1.cbz", "d.cbz/", "readme.txt"]), None);
        assert_eq!(empty_in([]), None);
        let d = tmpdir("heic");
        std::fs::write(d.join("1.avif"), b"x").unwrap();
        let e = open(&[d.to_string_lossy().into_owned()]).unwrap_err();
        assert!(e.contains("图片是 AVIF 格式"), "{e}");
        assert_eq!(unreadable(&d), Some(Empty::Format("AVIF").note()));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The Japanese names: 表紙 (the cover) first, 裏表紙 (the back cover) last, as the
    /// English and Chinese ones.
    #[test]
    fn japanese_cover_names_go_first_and_last() {
        let d = tmpdir("hyoshi");
        let names = ["裏表紙.jpg", "002.jpg", "表紙.jpg", "001.jpg"];
        std::fs::write(d.join("b.cbz"), zip(&names.map(|n| (n, n.as_bytes(), false)))).unwrap();
        let pages = open(&[d.join("b.cbz").to_string_lossy().into_owned()]).unwrap();
        let got: Vec<String> = pages.iter().map(|p| String::from_utf8(p.read().unwrap()).unwrap()).collect();
        assert_eq!(got, ["表紙.jpg", "001.jpg", "002.jpg", "裏表紙.jpg"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A page named as the back cover (back, backcover, back cover, 封底, any case) comes last
    /// in its own folder, after the pages, though its name sorts before them (page001.jpg); in
    /// a book of chapter folders it stays at the end of its chapter.
    #[test]
    fn a_page_named_back_cover_comes_last_in_its_folder() {
        let d = tmpdir("backlast");
        let names = ["page2.jpg", "Back Cover.jpg", "page10.jpg", "cover.jpg", "page1.jpg"];
        let want = ["cover.jpg", "page1.jpg", "page2.jpg", "page10.jpg", "Back Cover.jpg"];
        std::fs::write(d.join("b.cbz"), zip(&names.map(|n| (n, n.as_bytes(), false)))).unwrap();
        let folder = d.join("folder");
        std::fs::create_dir(&folder).unwrap();
        for n in names {
            std::fs::write(folder.join(n), n).unwrap();
        }
        for book in [d.join("b.cbz"), folder] {
            let pages = open(&[book.to_string_lossy().into_owned()]).unwrap();
            let got: Vec<String> = pages.iter().map(|p| String::from_utf8(p.read().unwrap()).unwrap()).collect();
            assert_eq!(got, want, "{}", book.display());
        }
        let chapters = ["Ch 2/a.png", "Ch 1/封底.png", "Ch 1/a.png", "Ch 1/backcover.png", "Ch 1/b.png"];
        std::fs::write(d.join("e.cbz"), zip(&chapters.map(|n| (n, n.as_bytes(), false)))).unwrap();
        let pages = open(&[d.join("e.cbz").to_string_lossy().into_owned()]).unwrap();
        let got: Vec<String> = pages.iter().map(|p| String::from_utf8(p.read().unwrap()).unwrap()).collect();
        assert_eq!(got, ["Ch 1/a.png", "Ch 1/b.png", "Ch 1/backcover.png", "Ch 1/封底.png", "Ch 2/a.png"]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// A page named as the cover (cover, front, 封面, any case) comes first in its own folder,
    /// before pages numbered 001 and on, in a folder, a ZIP, a TAR and a 7z alike; in a book of
    /// chapter folders each chapter's cover stays at the head of its chapter. A page whose name
    /// only holds the word (backcover, cover2) keeps its place.
    #[test]
    fn a_page_named_cover_comes_first_in_its_folder() {
        let d = tmpdir("coverfirst");
        let names = ["002.jpg", "001.jpg", "Cover.jpg", "backcover.jpg", "010.jpg"];
        let want = ["Cover.jpg", "001.jpg", "002.jpg", "010.jpg", "backcover.jpg"];
        let folder = d.join("folder");
        std::fs::create_dir(&folder).unwrap();
        for n in names {
            std::fs::write(folder.join(n), n).unwrap();
        }
        std::fs::write(d.join("b.cbz"), zip(&names.map(|n| (n, n.as_bytes(), false)))).unwrap();
        std::fs::write(d.join("c.cbt"), crate::tar::tests::tar(&names.map(|n| (n.as_bytes(), n.as_bytes(), b'0'))))
            .unwrap();
        for book in [folder, d.join("b.cbz"), d.join("c.cbt")] {
            let pages = open(&[book.to_string_lossy().into_owned()]).unwrap();
            let got: Vec<Vec<u8>> = pages.iter().map(|p| p.read().unwrap()).collect();
            assert_eq!(got, want.map(|n| n.as_bytes().to_vec()), "{}", book.display());
        }
        let chapters = ["Ch 2/002.png", "Ch 2/front.png", "Ch 10/001.png", "Ch 10/封面.png", "Ch 2/001.png"];
        std::fs::write(d.join("e.cbz"), zip(&chapters.map(|n| (n, n.as_bytes(), false)))).unwrap();
        let pages = open(&[d.join("e.cbz").to_string_lossy().into_owned()]).unwrap();
        let got: Vec<String> = pages.iter().map(|p| String::from_utf8(p.read().unwrap()).unwrap()).collect();
        assert_eq!(got, ["Ch 2/front.png", "Ch 2/001.png", "Ch 2/002.png", "Ch 10/封面.png", "Ch 10/001.png"]);
        assert_eq!(natural_cmp("x", "y"), std::cmp::Ordering::Less);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// JPEGs saved as .jfif (Windows browsers do) or .jpe are pages, in a folder, a ZIP and a
    /// TAR alike, in natural order with the others.
    #[test]
    fn jfif_and_jpe_pictures_are_pages() {
        let d = tmpdir("jfif");
        let names = ["p1.jfif", "p2.JPE", "p3.jpg", "p10.Jfif"];
        let folder = d.join("folder");
        std::fs::create_dir(&folder).unwrap();
        for n in names {
            std::fs::write(folder.join(n), n).unwrap();
        }
        let z = zip(&names.map(|n| (n, n.as_bytes(), false)));
        std::fs::write(d.join("b.cbz"), z).unwrap();
        let t = crate::tar::tests::tar(&names.map(|n| (n.as_bytes(), n.as_bytes(), b'0')));
        std::fs::write(d.join("c.cbt"), t).unwrap();
        for book in [folder, d.join("b.cbz"), d.join("c.cbt")] {
            let pages = open(&[book.to_string_lossy().into_owned()]).unwrap();
            let got: Vec<Vec<u8>> = pages.iter().map(|p| p.read().unwrap()).collect();
            assert_eq!(got, names.map(|n| n.as_bytes().to_vec()), "{}", book.display());
        }
        assert!(is_image("a/b.jfif") && is_image("x.jpe") && !is_image("x.jfi"));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
