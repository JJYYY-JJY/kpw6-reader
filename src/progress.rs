//! Reading position per book, kept in one small text file (one line per book, most recent first).
//!
//! A book is identified by its command-line arguments, made absolute. The saved page's name is
//! kept too, so a book whose files changed (pages added or removed) still reopens on the same
//! page when that page still exists. Writes go to a temporary file that is then renamed over the
//! old one, so a crash or power loss leaves either the old or the new state, never a torn file.
//!
//! A page turn does not write the whole file again (with thousands of chapters kept it is about
//! 100 KB of flash a turn): it adds one short line to a journal beside it ([`journal_of`]),
//! which every read takes in on top of the file. The journal is folded into the file once it
//! holds [`JOURNAL_MAX`] lines, when a book closes ([`Progress::settle`]) and when a book moved
//! since its place was saved takes that place over. A journal line counts once its newline is
//! on disk and its check sum matches, so a power cut or a full disk while it is added costs that
//! line only; one cut while folding in leaves a journal whose places the file already has (a
//! page turn that folds adds its line to the journal first).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Books on the Kindle remembered (the one read longest ago dropped first). Chapters read online
/// ("pica:…" keys, one per chapter) are counted apart, so reading a long series online does not
/// push the local books' places out.
const MAX_BOOKS: usize = 200;
/// Chapters read online remembered, all comics together. Over it, the comic with the most kept
/// gives up its oldest chapter, so a long series does not push the other comics' chapters out.
/// (The file is written on each page turn: 2000 chapters make it about 100 KB.)
const MAX_CHAPTERS: usize = 2000;

/// Page turns kept in the journal before it is folded into the file.
const JOURNAL_MAX: usize = 100;

/// Saves (and folds) one at a time: a background chapter's and the one read.
static SAVING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Tests: a power cut right after a fold wrote the file, before the journal's removal (under
/// these folders).
#[cfg(test)]
static CUT_BEFORE_REMOVAL: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// The journal beside the file `path`: `progress.txt.journal`.
pub(crate) fn journal_of(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".journal");
    path.with_file_name(name)
}

/// A journal line's check sum (FNV-1a), of the line before it.
fn sum(line: &str) -> u32 {
    line.bytes().fold(0x811c_9dc5, |h, b| (h ^ b as u32).wrapping_mul(0x0100_0193))
}

/// A state file as text, "" when there is none yet; any other failure (it is a directory, it
/// cannot be read) is one.
fn text(path: &Path) -> std::io::Result<String> {
    match crate::atomic::read_text(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        r => r,
    }
}

/// The file and its journal read together.
struct Read {
    /// Every place, the most recent first, one line per book.
    lines: Vec<String>,
    /// The journal's whole lines.
    journal: usize,
    /// The journal ends in the middle of a line (cut there): the next one starts on a new line.
    torn: bool,
}

/// The journal's whole, sound lines (oldest first), and whether it ends cut in a line.
fn turns(jtext: &str) -> (Vec<&str>, bool) {
    let whole = jtext.rfind('\n').map_or("", |i| &jtext[..i]);
    let turns = whole
        .lines()
        .filter_map(|l| {
            let (line, s) = l.rsplit_once('\t')?;
            (s.len() == 8 && u32::from_str_radix(s, 16).ok()? == sum(line)).then_some(line)
        })
        .collect();
    (turns, !jtext.is_empty() && !jtext.ends_with('\n'))
}

fn read_all(path: &Path) -> std::io::Result<Read> {
    let file = text(path)?;
    let jtext = text(&journal_of(path))?;
    let (turns, torn) = turns(&jtext);
    let lines = if turns.is_empty() {
        file.lines().map(str::to_owned).collect()
    } else {
        // A book's newest place is the journal's last line for it.
        let newer: std::collections::HashSet<&str> =
            turns.iter().map(|l| l.split('\t').next().unwrap_or_default()).collect();
        let mut seen = std::collections::HashSet::new();
        let journal = turns.iter().rev().filter(|l| seen.insert(l.split('\t').next().unwrap_or_default()));
        journal
            .copied()
            .chain(file.lines().filter(|l| !newer.contains(l.split('\t').next().unwrap_or_default())))
            .map(str::to_owned)
            .collect()
    };
    Ok(Read { lines, journal: turns.len(), torn })
}

pub(crate) fn online(key: &str) -> bool {
    key.starts_with("pica:")
}

pub struct Progress {
    path: PathBuf,
    key: String,
    /// Books on the Kindle kept.
    keep: usize,
    /// Chapters read online kept.
    keep_online: usize,
    /// What the book is made of (`book::identity`): its place is found by it when the book was
    /// moved or renamed. Empty: by its path only.
    id: String,
    /// Saved once already: a place under a path gone since was taken over then, so the page
    /// turns after it read the journal alone.
    saved: std::sync::atomic::AtomicBool,
}

/// A saved position: (file index, page within the file, file's page name).
pub type Saved = (usize, usize, String);

impl Progress {
    pub fn new(path: &Path, args: &[String]) -> Self {
        Progress {
            path: path.to_path_buf(),
            key: key(args),
            keep: MAX_BOOKS,
            keep_online: MAX_CHAPTERS,
            id: String::new(),
            saved: Default::default(),
        }
    }

    /// Know the book by what it is made of too (`book::identity`), so a place saved under another
    /// path, gone since (the book was moved or renamed), is its place.
    pub fn with_id(self, id: String) -> Self {
        Progress { id: clean(&id), ..self }
    }

    /// The file the places are kept in.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Remember `n` of each kind in this file instead of `MAX_BOOKS` and `MAX_CHAPTERS`.
    pub fn keeping(self, n: usize) -> Self {
        Progress { keep: n.max(1), keep_online: n.max(1), ..self }
    }

    fn lines(&self) -> Vec<String> {
        read_all(&self.path).map(|r| r.lines).unwrap_or_default()
    }

    pub fn load(&self) -> Option<Saved> {
        let lines = self.lines();
        lines
            .iter()
            .find_map(|l| parse(l).filter(|(k, _)| *k == self.key).map(|(_, s)| s))
            .or_else(|| moved(lines.iter().map(String::as_str), &self.id).map(|(_, s)| s))
    }

    /// The path this book's place was saved under before it was moved or renamed (`with_id`):
    /// None when it has a place under its own path, or no such place was found.
    pub fn moved_from(&self) -> Option<String> {
        let lines = self.lines();
        if lines.iter().any(|l| parse(l).is_some_and(|(k, _)| k == self.key)) {
            return None;
        }
        moved(lines.iter().map(String::as_str), &self.id).map(|(k, _)| k.to_owned())
    }

    pub fn save(&self, file: usize, page: usize, name: &str) -> Result<(), String> {
        let mut mine = format!("{}\t{file}\t{page}\t{}", self.key, clean(name));
        if !self.id.is_empty() {
            mine += &format!("\t{}", self.id);
        }
        let _one = SAVING.lock().unwrap_or_else(|e| e.into_inner());
        let failed = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
        let journal = journal_of(&self.path);
        use std::sync::atomic::Ordering::Relaxed;
        if self.saved.load(Relaxed) && self.path.is_file() {
            // A page turn: only the journal is read.
            let jtext = text(&journal).map_err(|e| failed(&journal, e))?;
            let (turns, torn) = turns(&jtext);
            if turns.len() < JOURNAL_MAX {
                return self.add(&journal, &mine, torn);
            }
        }
        let read = read_all(&self.path).map_err(|e| failed(&self.path, e))?;
        // The place it had under a path gone since (moved or renamed) is this one now.
        let was = moved(read.lines.iter().map(String::as_str), &self.id).map(|(k, _)| k.to_owned());
        let r = if was.is_none() && read.journal < JOURNAL_MAX {
            self.add(&journal, &mine, read.torn)
        } else {
            // In the journal first, too: a power cut after the file is written can leave the
            // journal (its removal is not waited for), and its older lines for this book would
            // then read as newer than the file's.
            let _ = self.add(&journal, &mine, read.torn);
            self.fold(Some(mine), read.lines, was)
        };
        self.saved.store(r.is_ok(), Relaxed);
        r
    }

    /// Add `line` to the journal (after a newline, when it was `torn`).
    fn add(&self, journal: &Path, line: &str, torn: bool) -> Result<(), String> {
        let turn = format!("{}{line}\t{:08x}\n", if torn { "\n" } else { "" }, sum(line));
        crate::atomic::append(journal, turn.as_bytes()).map_err(|e| format!("{}: {e}", journal.display()))
    }

    /// Fold the journal into the file (a book closing: the next page turns start a new one).
    /// Failing, the places stay where they are, the journal included.
    pub fn settle(&self) {
        if let Err(e) = self.settle_result() {
            elog!("progress not settled: {e}");
        }
    }

    /// Forget the book's place (it was deleted): the file written again without it, the
    /// journal folded in.
    pub fn forget(&self) -> Result<(), String> {
        let _one = SAVING.lock().unwrap_or_else(|e| e.into_inner());
        let read = read_all(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))?;
        if !read.lines.iter().any(|l| l.split('\t').next() == Some(&self.key)) {
            return Ok(());
        }
        self.fold(None, read.lines, Some(self.key.clone()))
    }

    pub(crate) fn settle_result(&self) -> Result<(), String> {
        let _one = SAVING.lock().unwrap_or_else(|e| e.into_inner());
        if !journal_of(&self.path).exists() {
            return Ok(());
        }
        let read = read_all(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))?;
        self.fold(None, read.lines, None)
    }

    /// Write the file again from `lines` (the file and journal read together), `mine` first,
    /// dropping the place under `was`, then the journal, now in it.
    fn fold(&self, mine: Option<String>, lines: Vec<String>, was: Option<String>) -> Result<(), String> {
        let ours = mine.is_some();
        let others = lines.into_iter().filter(|l| {
            let k = l.split('\t').next();
            (!ours || k != Some(&self.key)) && k != was.as_deref() && matches!(l.split('\t').count(), 4 | 5)
        });
        let mut local = 0;
        let mut body: Vec<String> = mine
            .into_iter()
            .chain(others)
            .filter(|l| {
                online(l.split('\t').next().unwrap_or_default()) || {
                    local += 1;
                    local <= self.keep
                }
            })
            .collect();
        drop_chapters(&mut body, self.keep_online, ours);
        crate::atomic::write(&self.path, (body.join("\n") + "\n").as_bytes())
            .map_err(|e| format!("{}: {e}", self.path.display()))?;
        // Now in the file. (Left by a cut here, it holds only places the file has, the one just
        // saved last.)
        let journal = journal_of(&self.path);
        #[cfg(test)]
        if CUT_BEFORE_REMOVAL.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|d| journal.starts_with(d)) {
            return Ok(());
        }
        match fs::remove_file(&journal) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                // Its places would read as newer than the file's: empty it at least.
                fs::OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(&journal)
                    .map(drop)
                    .map_err(|_| format!("{}: {e}", journal.display()))
            }
            _ => Ok(()),
        }
    }
}

/// The comic a line is of, for a chapter read online: "pica:ID:order" is a chapter of comic ID,
/// "pica:ID" (one line per comic) is its own. None for a book on the Kindle.
fn comic_of(l: &str) -> Option<&str> {
    let k = l.split('\t').next().filter(|k| online(k))?;
    Some(match k.matches(':').count() {
        2.. => &k[..k.rfind(':').unwrap_or(k.len())],
        _ => k,
    })
}

/// Down to `keep` chapters read online in `lines` (most recent first; with `first_stays` the
/// first is the one just saved and stays): each over it is the oldest of the comic with the most
/// kept, the one read longest ago among the longest.
fn drop_chapters(lines: &mut Vec<String>, keep: usize, first_stays: bool) {
    let gone = {
        let of: Vec<Option<&str>> = lines.iter().map(|l| comic_of(l)).collect();
        let mut count: HashMap<&str, usize> = HashMap::new();
        for c in of.iter().flatten() {
            *count.entry(c).or_default() += 1;
        }
        let total: usize = count.values().sum();
        if total <= keep {
            return;
        }
        let mut gone = vec![false; lines.len()];
        for _ in keep..total {
            let most = count.values().copied().max().unwrap_or(0);
            let Some(i) = (first_stays as usize..lines.len())
                .rev()
                .find(|&i| !gone[i] && of[i].is_some_and(|c| count[c] == most))
            else {
                break;
            };
            gone[i] = true;
            if let Some(n) = of[i].and_then(|c| count.get_mut(c)) {
                *n -= 1;
            }
        }
        gone
    };
    let mut k = 0;
    lines.retain(|_| {
        k += 1;
        !gone[k - 1]
    });
}

/// A book's key: its arguments made absolute.
pub(crate) fn key(args: &[String]) -> String {
    let key = args
        .iter()
        .map(|a| fs::canonicalize(a).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| a.clone()))
        .collect::<Vec<_>>()
        .join("|");
    clean(&key)
}

/// The one place among `lines` saved for a book made as `id` under a path that is no longer
/// there: (that path, the place). None for no id, none such, or more than one (two books alike
/// moved at once: neither is guessed).
fn moved<'a>(lines: impl Iterator<Item = &'a str>, id: &str) -> Option<(&'a str, Saved)> {
    if id.is_empty() {
        return None;
    }
    let mut found = lines
        .filter(|l| l.split('\t').nth(4) == Some(id))
        .filter_map(parse)
        .filter(|(k, _)| !k.contains('|') && !online(k) && !Path::new(k).exists());
    let first = found.next()?;
    // (A book's own older lines under the same path are the same one.)
    found.all(|(k, _)| k == first.0).then_some(first)
}

/// One line of the file: (key, saved position).
fn parse(l: &str) -> Option<(&str, Saved)> {
    let mut f = l.split('\t');
    let k = f.next()?;
    Some((k, (f.next()?.parse().ok()?, f.next()?.parse().ok()?, f.next()?.to_owned())))
}

/// Every saved position, read from the file once: for a list of books (a shelf of hundreds
/// would otherwise read the file once per book).
pub struct Table {
    by_key: HashMap<String, Saved>,
    /// The file's lines that carry a book's identity, for books moved or renamed since.
    with_id: Vec<String>,
}

impl Table {
    pub fn read(path: &Path) -> Self {
        let mut by_key = HashMap::new();
        let mut with_id = Vec::new();
        for l in read_all(path).map(|r| r.lines).unwrap_or_default() {
            let l = l.as_str();
            if let Some((k, s)) = parse(l) {
                // The file keeps the most recent first, and that is the one `load` finds.
                by_key.entry(k.to_owned()).or_insert(s);
                if l.split('\t').nth(4).is_some() {
                    with_id.push(l.to_owned());
                }
            }
        }
        Table { by_key, with_id }
    }

    /// Every book's key with its place.
    pub fn all(&self) -> impl Iterator<Item = (&str, &Saved)> {
        self.by_key.iter().map(|(k, s)| (k.as_str(), s))
    }

    /// What `Progress::new(path, args).load()` would give.
    pub fn get(&self, args: &[String]) -> Option<&Saved> {
        self.by_key.get(&key(args))
    }

    /// The books right in folder `dir` (its real path) that have a place: their names and
    /// places.
    pub fn in_folder(&self, dir: &Path) -> Vec<(&str, &Saved)> {
        let prefix = format!("{}/", clean(&dir.to_string_lossy()));
        self.by_key
            .iter()
            .filter_map(|(k, s)| Some((k.strip_prefix(prefix.as_str())?, s)))
            .filter(|(n, _)| !n.is_empty() && !n.contains(['/', '|']))
            .collect()
    }

    /// Whether a place may have been saved for a book moved or renamed since: a line that
    /// carries a book's identity under a path no longer there.
    pub fn has_moved(&self) -> bool {
        self.with_id.iter().filter_map(|l| parse(l)).any(|(k, _)| !k.contains('|') && !Path::new(k).exists())
    }

    /// What `Progress::new(path, args).with_id(id).load()` would give.
    pub fn get_with_id(&self, args: &[String], id: &str) -> Option<Saved> {
        self.get(args).cloned().or_else(|| moved(self.with_id.iter().map(String::as_str), &clean(id)).map(|(_, s)| s))
    }
}

/// Every book's key with what the book is made of (`book::identity`; empty when the line has
/// none), the one read last first.
pub fn keys_with_ids(path: &Path) -> Vec<(String, String)> {
    read_all(path)
        .map(|r| {
            r.lines
                .iter()
                .filter_map(|l| {
                    let mut f = l.split('\t');
                    let k = f.next().filter(|k| !k.is_empty())?;
                    Some((k.to_owned(), f.nth(3).unwrap_or_default().to_owned()))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Every place kept (one line per book: key, file, page, page name and maybe identity, by
/// tabs), the one read last first.
pub fn lines(path: &Path) -> Vec<String> {
    read_all(path).map(|r| r.lines).unwrap_or_default()
}

/// Every book's key, the one read last first.
#[cfg(test)]
pub fn keys(path: &Path) -> Vec<String> {
    read_all(path)
        .map(|r| {
            r.lines.iter().filter_map(|l| l.split('\t').next().filter(|k| !k.is_empty()).map(str::to_owned)).collect()
        })
        .unwrap_or_default()
}

/// Whether a book of `files` page files left on file `file` (0-based) was read to its end:
/// its place is its last file (either half of a last page that is a spread split in two, as the
/// reader shows it; the reader goes on to the next book from there). One rule for the shelf's
/// 读完 and its count of finished books.
pub fn finished(file: usize, files: usize) -> bool {
    files > 0 && file + 1 >= files
}

/// Where a saved position lands in the current list of page names: the same index if the name
/// still matches, else wherever that name moved to, else nowhere.
pub fn resolve(saved: &Saved, names: &[String]) -> Option<(usize, usize)> {
    let (file, page, name) = saved;
    if names.get(*file) == Some(name) {
        return Some((*file, *page));
    }
    if let Some(i) = names.iter().position(|n| n == name) {
        return Some((i, *page));
    }
    // A page in an archive is "archive:entry"; an archive renamed since keeps its entries. (Not
    // while an archive of the saved name is still among the book's: its page is gone.)
    let entry = |n: &str| n.split_once(':').map(|(_, e)| e.to_owned());
    let want = entry(name)?;
    let archive = &name[..name.len() - want.len()];
    if names.iter().any(|n| n.starts_with(archive)) {
        return None;
    }
    if names.get(*file).and_then(|n| entry(n)).as_ref() == Some(&want) {
        return Some((*file, *page));
    }
    names.iter().position(|n| entry(n).as_ref() == Some(&want)).map(|i| (i, *page))
}

/// Tabs and newlines would break the line format.
pub(crate) fn clean(s: &str) -> String {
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
        Progress::new(&state, &[book("a.cbz")]).settle();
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
        a.settle();
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2);
        // Garbage lines are ignored and dropped on the next save.
        fs::write(&path, "junk\n\t\t\n".to_string() + &fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(a.load(), Some((5, 0, "a.cbz:p6.jpg".into())));
        a.save(6, 0, "n").unwrap();
        a.settle();
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 2);
        // Old entries fall off.
        for i in 0..MAX_BOOKS + 5 {
            Progress::new(&path, &[format!("/b{i}")]).save(i, 0, "p").unwrap();
        }
        a.settle();
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), MAX_BOOKS);
        assert_eq!(a.load(), None);
        fs::remove_dir_all(&d).unwrap();

        let names: Vec<String> = ["p1", "p2", "p3"].map(String::from).into();
        assert_eq!(resolve(&(1, 1, "p2".into()), &names), Some((1, 1)));
        assert_eq!(resolve(&(0, 0, "p3".into()), &names), Some((2, 0)));
        assert_eq!(resolve(&(9, 0, "gone".into()), &names), None);
        // An archive renamed: its pages are found by their entries; not while an archive of the
        // old name is still in the book (then the page itself is gone).
        let renamed: Vec<String> = ["new.cbz:p1", "new.cbz:p2"].map(String::from).into();
        assert_eq!(resolve(&(1, 2, "old.cbz:p2".into()), &renamed), Some((1, 2)));
        let both: Vec<String> = ["old.cbz:p1", "new.cbz:p2"].map(String::from).into();
        assert_eq!(resolve(&(1, 0, "old.cbz:p2".into()), &both), None);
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
        b.settle();
        let mut raw = fs::read(&path).unwrap();
        raw.extend_from_slice(b"/books/c\xff.cbz\t1\t0\tp\xfe\n");
        fs::write(&path, raw).unwrap();
        assert_eq!(a.load(), Some((3, 1, "p4".into())));
        assert_eq!(keys(&path).first().map(String::as_str), Some("/books/b.cbz"));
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
        local.settle();
        let chapter = |i: usize| Progress::new(&path, &[format!("pica:{:024x}:{i}", 7)]);
        // As if chapters 1 to MAX_CHAPTERS + 29 had been read (newest first), then one more.
        let older: String =
            (1..MAX_CHAPTERS + 30).rev().map(|i| format!("pica:{:024x}:{i}\t9\t0\t0010.jpg\n", 7)).collect();
        fs::write(&path, fs::read_to_string(&path).unwrap() + &older).unwrap();
        chapter(MAX_CHAPTERS + 30).save(9, 0, "0010.jpg").unwrap();
        local.settle();
        assert_eq!(local.load(), Some((4, 0, "p5".into())));
        assert_eq!(chapter(30).load(), None);
        assert_eq!(chapter(31).load(), Some((9, 0, "0010.jpg".into())));
        assert_eq!(keys(&path).len(), MAX_CHAPTERS + 1);
        assert!(keys(&path)[0].ends_with(&format!(":{}", MAX_CHAPTERS + 30)));
        // Local books still fall off after MAX_BOOKS of their own.
        for i in 0..MAX_BOOKS {
            Progress::new(&path, &[format!("/books/v{i}.cbz")]).save(0, 0, "p").unwrap();
        }
        local.settle();
        assert_eq!(local.load(), None);
        assert_eq!(chapter(31).load(), Some((9, 0, "0010.jpg".into())));
        assert_eq!(keys(&path).len(), MAX_BOOKS + MAX_CHAPTERS);
        fs::remove_dir_all(&d).unwrap();
    }

    /// A long series read online gives up its own oldest chapters first: the few chapters read
    /// of other comics keep their places.
    #[test]
    fn a_long_series_does_not_push_other_comics_out() {
        let d = std::env::temp_dir().join(format!("kpw6-progress-fair-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let path = d.join("progress.txt");
        let chapter = |c: &str, i: usize| Progress::new(&path, &[format!("pica:{c}:{i}")]).keeping(20);
        for i in 1..=3 {
            chapter("b", i).save(i, 0, "p").unwrap();
        }
        for i in 1..=30 {
            chapter("a", i).save(i, 0, "p").unwrap();
        }
        chapter("a", 30).settle();
        assert_eq!(keys(&path).len(), 20);
        assert!((1..=3).all(|i| chapter("b", i).load().is_some()));
        assert_eq!(chapter("a", 13).load(), None);
        assert!((14..=30).all(|i| chapter("a", i).load().is_some()));
        // Then the other gives way, while it is the longer.
        for i in 4..=10 {
            chapter("b", i).save(i, 0, "p").unwrap();
        }
        chapter("b", 10).settle();
        assert_eq!(keys(&path).len(), 20);
        assert!((1..=10).all(|i| chapter("b", i).load().is_some()));
        assert_eq!(chapter("a", 20).load(), None);
        assert!((21..=30).all(|i| chapter("a", i).load().is_some()));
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
        comic(0).settle();
        assert_eq!(keys(&path).len(), MAX_BOOKS + 50);
        assert_eq!(comic(9).load(), None);
        assert_eq!(comic(10).load(), Some((11, 0, String::new())));
        fs::remove_dir_all(&d).unwrap();
    }

    /// A page turn adds one short line to a small journal beside the file instead of writing the
    /// whole file again; the journal is folded in once it is long, or when the book closes
    /// (`settle`).
    #[test]
    fn a_page_turn_writes_one_short_line() {
        let d = std::env::temp_dir().join(format!("kpw6-progress-turn-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let path = d.join("progress.txt");
        let older: String = (1..1500).map(|i| format!("pica:{:024x}:{i}\t9\t0\t0010.jpg\n", 7)).collect();
        fs::write(&path, &older).unwrap();
        let p = Progress::new(&path, &["pica:aa:3".into()]);
        for page in 0..JOURNAL_MAX {
            p.save(page, 0, &format!("{page:04}.jpg")).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), older, "the file itself was written again");
            assert_eq!(p.load(), Some((page, 0, format!("{page:04}.jpg"))));
            assert_eq!(Table::read(&path).get(&["pica:aa:3".into()]), Some(&(page, 0, format!("{page:04}.jpg"))));
        }
        let journal = journal_of(&path);
        assert!(fs::metadata(&journal).unwrap().len() < 64 * JOURNAL_MAX as u64);
        assert_eq!(keys(&path).len(), 1500, "one place for the chapter: {:?}", &keys(&path)[..3]);
        // Once long, the next save folds it in.
        p.save(99, 0, "0099.jpg").unwrap();
        assert!(!journal.exists());
        assert!(fs::read_to_string(&path).unwrap().starts_with("pica:aa:3\t99\t0\t0099.jpg\n"));
        // And when the book closes.
        p.save(7, 0, "0007.jpg").unwrap();
        assert!(journal.exists());
        p.settle();
        assert!(!journal.exists());
        assert_eq!(p.load(), Some((7, 0, "0007.jpg".into())));
        assert_eq!(keys(&path).len(), 1500);
        assert_eq!(fs::read_dir(&d).unwrap().count(), 1, "temporary files left behind");
        fs::remove_dir_all(&d).unwrap();
    }

    /// The power cut at any moment: while a line is added (a part of it, or zeros on a FAT
    /// file system whose size was written before its data) the place before it stays; while the
    /// journal is folded in (the file replaced, the journal not removed yet) nothing is lost.
    #[test]
    fn a_power_cut_at_any_point_keeps_a_place() {
        let d = std::env::temp_dir().join(format!("kpw6-progress-cut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let path = d.join("progress.txt");
        let journal = journal_of(&path);
        let a = Progress::new(&path, &["/books/a.cbz".into()]);
        let b = Progress::new(&path, &["/books/b.cbz".into()]);
        b.save(2, 0, "b3").unwrap();
        b.settle();
        a.save(1, 0, "a2").unwrap();
        let before = fs::read(&journal).unwrap();
        a.save(2, 0, "a3").unwrap();
        let after = fs::read(&journal).unwrap();
        for cut in before.len()..after.len() {
            for tail in [&b""[..], &[0u8; 40][..]] {
                let mut torn = after[..cut].to_vec();
                torn.extend_from_slice(tail);
                fs::write(&journal, &torn).unwrap();
                assert_eq!(a.load(), Some((1, 0, "a2".into())), "cut at {cut} of {}", after.len());
                assert_eq!(b.load(), Some((2, 0, "b3".into())));
                // The next page turn after the restart is kept, whole.
                a.save(5, 0, "a6").unwrap();
                assert_eq!(a.load(), Some((5, 0, "a6".into())));
                assert_eq!(Table::read(&path).get(&["/books/a.cbz".into()]), Some(&(5, 0, "a6".into())));
                b.save(3, 0, "b4").unwrap();
                assert_eq!((a.load(), b.load()), (Some((5, 0, "a6".into())), Some((3, 0, "b4".into()))));
                fs::write(&journal, &before).unwrap();
                b.save(2, 0, "b3").unwrap();
            }
        }
        // Cut while folding in: the file holds the journal's places, the journal is still there.
        // Then more pages turned: the newest place wins.
        fs::write(&journal, &after).unwrap();
        let kept = fs::read(&journal).unwrap();
        a.settle();
        fs::write(&journal, &kept).unwrap();
        assert_eq!(a.load(), Some((2, 0, "a3".into())));
        a.save(8, 0, "a9").unwrap();
        b.save(4, 0, "b5").unwrap();
        a.settle();
        assert_eq!((a.load(), b.load()), (Some((8, 0, "a9".into())), Some((4, 0, "b5".into()))));
        fs::remove_dir_all(&d).unwrap();
    }

    /// The page turn that folds a full journal in: a power cut before the journal's removal is
    /// on disk (it is not synced) leaves the journal there, and that turn's place must still win
    /// over the journal's older ones for the same book.
    #[test]
    fn a_cut_after_folding_a_full_journal_keeps_that_page() {
        let d = std::env::temp_dir().join(format!("kpw6-progress-foldcut-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let path = d.join("progress.txt");
        let p = Progress::new(&path, &["/books/a.cbz".into()]);
        for page in 0..JOURNAL_MAX {
            p.save(page, 0, &format!("{page:04}.jpg")).unwrap();
        }
        // This one folds the journal in, and the cut comes before the journal's removal.
        CUT_BEFORE_REMOVAL.lock().unwrap().push(d.clone());
        let r = p.save(JOURNAL_MAX, 0, "0100.jpg");
        CUT_BEFORE_REMOVAL.lock().unwrap().retain(|x| *x != d);
        r.unwrap();
        assert!(journal_of(&path).exists());
        let want = (JOURNAL_MAX, 0, "0100.jpg".to_string());
        assert_eq!(Progress::new(&path, &["/books/a.cbz".into()]).load(), Some(want.clone()));
        assert_eq!(Table::read(&path).get(&["/books/a.cbz".into()]), Some(&want));
        // The next turn after the restart, and the book closing, keep going from there.
        let p = Progress::new(&path, &["/books/a.cbz".into()]);
        p.save(JOURNAL_MAX + 1, 0, "0101.jpg").unwrap();
        p.settle();
        assert_eq!(p.load(), Some((JOURNAL_MAX + 1, 0, "0101.jpg".into())));
        fs::remove_dir_all(&d).unwrap();
    }

    /// Nothing can be written (a full disk, the user storage gone read-only): the save fails, as
    /// before, and the places already kept stay. A damaged line in the journal costs that line.
    #[test]
    fn a_full_disk_or_a_bad_line_in_the_journal_loses_no_other_place() {
        let d = std::env::temp_dir().join(format!("kpw6-progress-jfull-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        let path = d.join("progress.txt");
        let journal = journal_of(&path);
        let a = Progress::new(&path, &["/books/a.cbz".into()]);
        let b = Progress::new(&path, &["/books/b.cbz".into()]);
        a.save(1, 0, "a2").unwrap();
        b.save(4, 0, "b5").unwrap();
        crate::atomic::READ_ONLY.lock().unwrap().push(d.clone());
        let failed = (a.save(3, 0, "a4"), a.settle_result());
        crate::atomic::READ_ONLY.lock().unwrap().retain(|p| *p != d);
        assert!(failed.0.is_err() && failed.1.is_err(), "{failed:?}");
        assert_eq!((a.load(), b.load()), (Some((1, 0, "a2".into())), Some((4, 0, "b5".into()))));
        // A flipped byte in a's line: a falls back to what the file has (none here), b stays.
        let mut raw = fs::read(&journal).unwrap();
        let at = raw.windows(5).position(|w| w == b"a.cbz").unwrap();
        raw[at] = b'e';
        fs::write(&journal, &raw).unwrap();
        assert_eq!((a.load(), b.load()), (None, Some((4, 0, "b5".into()))));
        a.save(2, 0, "a3").unwrap();
        a.settle();
        assert_eq!((a.load(), b.load()), (Some((2, 0, "a3".into())), Some((4, 0, "b5".into()))));
        assert_eq!(keys(&path), ["/books/a.cbz", "/books/b.cbz"]);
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
        assert_eq!(keys(&path).len(), 8);
        Progress::new(&path, &["/b0".into()]).settle();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.is_empty() && text.lines().all(|l| l.split('\t').count() == 4), "{text:?}");
        assert_eq!(fs::read_dir(&d).unwrap().count(), 1, "temporary files left behind");
        fs::remove_dir_all(&d).unwrap();
    }
}
