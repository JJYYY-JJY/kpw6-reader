//! 7-Zip books (CB7, or any 7z whatever its name).
//!
//! 7-Zip usually compresses a book's files together in one "solid" block: page N can only be had
//! by decoding every file before it in the block. So the first time a page is read, a thread
//! decodes its block from the start and writes each page it passes into a folder of its own under
//! the data directory (`7z/<id>`, the id from what the book is made of, so it survives a move or
//! rename); whoever reads a page after that reads that file, as fast as a CBZ's. The thread goes
//! on to the end of the block while the book is open (it stops when nobody holds the book's pages
//! any more, or when the reader wants a page of another block and none of this one), decoding at
//! low priority.
//!
//! Limits, as for a ZIP (#109, #111): the header and what it lists may take 16 MiB, like a ZIP's
//! central directory, and list at most `MAX_ENTRIES` files; the decoder's dictionary may take
//! `MAX_DICT` (7-Zip's Maximum level; Ultra, at 64 MiB, is refused) and only one block is decoded at a time in the
//! whole app; a block whose other files before its last page add up to more than `MAX_SKIPPED`
//! is refused before anything is decoded (a few KB of 7z can say "300 MB of zeros, then a page").
//! A book that breaks one of these opens nowhere and says why, with what to do instead (repack it
//! as a CBZ), as every 7z did before.
//!
//! The extracted pages count as read pages: past the reading-cache limit chosen in 设置 (by
//! itself, beside the chapters read online), the folders of the books read longest ago go first,
//! never the one being read; at start (`sweep`) and before a block is decoded. Each folder notes
//! the file it came from (`SOURCE`): at start, one whose book is gone, moved without being read
//! since, or replaced by another version (its size or time changed) is deleted. A page found
//! there is checked against the size and CRC the archive lists, so a file cut short by a power
//! cut is decoded again rather than shown.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};

use sevenz_rust2::{Archive, BlockDecoder, EncoderMethod, Error, Password};

/// The header and the file list it holds (KiB), as a ZIP's central directory (book.rs).
const HEADER_LIMIT_KB: usize = 16 << 10;
/// Largest decoder dictionary (LZMA, LZMA2) a book may need: 7-Zip's level 7 (Maximum) uses
/// 32 MiB, its default 16 MiB. The decoder's window grows by doubling, so decoding takes about
/// twice this at its peak (armv7, `kpw6 bench`: +34 MB for 16 MiB, +66 MB for 32 MiB, +134 MB
/// for 64 MiB over the same pages in a CBZ); 64 MiB (level 9, Ultra) would leave too little of
/// the ~370 MB free next to the page decodes.
pub(crate) const MAX_DICT: u64 = 32 << 20;
/// Most files one archive may list.
const MAX_ENTRIES: usize = 100_000;
/// Most bytes of other files a block may make us decode before its last page.
const MAX_SKIPPED: u64 = 256 << 20;
/// ComicInfo.xml (the book's reading direction) is read when at most this much comes before it
/// in its block, or the extraction passes it within this much after the last page.
const INFO_REACH: u64 = 16 << 20;
/// Largest ComicInfo.xml read (as for a ZIP's, book::direction).
const MAX_INFO: u64 = 4 << 20;
/// In a book's folder: the file it came from (process id, size, modification time in
/// nanoseconds and path, tab-separated), written each time a block is decoded.
const SOURCE: &str = "source";

/// What the extracted pages of books not being read may take in all (0: no limit): the
/// reading-cache limit chosen in 设置.
fn keep_bytes() -> u64 {
    let dir = crate::pica_cli::data_dir();
    crate::pica_cli::CACHE_LIMITS[crate::pica_cli::cache_limit(&dir)].2
}

/// One page of a 7z book.
#[derive(Debug)]
pub struct Entry {
    pub name: String,
    /// Its index in the archive's file list (also its file name in the book's folder).
    file: usize,
    block: usize,
    pub crc: u32,
    pub size: u64,
}

/// An open 7z book: its parsed header, and who is decoding which block.
pub struct Book {
    path: PathBuf,
    /// Where its pages are extracted.
    dir: PathBuf,
    archive: Archive,
    state: Mutex<State>,
    cond: Condvar,
    /// Its folder's time was set to now (once, at the first page read).
    touched: std::sync::atomic::AtomicBool,
    /// Its ComicInfo.xml (the index in the file list), if it has one small enough to read.
    info: Option<usize>,
}

impl std::fmt::Debug for Book {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Book").field("path", &self.path).finish()
    }
}

#[derive(Default)]
struct State {
    /// The block a thread is decoding now.
    running: Option<usize>,
    /// Blocks that failed, and why.
    failed: HashMap<usize, String>,
    /// Blocks decoded to their last page since the book was opened.
    done: Vec<usize>,
    /// Readers waiting, by the block of the page each waits for.
    waiting: HashMap<usize, usize>,
    /// Blocks decoded (tests).
    #[cfg(test)]
    decodes: usize,
}

/// The folders of the books open now (one entry per open book): never trimmed or cleared.
static IN_USE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn in_use(dir: &Path) -> bool {
    IN_USE.lock().unwrap_or_else(|p| p.into_inner()).iter().any(|d| d == dir)
}

impl Drop for Book {
    fn drop(&mut self) {
        let mut open = IN_USE.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(k) = open.iter().position(|d| *d == self.dir) {
            open.swap_remove(k);
        }
    }
}

/// Only one block in the whole app is decoded at a time (each holds a dictionary of up to
/// `MAX_DICT`).
static DECODING: Mutex<()> = Mutex::new(());

/// Where extracted pages go.
fn root() -> PathBuf {
    #[cfg(test)]
    return std::env::temp_dir().join(format!("kpw6-7z-{}", std::process::id()));
    #[cfg(not(test))]
    root_in(&crate::pica_cli::data_dir())
}

/// The folder extracted books go in, for the data directory `data`.
pub fn root_in(data: &Path) -> PathBuf {
    data.join("7z")
}

const REPACK: &str = "在电脑上解压后打包成 ZIP，扩展名改成 .cbz";

/// How the note for pictures packed in a way not read here starts, for the shelf to tell it.
pub(crate) const METHOD_NOTE_START: &str = "7z 里的图片用 ";

/// A 7z that could not be made sense of (cut short, not 7z after all, or damaged), and what to
/// do.
pub fn broken_note() -> String {
    format!("7z 文件不完整或者坏了（可能没拷完）：在电脑上重新拷一次，或者{REPACK}")
}

fn method_name(id: &[u8]) -> String {
    EncoderMethod::by_id(id).map_or_else(|| format!("{id:02x?}"), |m| m.name().to_string())
}

/// Why a 7z cannot be read here, in plain words with what to do.
fn note(e: &Error) -> String {
    match e {
        Error::PasswordRequired | Error::MaybeBadPassword(_) => crate::book::LOCKED_NOTE.to_string(),
        Error::UnsupportedCompressionMethod(m) if m.contains("AES") => crate::book::LOCKED_NOTE.to_string(),
        Error::UnsupportedCompressionMethod(m) => format!("{METHOD_NOTE_START}{m} 压缩，这里读不了：{REPACK}"),
        Error::MaxMemLimited { actaul_kb, .. } => memory_note(*actaul_kb as u64 * 1024),
        _ => broken_note(),
    }
}

fn memory_note(bytes: u64) -> String {
    format!(
        "这个 7z 压缩时用了 {} 的字典，Kindle 上解压最多支持 {}：{REPACK}，或者压缩时字典选小一点",
        crate::pica_cli::human_bytes(bytes),
        crate::pica_cli::human_bytes(MAX_DICT)
    )
}

/// The dictionary a block's decoders need, or why it cannot be decoded here.
fn block_needs(archive: &Archive, block: usize) -> Result<u64, String> {
    let mut dict = 0u64;
    for c in &archive.blocks[block].coders {
        let id = c.encoder_method_id();
        let p = c.properties();
        dict = dict.max(match id {
            _ if id == EncoderMethod::ID_LZMA2 => match p.first() {
                Some(&b) if b < 40 => (2 | (b as u64 & 1)) << (b / 2 + 11),
                Some(40) => u32::MAX as u64,
                _ => return Err(broken_note()),
            },
            _ if id == EncoderMethod::ID_LZMA => match p.get(1..5) {
                Some(d) => u32::from_le_bytes(d.try_into().unwrap()) as u64,
                None => return Err(broken_note()),
            },
            _ if id == EncoderMethod::ID_COPY
                || id == EncoderMethod::ID_DELTA
                || id == EncoderMethod::ID_BCJ_X86
                || id == EncoderMethod::ID_BCJ_ARM
                || id == EncoderMethod::ID_BCJ_ARM64
                || id == EncoderMethod::ID_BCJ_ARM_THUMB
                || id == EncoderMethod::ID_BCJ_PPC
                || id == EncoderMethod::ID_BCJ_IA64
                || id == EncoderMethod::ID_BCJ_SPARC
                || id == EncoderMethod::ID_BCJ_RISCV =>
            {
                0
            }
            _ if id == EncoderMethod::ID_AES256_SHA256 => return Err(crate::book::LOCKED_NOTE.to_string()),
            _ => return Err(format!("{METHOD_NOTE_START}{} 压缩，这里读不了：{REPACK}", method_name(id))),
        });
    }
    if dict > MAX_DICT {
        return Err(memory_note(dict));
    }
    Ok(dict)
}

/// Is `head` (a file's first bytes) a 7z?
pub fn is_7z(head: &[u8]) -> bool {
    head.starts_with(b"7z\xbc\xaf\x27\x1c")
}

/// The book at `path`: its header read (nothing decoded), its pages in natural order, or why it
/// cannot be read here (a note in plain words).
pub fn open(path: &Path) -> Result<(Arc<Book>, Vec<Entry>), String> {
    open_in(path, &root())
}

/// The names of the files in the 7z at `path` (its header read, nothing decoded).
pub fn names(path: &Path) -> Result<Vec<String>, String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let archive = Archive::read_with_memory_limit(&mut f, &Password::empty(), HEADER_LIMIT_KB).map_err(|e| note(&e))?;
    Ok(archive.files.iter().filter(|e| !e.is_directory).map(|e| e.name.clone()).collect())
}

pub(crate) fn open_in(path: &Path, root: &Path) -> Result<(Arc<Book>, Vec<Entry>), String> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let archive = Archive::read_with_memory_limit(&mut f, &Password::empty(), HEADER_LIMIT_KB).map_err(|e| note(&e))?;
    if archive.files.len() > MAX_ENTRIES {
        return Err(format!("7z 里的文件太多（{} 个，最多 {MAX_ENTRIES} 个）：{REPACK}", archive.files.len()));
    }
    let mut pages: Vec<Entry> = Vec::new();
    for (i, e) in archive.files.iter().enumerate() {
        let name = e.name.replace('\\', "/");
        if e.is_directory || e.is_anti_item || !crate::book::is_image(&name) {
            continue;
        }
        let Some(block) = archive.stream_map.file_block_index[i] else { continue };
        pages.push(Entry { name, file: i, block, crc: e.crc as u32, size: e.size });
    }
    if pages.is_empty() {
        let names = archive.files.iter().filter(|e| !e.is_directory).map(|e| e.name.as_str());
        if let Some(why) = crate::book::empty_in(names) {
            return Err(why.note());
        }
    }
    pages.sort_by(|x, y| crate::book::page_cmp(&x.name, &y.name));
    // Every block that holds a page: decodable here, and not a bomb.
    let mut last: HashMap<usize, usize> = HashMap::new();
    for p in &pages {
        let l = last.entry(p.block).or_insert(p.file);
        *l = (*l).max(p.file);
    }
    let is_page: std::collections::HashSet<usize> = pages.iter().map(|p| p.file).collect();
    for (&block, &last_page) in &last {
        block_needs(&archive, block)?;
        let first = archive.stream_map.block_first_file_index[block];
        let skipped: u64 = (first..last_page).filter(|&i| !is_page.contains(&i)).map(|i| archive.files[i].size).sum();
        if skipped > MAX_SKIPPED {
            return Err(format!(
                "7z 里图片前面还有 {} 别的文件要先解出来，太多了：{REPACK}",
                crate::pica_cli::human_bytes(skipped)
            ));
        }
    }
    let dir = root.join(id(&pages));
    let info = archive.files.iter().enumerate().position(|(i, f)| {
        !f.is_directory
            && f.size <= MAX_INFO
            && archive.stream_map.file_block_index[i].is_some()
            && f.name.rsplit(['/', '\\']).next().is_some_and(|b| b.eq_ignore_ascii_case("ComicInfo.xml"))
    });
    IN_USE.lock().unwrap_or_else(|p| p.into_inner()).push(dir.clone());
    let book = Arc::new(Book {
        path: path.to_path_buf(),
        dir,
        archive,
        state: Mutex::default(),
        cond: Condvar::new(),
        touched: Default::default(),
        info,
    });
    Ok((book, pages))
}

/// The folder name for a book's pages: what it is made of (names, checksums, sizes).
fn id(pages: &[Entry]) -> String {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for p in pages {
        for &x in p.name.as_bytes().iter().chain(&p.crc.to_le_bytes()).chain(&p.size.to_le_bytes()).chain(b"\0") {
            h = (h ^ x as u64).wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("{}-{h:016x}", pages.len())
}

impl Book {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Where its pages are extracted.
    #[cfg(test)]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn page_path(&self, e: &Entry) -> PathBuf {
        self.dir.join(e.file.to_string())
    }

    /// The page already extracted, whole: its size and CRC as the archive lists them.
    fn extracted(&self, e: &Entry) -> Option<Vec<u8>> {
        let b = std::fs::read(self.page_path(e)).ok()?;
        (b.len() as u64 == e.size && (!self.archive.files[e.file].has_crc || crate::book::crc32(&b) == e.crc))
            .then_some(b)
    }

    /// The page's bytes: from the book's folder, or decoded there first (by a thread that goes on
    /// through the rest of its block while the book is open).
    pub fn read(self: &Arc<Self>, e: &Entry) -> Result<Vec<u8>, String> {
        if e.size > crate::book::MAX_PAGE_BYTES {
            return Err(format!("{} bytes is too large", e.size));
        }
        if !self.touched.swap(true, std::sync::atomic::Ordering::Relaxed) {
            // Read now: the trims keep the books read last.
            let _ = File::open(&self.dir).and_then(|d| d.set_modified(std::time::SystemTime::now()));
        }
        let mut started = false;
        let mut st = self.state.lock().unwrap();
        loop {
            if let Some(b) = self.extracted(e) {
                return Ok(b);
            }
            if let Some(why) = st.failed.get(&e.block) {
                return Err(why.clone());
            }
            if st.running.is_none() {
                if started && st.done.contains(&e.block) {
                    return Err(broken_note());
                }
                st.running = Some(e.block);
                started = true;
                let book = self.clone();
                let block = e.block;
                std::thread::spawn(move || book.extract(block));
            }
            *st.waiting.entry(e.block).or_default() += 1;
            st = self.cond.wait_timeout(st, std::time::Duration::from_millis(500)).unwrap().0;
            let w = st.waiting.get_mut(&e.block).unwrap();
            *w -= 1;
            if *w == 0 {
                st.waiting.remove(&e.block);
            }
        }
    }

    /// Keep going through `block`: somebody holds the book's pages besides this thread, and
    /// nobody is waiting for a page of another block while none waits for one of this.
    fn keep_going(self: &Arc<Self>, block: usize) -> bool {
        if Arc::strong_count(self) <= 1 {
            return false;
        }
        let st = self.state.lock().unwrap();
        st.waiting.contains_key(&block) || st.waiting.is_empty()
    }

    /// Decode `block` from its start, writing each page of it that is not extracted yet.
    fn extract(self: Arc<Self>, block: usize) {
        let r = {
            let _one = DECODING.lock().unwrap_or_else(|p| p.into_inner());
            // SAFETY: setpriority on this thread only (0: the caller); no pointers.
            unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) };
            self.decode(block)
        };
        let mut st = self.state.lock().unwrap();
        st.running = None;
        match r {
            Ok(true) => st.done.push(block),
            Ok(false) => {}
            Err(why) => {
                elog!("{}: {why}", self.path.display());
                st.failed.insert(block, why);
            }
        }
        #[cfg(test)]
        {
            st.decodes += 1;
        }
        drop(st);
        self.cond.notify_all();
    }

    /// Ok(true) when it got to the block's last page, Ok(false) when it stopped before.
    fn decode(self: &Arc<Self>, block: usize) -> Result<bool, String> {
        let a = &self.archive;
        let first = a.stream_map.block_first_file_index[block];
        let is_page = |i: usize| {
            let f = &a.files[i];
            !f.is_directory && crate::book::is_image(&f.name.replace('\\', "/"))
        };
        let Some(mut last_page) =
            (first..a.files.len()).rfind(|&i| a.stream_map.file_block_index[i] == Some(block) && is_page(i))
        else {
            return Ok(true);
        };
        // ComicInfo.xml too, when it is in this block not far past the last page (7-Zip often
        // puts it there: "001.jpg" sorts before it).
        let info = self.info.filter(|&i| {
            a.stream_map.file_block_index[i] == Some(block)
                && (i < last_page || (last_page + 1..i).map(|j| a.files[j].size).sum::<u64>() <= INFO_REACH)
        });
        if let Some(i) = info {
            last_page = last_page.max(i);
        }
        let todo: std::collections::HashSet<usize> = (first..=last_page)
            .filter(|&i| (is_page(i) || Some(i) == info) && a.stream_map.file_block_index[i] == Some(block))
            .filter(|&i| {
                let f = &a.files[i];
                let e = Entry { name: String::new(), file: i, block, crc: f.crc as u32, size: f.size };
                self.extracted(&e).is_none()
            })
            .collect();
        if todo.is_empty() {
            return Ok(true);
        }
        let needed: u64 = todo.iter().map(|&i| a.files[i].size).sum();
        let unwritable = |e: std::io::Error| self.write_note(&e, needed);
        std::fs::create_dir_all(&self.dir).map_err(unwritable)?;
        if let Some(line) = source_line(&self.path) {
            write_page(&self.dir.join(SOURCE), line.as_bytes()).map_err(unwritable)?;
        }
        let _ = File::open(&self.dir).and_then(|d| d.set_modified(std::time::SystemTime::now()));
        trim(self.dir.parent().unwrap_or(Path::new(".")), Some(&self.dir), needed, keep_bytes());
        if let Some(free) = crate::pica_cli::free_bytes(&self.dir) {
            if free < needed + crate::pica_cli::MIN_FREE {
                return Err(full_note(needed, free));
            }
        }
        let dict = block_needs(a, block)?;
        let limit_kb = (dict / 1024 + 1024) as usize;
        let mut f = File::open(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))?;
        let mut i = first;
        let mut reached = false;
        let mut failed: Option<String> = None;
        let r = BlockDecoder::new_with_memory_limit(1, limit_kb, block, a, &Password::empty(), &mut f)
            .for_each_entries(&mut |entry, data| {
                let at = i;
                i += 1;
                if at > last_page {
                    reached = true;
                    return Ok(false);
                }
                if todo.contains(&at) {
                    let mut b = Vec::with_capacity(entry.size.min(crate::book::MAX_PAGE_BYTES) as usize);
                    std::io::Read::read_to_end(
                        &mut std::io::Read::take(&mut *data, crate::book::MAX_PAGE_BYTES + 1),
                        &mut b,
                    )
                    .map_err(|e| Error::Io(e, "page".into()))?;
                    if b.len() as u64 != entry.size {
                        return Err(Error::Other("page size does not match the header".into()));
                    }
                    if let Err(e) = write_page(&self.dir.join(at.to_string()), &b) {
                        failed = Some(self.write_note(&e, needed));
                        return Ok(false);
                    }
                    self.cond.notify_all();
                }
                if at == last_page {
                    reached = true;
                    return Ok(false);
                }
                Ok(self.keep_going(block))
            });
        if let Some(why) = failed {
            return Err(why);
        }
        r.map_err(|e| note(&e))?;
        Ok(reached || i > last_page)
    }

    /// A write into the book's folder failed: in plain words when the storage is full or cannot
    /// be written, as the downloads say it (the error itself goes to the log).
    fn write_note(&self, e: &std::io::Error, needed: u64) -> String {
        elog!("{}: {e}", self.dir.display());
        match e.raw_os_error() {
            Some(28 | 122) => full_note(needed, crate::pica_cli::free_bytes(&self.dir).unwrap_or(0)),
            Some(30 | 5) => {
                "Kindle 的存储现在写不进去（可能接着电脑，或者出了错），这本 7z 的图片解不出来：拔掉电脑后再打开".into()
            }
            _ => format!("{}: {e}", self.dir.display()),
        }
    }

    /// Blocks decoded, once no thread is decoding (tests).
    #[cfg(test)]
    fn decodes(&self) -> usize {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            let st = self.state.lock().unwrap();
            if st.running.is_none() {
                return st.decodes;
            }
            drop(st);
            assert!(std::time::Instant::now() < deadline, "still decoding");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

/// Not enough room to extract `needed` bytes of pages, with `free` left, and what to do.
fn full_note(needed: u64, free: u64) -> String {
    format!(
        "Kindle 剩余空间不够：读 7z 要先把图片解出来（约 {}），现在只剩 {}。可以在主页“已下载”里删掉不看的漫画，最上面一行是 7z 解出来的图片",
        crate::pica_cli::human_bytes(needed),
        crate::pica_cli::human_bytes(free)
    )
}

/// The text of the book's ComicInfo.xml: from its folder (the extraction writes it there), or
/// decoded now when at most `reach` bytes come before it in its block. None when it has none,
/// or reading it would take decoding more than that.
pub fn comic_info(path: &Path) -> Option<String> {
    comic_info_in(path, &root(), INFO_REACH)
}

/// [`comic_info`] with the book's pages in `root` (tests of other modules).
#[cfg(test)]
pub(crate) fn comic_info_in_for_tests(path: &Path, root: &Path) -> Option<String> {
    comic_info_in(path, root, INFO_REACH)
}

fn comic_info_in(path: &Path, root: &Path, reach: u64) -> Option<String> {
    let (book, _) = open_in(path, root).ok()?;
    let i = book.info?;
    let a = &book.archive;
    let f = &a.files[i];
    let block = a.stream_map.file_block_index[i]?;
    let e = Entry { name: String::new(), file: i, block, crc: f.crc as u32, size: f.size };
    let text = |b: Vec<u8>| crate::book::xml_text(&b);
    if let Some(b) = book.extracted(&e) {
        return Some(text(b));
    }
    let first = a.stream_map.block_first_file_index[block];
    if (first..i).map(|j| a.files[j].size).sum::<u64>() > reach {
        return None;
    }
    let dict = block_needs(a, block).ok()?;
    let _one = DECODING.lock().unwrap_or_else(|p| p.into_inner());
    let mut src = File::open(path).ok()?;
    let (mut at, mut got) = (first, None);
    BlockDecoder::new_with_memory_limit(1, (dict / 1024 + 1024) as usize, block, a, &Password::empty(), &mut src)
        .for_each_entries(&mut |_, data| {
            let here = at;
            at += 1;
            if here < i {
                return Ok(true);
            }
            let mut b = Vec::new();
            std::io::Read::read_to_end(&mut std::io::Read::take(&mut *data, MAX_INFO + 1), &mut b)
                .map_err(|e| Error::Io(e, "ComicInfo.xml".into()))?;
            got = Some(b);
            Ok(false)
        })
        .ok()?;
    got.filter(|b| b.len() as u64 == f.size).map(text)
}

/// Write a page under its name, whole or not at all (a temporary name, then renamed). Not
/// synced: a page cut short by a power cut fails its size or CRC check and is decoded again.
fn write_page(path: &Path, b: &[u8]) -> std::io::Result<()> {
    #[cfg(test)]
    if crate::atomic::READ_ONLY.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|d| path.starts_with(d)) {
        return Err(std::io::Error::from_raw_os_error(30));
    }
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = path.with_file_name(format!(".{name}.{n}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, b)?;
    std::fs::rename(&tmp, path)
}

/// `SOURCE` for the book at `path` now (this process's id, its size and time, the path).
fn source_line(path: &Path) -> Option<String> {
    let m = std::fs::metadata(path).ok()?;
    let at = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
    Some(format!("{}\t{}\t{at}\t{}", std::process::id(), m.len(), path.to_string_lossy()))
}

/// The folder (a book's, under `root`) was written by this process, or its book is still where
/// it notes, as it was: same size and time.
fn source_holds(dir: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(dir.join(SOURCE)) else { return false };
    let mut f = text.splitn(4, '\t');
    let (Some(pid), Some(len), Some(at), Some(path)) = (f.next(), f.next(), f.next(), f.next()) else { return false };
    if pid.parse() == Ok(std::process::id()) {
        return true;
    }
    source_line(Path::new(path))
        .is_some_and(|now| now.split_once('\t').map(|n| n.1) == Some(&format!("{len}\t{at}\t{path}")[..]))
}

/// At start: delete the folders under `root` whose book is gone or changed (or that note none),
/// clean what an interrupted write left in the others, and keep them within `max` (0: no
/// limit). Folders deleted and bytes freed.
pub fn sweep(root: &Path, max: u64) -> (usize, u64) {
    let Ok(rd) = std::fs::read_dir(root) else { return (0, 0) };
    let (mut n, mut freed) = (0, 0);
    for e in rd.flatten() {
        let dir = e.path();
        if !e.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if source_holds(&dir) {
            crate::pica_cli::clean_stale_tmp(&dir);
        } else {
            let size = crate::pica_cli::dir_bytes(&dir);
            if std::fs::remove_dir_all(&dir).is_ok() {
                (n, freed) = (n + 1, freed + size);
            }
        }
    }
    let (m, f) = trim(root, None, 0, max);
    (n + m, freed + f)
}

/// Extracted books under `root`, and the space they take.
pub fn usage(root: &Path) -> (usize, u64) {
    let Ok(rd) = std::fs::read_dir(root) else { return (0, 0) };
    rd.flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .fold((0, 0), |(n, b), e| (n + 1, b + crate::pica_cli::dir_bytes(&e.path())))
}

/// Delete every extracted book under `root` but those open now (已下载's 删除). Their books
/// decode again when read. Folders deleted and bytes freed.
pub fn clear(root: &Path) -> (usize, u64) {
    let Ok(rd) = std::fs::read_dir(root) else { return (0, 0) };
    let (mut n, mut freed) = (0, 0);
    for e in rd.flatten() {
        let dir = e.path();
        if !e.file_type().is_ok_and(|t| t.is_dir()) || in_use(&dir) {
            continue;
        }
        let size = crate::pica_cli::dir_bytes(&dir);
        if std::fs::remove_dir_all(&dir).is_ok() {
            (n, freed) = (n + 1, freed + size);
        }
    }
    (n, freed)
}

/// Keep the extracted books under `root` other than `ours` within `max` (0: no limit) once
/// `needed` more is written: the books read longest ago go first. Folders deleted and bytes
/// freed.
fn trim(root: &Path, ours: Option<&Path>, needed: u64, max: u64) -> (usize, u64) {
    if max == 0 {
        return (0, 0);
    }
    let Ok(rd) = std::fs::read_dir(root) else { return (0, 0) };
    let mut books: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
        .flatten()
        .filter(|e| Some(e.path().as_path()) != ours && !in_use(&e.path()) && e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| {
            let at = e.metadata().ok()?.modified().ok()?;
            Some((crate::pica_cli::used_at(at), crate::pica_cli::dir_bytes(&e.path()), e.path()))
        })
        .collect();
    let mut total: u64 = books.iter().map(|b| b.1).sum::<u64>() + needed;
    books.sort();
    let (mut n, mut freed) = (0, 0);
    for (_, size, path) in books {
        if total <= max {
            break;
        }
        if std::fs::remove_dir_all(&path).is_ok() {
            (total, n, freed) = (total - size, n + 1, freed + size);
        }
    }
    (n, freed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/7z").join(name)
    }

    fn jpeg(name: &str) -> Vec<u8> {
        std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/jpeg").join(name)).unwrap()
    }

    /// A fresh folder for a test's extracted pages.
    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kpw6-7zt-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn a_solid_book_reads_in_natural_order_and_decodes_its_block_once() {
        let root = scratch("solid");
        let (book, pages) = open_in(&fixture("book.cb7"), &root).unwrap();
        let names: Vec<&str> = pages.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["p1.jpg", "p2.jpg", "p10.jpg"]);
        assert_eq!(book.read(&pages[0]).unwrap(), jpeg("gray.jpg"));
        assert_eq!(book.read(&pages[1]).unwrap(), jpeg("rgb.jpg"));
        assert_eq!(book.read(&pages[2]).unwrap(), jpeg("huff.jpg"));
        assert_eq!(book.decodes(), 1, "one pass through the block for all three pages");
        // Opened again (the reader comes back to it): read from the folder, nothing decoded.
        let (again, pages) = open_in(&fixture("book.cb7"), &root).unwrap();
        assert_eq!(again.read(&pages[2]).unwrap(), jpeg("huff.jpg"));
        assert_eq!(again.decodes(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_page_cut_short_in_the_folder_is_decoded_again() {
        let root = scratch("cut");
        let (book, pages) = open_in(&fixture("book.cb7"), &root).unwrap();
        book.read(&pages[1]).unwrap();
        let p = book.page_path(&pages[1]);
        let b = std::fs::read(&p).unwrap();
        std::fs::write(&p, &b[..b.len() / 2]).unwrap();
        let (again, pages) = open_in(&fixture("book.cb7"), &root).unwrap();
        assert_eq!(again.read(&pages[1]).unwrap(), jpeg("rgb.jpg"));
        assert_eq!(again.decodes(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_book_of_one_block_a_page_reads_each_page_alone() {
        let root = scratch("nonsolid");
        let (book, pages) = open_in(&fixture("nonsolid.cb7"), &root).unwrap();
        assert_eq!(book.read(&pages[2]).unwrap(), jpeg("huff.jpg"));
        assert_eq!(book.read(&pages[0]).unwrap(), jpeg("gray.jpg"));
        assert_eq!(book.decodes(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn decoding_stops_when_the_book_is_closed_or_another_block_is_wanted() {
        let root = scratch("stop");
        let (book, pages) = open_in(&fixture("nonsolid.cb7"), &root).unwrap();
        let (a, b) = (pages[0].block, pages[1].block);
        let thread = book.clone();
        assert!(thread.keep_going(a), "open, nobody waiting");
        book.state.lock().unwrap().waiting.insert(b, 1);
        assert!(!thread.keep_going(a), "the reader waits for a page of another block");
        book.state.lock().unwrap().waiting.insert(a, 1);
        assert!(thread.keep_going(a), "and for one of this block too");
        book.state.lock().unwrap().waiting.clear();
        drop((book, pages));
        assert!(!thread.keep_going(a), "nobody holds the book but the thread");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn books_that_cannot_be_read_here_say_why() {
        let root = scratch("why");
        let err = |f: &str| open_in(&fixture(f), &root).err().unwrap();
        let e = err("ppmd.cb7");
        assert!(e.contains("PPMD") && e.contains(".cbz"), "{e}");
        assert_eq!(err("locked.cb7"), crate::book::LOCKED_NOTE);
        let e = err("bomb.cb7");
        assert!(e.contains("300 MB") && e.contains(".cbz"), "{e}");
        // Cut short, or only the signature.
        let whole = std::fs::read(fixture("book.cb7")).unwrap();
        let cut = root.join("cut.cb7");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&cut, &whole[..whole.len() - 40]).unwrap();
        assert_eq!(open_in(&cut, &root).err().unwrap(), broken_note());
        std::fs::write(&cut, b"7z\xbc\xaf\x27\x1c the rest").unwrap();
        assert_eq!(open_in(&cut, &root).err().unwrap(), broken_note());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// plainheader.cb7 (header stored as is) with its LZMA2 dictionary set to `p` (the property
    /// byte: 16 = 1 MiB, 26 = 32 MiB … 40 = 4 GiB), checksums mended.
    fn with_dict(p: u8) -> Vec<u8> {
        let mut b = std::fs::read(fixture("plainheader.cb7")).unwrap();
        let off = 32 + u64::from_le_bytes(b[12..20].try_into().unwrap()) as usize;
        let len = u64::from_le_bytes(b[20..28].try_into().unwrap()) as usize;
        let at = (off..off + len - 2).find(|&i| b[i] == 0x21 && b[i + 1] == 0x01).expect("an LZMA2 coder");
        b[at + 2] = p;
        let crc = crate::book::crc32(&b[off..off + len]);
        b[28..32].copy_from_slice(&crc.to_le_bytes());
        let crc = crate::book::crc32(&b[12..32]);
        b[8..12].copy_from_slice(&crc.to_le_bytes());
        b
    }

    #[test]
    fn a_dictionary_over_the_limit_is_refused_before_anything_is_decoded() {
        let root = scratch("dict");
        std::fs::create_dir_all(&root).unwrap();
        let f = root.join("d.cb7");
        // 32 MiB (7-Zip's Maximum): opens and reads.
        std::fs::write(&f, with_dict(26)).unwrap();
        let (book, pages) = open_in(&f, &root).unwrap();
        assert_eq!(book.read(&pages[0]).unwrap(), jpeg("gray.jpg"));
        // 48 MiB, 64 MiB (Ultra) and 4 GiB: refused, saying how much.
        for (p, says) in [(27, "48 MB"), (28, "64 MB"), (40, "4.0 GB")] {
            std::fs::write(&f, with_dict(p)).unwrap();
            let e = open_in(&f, &root).err().unwrap();
            assert!(
                e.contains(&format!("用了 {says} 的字典")) && e.contains("最多支持 32 MB") && e.contains(".cbz"),
                "{e}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_full_or_broken_storage_is_said_plainly() {
        let root = scratch("full");
        let (book, _) = open_in(&fixture("book.cb7"), &root).unwrap();
        let full = book.write_note(&std::io::Error::from_raw_os_error(28), 3 << 20);
        assert!(
            full.starts_with("Kindle 剩余空间不够") && full.contains("3.0 MB") && full.contains("已下载"),
            "{full}"
        );
        let quota = book.write_note(&std::io::Error::from_raw_os_error(122), 3 << 20);
        assert!(quota.starts_with("Kindle 剩余空间不够"), "{quota}");
        let io = book.write_note(&std::io::Error::from_raw_os_error(5), 1);
        assert!(io.starts_with("Kindle 的存储现在写不进去"), "{io}");
        // Anything else as it is, with where.
        let other = book.write_note(&std::io::Error::from_raw_os_error(13), 1);
        assert!(other.contains("os error 13") && other.contains(&book.dir.display().to_string()), "{other}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_page_that_cannot_be_written_fails_with_why_and_nothing_is_kept() {
        let root = scratch("ro");
        let (book, pages) = open_in(&fixture("book.cb7"), &root).unwrap();
        crate::atomic::READ_ONLY.lock().unwrap().push(book.dir.clone());
        let e = book.read(&pages[0]);
        crate::atomic::READ_ONLY.lock().unwrap().retain(|d| *d != book.dir);
        let e = e.err().unwrap();
        assert!(e.starts_with("Kindle 的存储现在写不进去") && e.contains("拔掉电脑"), "{e}");
        assert!(!e.contains("os error") && !e.contains("/"), "no path or error code: {e}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Pages from `fixture` copied to `book` (in `root`), all read: its folder, as it is now.
    fn extracted(root: &Path, fixture_name: &str, book: &Path) -> PathBuf {
        std::fs::create_dir_all(book.parent().unwrap()).unwrap();
        std::fs::copy(fixture(fixture_name), book).unwrap();
        let (b, pages) = open_in(book, root).unwrap();
        for p in &pages {
            b.read(p).unwrap();
        }
        b.decodes();
        assert!(b.dir.join(SOURCE).exists());
        b.dir.clone()
    }

    /// `SOURCE` in `dir` as another process (one gone) wrote it.
    fn as_if_written_before(dir: &Path) {
        let text = std::fs::read_to_string(dir.join(SOURCE)).unwrap();
        let rest = text.split_once('\t').unwrap().1.to_string();
        std::fs::write(dir.join(SOURCE), format!("{}\t{rest}", u32::MAX)).unwrap();
    }

    #[test]
    fn at_start_folders_of_books_gone_or_replaced_are_deleted() {
        let root = scratch("sweep");
        let shelf = scratch("sweep-shelf");
        let kept = extracted(&root, "book.cb7", &shelf.join("kept.cb7"));
        let gone = extracted(&root, "other1.cb7", &shelf.join("gone.cb7"));
        let replaced = extracted(&root, "other2.cb7", &shelf.join("replaced.cb7"));
        for d in [&kept, &gone, &replaced] {
            as_if_written_before(d);
        }
        // Read before this folder noted its book (or a crash before it did).
        let old = root.join("3-0123456789abcdef");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("1"), b"page").unwrap();
        // Left by an interrupted write, in a folder kept.
        let tmp = kept.join(format!(".1.0.{}.tmp", u32::MAX));
        std::fs::write(&tmp, b"half").unwrap();
        std::fs::remove_file(shelf.join("gone.cb7")).unwrap();
        // A new version under the same name: its size differs.
        let mut b = std::fs::read(fixture("other2.cb7")).unwrap();
        b.extend_from_slice(b"\0");
        std::fs::write(shelf.join("replaced.cb7"), b).unwrap();
        let (n, _) = sweep(&root, 0);
        assert_eq!(n, 3);
        assert!(kept.exists() && !gone.exists() && !replaced.exists() && !old.exists());
        assert!(!tmp.exists(), "an interrupted write cleaned");
        // The book kept still reads from its folder.
        let (again, pages) = open_in(&shelf.join("kept.cb7"), &root).unwrap();
        again.read(&pages[0]).unwrap();
        assert_eq!(again.decodes(), 0);
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&shelf);
    }

    #[test]
    fn at_start_what_is_left_is_kept_within_the_limit() {
        let root = scratch("sweep-limit");
        let shelf = scratch("sweep-limit-shelf");
        let a = extracted(&root, "book.cb7", &shelf.join("a.cb7"));
        let b = extracted(&root, "other1.cb7", &shelf.join("b.cb7"));
        for (d, age) in [(&a, 100), (&b, 50)] {
            as_if_written_before(d);
            let t = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
            File::open(d).unwrap().set_modified(t).unwrap();
        }
        let size = crate::pica_cli::dir_bytes(&b);
        assert_eq!(sweep(&root, size).0, 1, "the one read longer ago goes");
        assert!(!a.exists() && b.exists());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&shelf);
    }

    #[test]
    fn comic_info_is_read_where_it_is_cheap_and_after_the_pages_are_extracted() {
        let root = scratch("info");
        let dir_of = |b: &str| crate::book::manga_direction(&comic_info_in(&fixture(b), &root, INFO_REACH)?);
        // First in its block (book.cb7), or in a block of its own (nonsolid.cb7): read at once.
        assert_eq!(dir_of("book.cb7"), Some(false));
        assert_eq!(dir_of("nonsolid.cb7"), Some(false));
        // None at all.
        assert_eq!(dir_of("other1.cb7"), None);
        // After the pages: read at once while that is cheap; past the reach, only once the
        // extraction has written it to the book's folder.
        assert_eq!(dir_of("infolast.cb7"), Some(true));
        assert_eq!(comic_info_in(&fixture("infolast.cb7"), &root, 0), None);
        let (book, pages) = open_in(&fixture("infolast.cb7"), &root).unwrap();
        book.read(&pages[0]).unwrap();
        assert_eq!(book.decodes(), 1);
        let info = comic_info_in(&fixture("infolast.cb7"), &root, 0).expect("written beside the pages");
        assert_eq!(crate::book::manga_direction(&info), Some(true));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn clearing_keeps_the_books_open_now() {
        let root = scratch("clear");
        let shelf = scratch("clear-shelf");
        let closed = extracted(&root, "other1.cb7", &shelf.join("closed.cb7"));
        std::fs::copy(fixture("book.cb7"), shelf.join("open.cb7")).unwrap();
        let (book, pages) = open_in(&shelf.join("open.cb7"), &root).unwrap();
        book.read(&pages[0]).unwrap();
        book.decodes();
        let (n, bytes) = usage(&root);
        assert_eq!(n, 2);
        assert!(bytes > 0);
        assert_eq!(clear(&root).0, 1);
        assert!(!closed.exists() && book.dir.exists(), "the open book's pages stay");
        // Trimming skips it too.
        assert_eq!(trim(&root, None, u64::MAX / 2, 1), (0, 0));
        let dir = book.dir.clone();
        drop((book, pages));
        assert_eq!(clear(&root).0, 1, "closed now");
        assert!(!dir.exists());
        assert_eq!(usage(&root), (0, 0));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&shelf);
    }

    #[test]
    fn old_books_folders_are_trimmed_to_the_budget_never_the_one_read() {
        let root = scratch("trim");
        let mk = |n: &str, age: u64, size: usize| {
            let d = root.join(n);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("0"), vec![0u8; size]).unwrap();
            let t = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
            File::open(&d).unwrap().set_modified(t).unwrap();
            d
        };
        let old = mk("old", 300, 10);
        let mid = mk("mid", 200, 10);
        let ours = mk("ours", 400, 10);
        const MAX: u64 = 1000;
        // Room for both: nothing goes.
        assert_eq!(trim(&root, Some(&ours), MAX - 20, MAX), (0, 0));
        assert!(old.exists() && mid.exists());
        // No limit (不限): nothing goes either.
        assert_eq!(trim(&root, Some(&ours), MAX, 0), (0, 0));
        // One too many: the older goes, ours stays though it is oldest.
        assert_eq!(trim(&root, Some(&ours), MAX - 15, MAX), (1, 10));
        assert!(!old.exists() && mid.exists() && ours.exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
