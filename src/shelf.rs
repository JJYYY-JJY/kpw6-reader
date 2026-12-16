//! The local shelf: comics copied onto the Kindle over USB, in /mnt/us/comics (the "comics"
//! folder at the top of the drive; $KPW6_SHELF overrides). A `.cbz` / `.zip` / `.epub` file or a folder of
//! images is a book; a folder of books (a series, say) is a folder, opened like a listing.

use std::path::{Path, PathBuf};

use crate::book::{self, natural_cmp};
use crate::progress::Progress;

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
        let Kind::Book(n) = self.kind else { return None };
        Progress::new(state, &[self.arg()]).load().map(|(f, _, _)| (f.min(n.saturating_sub(1)) + 1, n))
    }
}

fn is_book_file(p: &Path) -> bool {
    p.is_file() && book::has_ext(&p.to_string_lossy(), &book::ARCHIVE_EXT)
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
        let ep = e.path();
        if book::is_image(&name) && ep.is_file() {
            images += 1;
        } else if is_book_file(&ep) || (depth < 3 && ep.is_dir() && dir_kind(&ep, depth + 1).is_some()) {
            inner += 1;
        }
    }
    if images > 0 {
        Some(Kind::Book(images))
    } else if inner > 0 {
        Some(Kind::Folder(inner))
    } else {
        None
    }
}

/// The first book in a folder (depth first), for its cover.
pub fn first_book(dir: &Path) -> Option<PathBuf> {
    let items = scan(dir).ok()?;
    let b = items.iter().find(|i| matches!(i.kind, Kind::Book(n) if n > 0)).map(|i| i.path.clone());
    b.or_else(|| items.iter().filter(|i| matches!(i.kind, Kind::Folder(_))).find_map(|i| first_book(&i.path)))
}

/// The books and folders in `dir`, folders first, each in natural order.
pub fn scan(dir: &Path) -> Result<Vec<Item>, String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut items: Vec<Item> = rd
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .filter_map(|e| {
            let path = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            let kind = if is_book_file(&path) {
                // Counting pages reads only the archive's directory at its end.
                Kind::Book(book::open(&[path.to_string_lossy().into_owned()]).map_or(0, |p| p.len()))
            } else if path.is_dir() {
                dir_kind(&path, 0)?
            } else {
                return None;
            };
            let name = match kind {
                Kind::Book(_) if path.is_file() => name.rsplit_once('.').map_or(name.clone(), |(s, _)| s.to_string()),
                _ => name,
            };
            Some(Item { path, name, kind })
        })
        .collect();
    items.sort_by(|a, b| {
        matches!(b.kind, Kind::Folder(_))
            .cmp(&matches!(a.kind, Kind::Folder(_)))
            .then_with(|| natural_cmp(&a.name, &b.name))
    });
    Ok(items)
}

/// The books among `items` in reading order (by name, as `scan` lists them), whatever order the
/// shelf shows: reading on goes to the next volume, never to the one read before.
pub fn reading_order(items: &[Item]) -> Vec<Item> {
    let mut books: Vec<Item> = items.iter().filter(|b| matches!(b.kind, Kind::Book(_))).cloned().collect();
    books.sort_by(|a, b| natural_cmp(&a.name, &b.name));
    books
}

/// Order `items` by when they were read, the last first (a folder: its book read last); those
/// never read keep their order after them. `state` is the progress file.
pub fn sort_recent(items: &mut [Item], state: &Path) {
    let keys = crate::progress::keys(state);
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

#[cfg(test)]
mod tests {
    use super::*;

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
        // The last read first: Vol 10, then the folder (a chapter in it), then Vol 2; the rest as
        // they were.
        Progress::new(&state, &[d.join("Series/ch2").to_string_lossy().into_owned()]).save(0, 0, "1.jpg").unwrap();
        Progress::new(&state, &[items[4].arg()]).save(0, 0, "p1.jpg").unwrap();
        let mut by_recent = items.clone();
        sort_recent(&mut by_recent, &state);
        assert_eq!(
            by_recent.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            ["Vol 10", "Series", "Vol 2", "bad", "Book"]
        );
        // Reading on still goes by name: Vol 2, then Vol 10 (the folder is not a book).
        assert_eq!(
            reading_order(&by_recent).iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            ["bad", "Book", "Vol 2", "Vol 10"]
        );
        // Nothing read (no progress file): the order stays as it is.
        sort_recent(&mut by_recent, &d.join("none.txt"));
        assert_eq!(
            by_recent.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(),
            ["Vol 10", "Series", "Vol 2", "bad", "Book"]
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
