//! Reading position per book, kept in one small text file (one line per book, most recent first).
//!
//! A book is identified by its command-line arguments, made absolute. The saved page's name is
//! kept too, so a book whose files changed (pages added or removed) still reopens on the same
//! page when that page still exists. Writes go to a temporary file that is then renamed over the
//! old one, so a crash or power loss leaves either the old or the new state, never a torn file.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Books remembered (oldest dropped first).
const MAX_BOOKS: usize = 200;

pub struct Progress {
    path: PathBuf,
    key: String,
}

/// A saved position: (file index, page within the file, file's page name).
pub type Saved = (usize, usize, String);

impl Progress {
    pub fn new(path: &Path, args: &[String]) -> Self {
        let key = args
            .iter()
            .map(|a| fs::canonicalize(a).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| a.clone()))
            .collect::<Vec<_>>()
            .join("|");
        Progress { path: path.to_path_buf(), key: clean(&key) }
    }

    fn lines(&self) -> Vec<String> {
        fs::read_to_string(&self.path).map(|s| s.lines().map(str::to_owned).collect()).unwrap_or_default()
    }

    pub fn load(&self) -> Option<Saved> {
        self.lines().iter().find_map(|l| {
            let mut f = l.split('\t');
            if f.next()? != self.key {
                return None;
            }
            Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?, f.next()?.to_owned()))
        })
    }

    pub fn save(&self, file: usize, page: usize, name: &str) -> Result<(), String> {
        let mine = format!("{}\t{file}\t{page}\t{}", self.key, clean(name));
        let others =
            self.lines().into_iter().filter(|l| l.split('\t').next() != Some(&self.key) && l.split('\t').count() == 4);
        let body: Vec<String> = std::iter::once(mine).chain(others).take(MAX_BOOKS).collect();
        let tmp = self.path.with_extension("tmp");
        let write = || -> std::io::Result<()> {
            let mut f = fs::File::create(&tmp)?;
            f.write_all((body.join("\n") + "\n").as_bytes())?;
            f.sync_all()?;
            fs::rename(&tmp, &self.path)
        };
        write().map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

/// Every book's key, the one read last first.
pub fn keys(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .map(|s| s.lines().filter_map(|l| l.split('\t').next().filter(|k| !k.is_empty()).map(str::to_owned)).collect())
        .unwrap_or_default()
}

/// The key of the book saved last (the file keeps the most recent first).
pub fn latest(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()?.lines().next()?.split('\t').next().filter(|k| !k.is_empty()).map(str::to_owned)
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
}
