//! Reading position per book, kept in one small text file (one line per book, most recent first).
//!
//! A book is identified by its command-line arguments, made absolute. The saved page's name is
//! kept too, so a book whose files changed (pages added or removed) still reopens on the same
//! page when that page still exists. Writes go to a temporary file that is then renamed over the
//! old one, so a crash or power loss leaves either the old or the new state, never a torn file.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Books remembered (oldest dropped first), of each kind: chapters read online ("pica:…" keys,
/// one per chapter) and books on the Kindle. Counted apart, so reading a long series online does
/// not push the local books' places out.
const MAX_BOOKS: usize = 200;

fn online(key: &str) -> bool {
    key.starts_with("pica:")
}

pub struct Progress {
    path: PathBuf,
    key: String,
    keep: usize,
}

/// A saved position: (file index, page within the file, file's page name).
pub type Saved = (usize, usize, String);

impl Progress {
    pub fn new(path: &Path, args: &[String]) -> Self {
        Progress { path: path.to_path_buf(), key: key(args), keep: MAX_BOOKS }
    }

    /// Remember `n` of each kind in this file instead of `MAX_BOOKS`.
    pub fn keeping(self, n: usize) -> Self {
        Progress { keep: n.max(1), ..self }
    }

    fn lines(&self) -> Vec<String> {
        crate::atomic::read_text(&self.path).map(|s| s.lines().map(str::to_owned).collect()).unwrap_or_default()
    }

    pub fn load(&self) -> Option<Saved> {
        self.lines().iter().find_map(|l| parse(l).filter(|(k, _)| *k == self.key).map(|(_, s)| s))
    }

    pub fn save(&self, file: usize, page: usize, name: &str) -> Result<(), String> {
        let mine = format!("{}\t{file}\t{page}\t{}", self.key, clean(name));
        let others =
            self.lines().into_iter().filter(|l| l.split('\t').next() != Some(&self.key) && l.split('\t').count() == 4);
        let mut kept = [0usize; 2];
        let body: Vec<String> = std::iter::once(mine)
            .chain(others)
            .filter(|l| {
                let n = &mut kept[online(l.split('\t').next().unwrap_or_default()) as usize];
                *n += 1;
                *n <= self.keep
            })
            .collect();
        crate::atomic::write(&self.path, (body.join("\n") + "\n").as_bytes())
            .map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

/// A book's key: its arguments made absolute.
fn key(args: &[String]) -> String {
    let key = args
        .iter()
        .map(|a| fs::canonicalize(a).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| a.clone()))
        .collect::<Vec<_>>()
        .join("|");
    clean(&key)
}

/// One line of the file: (key, saved position).
fn parse(l: &str) -> Option<(&str, Saved)> {
    let mut f = l.split('\t');
    let k = f.next()?;
    Some((k, (f.next()?.parse().ok()?, f.next()?.parse().ok()?, f.next()?.to_owned())))
}

/// Every saved position, read from the file once: for a list of books (a shelf of hundreds
/// would otherwise read the file once per book).
pub struct Table(HashMap<String, Saved>);

impl Table {
    pub fn read(path: &Path) -> Self {
        let mut m = HashMap::new();
        for l in crate::atomic::read_text(path).unwrap_or_default().lines() {
            if let Some((k, s)) = parse(l) {
                // The file keeps the most recent first, and that is the one `load` finds.
                m.entry(k.to_owned()).or_insert(s);
            }
        }
        Table(m)
    }

    /// What `Progress::new(path, args).load()` would give.
    pub fn get(&self, args: &[String]) -> Option<&Saved> {
        self.0.get(&key(args))
    }
}

/// Every book's key, the one read last first.
pub fn keys(path: &Path) -> Vec<String> {
    crate::atomic::read_text(path)
        .map(|s| s.lines().filter_map(|l| l.split('\t').next().filter(|k| !k.is_empty()).map(str::to_owned)).collect())
        .unwrap_or_default()
}

/// The key of the book saved last (the file keeps the most recent first).
pub fn latest(path: &Path) -> Option<String> {
    crate::atomic::read_text(path).ok()?.lines().next()?.split('\t').next().filter(|k| !k.is_empty()).map(str::to_owned)
}

/// Where a saved position lands in the current list of page names: the same index if the name
/// still matches, else wherever that name moved to, else nowhere.
pub fn resolve(saved: &Saved, names: &[String]) -> Option<(usize, usize)> {
    let (file, page, name) = saved;
    if names.get(*file) == Some(name) {
        return Some((*file, *page));
    }
    names.iter().position(|n| n == name).map(|i| (i, *page))
}

/// Tabs and newlines would break the line format.
fn clean(s: &str) -> String {
    s.replace(['\t', '\n', '\r'], " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_reads_what_load_reads() {
        let d = std::env::temp_dir().join(format!("kpw6-progress-table-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("books")).unwrap();
        let state = d.join("progress.txt");
        let book = |n: &str| d.join("books").join(n).to_string_lossy().into_owned();
        for n in ["a.cbz", "b.cbz", "c.cbz"] {
            fs::write(book(n), b"x").unwrap();
        }
        // Nothing saved yet (no file).
        assert_eq!(Table::read(&state).get(&[book("a.cbz")]), None);
        Progress::new(&state, &[book("a.cbz")]).save(1, 0, "p1").unwrap();
        Progress::new(&state, &[book("b.cbz")]).save(5, 2, "p5").unwrap();
        Progress::new(&state, &[format!("pica:{}:1", "x")]).save(3, 0, "0004.jpg").unwrap();
        // A stale line for a.cbz after its newest one, and lines that do not parse.
        let text = fs::read_to_string(&state).unwrap();
        let stale = format!("{}\t9\t9\told\n", fs::canonicalize(book("a.cbz")).unwrap().display());
        fs::write(&state, format!("junk\n{text}{stale}{}\tx\t0\tbad\n", book("c.cbz"))).unwrap();
        let t = Table::read(&state);
        // A book named another way (a "..", a symbolic link) is the same book.
        std::os::unix::fs::symlink(d.join("books"), d.join("link")).unwrap();
        let other_way = d.join("link/../books/b.cbz").to_string_lossy().into_owned();
        let linked = d.join("link/a.cbz").to_string_lossy().into_owned();
        for args in [book("a.cbz"), book("b.cbz"), book("c.cbz"), other_way, linked, "pica:x:1".into(), "pica:y".into()]
        {
            let args = [args];
            assert_eq!(t.get(&args).cloned(), Progress::new(&state, &args).load(), "{args:?}");
        }
        assert_eq!(t.get(&[book("a.cbz")]), Some(&(1, 0, "p1".to_string())));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn save_load_and_resolve() {
        let d = std::env::temp_dir().join(format!("kpw6-progress-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let path = d.join("progress.txt");
        let a = Progress::new(&path, &["/books/a.cbz".into()]);
        let b = Progress::new(&path, &["/books/b".into(), "/books/c.jpg".into()]);
        assert_eq!(a.load(), None);
        a.save(3, 1, "a.cbz:p4.jpg").unwrap();
        b.save(0, 0, "x\ty").unwrap();
        a.save(5, 0, "a.cbz:p6.jpg").unwrap();
        assert_eq!(a.load(), Some((5, 0, "a.cbz:p6.jpg".into())));
        assert_eq!(b.load(), Some((0, 0, "x y".into())));
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2);
        // Garbage lines are ignored and dropped on the next save.
        fs::write(&path, "junk\n\t\t\n".to_string() + &fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(a.load(), Some((5, 0, "a.cbz:p6.jpg".into())));
        a.save(6, 0, "n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2);
        // Old entries fall off.
        for i in 0..MAX_BOOKS + 5 {
            Progress::new(&path, &[format!("/b{i}")]).save(i, 0, "p").unwrap();
        }
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), MAX_BOOKS);
        assert_eq!(a.load(), None);
        fs::remove_dir_all(&d).unwrap();

        let names: Vec<String> = ["p1", "p2", "p3"].map(String::from).into();
        assert_eq!(resolve(&(1, 1, "p2".into()), &names), Some((1, 1)));
        assert_eq!(resolve(&(0, 0, "p3".into()), &names), Some((2, 0)));
        assert_eq!(resolve(&(9, 0, "gone".into()), &names), None);
    }

    /// A damaged byte in one line (flash or FAT error, a bad copy) costs that line only: saving
    /// another book keeps every other position.
    #[test]
    fn a_damaged_line_loses_only_itself() {
        let d = std::env::temp_dir().join(format!("kpw6-progress-bad-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let path = d.join("progress.txt");
        let a = Progress::new(&path, &["/books/a.cbz".into()]);
        let b = Progress::new(&path, &["/books/b.cbz".into()]);
        a.save(3, 1, "p4").unwrap();
        b.save(7, 0, "p8").unwrap();
        let mut raw = fs::read(&path).unwrap();
        raw.extend_from_slice(b"/books/c\xff.cbz\t1\t0\tp\xfe\n");
        fs::write(&path, raw).unwrap();
        assert_eq!(a.load(), Some((3, 1, "p4".into())));
        assert_eq!(latest(&path).as_deref(), Some("/books/b.cbz"));
        Progress::new(&path, &["/books/d.cbz".into()]).save(0, 0, "p1").unwrap();
        assert_eq!((a.load(), b.load()), (Some((3, 1, "p4".into())), Some((7, 0, "p8".into()))));
        assert_eq!(keys(&path).len(), 4);
        fs::remove_dir_all(&d).unwrap();
    }

    /// Chapters read online and books on the Kindle are counted apart: a long series read online
    /// keeps the local books' places, and old chapters still fall off.
    #[test]
    fn online_chapters_do_not_push_local_books_out() {
        let d = std::env::temp_dir().join(format!("kpw6-progress-kinds-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let path = d.join("progress.txt");
        let local = Progress::new(&path, &["/books/a.cbz".into()]);
        local.save(4, 0, "p5").unwrap();
        let chapter = |i: usize| Progress::new(&path, &[format!("pica:{:024x}:{i}", 7)]);
        for i in 1..=MAX_BOOKS + 30 {
            chapter(i).save(9, 0, "0010.jpg").unwrap();
        }
        assert_eq!(local.load(), Some((4, 0, "p5".into())));
        assert_eq!(chapter(30).load(), None);
        assert_eq!(chapter(31).load(), Some((9, 0, "0010.jpg".into())));
        assert_eq!(keys(&path).len(), MAX_BOOKS + 1);
        assert!(latest(&path).unwrap().ends_with(&format!(":{}", MAX_BOOKS + 30)));
        // Local books still fall off after MAX_BOOKS of their own.
        for i in 0..MAX_BOOKS {
            Progress::new(&path, &[format!("/books/v{i}.cbz")]).save(0, 0, "p").unwrap();
        }
        assert_eq!(local.load(), None);
        assert_eq!(chapter(31).load(), Some((9, 0, "0010.jpg".into())));
        assert_eq!(keys(&path).len(), 2 * MAX_BOOKS);
        fs::remove_dir_all(&d).unwrap();
    }

    /// A file can keep more than `MAX_BOOKS` (the chapter last read of each comic keeps as many
    /// comics as 追更 looks through).
    #[test]
    fn a_file_can_keep_more() {
        let d = std::env::temp_dir().join(format!("kpw6-progress-keep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let path = d.join("last-ep.txt");
        let comic = |i: usize| Progress::new(&path, &[format!("pica:{i}")]).keeping(MAX_BOOKS + 50);
        for i in 0..MAX_BOOKS + 60 {
            comic(i).save(i + 1, 0, "").unwrap();
        }
        assert_eq!(keys(&path).len(), MAX_BOOKS + 50);
        assert_eq!(comic(9).load(), None);
        assert_eq!(comic(10).load(), Some((11, 0, String::new())));
        fs::remove_dir_all(&d).unwrap();
    }

    /// Two books saving at once (a background chapter and the one read): both saves work.
    #[test]
    fn saves_at_once_all_work() {
        let d = std::env::temp_dir().join(format!("kpw6-progress-race-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let path = d.join("last-ep.txt");
        let failed: usize = std::thread::scope(|s| {
            let hs: Vec<_> = (0..8)
                .map(|t| {
                    let p = Progress::new(&path, &[format!("/b{t}")]);
                    s.spawn(move || (0..30).filter(|&i| p.save(i, 0, "p").is_err()).count())
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).sum()
        });
        assert_eq!(failed, 0, "saves failed");
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.is_empty() && text.lines().all(|l| l.split('\t').count() == 4), "{text:?}");
        assert_eq!(fs::read_dir(&d).unwrap().count(), 1, "temporary files left behind");
        fs::remove_dir_all(&d).unwrap();
    }
}
