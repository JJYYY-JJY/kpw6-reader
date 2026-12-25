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

/// What a directory is: a book (it has images), a folder (it has books or folders), or neither.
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
    if images > 0 {
        Some(Kind::Book(images))
    } else if inner > 0 {
        Some(Kind::Folder(inner))
    } else if book::empty(p).is_some() {
        // Pictures only in a format read nowhere here (HEIC and the like): a book that says so.
        Some(Kind::Book(0))
    } else {
        None
    }
}

/// Pages in an archive (0 when it does not open). Reads only the archive's directory at its end.
fn archive_pages(p: &Path) -> usize {
    book::open(&[p.to_string_lossy().into_owned()]).map_or(0, |p| p.len())
}

/// The first book in a folder (depth first), for its cover: the first by name that opens, as
/// `scan` would list it, else the first in its folders. Opens only as many books as it takes.
pub fn first_book(dir: &Path) -> Option<PathBuf> {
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
/// count its pages (the app keeps the counts: [`scan_with_counts`]).
#[cfg(test)]
pub fn scan(dir: &Path) -> Result<Vec<Item>, String> {
    scan_counting(dir, &mut |p| archive_pages(p))
}

/// How many books' page counts `counts_file` keeps (the ones listed last).
const COUNTS_KEPT: usize = 5000;

/// [`scan`], with the page count of each file book kept in `counts_file` under its size and
/// modification time (as covers are), and taken from there while the file is unchanged. Opening
/// a book to count its pages can take long: an EPUB made by KCC has a document for each page,
/// all read for its spine (60 such books of 200 pages took 1.1 s under qemu-arm, Dec 25); the
/// count kept takes a stat. A book that does not open (no pages) is not kept: it may still be
/// copying.
pub fn scan_with_counts(dir: &Path, counts_file: &Path) -> Result<Vec<Item>, String> {
    let text = crate::atomic::read_text(counts_file).unwrap_or_default();
    // path -> (size, mtime in ns, pages), in the file's order.
    let mut kept: Vec<(String, u64, u128, usize)> = text
        .lines()
        .filter_map(|l| {
            let mut f = l.splitn(4, '\t');
            let (len, mtime, pages, path) = (f.next()?, f.next()?, f.next()?, f.next()?);
            Some((path.to_string(), len.parse().ok()?, mtime.parse().ok()?, pages.parse().ok()?))
        })
        .collect();
    let index: std::collections::HashMap<String, usize> =
        kept.iter().enumerate().map(|(i, k)| (k.0.clone(), i)).collect();
    let mut seen: Vec<(String, u64, u128, usize)> = Vec::new();
    let mut changed = false;
    let items = scan_counting(dir, &mut |p| {
        let key = p.to_string_lossy().into_owned();
        let stamp = std::fs::metadata(p).ok().and_then(|m| {
            let t = m.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
            Some((m.len(), t.as_nanos()))
        });
        let Some((len, mtime)) = stamp else { return archive_pages(p) };
        if let Some(&i) = index.get(&key) {
            let k = &kept[i];
            if (k.1, k.2) == (len, mtime) {
                seen.push(k.clone());
                return k.3;
            }
        }
        let n = archive_pages(p);
        if n > 0 {
            seen.push((key, len, mtime, n));
            changed = true;
        }
        n
    })?;
    if changed {
        // Those listed now first, then the rest as they were, up to COUNTS_KEPT.
        let now: std::collections::HashSet<String> = seen.iter().map(|k| k.0.clone()).collect();
        kept.retain(|k| !now.contains(&k.0));
        let all = seen.into_iter().chain(kept).take(COUNTS_KEPT);
        let out: String = all
            .filter(|k| !k.0.contains(['\n', '\t']))
            .map(|(path, len, mtime, n)| format!("{len}\t{mtime}\t{n}\t{path}\n"))
            .collect();
        if let Err(e) = crate::atomic::write(counts_file, out.as_bytes()) {
            elog!("{}: {e}", counts_file.display());
        }
    }
    Ok(items)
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
    let mut hits = Vec::new();
    look_for(root, id, 0, &mut hits);
    let found = match hits.as_slice() {
        [one] => std::fs::canonicalize(one).ok(),
        _ => None,
    };
    seen.insert(key, found.clone());
    found
}

/// What `find_moved` found (or did not) this run, by shelf and book.
static MOVED: std::sync::Mutex<std::collections::BTreeMap<(PathBuf, String), Option<PathBuf>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Forget what `find_moved` found: the shelf changed under a running reader (tests).
#[cfg(test)]
pub fn forget_moved() {
    MOVED.lock().unwrap().clear();
}

/// The books in `dir` and its folders (as `scan` sees them, three folders down) made as `id`,
/// into `hits`; stops looking once there are two.
fn look_for(dir: &Path, id: &str, depth: usize, hits: &mut Vec<PathBuf>) {
    let Ok(entries) = list(dir) else { return };
    for e in entries {
        if hits.len() > 1 {
            return;
        }
        let is_book = e.file || matches!(dir_kind(&e.path, 0), Some(Kind::Book(_)));
        if is_book {
            let made = book::open(&[e.path.to_string_lossy().into_owned()]).map(|p| book::identity(&p));
            if made.is_ok_and(|m| m == id) {
                hits.push(e.path);
            }
        } else if depth < 3 {
            look_for(&e.path, id, depth + 1, hits);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::Progress;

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
    /// kept, and the file keeps the books listed last, up to COUNTS_KEPT.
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
        let kinds =
            |dir: &Path| -> Vec<Kind> { scan_with_counts(dir, &counts).unwrap().into_iter().map(|i| i.kind).collect() };
        assert_eq!(kinds(&shelf), [Kind::Book(2), Kind::Book(0)]);
        let text = std::fs::read_to_string(&counts).unwrap();
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.ends_with(&format!("\t2\t{}\n", shelf.join("a.cbz").display())), "{text}");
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
        let paths: Vec<&str> = text.lines().map(|l| l.rsplit('\t').next().unwrap()).collect();
        let p = |d: &Path, n: &str| d.join(n).to_string_lossy().into_owned();
        assert_eq!(paths, [p(&other, "c.cbz"), p(&shelf, "a.cbz"), p(&shelf, "b.cbz")]);
        let many: String = (0..COUNTS_KEPT + 10).map(|i| format!("1\t1\t1\t/gone/{i}.cbz\n")).collect();
        std::fs::write(&counts, many).unwrap();
        std::fs::write(other.join("c.cbz"), &three).unwrap();
        assert_eq!(kinds(&other), [Kind::Book(3)]);
        let text = std::fs::read_to_string(&counts).unwrap();
        assert_eq!(text.lines().count(), COUNTS_KEPT);
        assert!(text.starts_with(&format!("{}\t", three.len())), "the book listed now is kept");
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn f_touch(p: &Path, t: std::time::SystemTime) {
        std::fs::OpenOptions::new().write(true).open(p).unwrap().set_modified(t).unwrap();
    }
}
