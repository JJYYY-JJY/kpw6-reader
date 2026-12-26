//! The local shelf: comics copied onto the Kindle over USB, in /mnt/us/comics (the "comics"
//! folder at the top of the drive; $KPW6_SHELF overrides). A `.cbz` / `.zip` / `.epub` file or a folder of
//! images is a book; a folder of books (a series, say) is a folder, opened like a listing.

use std::path::{Path, PathBuf};

use crate::book::{self, natural_cmp};
use crate::progress::Table;

pub const DEFAULT_DIR: &str = "/mnt/us/comics";

pub fn root() -> PathBuf {
    std::env::var_os("KPW6_SHELF").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(DEFAULT_DIR))
}

/// A book about to be deleted, as it was when asked about: its real path, size and time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Doomed {
    pub path: PathBuf,
    pub size: u64,
    pub modified: Option<std::time::SystemTime>,
}

/// Book `path` as [`delete_book`] would take it: a regular file (not a link, not a folder)
/// inside the comics folder `root`.
pub fn doomed(root: &Path, path: &Path) -> Result<Doomed, String> {
    let shown = |e: std::io::Error| format!("{}: {e}", path.display());
    let root = std::fs::canonicalize(root).map_err(|e| format!("{}: {e}", root.display()))?;
    let m = std::fs::symlink_metadata(path).map_err(shown)?;
    if m.file_type().is_symlink() {
        return Err("这是一个链接，不删".into());
    }
    if !m.is_file() {
        return Err("这不是一个书文件，不删".into());
    }
    let real = std::fs::canonicalize(path).map_err(shown)?;
    if !real.starts_with(&root) || real == root {
        return Err("这本书不在书架的文件夹里，不删".into());
    }
    Ok(Doomed { path: real, size: m.len(), modified: m.modified().ok() })
}

/// Delete the book `plan` (from [`doomed`]), checked again first: still a regular file inside
/// `root`, with the same size and time.
pub fn delete_book(root: &Path, plan: &Doomed) -> Result<(), String> {
    let now = doomed(root, &plan.path)?;
    if now != *plan {
        return Err("这本书在问过之后变了，没有删".into());
    }
    std::fs::remove_file(&plan.path).map_err(|e| format!("{}: {e}", plan.path.display()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Holds this many books and folders.
    Folder(usize),
    /// Pages (image files; a spread counts once).
    Book(usize),
}

#[derive(Clone, Debug)]
pub struct Item {
    pub path: PathBuf,
    pub name: String,
    pub kind: Kind,
}

impl Item {
    pub fn arg(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    /// Where the reader left this book: (file, of how many), from the progress file `state`.
    pub fn progress(&self, state: &Path) -> Option<(usize, usize)> {
        self.progress_in(&Table::read(state))
    }

    /// `progress` from a progress file already read: for a whole list of books.
    ///
    /// The page is found as the reader finds it when the book opens (`progress::resolve`): by
    /// the saved page's name, so a page added or removed before it moves it, and a book whose
    /// page is gone shows no place (it opens at the start). Only books with a saved place are
    /// opened again to see their pages.
    ///
    /// A book with no place under its path may have been moved or renamed: when the file has a
    /// place under a path gone since, the book is opened to see whether it is that one.
    pub fn progress_in(&self, table: &Table) -> Option<(usize, usize)> {
        let Kind::Book(_) = self.kind else { return None };
        let args = [self.arg()];
        let found = table.get(&args).cloned();
        if found.is_none() && !table.has_moved() {
            return None;
        }
        let pages = book::open(&args).ok()?;
        let saved = found.or_else(|| table.get_with_id(&args, &book::identity(&pages)))?;
        let names: Vec<String> = pages.iter().map(book::Page::name).collect();
        crate::progress::resolve(&saved, &names).map(|(f, _)| (f + 1, names.len()))
    }
}

/// What a directory entry is, following a symbolic link. The type comes from the directory
/// listing itself where the filesystem gives it (FAT does), so most entries cost no extra stat.
fn file_type(e: &std::fs::DirEntry) -> Option<std::fs::FileType> {
    let t = e.file_type().ok()?;
    if t.is_symlink() {
        std::fs::metadata(e.path()).ok().map(|m| m.file_type())
    } else {
        Some(t)
    }
}

/// A shelf entry that may be a book or a folder: an archive file (`file`) or a directory.
struct Listed {
    path: PathBuf,
    name: String,
    file: bool,
}

/// The archives and directories in `dir`, by name in natural order; an archive's name is shown
/// without its extension.
fn list(dir: &Path) -> Result<Vec<Listed>, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut v: Vec<Listed> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                return None;
            }
            let t = file_type(&e)?;
            if t.is_file()
                && (book::has_ext(&name, &book::ARCHIVE_EXT) || book::has_ext(&name, &book::OTHER_ARCHIVE_EXT))
            {
                let name = name.rsplit_once('.').map_or(name.clone(), |(s, _)| s.to_string());
                Some(Listed { path: e.path(), name, file: true })
            } else if t.is_dir() {
                Some(Listed { path: e.path(), name, file: false })
            } else {
                None
            }
        })
        .collect();
    v.sort_by(|a, b| natural_cmp(&a.name, &b.name));
    Ok(v)
}

/// Pictures beside a folder's books that make it no book of them: its covers.
const COVER_PICTURES: usize = 3;

/// What a directory is: a book (it has images), a folder (it has books or folders, and at most
/// COVER_PICTURES pictures beside them), or neither.
fn dir_kind(p: &Path, depth: usize) -> Option<Kind> {
    let rd = std::fs::read_dir(p).ok()?;
    let (mut images, mut inner) = (0, 0);
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let Some(t) = file_type(&e) else { continue };
        if t.is_file() && book::is_image(&name) {
            images += 1;
        } else if (t.is_file()
            && (book::has_ext(&name, &book::ARCHIVE_EXT) || book::has_ext(&name, &book::OTHER_ARCHIVE_EXT)))
            || (depth < 3 && t.is_dir() && dir_kind(&e.path(), depth + 1).is_some())
        {
            inner += 1;
        }
    }
    // A few pictures beside books are covers (cover.jpg, folder.jpg: library tools leave them
    // with a series' volumes), not pages: a folder.
    if inner > 0 && images <= COVER_PICTURES {
        Some(Kind::Folder(inner))
    } else if images > 0 {
        Some(Kind::Book(images))
    } else if book::empty(p).is_some() {
        // Pictures only in a format read nowhere here (HEIC and the like): a book that says so.
        Some(Kind::Book(0))
    } else {
        None
    }
}

/// The picture a folder of books has for its cover (see `first_book`); None in a book.
fn cover_picture(dir: &Path) -> Option<PathBuf> {
    if !matches!(dir_kind(dir, 0), Some(Kind::Folder(_))) {
        return None;
    }
    let mut pics: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            !name.starts_with('.') && book::is_image(&name) && file_type(e).is_some_and(|t| t.is_file())
        })
        .map(|e| e.path())
        .collect();
    let stem = |p: &PathBuf| p.file_stem().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
    pics.sort_by(|a, b| {
        let named = |p: &PathBuf| !["cover", "folder", "poster", "front"].contains(&stem(p).as_str());
        named(a).cmp(&named(b)).then_with(|| natural_cmp(&a.to_string_lossy(), &b.to_string_lossy()))
    });
    pics.into_iter().next()
}

/// Pages in an archive (0 when it does not open). Reads only the archive's directory at its end.
fn archive_pages(p: &Path) -> usize {
    book::open(&[p.to_string_lossy().into_owned()]).map_or(0, |p| p.len())
}

/// What a folder's cover is: a picture beside its books (one named cover, folder, poster or
/// front first, else the first by name), else its first book (depth first): the first by name
/// that opens, as `scan` would list it, else the first in its folders. Opens only as many books
/// as it takes.
pub fn first_book(dir: &Path) -> Option<PathBuf> {
    if let Some(p) = cover_picture(dir) {
        return Some(p);
    }
    let mut folders = Vec::new();
    for e in list(dir).ok()? {
        if e.file {
            if archive_pages(&e.path) > 0 {
                return Some(e.path);
            }
            continue;
        }
        match dir_kind(&e.path, 0) {
            Some(Kind::Book(n)) if n > 0 => return Some(e.path),
            Some(Kind::Folder(_)) => folders.push(e.path),
            _ => {}
        }
    }
    folders.iter().find_map(|f| first_book(f))
}

/// The books and folders in `dir`, folders first, each in natural order, every book opened to
/// count its pages (the app keeps the counts: [`scan_kept`]).
#[cfg(test)]
pub fn scan(dir: &Path) -> Result<Vec<Item>, String> {
    scan_counting(dir, &mut |p| archive_pages(p))
}

/// The first line of what [`Kept`] writes: what an older version wrote (its pages in another
/// order: cover pages first in their folders since #402, back covers last since #406, the
/// Japanese names of both since #412; no mark for a mostly text book before #426) is not used.
const KEPT_HEADER: &str = "#kept 5\n";

/// How many books [`Kept`] keeps (the ones listed last).
const COUNTS_KEPT: usize = 5000;

/// One book file as last opened: its size and modification time, page count, what it is made
/// of (`book::identity`), and where a saved place (by its hash) falls in it.
#[derive(Clone)]
struct KeptBook {
    len: u64,
    mtime: u128,
    pages: usize,
    id: String,
    /// An EPUB that opens as its pictures though it is mostly text ([`book::open_noting`]).
    text: bool,
    /// (hash of the saved place, the page it falls on, 0-based, if any).
    place: Option<(u64, Option<usize>)>,
    /// When it was listed: the ones listed last are kept first.
    used: u64,
}

/// What opening each book file of the shelf found, kept on disk (`shelf-pages.tsv` in the
/// data directory) under the file's size and modification time, as covers are, and taken from
/// there while the file is unchanged. Opening a book can take long: an EPUB made by KCC has a
/// document for each page, all read for its spine (60 such books of 200 pages took 0.6-1.1 s
/// to count and as long again to find their saved places, under qemu-arm, Dec 25); what is
/// kept takes a stat. A book that does not open (no pages) is not kept: it may still be
/// copying.
pub struct Kept {
    file: PathBuf,
    books: std::collections::HashMap<String, KeptBook>,
    /// The page names of the books opened in this listing, for finding their saved places
    /// without opening them a second time (not written down).
    names: std::collections::HashMap<String, Vec<String>>,
    /// Books opened, for the tests.
    opened: usize,
    tick: u64,
    changed: bool,
}

/// The size and modification time (ns) of the file at `p`.
fn stamp(p: &Path) -> Option<(u64, u128)> {
    let m = std::fs::metadata(p).ok()?;
    let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some((m.len(), t.as_nanos()))
}

/// A saved place, as one number.
fn place_hash(saved: &crate::progress::Saved) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in format!("{}\t{}\t{}", saved.0, saved.1, saved.2).bytes() {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

impl Kept {
    /// What `file` keeps (nothing when it is missing, unreadable or written by an older
    /// version). After KEPT_HEADER, lines are "size TAB mtime TAB pages TAB id TAB text TAB
    /// place TAB path" (text "t" for a mostly text book, else "-"), place "hash:page" ("hash:-" when it falls on no page, "-" when not found yet).
    pub fn load(file: &Path) -> Kept {
        let text = crate::atomic::read_text(file).unwrap_or_default();
        // What an older version kept (another page order, so other places and ids) is dropped.
        let text = text.strip_prefix(KEPT_HEADER).unwrap_or("");
        let n = text.lines().count() as u64;
        let mut books = std::collections::HashMap::new();
        for (i, l) in text.lines().enumerate() {
            let f: Vec<&str> = l.splitn(7, '\t').collect();
            let [len, mtime, pages, id, text, place, path] = f[..] else { continue };
            let text = text == "t";
            let (Ok(len), Ok(mtime), Ok(pages)) = (len.parse(), mtime.parse(), pages.parse()) else { continue };
            let place = place.split_once(':').and_then(|(h, at)| Some((h.parse().ok()?, at.parse().ok())));
            let used = n - i as u64;
            books.entry(path.to_string()).or_insert(KeptBook {
                len,
                mtime,
                pages,
                id: id.to_string(),
                text,
                place,
                used,
            });
        }
        Kept { file: file.to_path_buf(), books, names: Default::default(), opened: 0, tick: n, changed: false }
    }

    /// The book at `p` as kept, if the file is unchanged since; else opened again (and kept,
    /// if it has pages). None when it does not open.
    fn book(&mut self, p: &Path) -> Option<&mut KeptBook> {
        let key = p.to_string_lossy().into_owned();
        let (len, mtime) = stamp(p)?;
        self.tick += 1;
        let tick = self.tick;
        let fresh = self.books.get(&key).is_some_and(|b| (b.len, b.mtime) == (len, mtime));
        if !fresh {
            self.opened += 1;
            let (pages, text) = book::open_noting(std::slice::from_ref(&key)).ok().filter(|o| !o.0.is_empty())?;
            let b =
                KeptBook { len, mtime, pages: pages.len(), id: book::identity(&pages), text, place: None, used: tick };
            self.names.insert(key.clone(), pages.iter().map(book::Page::name).collect());
            self.books.insert(key.clone(), b);
            self.changed = true;
        }
        let b = self.books.get_mut(&key)?;
        b.used = tick;
        Some(b)
    }

    /// Pages in the book file at `p` (0 when it does not open).
    fn pages(&mut self, p: &Path) -> usize {
        match stamp(p) {
            Some(_) => self.book(p).map_or(0, |b| b.pages),
            None => archive_pages(p),
        }
    }

    /// [`Item::progress_in`], from what is kept for a book file: it is opened again only when
    /// it changed, or its saved place did.
    pub fn progress(&mut self, item: &Item, table: &Table) -> Option<(usize, usize)> {
        if item.path.is_dir() {
            return item.progress_in(table);
        }
        let Kind::Book(_) = item.kind else { return None };
        let args = [item.arg()];
        let found = table.get(&args).cloned();
        if found.is_none() && !table.has_moved() {
            return None;
        }
        let b = self.book(&item.path)?;
        let saved = found.or_else(|| table.get_with_id(&args, &b.id))?;
        self.place(&item.path, &saved)
    }

    /// Where the place `saved` falls in the book file at `path`, as `progress` gives it: from
    /// what is kept while the book and the place are unchanged, else from its pages.
    pub fn place(&mut self, path: &Path, saved: &crate::progress::Saved) -> Option<(usize, usize)> {
        let args = [path.to_string_lossy().into_owned()];
        let b = self.book(path)?;
        let h = place_hash(saved);
        let total = b.pages;
        let at = match b.place {
            Some((kept, at)) if kept == h => at,
            _ => {
                let names = match self.names.remove(&args[0]) {
                    Some(names) => names,
                    None => {
                        self.opened += 1;
                        book::open(&args).ok()?.iter().map(book::Page::name).collect()
                    }
                };
                let at = crate::progress::resolve(saved, &names).map(|(f, _)| f);
                let b = self.book(path)?;
                b.place = Some((h, at));
                self.changed = true;
                at
            }
        };
        at.map(|f| (f + 1, total))
    }

    /// Whether the book file of `item` opens as its pictures though it is mostly text
    /// ([`book::open_noting`]), as kept.
    pub fn mostly_text(&mut self, item: &Item) -> bool {
        !item.path.is_dir() && self.book(&item.path).is_some_and(|b| b.text)
    }

    /// Writes what is kept, if anything changed: the books listed last first, up to
    /// COUNTS_KEPT.
    pub fn save(&mut self) {
        if !self.changed {
            return;
        }
        let mut all: Vec<(&String, &KeptBook)> =
            self.books.iter().filter(|(p, b)| !p.contains(['\n', '\t']) && !b.id.contains(['\n', '\t'])).collect();
        all.sort_by_key(|(_, b)| std::cmp::Reverse(b.used));
        let out: String = std::iter::once(KEPT_HEADER.to_string())
            .chain(all.into_iter().take(COUNTS_KEPT).map(|(path, b)| {
                let place = match b.place {
                    Some((h, Some(at))) => format!("{h}:{at}"),
                    Some((h, None)) => format!("{h}:-"),
                    None => "-".into(),
                };
                let text = if b.text { "t" } else { "-" };
                format!("{}\t{}\t{}\t{}\t{text}\t{place}\t{path}\n", b.len, b.mtime, b.pages, b.id)
            }))
            .collect();
        match crate::atomic::write(&self.file, out.as_bytes()) {
            Ok(()) => self.changed = false,
            Err(e) => elog!("{}: {e}", self.file.display()),
        }
    }
}

/// [`scan`], with each file book's page count from `kept` (and kept there).
pub fn scan_kept(dir: &Path, kept: &mut Kept) -> Result<Vec<Item>, String> {
    scan_counting(dir, &mut |p| kept.pages(p))
}

/// [`scan`], with `pages` giving a file book's page count.
fn scan_counting(dir: &Path, pages: &mut dyn FnMut(&Path) -> usize) -> Result<Vec<Item>, String> {
    let mut items: Vec<Item> = list(dir)?
        .into_iter()
        .filter_map(|e| {
            let kind = if e.file { Kind::Book(pages(&e.path)) } else { dir_kind(&e.path, 0)? };
            Some(Item { path: e.path, name: e.name, kind })
        })
        .collect();
    // Already in name order: a stable sort puts the folders first and keeps it.
    items.sort_by_key(|i| !matches!(i.kind, Kind::Folder(_)));
    Ok(items)
}

/// A name as searched: full-width letters, digits and signs as their half-width forms, the
/// ideographic space as a space, any case as lower case.
fn fold(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            '\u{3000}' => ' ',
            c => c,
        })
        .flat_map(char::to_lowercase)
        .collect()
}

/// How well a title matched a search word: as written, by whole pinyin syllables (the last may
/// be unfinished, and initials may stand among them), or by the initials of its characters only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Hit {
    Written,
    Pinyin,
    Initials,
}

/// Title characters looked at for pinyin: a long title past these is not.
const PINYIN_CHARS: usize = 120;

/// How `word` (letters and digits) is in `name` (folded) as pinyin: each of some characters in a
/// row as the start of one of its readings, one letter or more (火影忍者: huoying, huoy, hyrz,
/// huoyrz), its letters and digits standing for themselves, spaces and signs passed over.
/// [`Hit::Pinyin`] when some character takes two letters or more, [`Hit::Initials`] when each
/// takes one. The work is the title's characters times the word's letters times the readings
/// tried: a long title does not make it slow.
fn pinyin_hit(name: &str, word: &str) -> Option<Hit> {
    let w = word.as_bytes();
    if w.is_empty() || w.len() > 60 || !w.iter().all(u8::is_ascii_alphanumeric) {
        return None;
    }
    // What each character may stand for: itself (a letter or digit), or its readings.
    enum Ch {
        Lit(u8),
        Han(&'static [&'static str]),
    }
    let chars: Vec<Ch> = name
        .chars()
        .filter_map(|c| {
            if c.is_ascii_alphanumeric() {
                Some(Ch::Lit(c as u8))
            } else {
                let r = crate::pinyin::readings(c);
                (!r.is_empty()).then_some(Ch::Han(r))
            }
        })
        .take(PINYIN_CHARS)
        .collect();
    // at[j]: bit 0 when w[..j] is matched by the characters just before, ending here with
    // initials only; bit 1, with some character taking more. A match may start at any character.
    let m = w.len();
    let mut at = vec![0u8; m + 1];
    let mut best: Option<Hit> = None;
    for c in &chars {
        let mut next = vec![0u8; m + 1];
        at[0] |= 1;
        for j in 0..m {
            if at[j] == 0 {
                continue;
            }
            match c {
                Ch::Lit(b) if *b == w[j] => next[j + 1] |= at[j],
                Ch::Lit(_) => {}
                Ch::Han(readings) => {
                    for r in readings.iter().map(|r| r.as_bytes()) {
                        // The longest start of this reading that is the word's next letters.
                        let k = r.iter().zip(&w[j..]).take_while(|(a, b)| a == b).count();
                        for len in 1..=k {
                            next[j + len] |= if len > 1 { 2 } else { at[j] };
                        }
                    }
                }
            }
        }
        if next[m] & 2 != 0 {
            return Some(Hit::Pinyin);
        }
        if next[m] & 1 != 0 {
            best = Some(Hit::Initials);
        }
        at = next;
    }
    best
}

/// How `name` (folded) holds every one of `words`: the weakest way any of them is in it (as
/// written, by pinyin, by initials), None if one is not.
fn name_hit(name: &str, words: &[String]) -> Option<Hit> {
    let mut worst = Hit::Written;
    for w in words {
        let hit = if name.contains(w.as_str()) { Hit::Written } else { pinyin_hit(name, w)? };
        worst = worst.max(hit);
    }
    Some(worst)
}

/// Books and folders found by name under the shelf folder `dir`, a search: every word of
/// `query` in the name (in any case, full-width or half-width), or as its characters' pinyin
/// ("huoying", "huoy", "hyrz": 火影忍者). Those with every word as written first, then by whole
/// pinyin, then by initials ([`Hit`]); in each, folders first, then as the folders list them (by
/// name, a folder's finds where it stands). Subfolders are looked in, to FIND_DEPTH; FIND_MAX are listed at most. A
/// file book's page count is from `kept`.
pub fn find(dir: &Path, query: &str, kept: &mut Kept) -> Vec<Item> {
    let words: Vec<String> = fold(query).split_whitespace().map(String::from).collect();
    let mut out = Vec::new();
    if !words.is_empty() {
        find_in(dir, &words, kept, 0, &mut out);
    }
    out.sort_by_key(|(i, hit)| (*hit, !matches!(i.kind, Kind::Folder(_))));
    out.into_iter().map(|(i, _)| i).collect()
}

const FIND_DEPTH: usize = 6;
const FIND_MAX: usize = 300;

fn find_in(dir: &Path, words: &[String], kept: &mut Kept, depth: usize, out: &mut Vec<(Item, Hit)>) {
    let Ok(entries) = list(dir) else { return };
    for e in entries {
        if out.len() >= FIND_MAX {
            return;
        }
        let hit = name_hit(&fold(&e.name), words);
        if e.file {
            if let Some(hit) = hit {
                out.push((Item { kind: Kind::Book(kept.pages(&e.path)), path: e.path, name: e.name }, hit));
            }
            continue;
        }
        let kind = hit.and_then(|_| dir_kind(&e.path, 0));
        let book = matches!(kind, Some(Kind::Book(_)));
        if let (Some(kind), Some(hit)) = (kind, hit) {
            out.push((Item { path: e.path.clone(), name: e.name.clone(), kind }, hit));
        }
        // A folder of pictures is a book: nothing in it to find.
        if !book && depth + 1 < FIND_DEPTH {
            find_in(&e.path, words, kept, depth + 1, out);
        }
    }
}

/// The books among `items` in reading order (by name, as `scan` lists them), whatever order the
/// shelf shows: reading on goes to the next volume, never to the one read before, and passes over
/// one that does not open (no pages: a broken or half-copied archive).
pub fn reading_order(items: &[Item]) -> Vec<Item> {
    let mut books: Vec<Item> = items.iter().filter(|b| matches!(b.kind, Kind::Book(n) if n > 0)).cloned().collect();
    books.sort_by(|a, b| natural_cmp(&a.name, &b.name));
    books
}

/// Order `items` by when they were read, the last first (a folder: its book read last); those
/// never read keep their order after them. `state` is the progress file. A book read and
/// moved or renamed since, on the shelf under `root`, counts where it is now (`find_moved`).
pub fn sort_recent(items: &mut [Item], state: &Path, root: &Path) {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let keys: Vec<String> = crate::progress::keys_with_ids(state)
        .into_iter()
        .map(|(k, id)| {
            let p = Path::new(&k);
            if k.contains('|') || !p.starts_with(&root) || p.exists() {
                return k;
            }
            find_moved(&root, &id).map_or(k, |p| p.to_string_lossy().into_owned())
        })
        .collect();
    let rank = |it: &Item| -> usize {
        let Ok(p) = std::fs::canonicalize(&it.path) else { return usize::MAX };
        let p = p.to_string_lossy();
        let inside = format!("{p}/");
        let hit = match it.kind {
            Kind::Folder(_) => keys.iter().position(|k| k.starts_with(&inside)),
            Kind::Book(_) => keys.iter().position(|k| *k == p),
        };
        hit.unwrap_or(usize::MAX)
    };
    items.sort_by_cached_key(rank);
}

/// The order books came onto the shelf in (`shelf-arrived.tsv` in the data directory), for
/// the shelf's 新拷入 order. A book's number is given when it is first found, one more than the
/// last: neither its modified time (a copy from Windows keeps the old one) nor the Kindle's
/// clock (it can jump) counts. A book moved or renamed since (over USB) is found by what it is
/// made of ([`book::identity`]) and keeps its number. The first time, every book on the shelf
/// is noted as there already (0): the order counts from then.
pub struct Arrived {
    file: PathBuf,
    /// Number and identity, by path.
    by_path: std::collections::HashMap<String, (u64, String)>,
    next: u64,
    /// No file yet: the shelf is looked through once, what is on it noted as there already.
    first: bool,
    changed: bool,
}

/// Books noted in `Arrived` (those whose path is gone dropped first beyond it).
const ARRIVED_KEPT: usize = 20000;

impl Arrived {
    /// What `file` notes (nothing when it is missing or unreadable: the first time). Lines are
    /// "number TAB identity TAB path".
    pub fn load(file: &Path) -> Arrived {
        let text = crate::atomic::read_text(file);
        let first = text.is_err();
        let mut by_path = std::collections::HashMap::new();
        let mut next = 1;
        for l in text.unwrap_or_default().lines() {
            let f: Vec<&str> = l.splitn(3, '\t').collect();
            let [n, id, path] = f[..] else { continue };
            let Ok(n) = n.parse::<u64>() else { continue };
            next = next.max(n + 1);
            by_path.insert(path.to_string(), (n, id.to_string()));
        }
        Arrived { file: file.to_path_buf(), by_path, next, first, changed: false }
    }

    /// The number of the book at `p` (a file, or a folder of pictures), given now if it is new.
    fn of(&mut self, p: &Path, kept: &mut Kept) -> u64 {
        let key = p.to_string_lossy().into_owned();
        if let Some(&(n, _)) = self.by_path.get(&key) {
            return n;
        }
        let id = if p.is_dir() {
            book::open(std::slice::from_ref(&key)).map(|pages| book::identity(&pages)).unwrap_or_default()
        } else {
            kept.book(p).map(|b| b.id.clone()).unwrap_or_default()
        };
        // Moved or renamed: the one book made so whose path is gone.
        let gone: Vec<String> = if id.is_empty() {
            Vec::new()
        } else {
            self.by_path
                .iter()
                .filter(|(path, (_, i))| *i == id && !Path::new(path).exists())
                .map(|(path, _)| path.clone())
                .collect()
        };
        let n = match gone.as_slice() {
            [old] => self.by_path.remove(old).map_or(0, |(n, _)| n),
            _ if self.first => 0,
            _ => {
                self.next += 1;
                self.next - 1
            }
        };
        self.by_path.insert(key, (n, id));
        self.changed = true;
        n
    }

    /// The newest number among the books in `dir` and its folders (three down, as `scan` looks).
    fn newest_in(&mut self, dir: &Path, kept: &mut Kept, depth: usize) -> u64 {
        let Ok(entries) = list(dir) else { return 0 };
        let mut newest = 0;
        for e in entries {
            let n = if e.file {
                self.of(&e.path, kept)
            } else {
                match dir_kind(&e.path, depth) {
                    Some(Kind::Book(_)) => self.of(&e.path, kept),
                    Some(Kind::Folder(_)) if depth < 3 => self.newest_in(&e.path, kept, depth + 1),
                    _ => 0,
                }
            };
            newest = newest.max(n);
        }
        newest
    }

    /// Writes what is noted, if anything changed.
    pub fn save(&mut self) {
        if !self.changed {
            return;
        }
        let mut all: Vec<(&String, &(u64, String))> = self
            .by_path
            .iter()
            .filter(|(p, (_, id))| !p.contains(['\n', '\t']) && !id.contains(['\n', '\t']))
            .collect();
        all.sort_by_key(|(p, (n, _))| (std::cmp::Reverse(Path::new(p).exists()), std::cmp::Reverse(*n)));
        let out: String =
            all.into_iter().take(ARRIVED_KEPT).map(|(path, (n, id))| format!("{n}\t{id}\t{path}\n")).collect();
        match crate::atomic::write(&self.file, out.as_bytes()) {
            Ok(()) => self.changed = false,
            Err(e) => elog!("{}: {e}", self.file.display()),
        }
    }
}

/// Order `items` by when they came onto the shelf under `root`, the newest first (a folder: its
/// newest book); those come at once, and those there before the order was first chosen, keep
/// their order.
pub fn sort_arrived(items: &mut [Item], root: &Path, arrived: &mut Arrived, kept: &mut Kept) {
    if arrived.first {
        arrived.newest_in(root, kept, 0);
        arrived.changed = true;
    }
    let mut rank = std::collections::HashMap::new();
    for it in items.iter() {
        let n = match it.kind {
            Kind::Folder(_) => arrived.newest_in(&it.path, kept, 1),
            Kind::Book(_) => arrived.of(&it.path, kept),
        };
        rank.insert(it.path.clone(), n);
    }
    arrived.first = false;
    items.sort_by_key(|it| std::cmp::Reverse(rank.get(&it.path).copied().unwrap_or(0)));
}

/// One thing read, for the home screen's list of what was read before.
#[derive(Clone, Debug, PartialEq)]
pub enum Read {
    /// A book of the shelf, where it is now.
    Book(PathBuf),
    /// A comic read online (its id).
    Comic(String),
}

/// What was read, the last first, up to `n`: the books of the shelf under `root` still there
/// (where they are now when moved or renamed, `find_moved`; a book gone is passed over), and
/// the comics chapters were read of, each once. Places whose whole line is in `hidden` (as
/// they were when 最近阅读 was emptied) are left out.
pub fn recent_reads(state: &Path, root: &Path, hidden: &std::collections::HashSet<String>, n: usize) -> Vec<Read> {
    // (No shelf yet: the comics still.)
    let root = std::fs::canonicalize(root).ok();
    let mut out: Vec<Read> = Vec::new();
    for l in crate::progress::lines(state) {
        if out.len() >= n {
            break;
        }
        let mut f = l.split('\t');
        let k = f.next().unwrap_or_default();
        let read = if let Some(rest) = k.strip_prefix("pica:") {
            let id = rest.split(':').next().unwrap_or_default();
            Read::Comic(id.to_string())
        } else {
            if hidden.contains(&l) || k.contains('|') {
                continue;
            }
            let p = PathBuf::from(k);
            let Some(root) = root.as_deref().filter(|r| p.starts_with(r)) else { continue };
            let id = f.nth(3).unwrap_or_default();
            match if p.exists() { Some(p) } else { find_moved(root, id) } {
                Some(p) => Read::Book(p),
                None => continue,
            }
        };
        if !out.contains(&read) {
            out.push(read);
        }
    }
    out
}

/// The book under `root` read last (by `state`, the progress file) that is still there, unless a
/// chapter online was read after it. A book deleted or renamed since is passed over for the one
/// read before it, so 继续阅读 does not jump to an old comic while other books wait half read.
pub fn last_read(state: &Path, root: &Path) -> Option<PathBuf> {
    let root = std::fs::canonicalize(root).ok()?;
    for (k, id) in crate::progress::keys_with_ids(state) {
        if crate::progress::online(&k) {
            return None;
        }
        // Several files read as one book (from the command line) is not a book of the shelf.
        let p = PathBuf::from(&k);
        if k.contains('|') || !p.starts_with(&root) {
            continue;
        }
        if p.exists() {
            return Some(p);
        }
        // Gone from where it was: moved or renamed on the shelf (over USB), found by what it is
        // made of, else deleted, and the one read before it goes on.
        if let Some(p) = find_moved(&root, &id) {
            return Some(p);
        }
    }
    None
}

/// Where a book made as `id` (`book::identity`) now is on the shelf under `root`: the only one
/// so made. Looked for once a run for each book (it is opened to know it): books are moved and
/// renamed over USB, with the reader not running.
fn find_moved(root: &Path, id: &str) -> Option<PathBuf> {
    if id.is_empty() {
        return None;
    }
    let mut seen = MOVED.lock().unwrap_or_else(|e| e.into_inner());
    let key = (root.to_path_buf(), id.to_string());
    if let Some(found) = seen.get(&key) {
        return found.clone().filter(|p| p.exists());
    }
    // Where every book of the shelf is, by what it is made of: looked through once a run.
    // (Again when its folders changed since: books copied or moved with the reader running.)
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    let now = folders_stamp(root, 0);
    if made.get(root).is_none_or(|(was, _)| *was != now) {
        let mut all = std::collections::HashMap::new();
        index(root, 0, &mut all);
        made.insert(root.to_path_buf(), (now, all));
    }
    let all = &made[root].1;
    let hits: Vec<&PathBuf> = all.get(id).map(|v| v.iter().filter(|p| p.exists()).collect()).unwrap_or_default();
    let found = match hits.as_slice() {
        [one] => std::fs::canonicalize(one).ok(),
        _ => None,
    };
    seen.insert(key, found.clone());
    found
}

/// The books of each shelf by what they are made of (`index`), made the first time a book is
/// looked for there this run.
#[allow(clippy::type_complexity)]
static MADE: std::sync::Mutex<
    std::collections::BTreeMap<PathBuf, (u128, std::collections::HashMap<String, Vec<PathBuf>>)>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());

/// What `find_moved` found (or did not) this run, by shelf and book.
static MOVED: std::sync::Mutex<std::collections::BTreeMap<(PathBuf, String), Option<PathBuf>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

// Books opened to find moved ones, on this thread (tests).
#[cfg(test)]
thread_local! {
    static OPENED_LOOKING: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Forget what `find_moved` found: the shelf changed under a running reader (tests).
#[cfg(test)]
pub fn forget_moved() {
    MOVED.lock().unwrap().clear();
    MADE.lock().unwrap().clear();
}

/// The modified times of `dir` and its folders (three down) together: a book copied, moved,
/// renamed or deleted in any of them changes it. Only folders are looked at.
fn folders_stamp(dir: &Path, depth: usize) -> u128 {
    let own = std::fs::metadata(dir)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    let Ok(rd) = std::fs::read_dir(dir) else { return own };
    let mut stamp = own;
    if depth < 4 {
        for e in rd.flatten() {
            if file_type(&e).is_some_and(|t| t.is_dir()) {
                stamp = stamp.wrapping_mul(31).wrapping_add(folders_stamp(&e.path(), depth + 1));
            }
        }
    }
    stamp
}

/// Every book in `dir` and its folders (as `scan` sees them, three folders down), by what it is
/// made of (`book::identity`), into `all`.
fn index(dir: &Path, depth: usize, all: &mut std::collections::HashMap<String, Vec<PathBuf>>) {
    let Ok(entries) = list(dir) else { return };
    for e in entries {
        let is_book = e.file || matches!(dir_kind(&e.path, 0), Some(Kind::Book(_)));
        if is_book {
            #[cfg(test)]
            OPENED_LOOKING.with(|n| n.set(n.get() + 1));
            if let Ok(pages) = book::open(&[e.path.to_string_lossy().into_owned()]) {
                all.entry(book::identity(&pages)).or_default().push(e.path);
            }
        } else if depth < 3 {
            index(&e.path, depth + 1, all);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::Progress;

    /// A series folder of volumes with a cover picture or two beside them (cover.jpg,
    /// folder.jpg, as library tools leave them) is a folder, its volumes listed and that picture
    /// its cover; one of many pictures with a stray archive is still a book of those pictures,
    /// and a folder with a picture alone is a book of one page.
    #[test]
    fn a_series_folder_with_a_cover_picture_is_a_folder() {
        let d = std::env::temp_dir().join(format!("kpw6-shelf-seriescover-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mk = |p: &str, data: &[u8]| {
            let f = d.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, data).unwrap();
        };
        let cbz = book::tests::zip(&[("1.png", b"a", false), ("2.png", b"b", false)]);
        mk("L/Series/a.png", b"x");
        mk("L/Series/Cover.JPG", b"x");
        mk("L/Series/Vol 1.cbz", &cbz);
        mk("L/Series/Vol 2/1.png", b"x");
        mk("L/Chapter/1.png", b"x");
        mk("L/Chapter/2.png", b"x");
        mk("L/Chapter/3.png", b"x");
        mk("L/Chapter/4.png", b"x");
        mk("L/Chapter/extras.zip", &cbz);
        mk("L/Single/only.png", b"x");
        mk("L/Plain/v1.cbz", &cbz);
        mk("L/Plain/folder.png", b"x");
        let items = scan(&d.join("L")).unwrap();
        let got: Vec<(&str, &Kind)> = items.iter().map(|i| (i.name.as_str(), &i.kind)).collect();
        assert_eq!(
            got,
            [
                ("Plain", &Kind::Folder(1)),
                ("Series", &Kind::Folder(2)),
                ("Chapter", &Kind::Book(4)),
                ("Single", &Kind::Book(1))
            ]
        );
        let inner: Vec<String> = scan(&d.join("L/Series")).unwrap().into_iter().map(|i| i.name).collect();
        assert_eq!(inner, ["Vol 1", "Vol 2"], "its volumes, the pictures not");
        // Its cover: a picture named as a cover first, else the first by name.
        assert_eq!(first_book(&d.join("L/Series")), Some(d.join("L/Series/Cover.JPG")));
        assert_eq!(first_book(&d.join("L/Plain")), Some(d.join("L/Plain/folder.png")));
        std::fs::remove_file(d.join("L/Series/Cover.JPG")).unwrap();
        assert_eq!(first_book(&d.join("L/Series")), Some(d.join("L/Series/a.png")));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn covers_and_links() {
        let d = std::env::temp_dir().join(format!("kpw6-shelf-covers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mk = |p: &str, data: &[u8]| {
            let f = d.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, data).unwrap();
        };
        let cbz = std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/zip/zip64-fz.cbz")).unwrap();
        // The cover is the first book by name that opens: not the broken one before it.
        mk("A/Vol 1.cbz", b"not a zip");
        mk("A/Vol 2.cbz", &cbz);
        mk("A/Vol 10.cbz", &cbz);
        assert_eq!(first_book(&d.join("A")), Some(d.join("A/Vol 2.cbz")));
        // A folder of images counts as a book, in name order with the archives.
        mk("B/b.cbz", &cbz);
        mk("B/a/1.jpg", b"x");
        assert_eq!(first_book(&d.join("B")), Some(d.join("B/a")));
        // No book at the top: the first folder's first book.
        mk("C/notes.txt", b"x");
        mk("C/s2/x.cbz", &cbz);
        mk("C/s10/x.cbz", &cbz);
        mk("C/empty/readme.txt", b"x");
        assert_eq!(first_book(&d.join("C")), Some(d.join("C/s2/x.cbz")));
        assert_eq!(first_book(&d.join("C/empty")), None);
        // Symbolic links count as what they point to; a dangling one is left out.
        std::fs::create_dir_all(d.join("L")).unwrap();
        std::os::unix::fs::symlink(d.join("A/Vol 2.cbz"), d.join("L/linked.cbz")).unwrap();
        std::os::unix::fs::symlink(d.join("B"), d.join("L/series")).unwrap();
        std::os::unix::fs::symlink(d.join("gone"), d.join("L/dangling.cbz")).unwrap();
        let items = scan(&d.join("L")).unwrap();
        let got: Vec<(&str, &Kind)> = items.iter().map(|i| (i.name.as_str(), &i.kind)).collect();
        let pages = archive_pages(&d.join("A/Vol 2.cbz"));
        assert!(pages > 0);
        assert_eq!(got, vec![("series", &Kind::Folder(2)), ("linked", &Kind::Book(pages))]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn books_folders_and_noise() {
        let d = std::env::temp_dir().join(format!("kpw6-shelf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let mk = |p: &str, data: &[u8]| {
            let f = d.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, data).unwrap();
        };
        mk("Vol 10/p1.jpg", b"x");
        mk("Vol 2/p1.jpg", b"x");
        mk("Vol 2/p2.png", b"x");
        mk("Series/ch1/1.jpg", b"x");
        mk("Series/ch2/1.jpg", b"x");
        mk("Series/notes.txt", b"x");
        mk("empty/readme.txt", b"x");
        mk(".hidden/1.jpg", b"x");
        mk("bad.cbz", b"not a zip");
        mk("Book.EPUB", b"not a zip either");
        mk("notes.txt", b"x");
        let items = scan(&d).unwrap();
        let got: Vec<(&str, &Kind)> = items.iter().map(|i| (i.name.as_str(), &i.kind)).collect();
        assert_eq!(
            got,
            vec![
                ("Series", &Kind::Folder(2)),
                ("bad", &Kind::Book(0)),
                ("Book", &Kind::Book(0)),
                ("Vol 2", &Kind::Book(2)),
                ("Vol 10", &Kind::Book(1))
            ]
        );
        let inner = scan(&d.join("Series")).unwrap();
        assert_eq!(inner.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["ch1", "ch2"]);
        // Progress comes from the reader's progress file, keyed by the book's path.
        let state = d.join("progress.txt");
        let vol2 = &items[3];
        assert_eq!(vol2.progress(&state), None);
        Progress::new(&state, &[vol2.arg()]).save(1, 0, "p2.png").unwrap();
        assert_eq!(vol2.progress(&state), Some((2, 2)));
        // A page added before it: the place follows the page, as the reader's does.
        mk("Vol 2/p0.jpg", b"x");
        let names: Vec<String> = book::open(&[vol2.arg()]).unwrap().iter().map(book::Page::name).collect();
        let at = crate::progress::resolve(&Progress::new(&state, &[vol2.arg()]).load().unwrap(), &names);
        assert_eq!(at, Some((2, 0)));
        assert_eq!(vol2.progress(&state), Some((3, 3)));
        // The page gone (renamed): no place, and the reader opens it at the start.
        std::fs::rename(d.join("Vol 2/p2.png"), d.join("Vol 2/p2-renamed.png")).unwrap();
        assert_eq!(vol2.progress(&state), None);
        std::fs::rename(d.join("Vol 2/p2-renamed.png"), d.join("Vol 2/p2.png")).unwrap();
        std::fs::remove_file(d.join("Vol 2/p0.jpg")).unwrap();
        // The last read first: Vol 10, then the folder (a chapter in it), then Vol 2; the rest as
        // they were.
        Progress::new(&state, &[d.join("Series/ch2").to_string_lossy().into_owned()]).save(0, 0, "1.jpg").unwrap();
        Progress::new(&state, &[items[4].arg()]).save(0, 0, "p1.jpg").unwrap();
        let mut by_recent = items.clone();
        sort_recent(&mut by_recent, &state, &d);
        assert_eq!(
            by_recent.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            ["Vol 10", "Series", "Vol 2", "bad", "Book"]
        );
        // Reading on still goes by name: Vol 2, then Vol 10 (the folder is not a book, and the
        // archives that do not open are passed over).
        assert_eq!(reading_order(&by_recent).iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["Vol 2", "Vol 10"]);
        // Nothing read (no progress file): the order stays as it is.
        sort_recent(&mut by_recent, &d.join("none.txt"), &d);
        assert_eq!(
            by_recent.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            ["Vol 10", "Series", "Vol 2", "bad", "Book"]
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A book moved into a folder, renamed or both (over USB, or another file manager) keeps
    /// its place, found by what is inside it: the same pages with the same contents. Another
    /// book of the same size with pages of the same names is not taken for it, and a copy left
    /// where the first one was keeps the place to itself.
    #[test]
    fn a_book_moved_or_renamed_keeps_its_place() {
        let d = std::env::temp_dir().join(format!("kpw6-shelf-moved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("Series")).unwrap();
        let state = d.join("progress.txt");
        let zip = |tag: u8| {
            let pages: Vec<(String, Vec<u8>)> = (1..=3).map(|i| (format!("p{i}.jpg"), vec![tag, i])).collect();
            let entries: Vec<(&str, &[u8], bool)> =
                pages.iter().map(|(n, b)| (n.as_str(), b.as_slice(), false)).collect();
            crate::book::tests::zip(&entries)
        };
        let path = |p: &str| d.join(p).to_string_lossy().into_owned();
        let read_at = |p: &str, file: usize| {
            let pages = book::open(&[path(p)]).unwrap();
            let name = pages[file].name();
            Progress::new(&state, &[path(p)]).with_id(book::identity(&pages)).save(file, 0, &name).unwrap();
        };
        let place = |p: &str| {
            let pages = book::open(&[path(p)]).unwrap();
            let names: Vec<String> = pages.iter().map(book::Page::name).collect();
            let saved = Progress::new(&state, &[path(p)]).with_id(book::identity(&pages)).load();
            saved.and_then(|s| crate::progress::resolve(&s, &names))
        };
        let shelf_place = |dir: &str, name: &str| {
            let items = scan(&d.join(dir)).unwrap();
            items.iter().find(|i| i.name == name).unwrap().progress(&state)
        };
        std::fs::write(d.join("Vol 1.cbz"), zip(1)).unwrap();
        std::fs::write(d.join("Vol 2.cbz"), zip(2)).unwrap();
        read_at("Vol 1.cbz", 2);
        // Moved into the series' folder and renamed.
        std::fs::rename(d.join("Vol 1.cbz"), d.join("Series/第1卷.cbz")).unwrap();
        assert_eq!(place("Series/第1卷.cbz"), Some((2, 0)));
        assert_eq!(shelf_place("Series", "第1卷"), Some((3, 3)));
        // The same size and page names, other pictures: not the book read.
        assert_eq!(place("Vol 2.cbz"), None);
        assert_eq!(shelf_place("", "Vol 2"), None);
        // Read on where it is now: one place kept, under its new name.
        read_at("Series/第1卷.cbz", 1);
        assert_eq!(crate::progress::keys(&state).len(), 1, "{:?}", crate::progress::keys(&state));
        // A copy left in the old place: each keeps to its own.
        std::fs::copy(d.join("Series/第1卷.cbz"), d.join("Vol 1.cbz")).unwrap();
        assert_eq!(place("Vol 1.cbz"), None);
        assert_eq!(place("Series/第1卷.cbz"), Some((1, 0)));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_last_book_read_passes_over_one_gone() {
        let d = std::env::temp_dir().join(format!("kpw6-shelf-last-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let root = d.join("comics");
        std::fs::create_dir_all(&root).unwrap();
        for n in ["a.cbz", "b.cbz", "c.cbz"] {
            std::fs::write(root.join(n), b"x").unwrap();
        }
        std::fs::write(d.join("outside.cbz"), b"x").unwrap();
        let state = d.join("progress.txt");
        let read = |p: &Path| Progress::new(&state, &[p.to_string_lossy().into_owned()]).save(0, 0, "1.jpg").unwrap();
        let root_c = std::fs::canonicalize(&root).unwrap();
        assert_eq!(last_read(&state, &root), None);
        read(&root.join("a.cbz"));
        read(&root.join("b.cbz"));
        read(&d.join("outside.cbz"));
        assert_eq!(last_read(&state, &root), Some(root_c.join("b.cbz")));
        // b deleted, then renamed: a, read before it, is the one to go on with.
        std::fs::remove_file(root.join("b.cbz")).unwrap();
        assert_eq!(last_read(&state, &root), Some(root_c.join("a.cbz")));
        std::fs::rename(root.join("a.cbz"), root.join("a2.cbz")).unwrap();
        assert_eq!(last_read(&state, &root), None);
        // A chapter online read after c: the comic is what goes on, even once c is gone.
        read(&root.join("c.cbz"));
        read(Path::new("pica:x:1"));
        assert_eq!(last_read(&state, &root), None);
        read(&root.join("a2.cbz"));
        std::fs::remove_file(root.join("a2.cbz")).unwrap();
        assert_eq!(last_read(&state, &root), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Books read and moved since (into a folder, renamed) keep their place in the 最近读 order,
    /// and so does the folder they are in now; a look-alike of one does not take its place.
    #[test]
    fn books_moved_since_keep_their_place_among_the_recent() {
        let d = std::env::temp_dir().join(format!("kpw6-shelf-recent-moved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("Series")).unwrap();
        let zip = |tag: u8| {
            let pages: Vec<(String, Vec<u8>)> = (1..=3).map(|i| (format!("p{i}.jpg"), vec![tag, i])).collect();
            let entries: Vec<(&str, &[u8], bool)> =
                pages.iter().map(|(n, b)| (n.as_str(), b.as_slice(), false)).collect();
            crate::book::tests::zip(&entries)
        };
        for (n, tag) in [("a.cbz", 1), ("b.cbz", 2), ("c.cbz", 3), ("d.cbz", 4)] {
            std::fs::write(d.join(n), zip(tag)).unwrap();
        }
        let state = d.join("progress.txt");
        let read = |p: &Path| {
            let arg = p.to_string_lossy().into_owned();
            let pages = book::open(std::slice::from_ref(&arg)).unwrap();
            Progress::new(&state, &[arg]).with_id(book::identity(&pages)).save(0, 0, &pages[0].name()).unwrap();
        };
        // Read c, then a, then b (b last).
        for n in ["c.cbz", "a.cbz", "b.cbz"] {
            read(&d.join(n));
        }
        // b into the series folder, renamed; a renamed where it is; d is a look-alike of b's.
        std::fs::rename(d.join("b.cbz"), d.join("Series/第2卷.cbz")).unwrap();
        std::fs::rename(d.join("a.cbz"), d.join("a 改名.cbz")).unwrap();
        let order = |dir: &Path| {
            let mut items = scan(dir).unwrap();
            sort_recent(&mut items, &state, &d);
            items.iter().map(|i| i.name.clone()).collect::<Vec<_>>()
        };
        assert_eq!(order(&d), ["Series", "a 改名", "c", "d"]);
        assert_eq!(order(&d.join("Series")), ["第2卷"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The book read last, moved into a folder and renamed since (over USB), is still the one to
    /// go on with, found by what it is made of; not one alike in size and page names, and not
    /// when two copies of it could be meant.
    #[test]
    fn the_last_book_read_is_found_after_a_move() {
        let d = std::env::temp_dir().join(format!("kpw6-shelf-last-moved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let root = d.join("comics");
        std::fs::create_dir_all(root.join("Series/Vols")).unwrap();
        let zip = |tag: u8| {
            let pages: Vec<(String, Vec<u8>)> = (1..=3).map(|i| (format!("p{i}.jpg"), vec![tag, i])).collect();
            let entries: Vec<(&str, &[u8], bool)> =
                pages.iter().map(|(n, b)| (n.as_str(), b.as_slice(), false)).collect();
            crate::book::tests::zip(&entries)
        };
        std::fs::write(root.join("a.cbz"), zip(1)).unwrap();
        std::fs::write(root.join("b.cbz"), zip(2)).unwrap();
        let state = d.join("progress.txt");
        let read = |p: &Path| {
            let arg = p.to_string_lossy().into_owned();
            let pages = book::open(std::slice::from_ref(&arg)).unwrap();
            Progress::new(&state, &[arg]).with_id(book::identity(&pages)).save(1, 0, &pages[1].name()).unwrap();
        };
        read(&root.join("a.cbz"));
        read(&root.join("b.cbz"));
        let moved = root.join("Series/Vols/第2卷.cbz");
        std::fs::rename(root.join("b.cbz"), &moved).unwrap();
        // A look-alike (same size, same page names, other pictures) on the shelf too.
        std::fs::write(root.join("c.cbz"), zip(3)).unwrap();
        assert_eq!(last_read(&state, &root), Some(std::fs::canonicalize(&moved).unwrap()));
        // Two copies of it: neither is guessed; the one read before it goes on.
        std::fs::copy(&moved, root.join("copy.cbz")).unwrap();
        forget_moved();
        assert_eq!(last_read(&state, &root), Some(std::fs::canonicalize(root.join("a.cbz")).unwrap()));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Page counts kept with each book's size and modification time: a book left alone is not
    /// opened again (its count is taken even when its inside changed under the same size and
    /// time), one changed in size or time is counted again, one that does not open is not
    /// kept, and the file keeps the books listed last, up to COUNTS_KEPT. Lines of #393 (no id,
    /// no place) still read.
    #[test]
    fn books_are_found_by_name_in_subfolders_in_any_case_and_width() {
        let d = std::env::temp_dir().join(format!("kpw6-shelf-find-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let shelf = d.join("comics");
        let one = book::tests::zip(&[("1.png", b"a", false)]);
        for p in [
            "One Piece/Vol 01.cbz",
            "One Piece/Vol 02.cbz",
            "杂志/ＯＮＥ　ＰＩＥＣＥ 特别篇.cbz",
            "one piece 外传.cbz",
            "Naruto 01.cbz",
        ] {
            let f = shelf.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, &one).unwrap();
        }
        // A folder of pictures named so: a book.
        let pics = shelf.join("画集/One Piece 画集");
        std::fs::create_dir_all(&pics).unwrap();
        std::fs::write(pics.join("1.png"), b"x").unwrap();
        let mut kept = Kept::load(&d.join("kept.tsv"));
        let names =
            |q: &str, kept: &mut Kept| -> Vec<String> { find(&shelf, q, kept).into_iter().map(|i| i.name).collect() };
        assert_eq!(
            names("one PIECE", &mut kept),
            ["One Piece", "one piece 外传", "ＯＮＥ　ＰＩＥＣＥ 特别篇", "One Piece 画集"]
        );
        assert_eq!(names("ｖｏｌ 02", &mut kept), ["Vol 02"]);
        assert_eq!(names("piece 外传", &mut kept), ["one piece 外传"]);
        assert!(names("  ", &mut kept).is_empty());
        assert!(names("bleach", &mut kept).is_empty());
        let found = find(&shelf, "naruto", &mut kept);
        assert_eq!(found[0].kind, Kind::Book(1));
        assert_eq!(found[0].path, shelf.join("Naruto 01.cbz"));
    }

    #[test]
    fn books_are_found_by_pinyin_initials_after_plain_matches() {
        let d = std::env::temp_dir().join(format!("kpw6-shelf-initials-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let shelf = d.join("comics");
        let one = book::tests::zip(&[("1.png", b"a", false)]);
        for p in ["火影忍者/火影忍者 第 01 卷.cbz", "樂園.cbz", "长老会.cbz", "ly 合集.cbz", "海贼王.cbz"]
        {
            let f = shelf.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, &one).unwrap();
        }
        let mut kept = Kept::load(&d.join("kept.tsv"));
        let names =
            |q: &str, kept: &mut Kept| -> Vec<String> { find(&shelf, q, kept).into_iter().map(|i| i.name).collect() };
        // The first letters of each character's pinyin, spaces in the name passed over.
        assert_eq!(names("hyrz", &mut kept), ["火影忍者", "火影忍者 第 01 卷"]);
        assert_eq!(names("HYRZ 01", &mut kept), ["火影忍者 第 01 卷"]);
        // A character read more than one way: any of them (长 chang, zhang); traditional too (樂).
        assert_eq!(names("zlh", &mut kept), ["长老会"]);
        assert_eq!(names("clh", &mut kept), ["长老会"]);
        assert_eq!(names("yy", &mut kept), ["樂園"]);
        // A title that has the letters themselves comes before one that has them as initials.
        assert_eq!(names("ly", &mut kept), ["ly 合集", "樂園"]);
        assert!(names("hzwx", &mut kept).is_empty());
    }

    #[test]
    fn books_are_found_by_full_pinyin_between_plain_and_initials_matches() {
        let d = std::env::temp_dir().join(format!("kpw6-shelf-pinyin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let shelf = d.join("comics");
        let one = book::tests::zip(&[("1.png", b"a", false)]);
        for p in ["火影忍者.cbz", "是韩爱你.cbz", "山海经.cbz", "shan 合集.cbz", "长".repeat(80).as_str()]
        {
            let f = shelf.join(if p.ends_with(".cbz") { p.to_string() } else { format!("{p}.cbz") });
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, &one).unwrap();
        }
        let mut kept = Kept::load(&d.join("kept.tsv"));
        let names =
            |q: &str, kept: &mut Kept| -> Vec<String> { find(&shelf, q, kept).into_iter().map(|i| i.name).collect() };
        // Whole syllables, the last one unfinished, and whole syllables mixed with initials.
        for q in ["huoying", "huoyingrenzhe", "huoy", "huoyrz", "yingren", "HuoYing"] {
            assert_eq!(names(q, &mut kept), ["火影忍者"], "{q}");
        }
        // Any reading of each character (者: zhe, zhu).
        assert_eq!(names("renzhu", &mut kept), ["火影忍者"]);
        assert!(names("huoyingx", &mut kept).is_empty());
        // As written first, then by whole pinyin, then by initials only.
        assert_eq!(names("shan", &mut kept), ["shan 合集", "山海经", "是韩爱你"]);
        // A long title of characters read more than one way: still found, and quickly.
        let t = std::time::Instant::now();
        assert_eq!(names(&"zhang".repeat(8), &mut kept).len(), 1);
        assert!(names(&format!("{}x", "chang".repeat(8)), &mut kept).is_empty());
        assert!(t.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn page_counts_are_kept_while_the_book_is_unchanged() {
        let d = std::env::temp_dir().join(format!("kpw6-shelf-counts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let shelf = d.join("comics");
        std::fs::create_dir_all(&shelf).unwrap();
        let counts = d.join("shelf-pages.tsv");
        let two = book::tests::zip(&[("1.png", b"a", false), ("2.png", b"b", false)]);
        let three = book::tests::zip(&[("1.png", b"a", false), ("2.png", b"b", false), ("3.png", b"c", false)]);
        std::fs::write(shelf.join("a.cbz"), &two).unwrap();
        std::fs::write(shelf.join("b.cbz"), b"half copied").unwrap();
        let kinds = |dir: &Path| -> Vec<Kind> {
            let mut k = Kept::load(&counts);
            let v = scan_kept(dir, &mut k).unwrap().into_iter().map(|i| i.kind).collect();
            k.save();
            v
        };
        assert_eq!(kinds(&shelf), [Kind::Book(2), Kind::Book(0)]);
        let text = std::fs::read_to_string(&counts).unwrap();
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.ends_with(&format!("\t-\t{}\n", shelf.join("a.cbz").display())), "{text}");
        assert_eq!(text.lines().nth(1).unwrap().split('\t').nth(2), Some("2"), "{text}");
        // Not opened again while its size and time stay: garbage of the same size reads as 2.
        let mtime = std::fs::metadata(shelf.join("a.cbz")).unwrap().modified().unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(shelf.join("a.cbz")).unwrap();
        std::os::unix::fs::FileExt::write_all_at(&f, &vec![b'x'; two.len()], 0).unwrap();
        f.set_modified(mtime).unwrap();
        drop(f);
        assert_eq!(kinds(&shelf), [Kind::Book(2), Kind::Book(0)]);
        assert_eq!(scan(&shelf).unwrap()[0].kind, Kind::Book(0), "scan opens it");
        // Another time: counted again (and a book that now opens is kept).
        f_touch(&shelf.join("a.cbz"), mtime + std::time::Duration::from_secs(2));
        std::fs::write(shelf.join("b.cbz"), &three).unwrap();
        assert_eq!(kinds(&shelf), [Kind::Book(0), Kind::Book(3)]);
        // Another size: counted again.
        std::fs::write(shelf.join("a.cbz"), &three).unwrap();
        f_touch(&shelf.join("a.cbz"), mtime + std::time::Duration::from_secs(2));
        assert_eq!(kinds(&shelf), [Kind::Book(3), Kind::Book(3)]);
        // Other folders' counts stay, the ones listed last first, up to COUNTS_KEPT.
        let other = d.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("c.cbz"), &two).unwrap();
        assert_eq!(kinds(&other), [Kind::Book(2)]);
        let text = std::fs::read_to_string(&counts).unwrap();
        let paths: Vec<&str> = text.lines().skip(1).map(|l| l.rsplit('\t').next().unwrap()).collect();
        let p = |d: &Path, n: &str| d.join(n).to_string_lossy().into_owned();
        assert_eq!(paths[0], p(&other, "c.cbz"));
        assert_eq!(paths.len(), 3);
        // What an older version wrote (no header: other page order) is not used; many lines
        // are cut to COUNTS_KEPT.
        let (len, t) = stamp(&other.join("c.cbz")).unwrap();
        let line = format!("{len}\t{t}\t7\tid\t-\t-\t{}\n", p(&other, "c.cbz"));
        std::fs::write(&counts, &line).unwrap();
        assert_eq!(kinds(&other), [Kind::Book(2)], "counted again");
        let mut many = format!("{KEPT_HEADER}{line}");
        many += &(0..COUNTS_KEPT + 10).map(|i| format!("1\t1\t1\tid\t-\t-\t/gone/{i}.cbz\n")).collect::<String>();
        std::fs::write(&counts, many).unwrap();
        assert_eq!(kinds(&other), [Kind::Book(7)], "taken from the kept line");
        std::fs::write(other.join("c.cbz"), &three).unwrap();
        assert_eq!(kinds(&other), [Kind::Book(3)]);
        let text = std::fs::read_to_string(&counts).unwrap();
        assert_eq!(text.lines().count(), COUNTS_KEPT + 1);
        assert!(text.starts_with(&format!("{KEPT_HEADER}{}\t", three.len())), "the book listed now is kept");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The place a book's line on the shelf shows, from what is kept: the same as
    /// `progress_in` gives, without opening the book again while it and its saved place stay;
    /// found again when the place changes, the book changes, or the book was moved (its place
    /// saved under a path gone since, found by what it is made of).
    #[test]
    fn saved_places_are_kept_while_book_and_place_stay() {
        let d = std::env::temp_dir().join(format!("kpw6-shelf-places-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let shelf = d.join("comics");
        std::fs::create_dir_all(&shelf).unwrap();
        let (counts, state) = (d.join("shelf-pages.tsv"), d.join("progress"));
        let three = book::tests::zip(&[("1.png", b"a", false), ("2.png", b"b", false), ("3.png", b"c", false)]);
        std::fs::write(shelf.join("a.cbz"), &three).unwrap();
        std::fs::write(shelf.join("unread.cbz"), book::tests::zip(&[("x.png", b"x", false)])).unwrap();
        let a = [shelf.join("a.cbz").to_string_lossy().into_owned()];
        let save = |args: &[String], i: usize| {
            let pages = book::open(args).unwrap();
            let id = book::identity(&pages);
            crate::progress::Progress::new(&state, args).with_id(id).save(i, 0, &pages[i].name()).unwrap();
        };
        save(&a, 1);
        let places = || -> Vec<Option<(usize, usize)>> {
            let mut k = Kept::load(&counts);
            let items = scan_kept(&shelf, &mut k).unwrap();
            let table = Table::read(&state);
            let v: Vec<_> = items.iter().map(|i| k.progress(i, &table)).collect();
            let plain: Vec<_> = items.iter().map(|i| i.progress_in(&table)).collect();
            k.save();
            assert_eq!(v, plain, "as progress_in gives");
            v
        };
        assert_eq!(places(), [Some((2, 3)), None]);
        assert!(std::fs::read_to_string(&counts).unwrap().contains(":1\t"));
        // Each book opened once, the first time; none the next.
        let opened = || {
            let mut k = Kept::load(&counts);
            let items = scan_kept(&shelf, &mut k).unwrap();
            let table = Table::read(&state);
            let _: Vec<_> = items.iter().map(|i| k.progress(i, &table)).collect();
            k.save();
            k.opened
        };
        std::fs::remove_file(&counts).unwrap();
        assert_eq!(opened(), 2, "a.cbz counted and placed in one open, unread.cbz counted");
        assert_eq!(opened(), 0);
        // Kept: a page that would be found elsewhere, under the same size and time, is not.
        let mtime = std::fs::metadata(&a[0]).unwrap().modified().unwrap();
        let swapped = book::tests::zip(&[("2.png", b"b", false), ("1.png", b"a", false), ("3.png", b"c", false)]);
        assert_eq!(swapped.len(), three.len());
        std::fs::write(&a[0], &swapped).unwrap();
        f_touch(Path::new(&a[0]), mtime);
        let mut k = Kept::load(&counts);
        let items = scan_kept(&shelf, &mut k).unwrap();
        assert_eq!(k.progress(&items[0], &Table::read(&state)), Some((2, 3)), "not opened again");
        // A new place: found again.
        std::fs::write(&a[0], &three).unwrap();
        f_touch(Path::new(&a[0]), mtime);
        save(&a, 2);
        assert_eq!(places(), [Some((3, 3)), None]);
        // The book moved: its place is found by what it is made of.
        std::fs::rename(&a[0], shelf.join("b.cbz")).unwrap();
        assert_eq!(places(), [Some((3, 3)), None]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// 新拷入: books that came onto the shelf since the order was first chosen come first, the
    /// newest first, and a folder where its newest book is. Nothing but the order they were
    /// found in counts: not a file's modified time (a copy from Windows keeps the old one, the
    /// Kindle's clock can jump), and a book moved into a folder or renamed is the same book.
    #[test]
    fn books_copied_in_since_come_first() {
        let d = std::env::temp_dir().join(format!("kpw6-shelf-arrived-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let root = d.join("comics");
        std::fs::create_dir_all(root.join("Series")).unwrap();
        let zip = |tag: u8| {
            let pages: Vec<(String, Vec<u8>)> = (1..=3).map(|i| (format!("p{i}.jpg"), vec![tag, i])).collect();
            let entries: Vec<(&str, &[u8], bool)> =
                pages.iter().map(|(n, b)| (n.as_str(), b.as_slice(), false)).collect();
            crate::book::tests::zip(&entries)
        };
        let put = |p: &str, tag: u8, when: std::time::SystemTime| {
            let f = root.join(p);
            std::fs::write(&f, zip(tag)).unwrap();
            f_touch(&f, when);
        };
        let long_ago = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(10 * 365 * 86400);
        put("a.cbz", 1, std::time::SystemTime::now());
        put("b.cbz", 2, future);
        put("Series/v1.cbz", 3, long_ago);
        let file = d.join("shelf-arrived.tsv");
        let kept_file = d.join("shelf-pages.tsv");
        let order = |dir: &Path| {
            let mut kept = Kept::load(&kept_file);
            let mut arrived = Arrived::load(&file);
            let mut items = scan_kept(dir, &mut kept).unwrap();
            sort_arrived(&mut items, &root, &mut arrived, &mut kept);
            arrived.save();
            kept.save();
            items.iter().map(|i| i.name.clone()).collect::<Vec<_>>()
        };
        // The first time: what is there was there before, in the usual order.
        assert_eq!(order(&root), ["Series", "a", "b"]);
        // Copied in since, with an old modified time (as from Windows): first.
        put("c.cbz", 4, long_ago);
        assert_eq!(order(&root), ["c", "Series", "a", "b"]);
        // A new volume in the series, later still: the folder comes first, the volume first in it.
        put("Series/v2.cbz", 5, long_ago);
        assert_eq!(order(&root), ["Series", "c", "a", "b"]);
        assert_eq!(order(&root.join("Series")), ["v2", "v1"]);
        // Renamed, moved into the folder, touched to a far-off time: none of it is new.
        std::fs::rename(root.join("a.cbz"), root.join("a 改名.cbz")).unwrap();
        std::fs::rename(root.join("b.cbz"), root.join("Series/v0.cbz")).unwrap();
        f_touch(&root.join("Series/v1.cbz"), future);
        assert_eq!(order(&root), ["Series", "c", "a 改名"]);
        assert_eq!(order(&root.join("Series")), ["v2", "v0", "v1"]);
        // A folder opened for the first time after the order was chosen: its books were there.
        // (Its volumes found then, not before: the shelf was looked through the first time.)
        assert!(crate::atomic::read_text(&file).unwrap().lines().count() >= 5);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Many books read and deleted since (as read volumes are): the home screen's lists look
    /// through the shelf once for where any of them went, not once for each.
    #[test]
    fn books_deleted_since_cost_one_look_through_the_shelf() {
        let d = std::env::temp_dir().join(format!("kpw6-shelf-gone-many-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let root = d.join("comics");
        let zip = |tag: u32| {
            let b = tag.to_le_bytes();
            crate::book::tests::zip(&[("1.png", &b[..], false), ("2.png", &b[..], false)])
        };
        for s in 0..3 {
            std::fs::create_dir_all(root.join(format!("S{s}"))).unwrap();
            for v in 0..10 {
                std::fs::write(root.join(format!("S{s}/v{v}.cbz")), zip(s * 100 + v)).unwrap();
            }
        }
        let state = d.join("progress.txt");
        let read = |p: &Path| {
            let arg = p.to_string_lossy().into_owned();
            let pages = book::open(std::slice::from_ref(&arg)).unwrap();
            Progress::new(&state, &[arg]).with_id(book::identity(&pages)).save(0, 0, &pages[0].name()).unwrap();
        };
        read(&root.join("S0/v1.cbz"));
        read(&root.join("S1/v2.cbz"));
        // Then 6 books read and deleted (and one moved: found).
        for g in 0..6 {
            let p = root.join(format!("gone{g}.cbz"));
            std::fs::write(&p, zip(9000 + g)).unwrap();
            read(&p);
            if g == 5 {
                std::fs::rename(&p, root.join("S2/moved.cbz")).unwrap();
            } else {
                std::fs::remove_file(&p).unwrap();
            }
        }
        OPENED_LOOKING.with(|n| n.set(0));
        let got = recent_reads(&state, &root, &Default::default(), 12);
        let real = |p: &str| Read::Book(std::fs::canonicalize(root.join(p)).unwrap());
        let got: Vec<Read> = got
            .into_iter()
            .map(|r| match r {
                Read::Book(p) => Read::Book(std::fs::canonicalize(p).unwrap()),
                r => r,
            })
            .collect();
        assert_eq!(got, [real("S2/moved.cbz"), real("S1/v2.cbz"), real("S0/v1.cbz")]);
        let opened = OPENED_LOOKING.with(|n| n.get());
        assert!(opened <= 31, "{opened} books opened for 6 gone");
        // Looked again, nothing changed: nothing opened.
        OPENED_LOOKING.with(|n| n.set(0));
        recent_reads(&state, &root, &Default::default(), 12);
        assert_eq!(OPENED_LOOKING.with(|n| n.get()), 0);
        // A book read, then moved with the reader running: found where it is now.
        read(&root.join("S0/v3.cbz"));
        std::fs::rename(root.join("S0/v3.cbz"), root.join("S1/v3 moved.cbz")).unwrap();
        assert_eq!(
            last_read(&state, &root).and_then(|p| std::fs::canonicalize(p).ok()),
            std::fs::canonicalize(root.join("S1/v3 moved.cbz")).ok()
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    /// What 新拷入 keeps (shelf-arrived.tsv) when it is damaged: a flipped byte in a book's
    /// line still knows that book (by what it is made of), a line cut short by a power cut costs
    /// only itself, and a book copied in since is still new.
    #[test]
    fn a_damaged_arrival_file_makes_no_old_book_new() {
        let d = std::env::temp_dir().join(format!("kpw6-shelf-arrived-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let root = d.join("comics");
        std::fs::create_dir_all(&root).unwrap();
        let zip = |tag: u8| crate::book::tests::zip(&[("1.png", &[tag][..], false), ("2.png", &[tag, 2][..], false)]);
        for (n, t) in [("a.cbz", 1), ("b.cbz", 2), ("c.cbz", 3)] {
            std::fs::write(root.join(n), zip(t)).unwrap();
        }
        let file = d.join("shelf-arrived.tsv");
        let order = || {
            let mut kept = Kept::load(&d.join("shelf-pages.tsv"));
            let mut arrived = Arrived::load(&file);
            let mut items = scan_kept(&root, &mut kept).unwrap();
            sort_arrived(&mut items, &root, &mut arrived, &mut kept);
            arrived.save();
            kept.save();
            items.iter().map(|i| i.name.clone()).collect::<Vec<_>>()
        };
        assert_eq!(order(), ["a", "b", "c"]);
        std::fs::write(root.join("new.cbz"), zip(4)).unwrap();
        assert_eq!(order(), ["new", "a", "b", "c"]);
        // b's path damaged, and the last line cut short.
        let text = crate::atomic::read_text(&file).unwrap();
        let mut raw = text.replace("b.cbz", "b\u{fffd}cbz").into_bytes();
        raw.truncate(raw.len() - 5);
        std::fs::write(&file, raw).unwrap();
        let got = order();
        assert_eq!(got[0], "new", "{got:?}");
        assert_eq!(&got[1..], ["a", "b", "c"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn f_touch(p: &Path, t: std::time::SystemTime) {
        std::fs::OpenOptions::new().write(true).open(p).unwrap().set_modified(t).unwrap();
    }
}
