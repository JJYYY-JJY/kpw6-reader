//! A book: the ordered list of page images the reader walks through.
//!
//! Each command-line argument is an image file, a directory of images, or a `.cbz` / `.zip`
//! archive. Directory and archive pages are ordered by natural sort ("p2" before "p10").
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
const MAX_PAGE_BYTES: u64 = 64 << 20;

/// Image types the decoder understands (by extension; the decoder checks the magic bytes).
const IMAGE_EXT: [&str; 4] = ["jpg", "jpeg", "webp", "png"];

#[derive(Clone, Debug)]
pub struct Entry {
    name: String,
    method: u16,
    crc: u32,
    csize: u64,
    usize: u64,
    local_offset: u64,
}

/// One page: cheap to clone and `Send`, so prefetch threads can read it themselves.
#[derive(Clone, Debug)]
pub enum Page {
    File(PathBuf),
    Zip(Arc<PathBuf>, Arc<Entry>),
    Remote(Arc<Remote>),
}

/// Where remote pages come from (the PicACG client); kept behind a trait so this module does not
/// know about HTTP.
pub trait Fetch: Send + Sync {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, String>;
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

/// Cache paths being downloaded right now, and the signal that one finished.
static BUSY: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static DONE: Condvar = Condvar::new();

impl Remote {
    /// Download into the cache unless it is there already (or another thread is downloading it,
    /// in which case wait for that). Returns the bytes when this call downloaded them.
    pub fn ensure_cached(&self) -> Result<Option<Vec<u8>>, String> {
        let mut busy = BUSY.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if self.cache.is_file() {
                return Ok(None);
            }
            if !busy.contains(&self.cache) {
                break;
            }
            busy = DONE.wait(busy).unwrap_or_else(|e| e.into_inner());
        }
        busy.push(self.cache.clone());
        drop(busy);
        let got = self.fetch.fetch(&self.url).and_then(|b| {
            if b.len() as u64 > MAX_PAGE_BYTES {
                return Err(format!("{} bytes is too large", b.len()));
            }
            write_new(&self.cache, &b).map_err(|e| format!("{}: {e}", self.cache.display()))?;
            Ok(b)
        });
        BUSY.lock().unwrap_or_else(|e| e.into_inner()).retain(|p| p != &self.cache);
        DONE.notify_all();
        got.map(Some).map_err(|e| format!("{}: {e}", self.name))
    }

    pub fn read(&self) -> Result<Vec<u8>, String> {
        match self.ensure_cached()? {
            Some(b) => Ok(b),
            None => read_file(&self.cache),
        }
    }
}

/// Write `data` to `path` via a temporary file in the same directory, then rename it into place.
fn write_new(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let base = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{base}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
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
            Page::Remote(r) => r.name.clone(),
        }
    }

    /// Short name for logs.
    pub fn name(&self) -> String {
        match self {
            Page::File(p) => p.file_name().unwrap_or(p.as_os_str()).to_string_lossy().into_owned(),
            Page::Zip(z, e) => format!("{}:{}", z.file_name().unwrap_or(z.as_os_str()).to_string_lossy(), e.name),
            Page::Remote(r) => r.name.clone(),
        }
    }

    /// The page's compressed image bytes.
    pub fn read(&self) -> Result<Vec<u8>, String> {
        match self {
            Page::File(p) => read_file(p),
            Page::Zip(z, e) => read_entry(z, e).map_err(|m| format!("{}: {m}", self.name())),
            Page::Remote(r) => r.read(),
        }
    }
}

/// Pages from every argument, in order.
pub fn open(args: &[String]) -> Result<Vec<Page>, String> {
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
            files.sort_by(|x, y| natural_cmp(&x.to_string_lossy(), &y.to_string_lossy()));
            pages.extend(files.into_iter().map(Page::File));
        } else if has_ext(a, &["cbz", "zip"]) {
            let z = Arc::new(p.to_path_buf());
            let mut entries = read_central_directory(p).map_err(|e| format!("{a}: {e}"))?;
            entries.retain(|e| is_image(&e.name));
            entries.sort_by(|x, y| natural_cmp(&x.name, &y.name));
            pages.extend(entries.into_iter().map(|e| Page::Zip(z.clone(), Arc::new(e))));
        } else {
            pages.push(Page::File(p.to_path_buf()));
        }
        if pages.len() == n0 {
            return Err(format!("{a}: no JPEG, WebP or PNG pages"));
        }
    }
    Ok(pages)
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
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let da = a.iter().take_while(|c| c.is_ascii_digit()).count();
                let db = b.iter().take_while(|c| c.is_ascii_digit()).count();
                let (na, nb) = (trim_zeros(&a[..da]), trim_zeros(&b[..db]));
                // Longer digit string (without leading zeros) is the bigger number.
                let o = na.len().cmp(&nb.len()).then_with(|| na.cmp(nb)).then_with(|| da.cmp(&db));
                if o != Ordering::Equal {
                    return o;
                }
                (a, b) = (&a[da..], &b[db..]);
            }
            (Some(x), Some(y)) => {
                let o = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase()).then(x.cmp(y));
                if o != Ordering::Equal {
                    return o;
                }
                (a, b) = (&a[1..], &b[1..]);
            }
        }
    }
}

fn trim_zeros(d: &[u8]) -> &[u8] {
    let z = d.iter().take_while(|&&c| c == b'0').count();
    &d[z.min(d.len().saturating_sub(1))..]
}

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

/// Entries of a ZIP archive's central directory (no ZIP64: archives over 4 GB / 65535 files).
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
    let (count, cd_size, cd_off) = (u16le(e, 10), u32le(e, 12) as u64, u32le(e, 16) as u64);
    if count == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_off == 0xFFFF_FFFF {
        return Err("ZIP64 archives are not supported".into());
    }
    if cd_off + cd_size > len || cd_size > 64 << 20 {
        return Err("corrupt ZIP (central directory out of range)".into());
    }
    let mut cd = vec![0; cd_size as usize];
    f.read_exact_at(&mut cd, cd_off).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(count as usize);
    let mut p = 0usize;
    for _ in 0..count {
        if p + 46 > cd.len() || u32le(&cd, p) != 0x0201_4b50 {
            return Err("corrupt ZIP (bad central directory entry)".into());
        }
        let (flags, method) = (u16le(&cd, p + 8), u16le(&cd, p + 10));
        let (nlen, xlen, clen) = (u16le(&cd, p + 28) as usize, u16le(&cd, p + 30) as usize, u16le(&cd, p + 32) as usize);
        if p + 46 + nlen + xlen + clen > cd.len() {
            return Err("corrupt ZIP (entry runs past the central directory)".into());
        }
        let name = String::from_utf8_lossy(&cd[p + 46..p + 46 + nlen]).into_owned();
        let e = Entry {
            name,
            method,
            crc: u32le(&cd, p + 16),
            csize: u32le(&cd, p + 20) as u64,
            usize: u32le(&cd, p + 24) as u64,
            local_offset: u32le(&cd, p + 42) as u64,
        };
        p += 46 + nlen + xlen + clen;
        if e.name.ends_with('/') {
            continue;
        }
        if flags & 1 != 0 {
            eprintln!("{}: {}: encrypted, skipped", path.display(), e.name);
            continue;
        }
        if e.csize == 0xFFFF_FFFF || e.usize == 0xFFFF_FFFF || e.local_offset == 0xFFFF_FFFF {
            return Err(format!("{}: ZIP64 entries are not supported", e.name));
        }
        out.push(e);
    }
    Ok(out)
}

fn read_entry(path: &Path, e: &Entry) -> Result<Vec<u8>, String> {
    if e.usize > MAX_PAGE_BYTES || e.csize > MAX_PAGE_BYTES {
        return Err(format!("{} bytes is too large", e.usize.max(e.csize)));
    }
    let f = File::open(path).map_err(|e| e.to_string())?;
    let mut lh = [0u8; 30];
    f.read_exact_at(&mut lh, e.local_offset).map_err(|e| e.to_string())?;
    if u32le(&lh, 0) != 0x0403_4b50 {
        return Err("corrupt ZIP (bad local header)".into());
    }
    // The local header's name/extra lengths can differ from the central directory's.
    let data_off = e.local_offset + 30 + u16le(&lh, 26) as u64 + u16le(&lh, 28) as u64;
    let mut comp = vec![0; e.csize as usize];
    f.read_exact_at(&mut comp, data_off).map_err(|e| e.to_string())?;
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
        m => return Err(format!("compression method {m} is not supported (only stored and deflate)")),
    };
    if crc32(&data) != e.crc {
        return Err("CRC mismatch (corrupt archive)".into());
    }
    Ok(data)
}

unsafe extern "C" {
    fn kpw6_crc32(crc: u32, p: *const u8, n: usize) -> u32;
}

/// CRC-32 (IEEE, as used by ZIP); hardware crc32 instructions on the A53 (src/img/simd.c).
fn crc32(data: &[u8]) -> u32 {
    // SAFETY: reads exactly data.len() bytes from data.
    unsafe { kpw6_crc32(0, data.as_ptr(), data.len()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order() {
        let mut v = vec!["p10.jpg", "p2.jpg", "P1.jpg", "p02.jpg", "a/p1.jpg", "p1.jpg", "cover.jpg", "p1a.jpg"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["a/p1.jpg", "cover.jpg", "P1.jpg", "p1.jpg", "p1a.jpg", "p2.jpg", "p02.jpg", "p10.jpg"]);
        assert_eq!(natural_cmp("x0", "x00"), Ordering::Less);
        assert_eq!(natural_cmp("x099", "x100"), Ordering::Less);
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
    fn zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let (mut out, mut cd) = (Vec::new(), Vec::new());
        for &(name, data, deflate) in entries {
            let comp = if deflate { miniz_oxide::deflate::compress_to_vec(data, 6) } else { data.to_vec() };
            let off = out.len() as u32;
            let method: u16 = if deflate { 8 } else { 0 };
            let mut h = Vec::new();
            h.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            h.extend_from_slice(&[20, 0, 0, 0]);
            h.extend_from_slice(&method.to_le_bytes());
            h.extend_from_slice(&[0; 4]);
            h.extend_from_slice(&crc32(data).to_le_bytes());
            h.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            h.extend_from_slice(&(data.len() as u32).to_le_bytes());
            h.extend_from_slice(&(name.len() as u16).to_le_bytes());
            h.extend_from_slice(&3u16.to_le_bytes()); // 3 bytes of local extra, absent from the CD
            out.extend_from_slice(&h);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&[0xAA; 3]);
            out.extend_from_slice(&comp);
            let mut c = Vec::new();
            c.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
            c.extend_from_slice(&[20, 0, 20, 0, 0, 0]);
            c.extend_from_slice(&method.to_le_bytes());
            c.extend_from_slice(&[0; 4]);
            c.extend_from_slice(&crc32(data).to_le_bytes());
            c.extend_from_slice(&(comp.len() as u32).to_le_bytes());
            c.extend_from_slice(&(data.len() as u32).to_le_bytes());
            c.extend_from_slice(&(name.len() as u16).to_le_bytes());
            c.extend_from_slice(&[0; 12]);
            c.extend_from_slice(&off.to_le_bytes());
            c.extend_from_slice(name.as_bytes());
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

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kpw6-book-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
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

    #[test]
    fn directories_and_plain_files() {
        let d = tmpdir("dir");
        for n in ["p10.jpg", "p9.webp", "p1.jpeg", "readme.md", ".hidden.jpg"] {
            std::fs::write(d.join(n), n).unwrap();
        }
        let pages = open(&[d.to_string_lossy().into_owned(), d.join("p10.jpg").to_string_lossy().into_owned()]).unwrap();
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
}
