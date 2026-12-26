//! Bookmarks: pages marked in a book to find again. The reading menu adds and removes them, and
//! shows them on its progress bar.
//!
//! One small text file beside the reading positions, a line per mark: the book's key (its
//! arguments made absolute, as `progress` keys it), what it is made of (`book::identity`) and
//! the page's name. A book moved or renamed finds its marks by what it is made of, as it finds
//! its place. Written through a temporary file renamed over the old one, as positions are.

use std::path::{Path, PathBuf};

/// Marks remembered in all (the oldest dropped first).
const MAX_MARKS: usize = 5000;

pub struct Marks {
    path: PathBuf,
    key: String,
    id: String,
}

/// The marks file beside the reading positions file `state`.
pub fn beside(state: &Path) -> PathBuf {
    state.with_file_name("marks.tsv")
}

/// A line's fields: (key, id, page name).
fn parse(l: &str) -> Option<(&str, &str, &str)> {
    let mut f = l.splitn(3, '\t');
    Some((f.next()?, f.next()?, f.next()?))
}

impl Marks {
    pub fn new(path: &Path, args: &[String]) -> Self {
        Marks { path: path.to_path_buf(), key: crate::progress::key(args), id: String::new() }
    }

    /// Know the book by what it is made of too (`book::identity`): marks saved under a path gone
    /// since (the book was moved or renamed) are its marks.
    pub fn with_id(self, id: &str) -> Self {
        Marks { id: crate::progress::clean(id), ..self }
    }

    fn lines(&self) -> Vec<String> {
        crate::atomic::read_text(&self.path).map(|s| s.lines().map(str::to_owned).collect()).unwrap_or_default()
    }

    /// Which lines are this book's: those under its key, else those of one book made as it is
    /// under a path that is no longer there (two such: neither is guessed).
    fn mine(&self, lines: &[String]) -> Vec<bool> {
        let own: Vec<bool> = lines.iter().map(|l| parse(l).is_some_and(|(k, _, _)| k == self.key)).collect();
        if own.contains(&true) || self.id.is_empty() {
            return own;
        }
        let gone = |k: &str| k.split('|').any(|p| !Path::new(p).exists());
        let mut keys: Vec<&str> = lines
            .iter()
            .filter_map(|l| parse(l))
            .filter(|(k, id, _)| *id == self.id && gone(k))
            .map(|(k, _, _)| k)
            .collect();
        keys.dedup();
        match keys[..] {
            [k] => lines.iter().map(|l| parse(l).is_some_and(|(lk, _, _)| lk == k)).collect(),
            _ => own,
        }
    }

    /// The marked pages among `names` (the book's pages' names, in order): their indices, in
    /// order. A mark on a page the book no longer has is left out.
    pub fn files(&self, names: &[String]) -> Vec<usize> {
        let lines = self.lines();
        let marked: std::collections::HashSet<&str> = lines
            .iter()
            .zip(self.mine(&lines))
            .filter(|(_, m)| *m)
            .filter_map(|(l, _)| parse(l).map(|(_, _, n)| n))
            .collect();
        names
            .iter()
            .enumerate()
            .filter(|(_, n)| marked.contains(crate::progress::clean(n).as_str()))
            .map(|(i, _)| i)
            .collect()
    }

    /// Marks the page named `name`, or takes its mark away if it has one: whether it is marked
    /// now. Marks found under the book's old path (moved) are kept under its path now.
    pub fn toggle(&self, name: &str) -> Result<bool, String> {
        let name = crate::progress::clean(name);
        let lines = self.lines();
        let mine = self.mine(&lines);
        let mut ours: Vec<String> = Vec::new();
        let mut others: Vec<String> = Vec::new();
        for (l, m) in lines.into_iter().zip(mine) {
            match (m, parse(&l)) {
                (true, Some((_, _, n))) => ours.push(n.to_owned()),
                _ => others.push(l),
            }
        }
        let had = ours.len();
        ours.retain(|n| *n != name);
        let marked = ours.len() == had;
        if marked {
            ours.push(name);
        }
        // This book's marks first (the ones kept when there are too many).
        let mut out: Vec<String> = ours.iter().map(|n| format!("{}\t{}\t{n}", self.key, self.id)).collect();
        out.extend(others);
        out.truncate(MAX_MARKS);
        let text: String = out.iter().map(|l| format!("{l}\n")).collect();
        crate::atomic::write(&self.path, text.as_bytes()).map_err(|e| format!("{}: {e}", self.path.display()))?;
        Ok(marked)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("kpw6-marks-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn marks_are_added_taken_away_and_kept_per_book() {
        let d = dir("toggle");
        let file = d.join("marks.tsv");
        let (a, b) = (d.join("a.cbz"), d.join("b.cbz"));
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let names: Vec<String> = ["1.jpg", "2.jpg", "3.jpg", "4.jpg"].map(String::from).to_vec();
        let ma = Marks::new(&file, &[a.to_string_lossy().into_owned()]);
        let mb = Marks::new(&file, &[b.to_string_lossy().into_owned()]);
        assert_eq!(ma.files(&names), Vec::<usize>::new());
        assert!(ma.toggle("3.jpg").unwrap());
        assert!(ma.toggle("1.jpg").unwrap());
        assert!(mb.toggle("2.jpg").unwrap());
        assert_eq!(ma.files(&names), [0, 2]);
        assert_eq!(mb.files(&names), [1]);
        assert!(!ma.toggle("3.jpg").unwrap());
        assert_eq!(ma.files(&names), [0]);
        assert_eq!(mb.files(&names), [1]);
        // A page the book no longer has: its mark is not shown.
        assert_eq!(ma.files(&names[1..]), Vec::<usize>::new());
    }

    #[test]
    fn a_moved_book_keeps_its_marks() {
        let d = dir("moved");
        let file = d.join("marks.tsv");
        let (old, new) = (d.join("old.cbz"), d.join("new.cbz"));
        std::fs::write(&old, b"x").unwrap();
        let names: Vec<String> = ["1.jpg", "2.jpg"].map(String::from).to_vec();
        let m = Marks::new(&file, &[old.to_string_lossy().into_owned()]).with_id("id1");
        assert!(m.toggle("2.jpg").unwrap());
        std::fs::rename(&old, &new).unwrap();
        let m = Marks::new(&file, &[new.to_string_lossy().into_owned()]).with_id("id1");
        assert_eq!(m.files(&names), [1]);
        // Another book that is not made the same way does not take them.
        let other = Marks::new(&file, &[d.join("c.cbz").to_string_lossy().into_owned()]).with_id("id2");
        assert_eq!(other.files(&names), Vec::<usize>::new());
        // Marking again keeps them under the new path.
        assert!(m.toggle("1.jpg").unwrap());
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(!text.contains("old.cbz"), "{text}");
        assert_eq!(m.files(&names), [0, 1]);
    }
}
