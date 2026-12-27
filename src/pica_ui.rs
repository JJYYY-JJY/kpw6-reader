//! `kpw6 pica ui`: the on-screen PicACG app, started from the Kindle library (dist/PicACG.sh →
//! kpw6-run.sh). Taps only: favourites, leaderboards, categories, recently read, a comic's
//! chapters, and the reader, which goes on to the next chapter after the last page.
//! Logging in stays on the computer (`kpw6 pica login`): there is no keyboard here.
//!
//! `kpw6 pica shot VIEW OUT.png [--no-covers]` renders one screen into a PNG instead (no screen,
//! no touch): VIEW is home, fav, rank, cats, cat:NAME, recent, comic:ID, settings or msg.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crate::book::{self, Fetch, Remote};
use crate::calib;
use crate::hal::display::{wfm_by_name, Display};
use crate::hal::input::{Phase, TouchDevice};
use crate::img::decode::{decode_gray_noting, WebpDecoder};
use crate::img::pipeline::{self, Filter, Gray};
use crate::jump;
use crate::pica::{self, Client, Comic, Ep, Listing};
use crate::pica_cli::{self, DlStatus, Download, Images, Wifi};
use crate::pinyin;
use crate::settings::{self, Settings, ITEMS};
use crate::shelf;
use crate::ui::{self, Fonts, Rect, BLACK, GRAY, LIGHT, WHITE};
use crate::{Opts, Outcome};

const LOGIN_HINT: &str = "还没有登录，或者登录已过期：点下面的“登录”（主页和设置里也有）。\n\n也可以在电脑上运行：\nssh -t kindle /mnt/us/kpw6/kpw6 pica login\n然后重新打开哔咔。";

const HEAD: usize = 130;
const FOOT: usize = 140;
/// The row of tabs at the top of the settings page.
const TAB_H: usize = 96;
const PAD: usize = 36;
const ROW: usize = 230;
const COVER: (usize, usize) = (156, 208);
const BIG_COVER: (usize, usize) = (330, 440);
const T_HEAD: f32 = 50.0;
const T_BTN: f32 = 46.0;
const T_TITLE: f32 = 42.0;
const T_META: f32 = 32.0;
/// Running text (comments).
const T_BODY: f32 = 38.0;
/// Beside the chapter count: what a long press on a chapter does.
const EPS_HINT: &str = "点一话阅读，长按只下载那一话";
const EPS_COLS: usize = 3;
const EPS_ROW: usize = 116;

#[derive(Clone, Debug, PartialEq)]
enum Act {
    Back,
    /// A list or a comic's details shown from what is saved offline: try the server again.
    Reload,
    Quit,
    Fav,
    Rank(&'static str),
    Cats,
    Cat(String),
    Recent,
    /// Every comic, newest first.
    All,
    Continue,
    /// One of what was read before, listed under 继续阅读 on the home screen.
    Again(usize),
    Open(usize),
    Prev,
    Next,
    Read(u64),
    Settings,
    /// Next choice of settings item i.
    Toggle(usize),
    /// Add the comic on top to the favourites, or take it out.
    ToggleFav,
    /// Download every chapter of the comic on top (or stop that download).
    Download,
    /// Forget 最近阅读 (two taps).
    ClearRecent,
    /// 追更: the new chapters of every comic on the list, downloaded (queued one after another).
    DownloadUpdates,
    /// The sign-in screen; which field keys go to (false: the email); one capital letter; the
    /// symbol keys; the password shown or not; sign in.
    Login,
    LoginField(bool),
    /// Today's 打卡.
    Punch,
    /// 喜欢 the comic on screen (or not any more).
    ToggleLike,
    /// The chapters newest first, or oldest first again.
    EpsOrder,
    /// 随机本子.
    Random,
    /// 骑士榜: who uploaded most.
    Knights,
    /// The comics of whoever uploaded the comic on screen.
    Uploader,
    /// 屏蔽分类: choose; hide or show one.
    BlockCats,
    /// 设置: the next limit for pages read online.
    CacheLimit,
    /// Home: 追更 (favourites with new chapters).
    Updates,
    Block(String),
    Shift,
    Symbols,
    ShowPass,
    DoLogin,
    /// Download only this chapter of the comic on top (a long press on it).
    DownloadEp(u64),
    /// The author's comics.
    Author,
    Tag(String),
    /// The local shelf (comics copied onto the Kindle).
    Shelf,
    /// The gray-scale test page.
    Calib,
    /// A tab of the settings page (`settings::TABS`).
    SettingsTab(usize),
    /// What is in the cache (downloads and pages read), with sizes.
    Cached,
    /// The search screen.
    Search,
    /// Search the local shelf folder on top by name.
    ShelfSearch,
    /// Delete book `i` of the shelf listing (its setting on, a long press there); the press
    /// was at this point.
    AskDelete(usize, (usize, usize)),
    /// 确认删除 on the question.
    ConfirmDelete,
    /// 跳到… on a comic's page: the keypad up; a key on it.
    JumpEp,
    PadKey(jump::Key),
    /// Typing on the search screen: a character, backspace, clear.
    Key(char),
    Backspace,
    ClearText,
    /// Search for what was typed, or for a word given.
    DoSearch,
    SearchWord(String),
    /// The next order for the list on top (newest, oldest, most liked, most viewed).
    Sort,
    /// Pinyin input on or off; candidate i of the pinyin typed; the next/previous candidates.
    ToggleCn,
    Pick(usize),
    CandPage(bool),
    /// Delete the cache of item i of the 已下载 listing (the second tap on the same row).
    Delete(usize),
    /// Next choice of network setting i (pica_cli::NET_ITEMS).
    Net(usize),
    /// The comments on the comic on top; the replies to comment i of the comments on top.
    Comments,
    Replies(usize),
}

/// 已下载's row for the CB7 pages extracted (not a comic id: those are 24 hex digits).
const SEVENZ_ROW: &str = "local-7z";

#[derive(Clone, Debug)]
enum Source {
    Fav,
    Rank(&'static str),
    Cat(String),
    Recent,
    /// A server filter: "a" (author) or "t" (tag), and its value.
    By(&'static str, String),
    /// A folder of the local shelf.
    Shelf(PathBuf),
    /// Books and folders found by name (this word) under a folder of the local shelf.
    Found(String),
    /// Comics in the cache.
    Cached,
    /// A keyword search.
    Search(String),
    /// Every comic (newest first, or another order).
    All,
    /// 随机本子: a batch the server picks (换一批 asks for another).
    Random,
    /// 骑士榜: users, not comics (a row opens their uploads).
    Knights,
    /// 追更: favourites read before that have more chapters now than then.
    Updates,
}

struct ListView {
    title: String,
    src: Source,
    items: Vec<Comic>,
    total: usize,
    server_page: u64,
    server_pages: u64,
    screen: usize,
    /// For the local shelf: what each item is (same order as `items`).
    local: Vec<shelf::Item>,
    /// Header text on the right.
    right: String,
    /// The 已下载 row whose 删除 was tapped once (the next tap deletes).
    confirm: Option<usize>,
    /// The server's order for this list (pica::SORTS), "" when it has no choice.
    sort: &'static str,
    /// For the local shelf: its folder's modified time when listed. Books copied in or taken
    /// out (over USB, the reader still running) change it, and the listing is made again.
    stamp: Option<std::time::SystemTime>,
    /// Comics taken out of this list (我的收藏: out of the favourites) since its pages were
    /// fetched: the server's later pages moved up as many places, so the next page fetched
    /// would skip as many comics. Before it, the last page is fetched again for them.
    dropped: usize,
}

impl ListView {
    /// Add server page `page` (of which `hidden` comics were left out by 屏蔽分类). A page that
    /// brings nothing, not even a hidden comic, is past the end, whatever the server counts: the
    /// list ends there and its total is what it holds, so a tap at its end asks for no more pages
    /// (up to 5 a tap) and the footer counts only screens there are.
    fn take_page(&mut self, got: Listing, hidden: usize, page: u64) {
        self.total = self.total.saturating_sub(hidden);
        self.server_page = page;
        if got.comics.is_empty() && hidden == 0 {
            self.server_pages = page;
            self.total = self.items.len();
            return;
        }
        // A comic the list holds already (the server's pages moved down a place, when one was
        // added to the favourites) is not listed twice.
        let seen: HashSet<String> = self.items.iter().map(|c| c.id.clone()).collect();
        let (n, before) = (got.comics.len(), self.items.len());
        self.items.extend(got.comics.into_iter().filter(|c| !seen.contains(&c.id)));
        self.total = self.total.saturating_sub(n - (self.items.len() - before)).max(self.items.len());
        self.server_pages = got.pages.max(page);
    }
}

struct ComicView {
    comic: Comic,
    desc: String,
    eps: Vec<Ep>,
    screen: usize,
    offline: bool,
    /// In the favourites, liked (None: unknown).
    fav: Option<bool>,
    liked: Option<bool>,
    /// Chapters fully in the cache.
    done: HashSet<u64>,
    /// Chapters listed short with some of their images here (`pica_cli::part_eps`): they read
    /// offline, but are not complete.
    part: HashSet<u64>,
    /// How many comments it has (as the details say).
    comments: u64,
    /// The chapters newest first (倒序).
    rev: bool,
    /// When it was last updated, as shown ("12-01 更新"; "" if not known).
    updated: String,
    /// 跳到…: the keypad and what it found.
    jump: Box<EpJump>,
}

/// 跳到… on a comic's page ([`crate::jump`]).
#[derive(Default)]
struct EpJump {
    /// The keypad is up, with what was typed.
    typed: Option<String>,
    /// The chapter found (its order), marked in the list, and what was said about it.
    found: Option<(u64, String)>,
}

/// A comic's comments, or the replies to a comment, a screen at a time (as many as fit: they
/// differ in length).
struct CommentsView {
    /// The comic's id; or the comment's, for its replies (then the comment itself is item 0).
    id: String,
    replies: bool,
    items: Vec<pica::Comment>,
    /// Server pages loaded, of how many; comments in all.
    page: u64,
    pages: u64,
    total: u64,
    /// Where each screen seen so far starts, and the one on screen.
    starts: Vec<usize>,
    screen: usize,
    /// Where the screen on show ends (set when drawn).
    end: usize,
}

struct SearchView {
    text: String,
    /// Pinyin typed but not yet turned into a character, whether letters go there, and which
    /// screenful of its candidates shows.
    py: String,
    cn: bool,
    cand_page: usize,
    /// The server's hot words, and this Kindle's last searches.
    hot: Vec<String>,
    recent: Vec<String>,
    /// A search of the local shelf under this folder (by name), not of the server.
    local: Option<PathBuf>,
}

/// Signing in on the Kindle: an email and a password typed on the screen keyboard. The
/// password goes to the server and nowhere else (not to the log, not to a file); the token the
/// server gives back is what is kept.
struct LoginView {
    email: String,
    pass: String,
    /// Keys go to the password (else to the email).
    on_pass: bool,
    /// The next letter in capitals; the symbol keys instead of letters; the password shown.
    shift: bool,
    sym: bool,
    show: bool,
    /// What went wrong last.
    note: String,
}

enum View {
    Home,
    Search(SearchView),
    Login(LoginView),
    List(ListView),
    /// The categories; with `block`, the ones to hide from the lists (tap to hide or show).
    Cats {
        names: Vec<String>,
        screen: usize,
        block: bool,
    },
    Comic(ComicView),
    Comments(CommentsView),
    Settings,
    Calib,
    Message(String),
    /// Whether to delete a book of the shelf.
    Delete(Box<DeleteView>),
}

/// A tap on 确认删除 sooner than this after the question showed does nothing (a touch repeated,
/// or the long press's own finger).
const CONFIRM_AFTER: Duration = Duration::from_millis(800);

/// Whether to delete a book of the shelf ([`shelf::doomed`]).
struct DeleteView {
    plan: shelf::Doomed,
    name: String,
    folder: String,
    /// Where the long press was: 确认删除 is put away from it.
    at: (usize, usize),
    shown: Instant,
}

#[cfg(test)]
thread_local! {
    /// Tests: the delete fails.
    static FAIL_DELETE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

enum Flow {
    Redraw(bool),
    /// Only this part of the screen changed (typing).
    Partial(Rect),
    Exit,
}

fn rank_title(tt: &str) -> &'static str {
    match tt {
        "D7" => "排行榜 · 7 天",
        "D30" => "排行榜 · 30 天",
        _ => "排行榜 · 24 小时",
    }
}

/// Leave out the comics of hidden categories where the server chose them (see `fetch_list`);
/// returns how many went (the listing's total goes down as much).
fn hide_blocked(blocked: &BTreeSet<String>, src: &Source, l: &mut Listing) -> usize {
    let browse = matches!(
        src,
        Source::All | Source::Rank(_) | Source::Cat(_) | Source::By(..) | Source::Search(_) | Source::Random
    );
    if !browse || blocked.is_empty() {
        return 0;
    }
    let opened = if let Source::Cat(name) = src { Some(name) } else { None };
    let before = l.comics.len();
    l.comics.retain(|c| !c.categories.iter().any(|k| blocked.contains(k) && Some(k) != opened));
    let hidden = before - l.comics.len();
    l.total = l.total.saturating_sub(hidden as u64);
    hidden
}

/// "12-01 更新" (this year) or "2025-03-04 更新"; "" when the date is not known.
fn updated_label(when: Option<(i32, u32, u32)>, now: Option<(i32, u32, u32)>) -> String {
    match (when, now) {
        (Some((y, m, d)), Some((ny, _, _))) if y == ny => format!("{m:02}-{d:02} 更新"),
        (Some((y, m, d)), _) => format!("{y}-{m:02}-{d:02} 更新"),
        _ => String::new(),
    }
}

/// A list row's second line: author · how far it was read (or how many chapters) · new chapters
/// since it was last read · chapters on the Kindle · pages · 完结 · likes, in full. `read`: the
/// chapter it was left at; `seen`: how many chapters it had then; `done`: that chapter was read
/// to its last page. The last chapter there read to its end: 读完 when the comic is complete,
/// else 已追到最新 (until a new chapter comes, which 追更 lists). `here`: chapters on the Kindle
/// whole (they read offline; `pica_cli::complete_eps`): 已下载 N/M 话, or 已下载 when all are.
#[cfg(test)]
fn row_meta(c: &Comic, read: Option<u64>, seen: Option<u64>, done: bool, here: usize) -> String {
    let parts = row_parts(c, read, seen, done, here);
    join_parts(&parts, &vec![0; parts.len()])
}

/// The parts of `row_meta`, in its order, each with its forms: in full first, then shorter;
/// "" leaves it out (`fit_parts`).
fn row_parts(c: &Comic, read: Option<u64>, seen: Option<u64>, done: bool, here: usize) -> Vec<Vec<String>> {
    let author = if c.author.is_empty() {
        vec![String::new()]
    } else {
        let mut forms = vec![c.author.clone()];
        for n in [8, 4] {
            if c.author.chars().count() > n + 1 {
                forms.push(c.author.chars().take(n).collect::<String>() + "…");
            }
        }
        forms.push(String::new());
        forms
    };
    let reading = match read {
        Some(o) if c.eps > 0 && o >= c.eps && done => {
            if c.finished {
                vec!["读完".into()]
            } else {
                vec!["已追到最新".into(), "追到最新".into()]
            }
        }
        Some(o) if c.eps > 0 => vec![format!("读到第 {o}/{} 话", c.eps), format!("读到 {o}/{}", c.eps)],
        Some(o) => vec![format!("读到第 {o} 话"), format!("读到 {o}")],
        None if c.eps > 0 => vec![format!("{} 话", c.eps)],
        None => vec![String::new()],
    };
    let new = match seen.filter(|&s| s > 0 && c.eps > s) {
        Some(was) => vec![format!("更新 {} 话", c.eps - was), format!("新 {} 话", c.eps - was)],
        None => vec![String::new()],
    };
    let got = match here as u64 {
        0 => vec![String::new()],
        n if c.eps > 0 && n >= c.eps => vec!["已下载".into()],
        n if c.eps > 0 => vec![format!("已下载 {n}/{} 话", c.eps), format!("已下 {n}/{}", c.eps)],
        n => vec![format!("已下载 {n} 话"), format!("已下 {n} 话")],
    };
    let or_gone = |on: bool, s: String| if on { vec![s, String::new()] } else { vec![String::new()] };
    vec![
        author,
        reading,
        new,
        got,
        or_gone(c.pages > 0, format!("{} 页", c.pages)),
        or_gone(c.finished, "完结".into()),
        or_gone(c.likes > 0, format!("♥{}", c.likes)),
    ]
}

/// Room for a row's second line at the Kindle's width (beside the cover).
#[cfg(test)]
const ROW_TEXT_W: usize = 1272 - PAD - (PAD + COVER.0 + 30);

/// How `row_parts` give way, a step at a time, until the line fits: likes, pages, the author
/// shortened twice, 完结, then the short forms of how far, what is new and 已下载, the author
/// last.
const ROW_STEPS: &[usize] = &[6, 4, 0, 0, 5, 1, 2, 3, 0];

/// The parts of a shelf row's second line (`shelf_rows`, joined with " · "), each with its
/// shorter forms, and the order they give way in: a find's folder to its last part, the
/// bookmarks without 个, 正文看不了 as 无正文, then the kind of book and its pages left out. How
/// far it was read, the bookmarks and the folder a find is in stay.
fn shelf_parts(meta: &str) -> (Vec<Vec<String>>, Vec<usize>) {
    let mut rank = Vec::new();
    let parts = meta
        .split(" · ")
        .enumerate()
        .map(|(i, t)| {
            let t = t.to_string();
            let (r, forms) = if let Some(n) = t.strip_prefix("书签 ").and_then(|r| r.strip_suffix(" 个")) {
                (1, vec![t.clone(), format!("书签 {n}")])
            } else if t == "正文看不了" {
                (2, vec![t, "无正文".into()])
            } else if matches!(t.as_str(), "CBZ" | "EPUB" | "CB7" | "CBT" | "图片") {
                (3, vec![t, String::new()])
            } else if t.ends_with(" 页") || t.ends_with(" 页插图") {
                (4, vec![t, String::new()])
            } else if let Some((_, last)) = t.rsplit_once('/') {
                (0, vec![t.clone(), format!("…/{last}")])
            } else {
                (5, vec![t])
            };
            rank.push((r, i));
            forms
        })
        .collect();
    rank.sort();
    (parts, rank.into_iter().filter(|r| r.0 < 5).map(|r| r.1).collect())
}

/// The parts at forms `at` (past the last form: the last), joined with " · ".
fn join_parts(parts: &[Vec<String>], at: &[usize]) -> String {
    parts
        .iter()
        .zip(at)
        .map(|(p, &i)| p[i.min(p.len() - 1)].as_str())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

/// `parts` joined, shortened by `steps` one at a time until the line is `max_w` wide at
/// `size`: each step the next form of that part; then cut with "…" if it still does not fit.
fn fit_parts(f: &Fonts, size: f32, parts: &[Vec<String>], steps: &[usize], max_w: usize) -> String {
    let mut at = vec![0; parts.len()];
    for &k in steps {
        if f.width(size, &join_parts(parts, &at)) <= max_w {
            break;
        }
        if let Some(a) = at.get_mut(k) {
            *a += 1;
        }
    }
    f.fit(size, &join_parts(parts, &at), max_w)
}

/// The header's "name  Lv.N", from the server's profile.
fn user_line(u: &serde_json::Value) -> String {
    let g =
        |k: &str| u.get(k).map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string())).unwrap_or_default();
    format!("{}  Lv.{}", g("name"), g("level"))
}

/// 追更: the comics of 我的收藏 with more chapters now than when last read (`recent`: the
/// counts then), the most new first. All the pages of favourites, 4 at a time (at most 50).
fn find_updates(c: &pica::Client, recent: &[Comic]) -> Result<Vec<Comic>, String> {
    let first = c.favourites(1, "dd").map_err(err)?;
    let mut all = first.comics;
    let rest: Vec<u64> = (2..=first.pages.min(50)).collect();
    for batch in rest.chunks(4) {
        let got: Vec<_> = std::thread::scope(|s| {
            let hs: Vec<_> = batch.iter().map(|&p| s.spawn(move || c.favourites(p, "dd"))).collect();
            hs.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(pica::other("线程崩了")))).collect()
        });
        for r in got {
            // A page after the first that does not come (asked again already): the updates the
            // others show are still found; only its 20 are not looked at this time. A lost login
            // is said.
            match r {
                Ok(l) => all.extend(l.comics),
                Err(e @ pica::Error::Auth(_)) => return Err(err(e)),
                Err(e) => elog!("updates: a page of favourites not had: {e}"),
            }
        }
    }
    let mut ids = HashSet::new();
    all.retain(|c| ids.insert(c.id.clone()));
    let n = all.len();
    let seen: HashMap<&str, u64> = recent.iter().map(|c| (c.id.as_str(), c.eps)).collect();
    let mut up: Vec<(u64, Comic)> = all
        .into_iter()
        .filter_map(|c| {
            let was = *seen.get(c.id.as_str())?;
            (was > 0 && c.eps > was).then(|| (c.eps - was, c))
        })
        .collect();
    up.sort_by_key(|u| std::cmp::Reverse(u.0));
    outln!("updates: {} of {n} favourites", up.len());
    Ok(up.into_iter().map(|u| u.1).collect())
}

fn err(e: pica::Error) -> String {
    match e {
        pica::Error::Auth(_) => LOGIN_HINT.into(),
        pica::Error::Other(m) => m,
    }
}

/// A list that could not be loaded for want of a network: the error, and what there is to read
/// offline instead (some lists keep the copy last seen, others none). Other errors as they are.
fn offline_note(e: String, keeps_copy: bool) -> String {
    if !e.starts_with("网络错误") {
        return e;
    }
    let note = if keeps_copy {
        "这个列表还没有离线副本：联网打开过一次后，没网时会显示上次看到的。"
    } else {
        "这个列表不存离线副本，联网后再打开。没网时可以看「已下载」和本地书架。"
    };
    format!("{e}\n\n{note}")
}

/// Another order could not be fetched for want of a network: the list shown stays as it was.
fn sort_note(e: String) -> String {
    if e.starts_with("网络错误") {
        format!("{e}\n\n换排序要联网，列表还是原来的顺序。")
    } else {
        e
    }
}

/// A chapter that could not be opened: the reason, and the login hint when logging in would
/// help (not logged in, or the server turned the token down: pica::Error::Auth as text).
fn chapter_error(e: String, logged_in: bool) -> String {
    if e.contains(pica::LOGGED_OUT) {
        LOGIN_HINT.into()
    } else if logged_in {
        e
    } else {
        format!("{e}\n\n{LOGIN_HINT}")
    }
}

/// Copy rectangle `r` of the canvas to the screen and refresh just that.
/// Which local books share a page direction picked in the menu: those of one folder.
fn local_dir_key(book: &Path) -> String {
    format!("local:{}", book.parent().unwrap_or(book).display())
}

/// The page direction for the local book at `path` (`arg`, pages `pages`), Some(true) left to
/// right: the one picked in the menu for its folder, else what the book says it is.
///
/// A folder renamed or moved since takes its pick along: when the book's place was saved under
/// a folder that is gone (`Progress::moved_from`), that folder's pick is the new folder's from
/// now on. (A book moved on its own, out of a folder still there, reads as its new folder does.)
fn local_ltr(
    dirs: &mut settings::BookDirs,
    dir: &Path,
    state: &Path,
    path: &Path,
    arg: &str,
    pages: &[book::Page],
) -> Option<bool> {
    let key = local_dir_key(path);
    if let Some(ltr) = dirs.get(dir, &key) {
        return Some(ltr);
    }
    let was = crate::progress::Progress::new(state, &[arg.to_string()]).with_id(book::identity(pages)).moved_from();
    let carried = was
        .map(PathBuf::from)
        .filter(|w| w.parent().is_some_and(|p| !p.exists()))
        .and_then(|w| dirs.get(dir, &local_dir_key(&w)));
    if let Some(ltr) = carried {
        dirs.set(dir, &key, ltr);
        return Some(ltr);
    }
    book::direction(path)
}

/// Start the next queued comic while no download runs (one that cannot start is skipped).
/// Whether one was started.
fn start_next(dir: &Path, dl: &mut Option<Download>, queue: &mut VecDeque<QueuedDownload>, wifi: &Wifi) -> bool {
    while dl.is_none() {
        let Some((id, todo)) = queue.pop_front() else { return false };
        match Download::start_with(dir, &id, todo.clone(), wifi.clone()) {
            Ok(d) => {
                outln!("download {id} started ({} chapters)", todo.len());
                *dl = Some(d);
                return true;
            }
            Err(e) => elog!("download {id}: {e}"),
        }
    }
    false
}

/// The downloads while the reader is open: the reader asks `busy` (on each tap, and at least
/// every 30 s while it is true), which also starts the next queued comic when one is done, so
/// a queue keeps going through a long read and the reader stays awake until it is through.
/// Something read before, as the home screen lists it under 继续阅读.
#[derive(Clone, Debug)]
enum Recent {
    /// A book of the shelf, where it is now.
    Book(PathBuf),
    /// A comic read online, as 最近阅读 keeps it.
    Comic(Comic),
}

impl Recent {
    fn name(&self) -> String {
        match self {
            Recent::Book(p) => p.file_stem().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            Recent::Comic(c) => c.title.clone(),
        }
    }
}

/// What 清空 (最近阅读) hid from the home screen's list: the places of the shelf's books as they
/// were then (`shelf::recent_reads`), in the data directory.
const HIDDEN_FILE: &str = "recent-hidden.tsv";

/// Things read before listed under 继续阅读 on the home screen.
const RECENT_ON_HOME: usize = 4;

/// Where `App::chapters_here` keeps its counts, in the data directory.
const HERE_FILE: &str = "chapters-here.tsv";

/// The counts kept in `file` ("id TAB folders TAB stamp TAB chapters"), at most 2000 comics.
fn load_here(file: &Path) -> HashMap<String, ((usize, u128), usize)> {
    crate::atomic::read_text(file)
        .unwrap_or_default()
        .lines()
        .take(2000)
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let [id, k, t, n] = f[..] else { return None };
            let ok = id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit());
            ok.then_some((id.to_string(), ((k.parse().ok()?, t.parse().ok()?), n.parse().ok()?)))
        })
        .collect()
}

/// The local shelf's orders: by name, the last read first, the last copied in first
/// (`shelf::Arrived`).
const SHELF_SORTS: &[(&str, &str)] = &[("name", "名称"), ("recent", "最近读"), ("arrived", "新拷入")];

/// A comic waiting to be downloaded: its id and the chapters wanted.
type QueuedDownload = (String, Vec<u64>);

struct ReaderDownloads {
    dir: PathBuf,
    /// The running download, and the queue: (comic id, chapters).
    cell: RefCell<(Option<Download>, VecDeque<QueuedDownload>)>,
    /// Those that ended meanwhile (App deals with them once the reader is closed).
    ended: RefCell<Vec<(String, pica_cli::DlStatus)>>,
    wifi: Wifi,
    /// What the queue waits for (its download stopped for it), if anything.
    held: std::cell::Cell<Option<Hold>>,
}

impl ReaderDownloads {
    fn busy(&self) -> bool {
        let mut g = self.cell.borrow_mut();
        let (dl, queue) = &mut *g;
        if let Some(d) = dl.as_ref() {
            let st = d.status();
            if !st.finished {
                return true;
            }
            outln!(
                "download {} {}/{} chapters, {} failed, {} pages, done",
                d.id,
                st.eps_done,
                st.eps_total,
                st.eps_failed,
                st.pages
            );
            self.ended.borrow_mut().push((d.id.clone(), st.clone()));
            let ended = dl.take();
            // Stopped for the login, for space or for Wi-Fi: the rest waits (kept in
            // downloads.tsv).
            if let Some(h) = Hold::of(&st) {
                if let Some(d) = ended {
                    requeue(&self.dir, &d, queue, h.what());
                }
                self.held.set(Some(h));
                return false;
            }
        }
        // A queue waiting stays so on every tap: for a login or for space until the reader is
        // left (neither comes while it is open), for Wi-Fi until it is back.
        match self.held.get() {
            Some(Hold::Wifi) if !(self.wifi.down)() => self.held.set(None),
            Some(_) if !queue.is_empty() => return false,
            _ => self.held.set(None),
        }
        start_next(&self.dir, dl, queue, &self.wifi)
    }
}

/// What a queue whose download stopped waits for before it goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Hold {
    /// A new login (the server turned the login down).
    Login,
    /// Space freed (a delete in 已下载, or the next start).
    Space,
    /// Wi-Fi back.
    Wifi,
}

impl Hold {
    /// What a download that ended with `st` leaves its queue waiting for.
    fn of(st: &DlStatus) -> Option<Hold> {
        if st.logged_out {
            Some(Hold::Login)
        } else if st.low_space || st.no_write {
            Some(Hold::Space)
        } else if st.no_wifi {
            Some(Hold::Wifi)
        } else {
            None
        }
    }

    /// As the log says it.
    fn what(self) -> &'static str {
        match self {
            Hold::Login => "a login",
            Hold::Space => "free space",
            Hold::Wifi => "Wi-Fi",
        }
    }
}

/// A download stopped by the server's login turning it down, by the Kindle running low on space
/// or by Wi-Fi staying down: the chapters it did not get go back to the front of the queue (with
/// any of the comic's waiting there), which waits for a new login, for space freed (a delete in
/// 已下载, or the next start) or for Wi-Fi to come back.
fn requeue(dir: &Path, d: &Download, queue: &mut VecDeque<QueuedDownload>, waits_for: &str) {
    let done = pica_cli::complete_eps(dir, &d.id);
    let mut todo: Vec<u64> = d.orders.iter().copied().filter(|o| !done.contains(o)).collect();
    if let Some(k) = queue.iter().position(|q| q.0 == d.id) {
        let (_, more) = queue.remove(k).unwrap_or_default();
        for o in more {
            if !todo.contains(&o) {
                todo.push(o);
            }
        }
    }
    if !todo.is_empty() {
        outln!("download {} waits for {waits_for} ({} chapters)", d.id, todo.len());
        queue.push_front((d.id.clone(), todo));
    }
}

/// How long a delete waits for the comic's running download to stop (its pages in flight).
const DELETE_WAIT: Duration = if cfg!(test) { Duration::from_millis(300) } else { Duration::from_secs(30) };

/// Large UI updates per flash (the reader has its own setting).
const UI_FLASH_EVERY: u32 = 3;

/// The smallest rectangle holding every pixel where `a` and `b` (same size) differ.
fn changed_box(a: &Gray, b: &Gray) -> Option<Rect> {
    if (a.w, a.h) != (b.w, b.h) {
        return Some(Rect::new(0, 0, b.w, b.h));
    }
    let w = a.w;
    let rows = |y: usize| (&a.px[y * w..(y + 1) * w], &b.px[y * w..(y + 1) * w]);
    let top = (0..a.h).find(|&y| rows(y).0 != rows(y).1)?;
    let bottom = (top..a.h).rev().find(|&y| rows(y).0 != rows(y).1)?;
    let (mut left, mut right) = (w, 0);
    for y in top..=bottom {
        let (ra, rb) = rows(y);
        if let Some(l) = (0..left).find(|&x| ra[x] != rb[x]) {
            left = l;
        }
        if let Some(r) = (right..w).rev().find(|&x| ra[x] != rb[x]) {
            right = r;
        }
    }
    Some(Rect::new(left, top, right + 1 - left, bottom + 1 - top))
}

/// Copy rectangle `r` of `src` into `dst` (same size).
fn copy_rect(src: &Gray, dst: &mut Gray, r: Rect) {
    let x1 = (r.x + r.w).min(src.w).min(dst.w);
    let y1 = (r.y + r.h).min(src.h).min(dst.h);
    if r.x >= x1 || src.w != dst.w {
        return;
    }
    for y in r.y..y1 {
        dst.px[y * dst.w + r.x..y * dst.w + x1].copy_from_slice(&src.px[y * src.w + r.x..y * src.w + x1]);
    }
}

fn push_rect(d: &mut Display, canvas: &Gray, r: Rect, wfm: &str, flash: bool) -> Result<(), String> {
    let r = Rect::new(
        r.x.min(canvas.w),
        r.y.min(canvas.h),
        r.w.min(canvas.w - r.x.min(canvas.w)),
        r.h.min(canvas.h - r.y.min(canvas.h)),
    );
    if r.w == 0 || r.h == 0 || canvas.w < 2 || canvas.h < 2 {
        return Ok(());
    }
    // The panel takes nothing under 2×2: a 1-px change goes up with a neighbour.
    let (x, w) = if r.w < 2 { (r.x.min(canvas.w - 2), 2) } else { (r.x, r.w) };
    let (y, h) = if r.h < 2 { (r.y.min(canvas.h - 2), 2) } else { (r.y, r.h) };
    let r = Rect::new(x, y, w, h);
    let mut sub = Gray::new(r.w, r.h, WHITE);
    for y in 0..r.h {
        sub.px[y * r.w..(y + 1) * r.w]
            .copy_from_slice(&canvas.px[(r.y + y) * canvas.w + r.x..(r.y + y) * canvas.w + r.x + r.w]);
    }
    d.blit(&sub, r.x, r.y);
    d.refresh(r.x, r.y, r.w, r.h, wfm_by_name(wfm).unwrap(), flash, false).map(|_| ())
}

/// Covers: downloaded once into cache/covers (3 at a time, in the background), decoded, kept
/// small in memory for the screens that show them.
/// Covers decoding at once: each decode of a large cover peaks at ~27 MB on the PW6.
const COVER_DECODES: usize = 2;
static COVERS_DECODING: std::sync::Mutex<usize> = std::sync::Mutex::new(0);
static COVER_DECODED: std::sync::Condvar = std::sync::Condvar::new();
/// The most covers ever decoding at once (tests check the limit).
#[cfg(test)]
static COVERS_DECODING_PEAK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A turn to decode a cover (one of COVER_DECODES), held until dropped.
struct DecodeTurn;

impl DecodeTurn {
    fn take() -> DecodeTurn {
        let mut n = COVERS_DECODING.lock().unwrap_or_else(|e| e.into_inner());
        while *n >= COVER_DECODES {
            n = COVER_DECODED.wait(n).unwrap_or_else(|e| e.into_inner());
        }
        *n += 1;
        #[cfg(test)]
        COVERS_DECODING_PEAK.fetch_max(*n, Ordering::SeqCst);
        DecodeTurn
    }
}

impl Drop for DecodeTurn {
    fn drop(&mut self) {
        *COVERS_DECODING.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        COVER_DECODED.notify_one();
    }
}

/// A local book's cover as kept on disk: "KPW6COV1", its width and height (u32 LE), then its
/// pixels deflated.
fn kept_cover_bytes(g: &Gray) -> Vec<u8> {
    let mut out = b"KPW6COV1".to_vec();
    out.extend_from_slice(&(g.w as u32).to_le_bytes());
    out.extend_from_slice(&(g.h as u32).to_le_bytes());
    out.extend_from_slice(&miniz_oxide::deflate::compress_to_vec(&g.px, 1));
    out
}

/// A cover kept by `kept_cover_bytes`; None when there is none, or it is damaged.
/// A cover kept on disk was just shown from there: its time made now, so the trim of the covers
/// (oldest first, `pica_cli::trim_dir`) takes those not shown for longest. Left alone within a
/// day of the last time, to spare the flash a write per cover shown; a time over a day ahead
/// (the clock went back since) is made now too.
fn cover_shown(path: &Path) {
    let day = Duration::from_secs(86400);
    let stale = std::fs::metadata(path).and_then(|m| m.modified()).is_ok_and(|t| match t.elapsed() {
        Ok(e) => e > day,
        Err(ahead) => ahead.duration() > day,
    });
    if stale {
        if let Err(e) = std::fs::File::open(path).and_then(|f| f.set_modified(std::time::SystemTime::now())) {
            elog!("{}: {e}", path.display());
        }
    }
}

fn read_kept_cover(path: &Path) -> Option<Gray> {
    let b = std::fs::read(path).ok()?;
    let rest = b.strip_prefix(b"KPW6COV1")?;
    let (w, h) =
        (u32::from_le_bytes(rest.get(..4)?.try_into().ok()?), u32::from_le_bytes(rest.get(4..8)?.try_into().ok()?));
    let n = (w as usize).checked_mul(h as usize).filter(|&n| n > 0 && n <= 4 << 20)?;
    let px = miniz_oxide::inflate::decompress_to_vec_with_limit(rest.get(8..)?, n).ok().filter(|px| px.len() == n)?;
    Some(Gray { w: w as usize, h: h as usize, px })
}

struct Covers {
    dir: PathBuf,
    fetch: Arc<dyn Fetch>,
    mem: HashMap<String, Arc<Gray>>,
    order: VecDeque<String>,
    queue: VecDeque<(String, String)>,
    pending: HashSet<String>,
    /// Covers that failed, and when (asked for again `retry` later).
    failed: HashMap<String, Instant>,
    /// How long a cover that failed waits before it is asked for again.
    retry: Duration,
    /// A local book's cover: its file's modified time and size when the cover was read. A book
    /// copied over (a new version, or a half-copied one copied whole) has its cover read again.
    stamps: HashMap<String, Option<(std::time::SystemTime, u64)>>,
    /// Downloads of the screen shown, and of screens left since they started (they finish on
    /// their own; a cover that arrives is kept all the same).
    running: HashSet<String>,
    stale: HashSet<String>,
    tx: mpsc::Sender<(String, Option<Gray>)>,
    rx: mpsc::Receiver<(String, Option<Gray>)>,
    /// Local covers made from the book's own first page (not from the copy kept on disk).
    local_decodes: Arc<std::sync::atomic::AtomicUsize>,
}

impl Covers {
    const KEEP: usize = 60;
    /// A cover that failed (Wi-Fi off, the server busy) is asked for again after this long.
    const RETRY: Duration = Duration::from_secs(60);
    /// Covers of the screen shown downloading at once (decoding is limited apart, to
    /// COVER_DECODES: a download holds only its bytes).
    const THREADS: usize = 4;
    /// Downloads at once in all, those of screens left included: on a slow network they can
    /// take until a timeout, and the screen shown does not wait for them while there is room.
    const MAX_THREADS: usize = 8;

    fn new(dir: PathBuf, fetch: Arc<dyn Fetch>) -> Self {
        let (tx, rx) = mpsc::channel();
        Covers {
            dir,
            fetch,
            mem: HashMap::new(),
            order: VecDeque::new(),
            queue: VecDeque::new(),
            pending: HashSet::new(),
            failed: HashMap::new(),
            retry: Self::RETRY,
            stamps: HashMap::new(),
            running: HashSet::new(),
            stale: HashSet::new(),
            tx,
            rx,
            local_decodes: Arc::default(),
        }
    }

    /// When and how big local book `url` ("local:PATH") is now; None for a cover from the server.
    fn local_stamp(url: &str) -> Option<Option<(std::time::SystemTime, u64)>> {
        let p = url.strip_prefix("local:")?;
        Some(std::fs::metadata(p).ok().and_then(|m| Some((m.modified().ok()?, m.len()))))
    }

    /// A local book's cover read (or failed) before the book was copied over: forgotten, so the
    /// next `want` reads it again.
    fn fresh(&mut self, id: &str, url: &str) {
        let Some(now) = Self::local_stamp(url) else { return };
        if self.stamps.get(id).is_some_and(|was| *was != now) && !self.pending.contains(id) {
            self.stamps.remove(id);
            self.failed.remove(id);
            if self.mem.remove(id).is_some() {
                self.order.retain(|o| o != id);
            }
        }
    }

    fn want(&mut self, id: &str, url: &str) {
        if url.is_empty() || self.mem.contains_key(id) || self.pending.contains(id) {
            return;
        }
        match self.failed.get(id) {
            Some(when) if when.elapsed() < self.retry => return,
            Some(_) => {
                self.failed.remove(id);
            }
            None => {}
        }
        if let Some(now) = Self::local_stamp(url) {
            self.stamps.insert(id.to_string(), now);
        }
        self.pending.insert(id.to_string());
        self.queue.push_back((id.to_string(), url.to_string()));
        self.pump();
    }

    fn pump(&mut self) {
        while self.running.len() < Self::THREADS && self.running.len() + self.stale.len() < Self::MAX_THREADS {
            let Some((id, url)) = self.queue.pop_front() else { break };
            self.running.insert(id.clone());
            // A local book's cover is its first page (read where it is; not copied to the cache).
            let local = url.strip_prefix("local:").map(|p| p.to_string());
            let r = Remote { name: format!("cover {id}"), url, cache: self.dir.join(&id), fetch: self.fetch.clone() };
            let tx = self.tx.clone();
            let (covers_dir, local_decodes) = (self.dir.clone(), self.local_decodes.clone());
            std::thread::spawn(move || {
                // The cover at its size here, and whether its data ended early (gray from there).
                let decode_noting = |b: Vec<u8>| {
                    let _turn = DecodeTurn::take();
                    decode_gray_noting(&b, WebpDecoder::Libwebp, true).map(|(g, short)| {
                        let (w, h) = pipeline::fit(g.w, g.h, 400, 540);
                        let g = if w < g.w {
                            pipeline::resample_rect(
                                &g,
                                pipeline::Rect { x: 0, y: 0, w: g.w, h: g.h },
                                w,
                                h,
                                Filter::Tent,
                            )
                        } else {
                            g
                        };
                        (g, short)
                    })
                };
                let decode = |b: Vec<u8>| decode_noting(b).map(|(g, _)| g);
                let g = match &local {
                    // Kept on disk, small, under what the book is made of: found again after a
                    // new start or the book moved or renamed; a new version is a new book.
                    Some(p) => book::open(std::slice::from_ref(p)).and_then(|pages| {
                        let first = pages.first().ok_or("没有图片".to_string())?;
                        let kept = covers_dir.join(format!("local-{}", book::identity(&pages)));
                        if let Some(g) = read_kept_cover(&kept) {
                            cover_shown(&kept);
                            return Ok(g);
                        }
                        let g = decode(first.read()?)?;
                        local_decodes.fetch_add(1, Ordering::Relaxed);
                        if let Err(e) = crate::atomic::write(&kept, &kept_cover_bytes(&g)) {
                            elog!("{}: {e}", kept.display());
                        }
                        Ok(g)
                    }),
                    None => (|| {
                        let got = r.ensure_cached()?;
                        let downloaded = got.is_some();
                        let b = match got {
                            Some(b) => b,
                            None => {
                                cover_shown(&r.cache);
                                r.read()?
                            }
                        };
                        match decode_noting(b) {
                            // Its data ends early (a piece missing, the rest gray): downloaded
                            // once more; if that fails, or is the same, shown as it is.
                            Ok((g, true)) if !r.short_seen() => {
                                elog!("{}: data ends early; downloading it again", r.name);
                                Ok(r.redownload().and_then(decode).unwrap_or(g))
                            }
                            Ok((g, _)) => Ok(g),
                            // The copy kept on disk does not decode (damaged inside, or not a
                            // picture): dropped and downloaded once more.
                            Err(e) if !downloaded => {
                                elog!("{}: {e}", r.name);
                                r.discard();
                                r.read().and_then(decode).inspect_err(|_| r.discard())
                            }
                            // Just downloaded and does not decode: not kept, so the next start of
                            // the reader tries again.
                            Err(e) => {
                                r.discard();
                                Err(e)
                            }
                        }
                    })(),
                };
                if let Err(e) = &g {
                    elog!("{}: {e}", r.name);
                }
                let _ = tx.send((id, g.ok()));
            });
        }
    }

    /// Covers that arrived since the last call.
    fn poll(&mut self) -> Vec<String> {
        let mut got = Vec::new();
        while let Ok((id, g)) = self.rx.try_recv() {
            if !self.running.remove(&id) {
                self.stale.remove(&id);
            }
            self.pending.remove(&id);
            match g {
                Some(g) => {
                    self.mem.insert(id.clone(), Arc::new(g));
                    self.order.push_back(id.clone());
                    while self.order.len() > Self::KEEP {
                        if let Some(old) = self.order.pop_front() {
                            self.mem.remove(&old);
                        }
                    }
                    got.push(id);
                }
                None => {
                    self.failed.insert(id, Instant::now());
                }
            }
        }
        self.pump();
        got
    }

    /// Forget queued (not yet started) downloads: the screen they were for is gone. Those
    /// under way go on, but no longer keep the next screen's covers waiting.
    fn drop_queue(&mut self) {
        for (id, _) in self.queue.drain(..) {
            self.pending.remove(&id);
        }
        self.stale.extend(self.running.drain());
    }

    /// Covers still loading or waiting to (the screen draws them as they come).
    fn busy(&self) -> bool {
        !self.running.is_empty() || !self.stale.is_empty() || !self.queue.is_empty()
    }
}

struct App {
    dir: PathBuf,
    state: String,
    o: Opts,
    fonts: Fonts,
    canvas: Gray,
    stack: Vec<View>,
    hits: Vec<(Rect, Act)>,
    slots: Vec<(String, String, Rect)>,
    api: Client,
    fetch: Arc<dyn Fetch>,
    covers: Covers,
    no_covers: bool,
    /// Chapters of each comic on the Kindle whole (`chapters_here`), with what they were counted
    /// from (`pica_cli::cache_stamp`).
    here: HashMap<String, ((usize, u128), usize)>,
    /// Times they were counted (for the tests).
    here_scans: usize,
    user: Option<String>,
    /// Whether today's 打卡 is done (None: not known).
    punched: Option<bool>,
    /// Categories whose comics the lists leave out (屏蔽分类, blocked.txt).
    blocked: BTreeSet<String>,
    /// Page directions picked while reading (see settings::BookDirs).
    book_dirs: settings::BookDirs,
    /// How the local shelf is ordered: "name" or "recent" (shelf-sort.txt).
    shelf_sort: &'static str,
    profile_rx: Option<mpsc::Receiver<(String, Option<bool>)>>,
    d: Option<Display>,
    t: Option<TouchDevice>,
    /// Large updates since the last flash.
    since_flash: u32,
    /// What the screen shows (None: not known, e.g. after the reader): each update sends only
    /// the part that changed.
    shown: Option<Gray>,
    /// Dark share of the screen shown (‰): leaving a dark screen for a light one flashes.
    prev_dark: u32,
    /// A download ran out of space while the reader was open (chapters it got): said once
    /// the reader is closed.
    low_space: Option<usize>,
    /// The download in `low_space` stopped because pages could not be written at all, not for
    /// want of space (its message says so).
    no_write: bool,
    /// A download stopped for an expired login while the reader was open: said once the
    /// reader is closed (on top of the comic screen it returns to).
    logged_out: bool,
    /// What downloads.tsv holds (written when the downloads change; None: not written yet, so
    /// the first save always writes).
    dl_saved: Option<String>,
    settings: Settings,
    /// Whether a failed save of settings.txt was already reported (once per run).
    settings_unsaved_said: bool,
    /// The whole-comic download running in the background, if any.
    dl: Option<Download>,
    /// Whole-comic downloads asked for while another ran: started in turn (id, chapters).
    dl_queue: VecDeque<QueuedDownload>,
    /// How downloads see the Kindle's Wi-Fi (tests use their own).
    wifi: Wifi,
    /// What the queue waits for (its download stopped for it), if anything: on Wi-Fi back it
    /// starts again by itself; a new login, a delete or a download asked for starts it.
    held: Option<Hold>,
    /// Downloads of comics deleted while they were still writing (pages in flight past
    /// DELETE_WAIT): their folders go again once they end, so nothing they wrote late brings
    /// the comic back to 已下载.
    deleting: Vec<Download>,
    /// Downloads stopped with a tap, kept until they end: the pages in flight still land, so a
    /// delete of the comic meanwhile waits for them as it does for the running download.
    stopping: Vec<Download>,
    dl_seen: Option<DlStatus>,
    /// An action tapped once that does something hard to undo on the second tap (退出 while
    /// downloading, 清空 最近阅读); any other tap in between takes it back.
    armed: Option<Act>,
    /// Covers drawn but not yet on the screen: where, since when, how many (they go up together,
    /// one refresh, not one each).
    cover_dirty: Option<(Rect, Instant, usize)>,
    dl_at: Instant,
    /// Where the comic screen's download button is (updated in place as the download goes).
    dl_rect: Option<Rect>,
    /// The comics of 追更 as last looked (at the start, or the list opened): id, chapters now.
    updates: RefCell<Option<HashMap<String, u64>>>,
    /// The low battery note on the home screen ([`crate::power::status`]), until the next tap.
    low_note: Option<String>,
    /// The comics folder (`shelf::root`): only books in it can be deleted.
    shelf_root: PathBuf,
    /// The clock and battery the header shows, and where (None: no room).
    head_status: Option<String>,
    head_status_at: Option<Rect>,
    /// The settings page's tab shown (`settings::TABS`); the first each time it is opened.
    settings_tab: usize,
    updates_rx: Option<mpsc::Receiver<Vec<Comic>>>,
    /// Comics taken out of the favourites since the app started (and not added back): the look
    /// at 追更 begun then may still find them.
    fav_off: HashSet<String>,
}

impl App {
    fn new(dir: &Path, d: Option<Display>, t: Option<TouchDevice>, mut o: Opts) -> Result<Self, String> {
        let settings = Settings::load(dir);
        settings.apply(&mut o);
        let (w, h) = d.as_ref().map_or((1272, 1696), |d| (d.w(), d.h()));
        let api = pica_cli::client(dir, false)?;
        let fetch: Arc<dyn Fetch> = Arc::new(Images(pica_cli::client(dir, false)?));
        // Account name for the home screen, fetched while the first screen is up.
        let profile_rx = api.logged_in().then(|| {
            let (tx, rx) = mpsc::channel();
            let c = pica_cli::client(dir, false);
            std::thread::spawn(move || {
                let s = match c.map_err(pica::Error::Other).and_then(|c| c.profile()) {
                    Ok(u) => (user_line(&u), u.get("isPunched").and_then(|p| p.as_bool())),
                    Err(pica::Error::Auth(_)) => ("登录已过期".into(), None),
                    Err(_) => ("离线".into(), None),
                };
                let _ = tx.send(s);
            });
            rx
        });
        let state = match &o.state {
            Some(s) => s.clone(),
            None if Path::new("/mnt/us/kpw6").is_dir() => crate::DEFAULT_STATE.to_string(),
            None => dir.join("progress.txt").to_string_lossy().into_owned(),
        };
        let mut app = App {
            dir: dir.to_path_buf(),
            state,
            o,
            fonts: Fonts::load()?,
            canvas: Gray::new(w, h, WHITE),
            stack: vec![View::Home],
            hits: Vec::new(),
            slots: Vec::new(),
            user: (!api.logged_in()).then(|| "未登录".to_string()),
            punched: None,
            shelf_sort: {
                let kept = std::fs::read_to_string(dir.join("shelf-sort.txt")).unwrap_or_default();
                SHELF_SORTS.iter().map(|s| s.0).find(|s| *s == kept.trim()).unwrap_or("name")
            },
            blocked: word_lines(&dir.join("blocked.txt")).into_iter().collect(),
            book_dirs: settings::BookDirs::default(),
            api,
            covers: Covers::new(dir.join("cache").join("covers"), fetch.clone()),
            fetch,
            no_covers: false,
            here: HashMap::new(),
            here_scans: 0,
            profile_rx,
            d,
            t,
            since_flash: 0,
            shown: None,
            prev_dark: 0,
            low_space: None,
            no_write: false,
            logged_out: false,
            dl_saved: None,
            updates: RefCell::new(None),
            low_note: None,
            shelf_root: shelf::root(),
            head_status: None,
            head_status_at: None,
            settings_tab: 0,
            updates_rx: None,
            fav_off: HashSet::new(),
            settings,
            settings_unsaved_said: false,
            dl: None,
            dl_queue: VecDeque::new(),
            wifi: Wifi::default(),
            held: None,
            deleting: Vec::new(),
            stopping: Vec::new(),
            dl_seen: None,
            armed: None,
            cover_dirty: None,
            dl_at: Instant::now(),
            dl_rect: None,
        };
        // A net.conf the app cannot fully use (edited by hand): opened without those lines,
        // and said on top of the first screen.
        let bad = pica_cli::net_problems(dir);
        if !bad.is_empty() {
            app.stack.push(View::Message(format!(
                "net.conf 里有用不了的设置，这次先跳过了：\n\n{}\n\n可以在 设置 里重新选，或在电脑上改 net.conf。",
                bad.join("\n")
            )));
        }
        Ok(app)
    }

    fn w(&self) -> usize {
        self.canvas.w
    }
    fn h(&self) -> usize {
        self.canvas.h
    }

    fn api(&self) -> Result<&Client, String> {
        if self.api.logged_in() {
            Ok(&self.api)
        } else {
            Err(LOGIN_HINT.into())
        }
    }

    // ------------------------------------------------------------------ drawing primitives

    fn line_h(&self, size: f32) -> usize {
        (size * 1.32).round() as usize
    }

    /// One line at (x, y top), shortened to `max_w`.
    fn text(&mut self, x: usize, y: usize, size: f32, color: u8, s: &str, max_w: usize) -> usize {
        let line = self.fonts.fit(size, s, max_w);
        let clip = Rect::new(x, 0, max_w, self.canvas.h);
        self.fonts.draw(&mut self.canvas, x, y, size, color, &line, clip)
    }

    /// Wrapped text (paragraphs split at '\n'); returns the height used.
    #[allow(clippy::too_many_arguments)] // position, style and limits of one text block
    fn para(&mut self, x: usize, y: usize, size: f32, color: u8, s: &str, max_w: usize, max_lines: usize) -> usize {
        let lines = self.wrap_para(size, s, max_w, max_lines);
        let lh = self.line_h(size);
        for (i, l) in lines.iter().enumerate() {
            let clip = Rect::new(x, 0, max_w, self.canvas.h);
            self.fonts.draw(&mut self.canvas, x, y + i * lh, size, color, l, clip);
        }
        lines.len() * lh
    }

    /// One line centred in `r`.
    fn centered(&mut self, r: Rect, size: f32, color: u8, s: &str) {
        let line = self.fonts.fit(size, s, r.w.saturating_sub(24));
        let tw = self.fonts.width(size, &line);
        let x = r.x + r.w.saturating_sub(tw) / 2;
        let em = self.fonts.ascent(size) - self.fonts.descent(size);
        let y = (r.y as f32 + (r.h as f32 - em) / 2.0).max(0.0) as usize;
        self.fonts.draw(&mut self.canvas, x, y, size, color, &line, r);
    }

    fn button(&mut self, r: Rect, label: &str, size: f32, act: Option<Act>, dark: bool) {
        if dark {
            ui::fill(&mut self.canvas, r, BLACK);
            self.centered(r, size, WHITE, label);
        } else {
            ui::fill(&mut self.canvas, r, WHITE);
            ui::frame(&mut self.canvas, r, 3, if act.is_some() { BLACK } else { LIGHT });
            self.centered(r, size, if act.is_some() { BLACK } else { LIGHT }, label);
        }
        if let Some(a) = act {
            self.hits.push((r, a));
        }
    }

    /// Small framed labels laid out in rows from (x0, y0) within `max_w`, down to `max_y`; the
    /// ones that do not fit are left out. Returns the bottom of the last row drawn.
    fn chips(&mut self, x0: usize, y0: usize, max_w: usize, max_y: usize, items: &[(String, Option<Act>)]) -> usize {
        let (size, ch, gap) = (T_META - 4.0, 70, 14);
        let (mut x, mut y, mut bottom) = (x0, y0, y0);
        for (label, act) in items {
            let label = self.fonts.fit(size, label, max_w.saturating_sub(32));
            let cw = self.fonts.width(size, &label) + 32;
            if x > x0 && x + cw > x0 + max_w {
                x = x0;
                y += ch + gap;
            }
            if y + ch > max_y {
                break;
            }
            let r = Rect::new(x, y, cw, ch);
            ui::frame(&mut self.canvas, r, 2, if act.is_some() { GRAY } else { LIGHT });
            self.centered(r, size, if act.is_some() { BLACK } else { GRAY }, &label);
            if let Some(a) = act {
                self.hits.push((r, a.clone()));
            }
            bottom = y + ch;
            x += cw + gap;
        }
        bottom
    }

    fn header(&mut self, title: &str, back: Option<&str>, right: &str) {
        self.header_reserving(title, back, right, 0);
    }

    /// [`header`], the title kept clear of `reserve` more pixels left of the right end (for
    /// another button there).
    fn header_reserving(&mut self, title: &str, back: Option<&str>, right: &str, reserve: usize) {
        let w = self.w();
        let mut x = PAD;
        if let Some(b) = back {
            let r = Rect::new(0, 0, 250, HEAD);
            self.centered(r, T_HEAD, BLACK, b);
            self.hits.push((r, Act::Back));
            ui::fill(&mut self.canvas, Rect::new(250, 30, 2, HEAD - 60), LIGHT);
            x = 280;
        }
        let rw = if right.is_empty() { 0 } else { self.fonts.width(T_META, right).min(w / 3) };
        if rw > 0 {
            self.text(w - PAD - rw, (HEAD - self.line_h(T_META)) / 2 + 4, T_META, GRAY, right, rw);
        }
        let tw = w - x - PAD - if rw > 0 { rw + 30 } else { 0 } - reserve;
        self.text(x, (HEAD - self.line_h(T_HEAD)) / 2 + 6, T_HEAD, BLACK, title, tw);
        // The clock and the battery after the title, read now, only where they fit whole (a
        // chip on the right is framed 20 px wider than its text).
        let status = crate::power::line();
        let (sx, sw) = (x + self.fonts.width(T_HEAD, title) + 40, self.fonts.width(T_META, &status));
        let end = (x + tw).saturating_sub(if rw > 0 { 20 } else { 0 });
        (self.head_status, self.head_status_at) = (None, None);
        if !status.is_empty() && sx + sw <= end {
            let r = Rect::new(sx, (HEAD - self.line_h(T_META)) / 2 + 4, sw, self.line_h(T_META));
            self.text(r.x, r.y, T_META, GRAY, &status, sw);
            (self.head_status, self.head_status_at) = (Some(status), Some(r));
        }
        ui::fill(&mut self.canvas, Rect::new(0, HEAD - 4, w, 4), BLACK);
    }

    /// Frame the text `header` put on the right, and make it (and the header's right end) a
    /// button.
    fn header_chip(&mut self, right: &str, act: Act) {
        let w = self.w();
        let rw = self.fonts.width(T_META, right).min(w / 3);
        let r = Rect::new(w - PAD - rw - 20, 28, rw + 40, HEAD - 56);
        ui::frame(&mut self.canvas, r, 2, GRAY);
        self.hits.push((Rect::new(r.x, 0, w - r.x, HEAD - 4), act));
    }

    fn footer(&mut self, screen: usize, screens: usize) {
        self.footer_with(screen > 0, screen + 1 < screens, &format!("{} / {}", screen + 1, screens.max(1)));
    }

    /// 上一页 / `label` / 下一页.
    fn footer_with(&mut self, has_prev: bool, has_next: bool, label: &str) {
        let (w, h) = (self.w(), self.h());
        let y = h - FOOT;
        ui::fill(&mut self.canvas, Rect::new(0, y, w, 3), BLACK);
        let third = w / 3;
        let prev = Rect::new(0, y + 3, third, FOOT - 3);
        let next = Rect::new(w - third, y + 3, third, FOOT - 3);
        self.centered(prev, T_BTN, if has_prev { BLACK } else { LIGHT }, "上一页");
        self.centered(next, T_BTN, if has_next { BLACK } else { LIGHT }, "下一页");
        if has_prev {
            self.hits.push((prev, Act::Prev));
        }
        if has_next {
            self.hits.push((next, Act::Next));
        }
        self.centered(Rect::new(third, y + 3, third, FOOT - 3), T_META, GRAY, label);
    }

    fn cover(&mut self, id: &str, url: &str, r: Rect) {
        self.covers.fresh(id, url);
        match self.covers.mem.get(id).cloned() {
            Some(img) => ui::blit(&mut self.canvas, &ui::cover_fit(&img, r.w, r.h), r.x, r.y),
            None => {
                ui::fill(&mut self.canvas, r, 0xDD);
                ui::frame(&mut self.canvas, r, 2, LIGHT);
                if !self.no_covers {
                    self.covers.want(id, url);
                }
            }
        }
        self.slots.push((id.to_string(), url.to_string(), r));
    }

    // ------------------------------------------------------------------ screens

    fn render(&mut self) {
        self.hits.clear();
        self.slots.clear();
        // The whole screen goes up next, covers and all.
        self.cover_dirty = None;
        self.covers.drop_queue();
        self.canvas.px.fill(WHITE);
        let mut v = self.stack.pop().unwrap_or(View::Home);
        match &mut v {
            View::Comments(c) => self.render_comments(c),
            View::Home => self.render_home(),
            View::List(l) => self.render_list(l),
            View::Cats { names, screen, block } => self.render_cats(names, *screen, *block),
            View::Comic(c) => self.render_comic(c),
            View::Settings => self.render_settings(),
            View::Calib => self.render_calib(),
            View::Search(s) => self.render_search(s),
            View::Login(l) => self.render_login(l),
            View::Delete(d) => self.render_delete(d),
            View::Message(m) => {
                self.header("提示", Some("返回"), "");
                let w = self.w();
                let y = HEAD + 80 + self.para(PAD + 20, HEAD + 80, T_BTN, BLACK, m, w - 2 * PAD - 40, 20);
                // (Also under another reason: "没有缓存的页面列表…" then the hint.)
                if m.ends_with(LOGIN_HINT) {
                    self.button(Rect::new(PAD + 20, y + 40, 300, 120), "登录", T_BTN, Some(Act::Login), true);
                }
            }
        }
        self.stack.push(v);
    }

    fn rows_per_screen(&self) -> usize {
        ((self.h() - HEAD - FOOT) / ROW).max(1)
    }

    fn cats_per_screen(&self) -> usize {
        3 * ((self.h() - HEAD - FOOT - 40) / 144).max(1)
    }

    fn eps_per_screen(&self) -> usize {
        let top = HEAD + 30 + BIG_COVER.1 + 30 + 3 * self.line_h(T_META) + 20 + 130 + 30 + self.line_h(T_META) + 16;
        EPS_COLS * ((self.h() - FOOT - 20).saturating_sub(top) / EPS_ROW).max(1)
    }

    /// The home header's right: the account, then " · 打卡" when not checked in today (a long
    /// name is shortened, never the 打卡: the header keeps w/3 for it).
    fn home_right(&self) -> String {
        let user = self.user.clone().unwrap_or_default();
        if self.punched != Some(false) {
            return user;
        }
        let tail = " · 打卡";
        let room = (self.w() / 3).saturating_sub(self.fonts.width(T_META, tail));
        format!("{}{tail}", self.fonts.fit(T_META, &user, room))
    }

    fn render_home(&mut self) {
        let (w, h) = (self.w(), self.h());
        // Not checked in today: the account name says so, and a tap does it.
        let punch = self.punched == Some(false);
        let right = self.home_right();
        self.header("哔咔漫画", None, &right);
        if punch {
            self.header_chip(&right, Act::Punch);
        }
        // (The clock and the battery: beside the title, as on every screen.) The low battery
        // note once per drop, kept until the next tap.
        let (_, note) = crate::power::status();
        if note.is_some() {
            self.low_note = note;
        }
        let bw = w - 2 * PAD;
        let mut y = HEAD + 40;
        if let Some(n) = self.low_note.clone() {
            outln!("home note {n}");
            self.text(PAD, y, T_BTN, BLACK, &n, bw);
            y += self.line_h(T_BTN) + 30;
        }
        if !self.api.logged_in() || self.user.as_deref() == Some("登录已过期") {
            let hint =
                if self.api.logged_in() { "登录已过期：再登录一次就好。" } else { "还没有登录。" };
            self.text(PAD, y + 30, T_BTN, BLACK, hint, bw - 300);
            self.button(Rect::new(w - PAD - 260, y, 260, 120), "登录", T_BTN, Some(Act::Login), true);
            y += 120 + 30;
        }
        if let Some((dir, b, go)) = self.continue_local_in(&shelf::root()) {
            // A book of the local shelf was read last: that one (the next one, when it was
            // finished).
            let r = Rect::new(PAD, y, bw, 200);
            ui::fill(&mut self.canvas, r, BLACK);
            let cr = Rect::new(r.x + 20, r.y + 20, 120, 160);
            let id = format!("local:{}", b.arg());
            self.cover(&id, &id, cr);
            let tx = cr.x + cr.w + 30;
            let label = match b.progress(Path::new(&self.state)) {
                _ if go == Go::Next => "继续阅读 · 本地 · 下一本".to_string(),
                _ if go == Go::Done => "读完了 · 本地 · 点开回到文件夹".to_string(),
                Some((p, n)) => format!("继续阅读 · 本地 · {p}/{n}"),
                None => "继续阅读 · 本地".to_string(),
            };
            outln!("home {label}");
            self.text(tx, r.y + 28, T_BTN, WHITE, &label, r.x + r.w - tx - 20);
            let folder = if Some(dir.as_path()) == std::fs::canonicalize(shelf::root()).ok().as_deref() {
                String::new()
            } else {
                dir.file_name().map(|f| f.to_string_lossy() + " / ").unwrap_or_default().into_owned()
            };
            self.para(
                tx,
                r.y + 28 + self.line_h(T_BTN) + 6,
                T_META,
                LIGHT,
                &format!("{folder}{}", b.name),
                r.x + r.w - tx - 20,
                2,
            );
            self.hits.push((r, Act::Continue));
            y += 200 + 40;
        } else if let Some((c, (order, go))) = self.recent().into_iter().next().map(|c| {
            // The chapter 继续阅读 opens (the next one when the last was finished), from the
            // chapters saved with the comic.
            let card = self.comic_card(&c);
            (c, card)
        }) {
            let r = Rect::new(PAD, y, bw, 200);
            ui::fill(&mut self.canvas, r, BLACK);
            let cr = Rect::new(r.x + 20, r.y + 20, 120, 160);
            self.cover(&c.id, &c.thumb, cr);
            let tx = cr.x + cr.w + 30;
            let label = self.card_label(&c, order, go);
            outln!("home {label}");
            self.text(tx, r.y + 28, T_BTN, WHITE, &label, r.x + r.w - tx - 20);
            self.para(tx, r.y + 28 + self.line_h(T_BTN) + 6, T_META, LIGHT, &c.title, r.x + r.w - tx - 20, 2);
            self.hits.push((r, Act::Continue));
            y += 200 + 40;
        }
        // How long was read, small (its setting can hide it).
        if let Some(t) = self.time_line() {
            outln!("home time {t}");
            self.text(PAD, y, T_META, GRAY, &t, bw);
            y += self.line_h(T_META) + 30;
        }
        let third = (bw - 2 * 30) / 3;
        let news = self.news();
        if news > 0 {
            outln!("updates on home: {news}");
        }
        let upd = if news > 0 { format!("追更 · {news}") } else { "追更".to_string() };
        for (i, (label, act)) in
            [("我的收藏", Act::Fav), (upd.as_str(), Act::Updates), ("搜索", Act::Search)].into_iter().enumerate()
        {
            self.button(Rect::new(PAD + i * (third + 30), y, third, 150), label, T_BTN, Some(act), false);
        }
        y += 150 + 40;
        self.text(PAD, y, T_META, GRAY, "排行榜", bw);
        y += self.line_h(T_META) + 12;
        let quarter = (bw - 3 * 30) / 4;
        for (i, (label, act)) in [
            ("24 小时", Act::Rank("H24")),
            ("7 天", Act::Rank("D7")),
            ("30 天", Act::Rank("D30")),
            ("骑士榜", Act::Knights),
        ]
        .into_iter()
        .enumerate()
        {
            self.button(Rect::new(PAD + i * (quarter + 30), y, quarter, 150), label, T_BTN, Some(act), false);
        }
        y += 150 + 40;
        for (i, (label, act)) in
            [("最新", Act::All), ("分类", Act::Cats), ("最近阅读", Act::Recent)].into_iter().enumerate()
        {
            self.button(Rect::new(PAD + i * (third + 30), y, third, 150), label, T_BTN, Some(act), false);
        }
        y += 150 + 40;
        for (i, (label, act)) in
            [("本地漫画", Act::Shelf), ("已下载", Act::Cached), ("设置", Act::Settings)].into_iter().enumerate()
        {
            self.button(Rect::new(PAD + i * (third + 30), y, third, 150), label, T_BTN, Some(act), false);
        }
        y += 150 + 24;
        // What was read before, in the room left (its heading left out where it is short, as
        // with the 登录 line above; nothing where even small covers do not fit).
        let mh = self.line_h(T_META);
        let avail = (h - FOOT).saturating_sub(y + 16);
        let name_h = 8 + mh;
        let (heading, cover_h) = match avail.saturating_sub(name_h) {
            a if a >= mh + 12 + 120 => (true, (a - mh - 12).min(160)),
            a => (false, a.min(160)),
        };
        if cover_h >= 100 {
            let recent = self.recent_reads_in(&shelf::root());
            if !recent.is_empty() {
                let mut ty = y;
                if heading {
                    self.text(PAD, y, T_META, GRAY, "之前读的", bw);
                    ty += mh + 12;
                }
                let tw = (bw - (RECENT_ON_HOME - 1) * 30) / RECENT_ON_HOME;
                let cw = cover_h * 3 / 4;
                if std::env::var_os("KPW6_TAP_FIFO").is_some() {
                    outln!("home before: {}", recent.iter().map(Recent::name).collect::<Vec<_>>().join(" | "));
                }
                for (i, r) in recent.iter().enumerate() {
                    let x = PAD + i * (tw + 30);
                    let cr = Rect::new(x + (tw - cw) / 2, ty, cw, cover_h);
                    match r {
                        Recent::Book(p) => {
                            let id = format!("local:{}", p.display());
                            self.cover(&id, &id, cr);
                        }
                        Recent::Comic(c) => self.cover(&c.id, &c.thumb, cr),
                    }
                    let name = r.name();
                    let nw = self.fonts.width(T_META, &self.fonts.fit(T_META, &name, tw)).min(tw);
                    self.text(x + (tw - nw) / 2, ty + cover_h + 8, T_META, BLACK, &name, tw);
                    self.hits.push((Rect::new(x, ty, tw, cover_h + name_h), Act::Again(i)));
                }
            }
        }
        // Bottom: how to read, and the way out.
        let fy = h - FOOT;
        ui::fill(&mut self.canvas, Rect::new(0, fy, w, 3), BLACK);
        let armed = self.armed == Some(Act::Quit);
        self.button(
            Rect::new(PAD, fy + 25, 300, FOOT - 50),
            if armed { "再点退出" } else { "退出" },
            T_BTN,
            Some(Act::Quit),
            armed,
        );
        let hint_w = w - PAD * 2 - 340;
        let waiting = if armed { self.dl_queue.len() + self.dl.is_some() as usize } else { 0 };
        let stop = format!("正在下载（{waiting} 本）：退出就先停下，下次打开时接着下。");
        // A download going on (maybe picked up again at the start): how far it is.
        let going = self.dl.as_ref().map(|d| {
            let st = d.status();
            let q = self.dl_queue.len();
            format!(
                "正在后台下载：{}/{} 话{}。",
                st.eps_done + st.eps_failed,
                st.eps_total,
                if q > 0 { format!("，还有 {q} 本排队") } else { String::new() }
            )
        });
        let hint = match (&going, armed) {
            (_, true) => stop.as_str(),
            (Some(g), false) => g.as_str(),
            (None, false) => self.settings.read_hint(),
        };
        let lines = self.fonts.wrap(T_META, hint, hint_w, 2).len();
        self.para(PAD + 340, fy + (FOOT - lines * self.line_h(T_META)) / 2, T_META, GRAY, hint, hint_w, 2);
    }

    /// The tallest a settings row can be with the tab that has the most rows shown.
    fn settings_row_h(&self) -> usize {
        let most = crate::settings::TABS.iter().map(|t| t.1.len()).max().unwrap_or(1);
        ((self.h() - HEAD - TAB_H - FOOT - 40) / most).min(130)
    }

    /// One settings row: the name on the left, the choice on the right, a tap acts.
    fn settings_row(&mut self, y: usize, rh: usize, label: &str, v: &str, act: Act, line: bool) {
        let w = self.w();
        let r = Rect::new(PAD, y, w - 2 * PAD, rh);
        let ty = r.y + (rh - self.line_h(T_BTN)) / 2 + 4;
        self.text(r.x + 8, ty, T_BTN, BLACK, label, 330);
        let vw = self.fonts.width(T_BTN, v).min(r.w - 360);
        self.text(r.x + r.w - 8 - vw, ty, T_BTN, GRAY, v, vw);
        if line {
            ui::fill(&mut self.canvas, Rect::new(r.x, r.y + rh - 2, r.w, 2), LIGHT);
        }
        self.hits.push((r, act));
    }

    /// Settings in tabs (画面 / 阅读 / 书架与网络, [`crate::settings::TABS`]), one row per
    /// setting: name on the left, current choice on the right; a tap moves on to the next
    /// choice.
    fn render_settings(&mut self) {
        let (w, h) = (self.w(), self.h());
        self.header("设置", Some("返回"), "");
        let tabs = crate::settings::TABS;
        let gap = 16;
        let tw = (w - 2 * PAD - gap * (tabs.len() - 1)) / tabs.len();
        for (t, (name, _)) in tabs.iter().enumerate() {
            let r = Rect::new(PAD + t * (tw + gap), HEAD + 14, tw, TAB_H);
            self.button(r, name, T_BTN, Some(Act::SettingsTab(t)), t == self.settings_tab);
        }
        let rh = self.settings_row_h();
        let mut y = HEAD + 14 + TAB_H + 16;
        let rows = tabs[self.settings_tab.min(tabs.len() - 1)].1;
        let net = pica_cli::load_net(&self.dir);
        for (n, key) in rows.iter().enumerate() {
            let line = n + 1 < rows.len();
            if let Some(i) = ITEMS.iter().position(|it| it.key == *key) {
                let v = self.settings.shown(i).to_string();
                self.settings_row(y, rh, ITEMS[i].label, &v, Act::Toggle(i), line);
            } else if let Some(i) =
                key.strip_prefix("net:").and_then(|k| pica_cli::NET_ITEMS.iter().position(|n| n.0 == k))
            {
                // Network (net.conf): image quality, the line to the server.
                let (key, label, choices) = pica_cli::NET_ITEMS[i];
                let now = pica_cli::net_value(&net, key);
                let v = match choices.iter().find(|c| c.0 == now) {
                    Some(c) => c.1.to_string(),
                    None if key == "ip" && net.proxy.is_some() => "代理".to_string(),
                    None => now,
                };
                self.settings_row(y, rh, label, &v, Act::Net(i), line);
            } else if *key == "blocked" {
                // Categories left out of the lists.
                let v = if self.blocked.is_empty() {
                    "无".to_string()
                } else {
                    self.blocked.iter().cloned().collect::<Vec<_>>().join("、")
                };
                self.settings_row(y, rh, "屏蔽分类", &v, Act::BlockCats, line);
            } else if *key == "cache" {
                // How much of what was read online (not downloaded) stays on the Kindle.
                let v = match pica_cli::CACHE_LIMITS[pica_cli::cache_limit(&self.dir)] {
                    (_, _, 0) => "不限".to_string(),
                    (_, l, _) => format!("最多 {l}（下载的不算）"),
                };
                self.settings_row(y, rh, "读过的缓存", &v, Act::CacheLimit, line);
            } else if *key == "account" {
                // The account: log in again, or as someone else.
                let v = match self.user.as_deref() {
                    Some(u) if self.api.logged_in() && !u.is_empty() => format!("{u} · 换个账号"),
                    _ => "登录".to_string(),
                };
                self.settings_row(y, rh, "账号", &v, Act::Login, line);
            } else {
                continue;
            }
            y += rh;
        }
        let fy = h - FOOT;
        ui::fill(&mut self.canvas, Rect::new(0, fy, w, 3), BLACK);
        let bw = 300;
        self.button(Rect::new(w - PAD - bw, fy + 25, bw, FOOT - 50), "灰阶测试页", T_META, Some(Act::Calib), false);
        self.para(
            PAD,
            fy + 24,
            T_META,
            GRAY,
            "点一行换到下一个选项，马上保存；画质从下一次打开漫画起生效。",
            w - 3 * PAD - bw,
            2,
        );
    }

    fn search_input_rect(&self) -> Rect {
        Rect::new(PAD, HEAD + 30, self.w() - 2 * PAD, 110)
    }

    /// The row of pinyin candidates under the input box.
    fn cand_rect(&self) -> Rect {
        let ir = self.search_input_rect();
        Rect::new(PAD, ir.y + ir.h + 16, self.w() - 2 * PAD, 100)
    }

    /// The candidate row's arrows (‹ and › take the ends) and text size.
    const CAND_ARROW: usize = 90;
    const T_CAND: f32 = T_BTN + 4.0;

    /// A candidate's cell: its text with room around it, at least a key wide.
    fn cand_width(&self, text: &str) -> usize {
        (self.fonts.width(Self::T_CAND, text) + 56).max(104)
    }

    /// The candidates of each screenful of the row, as many as fit between the arrows.
    fn cand_pages(&self, cands: &[(String, usize)]) -> Vec<std::ops::Range<usize>> {
        let room = self.cand_rect().w - 2 * Self::CAND_ARROW;
        let (mut pages, mut start, mut used) = (Vec::new(), 0, 0);
        for (k, c) in cands.iter().enumerate() {
            let cw = self.cand_width(&c.0).min(room);
            if used + cw > room {
                pages.push(start..k);
                (start, used) = (k, 0);
            }
            used += cw;
        }
        if start < cands.len() {
            pages.push(start..cands.len());
        }
        pages
    }

    /// Keys: rows of (label, act, width in key units), bottom row first drawn last.
    fn keyboard() -> Vec<Vec<(String, Act, usize)>> {
        let chars = |s: &str| s.chars().map(|c| (c.to_string(), Act::Key(c), 2)).collect::<Vec<_>>();
        let mut z = chars("zxcvbnm");
        z.push(("⌫".into(), Act::Backspace, 6));
        vec![
            chars("1234567890"),
            chars("qwertyuiop"),
            chars("asdfghjkl"),
            z,
            vec![
                ("拼音".into(), Act::ToggleCn, 4),
                ("清空".into(), Act::ClearText, 4),
                ("空格".into(), Act::Key(' '), 6),
                ("搜索".into(), Act::DoSearch, 6),
            ],
        ]
    }

    /// A keyboard at the bottom of the screen, rows of 20 units; returns where its top is.
    fn keys(&mut self, rows: &[Vec<(String, Act, usize)>], dark: &dyn Fn(&Act) -> bool) -> usize {
        let (gap, kh) = (12, 104);
        let unit = (self.w() - 2 * PAD + gap) / 20;
        let kb_y = self.h() - 24 - rows.len() * (kh + gap);
        for (ri, row) in rows.iter().enumerate() {
            let units: usize = row.iter().map(|k| k.2).sum();
            let mut x = PAD + (20 - units) * unit / 2;
            let y = kb_y + ri * (kh + gap);
            for (label, act, n) in row {
                let r = Rect::new(x, y, n * unit - gap, kh);
                let size = if label.chars().count() > 1 { T_META } else { T_BTN };
                self.button(r, label, size, Some(act.clone()), dark(act));
                x += n * unit;
            }
        }
        kb_y
    }

    /// The sign-in keyboard: letters (⇧ makes the next one a capital) or the symbols a password
    /// may hold; every printable ASCII character is on one of the two.
    fn login_keyboard(v: &LoginView) -> Vec<Vec<(String, Act, usize)>> {
        let chars = |s: &str| {
            s.chars()
                .map(|c| (if v.shift { c.to_ascii_uppercase() } else { c }.to_string(), Act::Key(c), 2))
                .collect::<Vec<_>>()
        };
        let (r2, r3, mut r4) = if v.sym {
            (chars("!#$%^&*()="), chars("+[]{}\\|;:'"), chars("\",/<>?~`"))
        } else {
            let mut z = vec![("⇧".to_string(), Act::Shift, 3)];
            z.extend(chars("zxcvbnm"));
            (chars("qwertyuiop"), chars("asdfghjkl"), z)
        };
        r4.push(("⌫".into(), Act::Backspace, if v.sym { 4 } else { 3 }));
        let mut bottom = vec![(if v.sym { "字母" } else { "符号" }.to_string(), Act::Symbols, 4)];
        bottom.extend(chars("@._-"));
        bottom.push(("空格".into(), Act::Key(' '), 4));
        bottom.push(("清空".into(), Act::ClearText, 4));
        vec![chars("1234567890"), r2, r3, r4, bottom]
    }

    /// Where the sign-in screen's two fields and 显示 go.
    fn login_rects(&self) -> (Rect, Rect, Rect) {
        let lh = self.line_h(T_META) + 8;
        let email = Rect::new(PAD, HEAD + 30 + lh, self.w() - 2 * PAD, 110);
        let pass = Rect::new(PAD, email.y + email.h + 24 + lh, email.w, 110);
        (email, pass, Rect::new(pass.x + pass.w - 170, pass.y, 170, pass.h))
    }

    /// Sign in: email, password (dots unless 显示), what went wrong, 登录, and a keyboard.
    fn render_login(&mut self, v: &LoginView) {
        let w = self.w();
        self.header("登录哔咔", Some("返回"), "");
        let (er, pr, sr) = self.login_rects();
        let lh = self.line_h(T_META) + 8;
        let dots = if v.show { v.pass.clone() } else { "●".repeat(v.pass.chars().count()) };
        for (label, r, text, active, hint) in [
            ("邮箱", er, v.email.clone(), !v.on_pass, "点这里，用下面的键盘输入"),
            ("密码", pr, dots, v.on_pass, "点这里输入密码"),
        ] {
            self.text(r.x, r.y - lh, T_META, GRAY, label, r.w);
            ui::frame(&mut self.canvas, r, if active { 4 } else { 2 }, if active { BLACK } else { GRAY });
            let room = r.w - 80 - if r == pr { sr.w } else { 0 };
            let ty = r.y + (r.h - self.line_h(T_TITLE)) / 2 + 4;
            let mut x = r.x + 24;
            if text.is_empty() {
                if !active {
                    self.text(x, ty, T_META, LIGHT, hint, room);
                }
            } else {
                // The end of a long one stays in view.
                let mut shown = text;
                while self.fonts.width(T_TITLE, &shown) > room {
                    shown.remove(0);
                }
                x += self.text(x, ty, T_TITLE, BLACK, &shown, room);
            }
            if active {
                ui::fill(&mut self.canvas, Rect::new(x + 4, r.y + 22, 4, r.h - 44), BLACK);
            }
            self.hits.push((if r == pr { Rect::new(r.x, r.y, r.w - sr.w, r.h) } else { r }, Act::LoginField(r == pr)));
        }
        ui::fill(&mut self.canvas, Rect::new(sr.x, sr.y + 20, 2, sr.h - 40), LIGHT);
        self.centered(sr, T_META, GRAY, if v.show { "隐藏" } else { "显示" });
        self.hits.push((sr, Act::ShowPass));
        let mut y = pr.y + pr.h + 24;
        if !v.note.is_empty() {
            y += self.para(PAD, y, T_META, BLACK, &v.note, w - 2 * PAD, 3) + 16;
        }
        let ready = !v.email.trim().is_empty() && !v.pass.is_empty();
        self.button(Rect::new(PAD, y, w - 2 * PAD, 120), "登录", T_BTN, Some(Act::DoLogin), ready);
        y += 120 + 24;
        let kb_y = self.keys(&Self::login_keyboard(v), &|act| match act {
            Act::Shift => v.shift,
            Act::Symbols => v.sym,
            _ => false,
        });
        let note = "密码只发给哔咔的服务器，不写进文件也不记日志；留下的只有服务器给的令牌（大约一周后过期，过期了在这里再登录一次）。";
        if y + 3 * self.line_h(T_META) < kb_y {
            self.para(PAD, y, T_META, GRAY, note, w - 2 * PAD, 4);
        }
    }

    /// Search: what was typed, the last searches and the server's hot words (tap one to search
    /// it), and a keyboard for letters and digits.
    fn render_search(&mut self, v: &SearchView) {
        let w = self.w();
        self.header(if v.local.is_some() { "搜索本地漫画" } else { "搜索" }, Some("返回"), "");
        let ir = self.search_input_rect();
        ui::frame(&mut self.canvas, ir, 3, BLACK);
        let ty = ir.y + (ir.h - self.line_h(T_TITLE)) / 2 + 4;
        if v.text.is_empty() && v.py.is_empty() {
            let hint = match (v.local.is_some(), v.cn) {
                (true, true) => "按书名找：打拼音选字",
                (true, false) => "按书名找：输入字母或数字",
                (false, true) => "打拼音选字，或者点下面的词",
                (false, false) => "输入字母或数字，或者点下面的词",
            };
            self.text(ir.x + 24, ty, T_META, LIGHT, hint, ir.w - 48);
        } else {
            // The end of a long text stays visible, then the pinyin being typed (underlined), then
            // a cursor.
            let room = ir.w - 80 - self.fonts.width(T_TITLE, &v.py);
            let mut shown: String = v.text.clone();
            while !shown.is_empty() && self.fonts.width(T_TITLE, &shown) > room {
                shown.remove(0);
            }
            let mut x = ir.x + 24;
            if !shown.is_empty() {
                x += self.text(x, ty, T_TITLE, BLACK, &shown, ir.w - 60);
            }
            if !v.py.is_empty() {
                let pw = self.text(x + 4, ty, T_TITLE, GRAY, &v.py, ir.x + ir.w - x - 30);
                ui::fill(&mut self.canvas, Rect::new(x + 4, ir.y + ir.h - 26, pw, 3), GRAY);
                x += pw + 4;
            }
            ui::fill(&mut self.canvas, Rect::new(x + 4, ir.y + 22, 4, ir.h - 44), BLACK);
        }
        // Pinyin candidates: tap one to put it in.
        let cr = self.cand_rect();
        if v.cn {
            let cands = pinyin::candidates(&v.py);
            let pages = self.cand_pages(&cands);
            if cands.is_empty() {
                let hint = if v.py.is_empty() {
                    "拼音候选会在这里出现；“拼音”键切换到英文"
                } else {
                    "没有这个拼音"
                };
                self.text(cr.x + 8, cr.y + (cr.h - self.line_h(T_META)) / 2, T_META, LIGHT, hint, cr.w - 16);
            } else {
                let page = v.cand_page.min(pages.len() - 1);
                let arrow = Self::CAND_ARROW;
                if page > 0 {
                    self.button(Rect::new(cr.x, cr.y, arrow - 10, cr.h), "‹", T_BTN, Some(Act::CandPage(false)), false);
                }
                let mut x = cr.x + arrow;
                for k in pages[page].clone() {
                    let cw = self.cand_width(&cands[k].0).min(cr.w - 2 * arrow);
                    let r = Rect::new(x, cr.y, cw, cr.h);
                    self.centered(r, Self::T_CAND, BLACK, &cands[k].0);
                    self.hits.push((r, Act::Pick(k)));
                    x += cw;
                }
                if page + 1 < pages.len() {
                    self.button(
                        Rect::new(cr.x + cr.w - arrow + 10, cr.y, arrow - 10, cr.h),
                        "›",
                        T_BTN,
                        Some(Act::CandPage(true)),
                        false,
                    );
                }
            }
            ui::fill(&mut self.canvas, Rect::new(cr.x, cr.y + cr.h + 6, cr.w, 2), LIGHT);
        }
        let kb_y = self.keys(&Self::keyboard(), &|act| match act {
            Act::DoSearch => !(v.text.trim().is_empty() && v.py.is_empty()),
            Act::ToggleCn => v.cn,
            _ => false,
        });
        // Words between the candidates and the keyboard.
        let mut y = cr.y + cr.h + 30;
        for (label, words) in [("最近搜过", &v.recent), ("热门", &v.hot)] {
            if words.is_empty() || y + 120 > kb_y {
                continue;
            }
            self.text(PAD, y, T_META, GRAY, label, w - 2 * PAD);
            y += self.line_h(T_META) + 8;
            let items: Vec<(String, Option<Act>)> =
                words.iter().map(|k| (k.clone(), Some(Act::SearchWord(k.clone())))).collect();
            // At most two rows of recent words; the hot ones get the rest.
            let max_y = if label == "热门" { kb_y - 20 } else { (y + 2 * 84).min(kb_y - 20) };
            y = self.chips(PAD, y, w - 2 * PAD, max_y, &items) + 36;
        }
    }

    /// The words searched, newest first, each once (a file edited by hand may list one twice).
    fn search_history(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        word_lines(&self.dir.join("search.txt")).into_iter().filter(|w| seen.insert(w.clone())).collect()
    }

    /// The words searched on the local shelf, newest first, each once.
    fn shelf_search_history(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        word_lines(&self.dir.join("shelf-search.txt")).into_iter().filter(|w| seen.insert(w.clone())).collect()
    }

    /// The local shelf under `dir` searched for `kw` by name (remembered as the server's
    /// searches are, in a list of its own): the books and folders found, as a listing.
    fn shelf_search(&mut self, dir: &Path, kw: &str) -> Result<Flow, String> {
        let mut words = vec![kw.to_string()];
        words.extend(self.shelf_search_history().into_iter().filter(|w| w != kw).take(11));
        let _ = pica_cli::save(&self.dir.join("shelf-search.txt"), &(words.join("\n") + "\n"));
        if let Some(View::Search(v)) = self.stack.last_mut() {
            v.recent = words;
        }
        let v = self.found_view(dir, kw);
        outln!("shelf search {kw}: {} found", v.local.len());
        self.stack.push(View::List(v));
        Ok(Flow::Redraw(true))
    }

    /// Search for `kw` (remembered first, newest on top, 12 kept).
    fn search(&mut self, kw: &str) -> Result<Flow, String> {
        let kw = kw.trim().to_string();
        if kw.is_empty() {
            return Ok(Flow::Redraw(false));
        }
        if let Some(View::Search(SearchView { local: Some(dir), .. })) = self.stack.last() {
            let dir = dir.clone();
            return self.shelf_search(&dir, &kw);
        }
        let mut words = vec![kw.clone()];
        words.extend(self.search_history().into_iter().filter(|w| *w != kw).take(11));
        let _ = pica_cli::save(&self.dir.join("search.txt"), &(words.join("\n") + "\n"));
        if let Some(View::Search(v)) = self.stack.last_mut() {
            v.recent = words;
        }
        outln!("search {kw}");
        self.open_list(&format!("搜索 · {kw}"), Source::Search(kw))
    }

    /// The gray-scale test page: the 16 panel levels, a ramp through each dither and each gamma
    /// choice, both ends of the range, and fine detail, all through the reader's own tone curve
    /// and quantizer (current settings unless a row says otherwise). A tap anywhere goes back.
    fn render_calib(&mut self) {
        let w = self.w();
        self.header("灰阶测试页", Some("返回"), "");
        let (gamma, dither) = (self.o.gamma, self.o.dither);
        let name = |key: &str, v: &str| settings::choices(key).iter().find(|c| c.0 == v).map_or("", |c| c.1);
        let (cur_d, cur_g) = (self.settings.value("dither"), self.settings.value("gamma"));
        let lh = self.line_h(T_META);
        let (lab_w, x0) = (190, PAD + 190);
        let sw = w - PAD - x0;
        let mut y = HEAD + 14;
        let heading = |app: &mut Self, y: &mut usize, s: &str| {
            app.text(PAD, *y, T_META, BLACK, s, w - 2 * PAD);
            *y += lh + 6;
        };
        let put = |app: &mut Self, y: &mut usize, label: &str, strong: bool, g: Gray| {
            let ty = *y + g.h.saturating_sub(lh) / 2 + 2;
            app.text(PAD, ty, T_META - 4.0, if strong { BLACK } else { GRAY }, label, lab_w - 12);
            ui::blit(&mut app.canvas, &g, x0, *y);
            *y += g.h + 8;
        };

        heading(self, &mut y, "16 级灰阶（面板能显示的全部灰度）");
        let pw = (w - 2 * PAD) / 8;
        for row in 0..2 {
            for i in 0..8 {
                let n = row * 8 + i;
                let r = Rect::new(PAD + i * pw, y, pw, 96);
                ui::fill(&mut self.canvas, r, (n * 17) as u8);
                self.centered(r, T_META - 4.0, if n < 8 { WHITE } else { BLACK }, &n.to_string());
            }
            y += 96;
        }
        ui::frame(&mut self.canvas, Rect::new(PAD, y - 192, pw * 8, 192), 2, GRAY);
        y += 14;

        heading(self, &mut y, &format!("抖动（当前：{}）", name("dither", cur_d)));
        for &(v, label) in settings::choices("dither") {
            let g = calib::finish(calib::ramp(sw, 80, 0, 255), gamma, settings::dither_of(v));
            put(self, &mut y, label, v == cur_d, g);
        }
        y += 6;

        heading(self, &mut y, &format!("灰度（当前：{}）", name("gamma", cur_g)));
        for &(v, label) in settings::choices("gamma") {
            let g = calib::finish(calib::ramp(sw, 56, 0, 255), v.parse().unwrap_or(1.0), dither);
            put(self, &mut y, label, v == cur_g, g);
        }
        y += 6;

        heading(self, &mut y, "亮部 224–255、暗部 0–48（放大看两头能分出几级）");
        put(self, &mut y, "亮部", false, calib::finish(calib::ramp(sw, 64, 224, 255), gamma, dither));
        put(self, &mut y, "暗部", false, calib::finish(calib::ramp(sw, 64, 0, 48), gamma, dither));
        y += 6;

        heading(self, &mut y, "细节：同心圆、1 像素竖线、棋盘格、2 像素横线、网点");
        let h = self.h();
        let side = (h.saturating_sub(y + 12)).min((w - 2 * PAD - 4 * 20) / 5);
        let tiles = [
            calib::finish(calib::zone_plate(side, side), gamma, dither),
            calib::stripes(side, side, 2, true),
            calib::checker(side, side),
            calib::stripes(side, side, 4, false),
            calib::finish(calib::screentone(side, side, 6.0, 0.3), gamma, dither),
        ];
        for (i, t) in tiles.iter().enumerate() {
            ui::blit(&mut self.canvas, t, PAD + i * (side + 20), y);
        }
        // The whole page (返回 included) is one target.
        self.hits.clear();
        self.hits.push((Rect::new(0, 0, w, h), Act::Back));
    }

    fn render_list(&mut self, l: &ListView) {
        let w = self.w();
        // Comics read before (not the shelf's books or the cache's list, which say more).
        let read = if matches!(l.src, Source::Shelf(_) | Source::Found(..) | Source::Cached) {
            HashMap::new()
        } else {
            pica_cli::last_eps(&self.dir)
        };
        // How many chapters each comic had when it was last read (from 最近阅读): more now is new.
        let seen: HashMap<String, u64> =
            if matches!(l.src, Source::Shelf(_) | Source::Found(..) | Source::Cached | Source::Recent) {
                HashMap::new()
            } else {
                self.recent().into_iter().map(|c| (c.id, c.eps)).collect()
            };
        // A list the server can order: the order on the right, tap for the next one.
        let order = Self::sorts(&l.src).iter().find(|s| s.0 == l.sort);
        let right = match order {
            Some(s) => format!("{} ⇅", s.1),
            None => l.right.clone(),
        };
        // 最近阅读: 清空 on the right (再点清空 after the first tap); 随机本子: 换一批; 追更:
        // 下载新话 (for those not downloading already).
        let clear = matches!(l.src, Source::Recent) && !l.items.is_empty();
        let random = matches!(l.src, Source::Random);
        let fetch_new = matches!(l.src, Source::Updates) && !self.updates_to_download(&l.items).is_empty();
        let right = if random {
            "换一批".to_string()
        } else if fetch_new {
            "下载新话".to_string()
        } else if !clear {
            right
        } else if self.armed == Some(Act::ClearRecent) {
            "再点一次清空".to_string()
        } else {
            "清空".to_string()
        };
        // The shelf: 搜索 left of its order, to find a book by name in it and its folders.
        let search_w = if matches!(l.src, Source::Shelf(_)) { self.fonts.width(T_META, "搜索") + 40 } else { 0 };
        self.header_reserving(&l.title, Some("返回"), &right, if search_w > 0 { search_w + 30 } else { 0 });
        if search_w > 0 {
            let rw = if right.is_empty() { 0 } else { self.fonts.width(T_META, &right).min(w / 3) + 20 };
            let r = Rect::new(w - PAD - rw - 24 - search_w, 28, search_w, HEAD - 56);
            ui::frame(&mut self.canvas, r, 2, GRAY);
            self.centered(r, T_META, BLACK, "搜索");
            self.hits.push((Rect::new(r.x, 0, r.w, HEAD - 4), Act::ShelfSearch));
        }
        // Shown from its offline copy: 离线 · when is a button that asks the server again.
        let reload = order.is_none() && !(clear || random || fetch_new) && l.right.starts_with("离线");
        if order.is_some() || clear || random || fetch_new || reload {
            self.header_chip(
                &right,
                if clear {
                    Act::ClearRecent
                } else if fetch_new {
                    Act::DownloadUpdates
                } else if reload {
                    Act::Reload
                } else {
                    Act::Sort
                },
            );
        }
        let n = self.rows_per_screen();
        let screens = l.total.max(l.items.len()).div_ceil(n);
        for k in 0..n {
            let i = l.screen * n + k;
            let Some(c) = l.items.get(i) else { break };
            let mut r = Rect::new(0, HEAD + k * ROW, w, ROW);
            // 已下载: a 删除 button on the right (dark 确认删除 after the first tap).
            if matches!(l.src, Source::Cached) {
                let (bw, bh) = (220, 100);
                let b = Rect::new(w - PAD - bw, r.y + (ROW - bh) / 2, bw, bh);
                let sure = l.confirm == Some(i);
                self.button(b, if sure { "确认删除" } else { "删除" }, T_META, Some(Act::Delete(i)), sure);
                r.w = b.x - 20;
            }
            let cr = Rect::new(PAD, r.y + (ROW - COVER.1) / 2, COVER.0, COVER.1);
            self.cover(&c.id, &c.thumb, cr);
            let tx = cr.x + cr.w + 30;
            let tw = r.w.min(w - PAD) - tx;
            self.para(tx, r.y + 22, T_TITLE, BLACK, &c.title, tw, 2);
            let last = read.get(&c.id).copied();
            // Its last chapter read to the end (only looked at when it is the last one there).
            let done = last.is_some_and(|o| {
                c.eps > 0
                    && o >= c.eps
                    && matches!(self.chapter_place(&c.id, o), (Some(at), pages) if crate::progress::finished(at, pages))
            });
            // (A book of the shelf, or 已下载 itself, says so its own way.)
            let here = if matches!(l.src, Source::Shelf(_) | Source::Found(..) | Source::Cached) {
                0
            } else {
                self.chapters_here(&c.id)
            };
            let shelf = matches!(l.src, Source::Shelf(_) | Source::Found(..));
            let (parts, steps) = if shelf {
                shelf_parts(&c.author)
            } else {
                (row_parts(c, last, seen.get(&c.id).copied(), done, here), ROW_STEPS.to_vec())
            };
            let meta = fit_parts(&self.fonts, T_META, &parts, &steps, tw);
            // Under test (the device check), each online row's second line.
            if !shelf && std::env::var_os("KPW6_TAP_FIFO").is_some() {
                outln!("row {}: {meta}", c.id);
            }
            if let Some(&was) = seen.get(&c.id).filter(|&&s| s > 0 && c.eps > s) {
                if std::env::var_os("KPW6_TAP_FIFO").is_some() {
                    outln!("new chapters {} +{}", c.id, c.eps - was);
                }
            }
            let mh = self.line_h(T_META);
            self.text(tx, r.y + ROW - 22 - mh, T_META, GRAY, &meta, tw);
            ui::fill(&mut self.canvas, Rect::new(PAD, r.y + ROW - 1, w - 2 * PAD, 1), LIGHT);
            self.hits.push((r, Act::Open(i)));
        }
        // The next screen's covers, queued after this one's: turning to it shows them at once.
        // (Not a local book's: that is a whole first page to decode.)
        // (Nor with Wi-Fi off: they would fail, and a failed cover waits a while to be asked for again.)
        if !self.no_covers && !pica::wifi_down() {
            for c in l.items.iter().skip((l.screen + 1) * n).take(n).filter(|c| !c.thumb.starts_with("local:")) {
                self.covers.want(&c.id, &c.thumb);
            }
        }
        if l.items.is_empty() {
            let h = self.h();
            if let Source::Found(kw) = &l.src {
                let text = format!("书名里没有“{kw}”的书或文件夹（这个文件夹和里面的文件夹都找过了）。");
                self.para(PAD, HEAD + 60, T_META, GRAY, &text, w - 2 * PAD, 6);
            } else if matches!(l.src, Source::Shelf(_)) {
                let text = format!("这里还没有漫画。\n\n用 USB 连上电脑，在 Kindle 盘的根目录建一个 comics 文件夹，把 CBZ / ZIP / EPUB 或者一话一个的图片文件夹拷进去；一个系列可以放在一个文件夹里。\n\n（{}）", shelf::root().display());
                self.para(PAD, HEAD + 60, T_META, GRAY, &text, w - 2 * PAD, 12);
            } else if matches!(l.src, Source::Updates) {
                self.para(PAD, HEAD + 60, T_META, GRAY, "收藏里读过的漫画都没有新的话。\n\n这里只看读过的：比上次读的时候多出来几话就列在这里（多的在前），点开接着读。", w - 2 * PAD, 8);
            } else if matches!(l.src, Source::Cached) {
                self.para(
                    PAD,
                    HEAD + 60,
                    T_META,
                    GRAY,
                    "还没有缓存。\n\n读过的页面和“下载全部”下好的漫画会出现在这里，可以看每本占多大，不要的删掉。",
                    w - 2 * PAD,
                    8,
                );
            } else {
                self.centered(Rect::new(0, HEAD, w, h - HEAD - FOOT), T_BTN, GRAY, "这里还没有漫画");
            }
        }
        self.footer(l.screen, screens);
    }

    fn render_cats(&mut self, names: &[String], screen: usize, block: bool) {
        let w = self.w();
        let per = self.cats_per_screen();
        let cw = (w - 2 * PAD - 2 * 24) / 3;
        // 随机本子 first, as the app has it. Choosing what to hide: the hidden ones dark.
        let cells: Vec<(&str, Act, bool)> = if block {
            self.header("屏蔽分类", Some("返回"), &format!("已屏蔽 {} 个", self.blocked.len()));
            names.iter().map(|n| (n.as_str(), Act::Block(n.clone()), self.blocked.contains(n))).collect()
        } else {
            self.header("分类", Some("返回"), "");
            std::iter::once(("随机本子", Act::Random, false))
                .chain(names.iter().map(|n| (n.as_str(), Act::Cat(n.clone()), false)))
                .collect()
        };
        let screens = cells.len().div_ceil(per);
        for (k, (name, act, dark)) in cells.into_iter().skip(screen * per).take(per).enumerate() {
            let r = Rect::new(PAD + (k % 3) * (cw + 24), HEAD + 40 + (k / 3) * 144, cw, 120);
            self.button(r, name, T_META + 4.0, Some(act), dark);
        }
        self.footer(screen, screens);
    }

    fn render_comments(&mut self, v: &mut CommentsView) {
        let (w, h) = (self.w(), self.h());
        self.header(if v.replies { "回复" } else { "评论" }, Some("返回"), &format!("共 {} 条", v.total));
        let (lh, mh) = (self.line_h(T_BODY), self.line_h(T_META));
        let bottom = h - FOOT - 10;
        let tw = w - 2 * PAD;
        let mut y = HEAD + 24;
        let mut i = v.starts[v.screen];
        if v.items.len() <= usize::from(v.replies) {
            let none = if v.replies { "还没有回复。" } else { "还没有评论。" };
            self.para(PAD, HEAD + 80 + if v.replies { 300 } else { 0 }, T_BTN, GRAY, none, tw, 2);
        }
        while let Some(c) = v.items.get(i) {
            let room = bottom.saturating_sub(y + mh + 8) / lh;
            let (lines, cut) = self.wrap_para_cut(T_BODY, &c.content, tw, room.max(1));
            // Does not fit: on the next screen, unless it is first here (then cut short, its
            // last line ending in "…").
            if (cut || room == 0) && i > v.starts[v.screen] {
                break;
            }
            let mut meta = vec![if c.user.is_empty() { "匿名".to_string() } else { c.user.clone() }];
            if c.level > 0 {
                meta.push(format!("Lv.{}", c.level));
            }
            if !c.date.is_empty() {
                meta.push(c.date.clone());
            }
            if c.likes > 0 {
                meta.push(format!("♥{}", c.likes));
            }
            if c.replies > 0 {
                meta.push(format!("{} 条回复", c.replies));
            }
            // The comment replied to (first, in its replies); one with replies opens them.
            let first = v.replies && i == 0;
            let opens = !v.replies && c.replies > 0;
            if opens {
                if let Some(m) = meta.last_mut() {
                    m.push_str(" ›");
                }
            }
            let meta = format!(
                "{}{}",
                if first {
                    "原评论 · "
                } else if c.top {
                    "置顶 · "
                } else {
                    ""
                },
                meta.join(" · ")
            );
            let top = y;
            self.text(PAD, y, T_META, GRAY, &meta, tw);
            y += mh + 8;
            for l in &lines {
                let clip = Rect::new(PAD, 0, tw, self.canvas.h);
                self.fonts.draw(&mut self.canvas, PAD, y, T_BODY, BLACK, l, clip);
                y += lh;
            }
            y += 18;
            if opens {
                let y0 = top.saturating_sub(10);
                self.hits.push((Rect::new(0, y0, w, y.min(bottom).saturating_sub(y0)), Act::Replies(i)));
            }
            // Under the comment replied to, a heavier line.
            ui::fill(
                &mut self.canvas,
                Rect::new(PAD, y, tw, if first { 3 } else { 1 }),
                if first { BLACK } else { LIGHT },
            );
            y += 22;
            i += 1;
        }
        v.end = i;
        let more = v.end < v.items.len() || v.page < v.pages;
        // (Counted without the comment replied to.)
        let skip = usize::from(v.replies);
        let (from, to) = ((v.starts[v.screen] + 1).saturating_sub(skip).max(1), v.end.saturating_sub(skip));
        let label = if to == 0 { String::new() } else { format!("第 {from}–{to} 条") };
        self.footer_with(v.screen > 0, more, &label);
    }

    /// The lines `s` wraps to (paragraphs at '\n'), at most `max_lines`.
    fn wrap_para(&self, size: f32, s: &str, max_w: usize, max_lines: usize) -> Vec<String> {
        self.wrap_para_cut(size, s, max_w, max_lines).0
    }

    /// `wrap_para`, and whether text was left out. When it was, the last line ends in "…",
    /// wherever the cut falls: inside a paragraph or between two (blank lines before the cut
    /// are dropped then, rather than end on an empty line).
    fn wrap_para_cut(&self, size: f32, s: &str, max_w: usize, max_lines: usize) -> (Vec<String>, bool) {
        let mut lines: Vec<String> = Vec::new();
        let paras: Vec<&str> = s.split('\n').collect();
        for (k, p) in paras.iter().enumerate() {
            let left = max_lines.saturating_sub(lines.len());
            if left == 0 {
                if !paras[k..].iter().any(|p| !p.trim().is_empty()) {
                    break;
                }
                while lines.last().is_some_and(|l| l.is_empty()) {
                    lines.pop();
                }
                if let Some(last) = lines.last_mut().filter(|l| !l.ends_with('…')) {
                    *last = self.fonts.fit(size, &format!("{last}…"), max_w);
                }
                return (lines, true);
            }
            if p.trim().is_empty() {
                lines.push(String::new());
                continue;
            }
            let wrapped = self.fonts.wrap(size, p, max_w, left);
            // Cut inside this paragraph (the wrap has ended it in "…").
            let cut = wrapped.len() == left && self.fonts.wrap(size, p, max_w, left + 1).len() > left;
            lines.extend(wrapped);
            if cut {
                return (lines, true);
            }
        }
        (lines, false)
    }

    fn render_comic(&mut self, v: &ComicView) {
        let w = self.w();
        let c = &v.comic;
        let right = if v.offline {
            "离线（用的是缓存）".to_string()
        } else if v.comments > 0 {
            format!("评论 {}", v.comments)
        } else {
            "评论".to_string()
        };
        self.header("详情", Some("返回"), &right);
        // Comments (online) or, from what is saved, a try at the server again: a chip on the
        // right of the header.
        self.header_chip(&right, if v.offline { Act::Reload } else { Act::Comments });
        if let Some(typed) = &v.jump.typed {
            self.render_pad(typed);
            return;
        }
        let cr = Rect::new(PAD, HEAD + 30, BIG_COVER.0, BIG_COVER.1);
        self.cover(&c.id, &c.thumb, cr);
        let tx = cr.x + cr.w + 36;
        let tw = w - tx - PAD;
        let mut y = cr.y;
        y += self.para(tx, y, T_TITLE + 2.0, BLACK, &c.title, tw, 3) + 16;
        if !c.author.is_empty() {
            // Tap the author for their other comics (underlined: it is a link).
            let lh = self.line_h(T_META);
            let lw = self.text(tx, y, T_META, BLACK, &format!("作者：{}", c.author), tw);
            ui::fill(&mut self.canvas, Rect::new(tx, y + lh - 2, lw, 2), GRAY);
            // (The 上传 line follows 14 px below: the two tap areas meet half way, 7 px each.)
            if !v.offline {
                self.hits.push((Rect::new(tx, y.saturating_sub(12), lw.max(160), lh + 19), Act::Author));
            }
            y += lh + 14;
        }
        // Who uploaded it (a link to their other uploads), online only.
        if !c.uploader.0.is_empty() && !v.offline {
            let lh = self.line_h(T_META);
            let lw = self.text(tx, y, T_META, BLACK, &format!("上传：{}", c.uploader.1), tw);
            ui::fill(&mut self.canvas, Rect::new(tx, y + lh - 2, lw, 2), GRAY);
            self.hits.push((Rect::new(tx, y.saturating_sub(7), lw.max(160), lh + 19), Act::Uploader));
            y += lh + 14;
        }
        let mut meta = vec![format!("{} 话", v.eps.len().max(c.eps as usize))];
        if c.pages > 0 {
            meta.push(format!("{} 页", c.pages));
        }
        meta.push(if c.finished { "完结".into() } else { "连载中".into() });
        if c.likes > 0 {
            meta.push(format!("♥ {}", c.likes));
        }
        // The date after the rest, or on a line of its own when it does not fit there (the
        // chips below stop at the cover's end).
        let mut line = meta.join(" · ");
        if !v.updated.is_empty() {
            let one = format!("{line} · {}", v.updated);
            line = if self.fonts.width(T_META, &one) <= tw { one } else { format!("{line}\n{}", v.updated) };
        }
        y += self.para(tx, y, T_META, GRAY, &line, tw, 2) + 16;
        // Categories, then tags, as chips that open their listings (as many as fit).
        let chips: Vec<(String, Option<Act>)> = c
            .categories
            .iter()
            .map(|n| (n.clone(), Act::Cat(n.clone())))
            .chain(c.tags.iter().filter(|t| !c.categories.contains(t)).map(|t| (format!("#{t}"), Act::Tag(t.clone()))))
            .map(|(l, a)| (l, (!v.offline).then_some(a)))
            .collect();
        self.chips(tx, y, tw, cr.y + cr.h + 10, &chips);
        let mut y = cr.y + cr.h + 30;
        let desc_h = 3 * self.line_h(T_META);
        if !v.desc.is_empty() {
            self.para(PAD, y, T_META, BLACK, &v.desc, w - 2 * PAD, 3);
        }
        y += desc_h + 20;
        let last = pica_cli::last_ep(&self.dir, &c.id);
        let (label, order) = match self.resume(&c.id, &v.eps) {
            Some((e, true)) => (format!("继续阅读 · {}", ep_label(e)), e.order),
            Some((e, false)) => (format!("开始阅读 · {}", ep_label(e)), e.order),
            None => ("没有章节".to_string(), 0),
        };
        let (fw, dw) = (180, 280);
        let rw = w - 2 * PAD - 2 * fw - dw - 60;
        // A long chapter title: the smaller type (as on 下载) rather than cut.
        let size = if self.fonts.width(T_BTN, &label) + 24 > rw { T_META } else { T_BTN };
        self.button(Rect::new(PAD, y, rw, 130), &label, size, (order > 0).then_some(Act::Read(order)), order > 0);
        let fav = if v.fav == Some(true) { "已收藏" } else { "收藏" };
        self.button(Rect::new(PAD + rw + 20, y, fw, 130), fav, T_BTN, (!v.offline).then_some(Act::ToggleFav), false);
        let like = if v.liked == Some(true) { "已喜欢" } else { "喜欢" };
        self.button(
            Rect::new(PAD + rw + fw + 40, y, fw, 130),
            like,
            T_BTN,
            (!v.offline).then_some(Act::ToggleLike),
            false,
        );
        let dr = Rect::new(w - PAD - dw, y, dw, 130);
        self.dl_rect = Some(dr);
        // All here and downloaded on purpose (read online in full, it is still 下载全部: a tap
        // keeps it from the reading-cache limit).
        let here = !v.eps.is_empty() && v.eps.iter().all(|e| v.done.contains(&e.order));
        let all = here && pica_cli::is_kept(&self.dir, &c.id);
        let queued = self.dl_queue.iter().any(|q| q.0 == c.id);
        let (dl_label, dl_act) = match self.dl.as_ref().filter(|d| d.id == c.id).map(|d| d.status()) {
            Some(st) => (format!("下载中 {}/{}", st.eps_done + st.eps_failed, st.eps_total), Some(Act::Download)),
            // Waiting for the download before it; a tap takes it out of the queue.
            None if queued => ("排队中".to_string(), Some(Act::Download)),
            None if all => ("已下载".to_string(), None),
            None => ("下载全部".to_string(), (!v.offline || here).then_some(Act::Download)),
        };
        self.button(dr, &dl_label, if dl_label.chars().count() > 4 { T_META } else { T_BTN }, dl_act, false);
        y += 130 + 30;
        let got = v.eps.iter().filter(|e| v.done.contains(&e.order)).count();
        let got = if got > 0 { format!("，已下载 {got} 话") } else { String::new() };
        let hint = if v.offline { "" } else { EPS_HINT };
        // More than a screen of chapters: 倒序 (newest first) or back, at the right of this line.
        let per = self.eps_per_screen();
        let mut tw = w - 2 * PAD;
        if v.eps.len() > per {
            // 倒序 and 跳到… at the right of this line.
            let mut right = w - PAD;
            for (label, act) in [(if v.rev { "倒序 ⇅" } else { "正序 ⇅" }, Act::EpsOrder), ("跳到…", Act::JumpEp)]
            {
                let lw = self.fonts.width(T_META, label);
                let r = Rect::new(right - lw - 40, y - 14, lw + 40, self.line_h(T_META) + 20);
                ui::frame(&mut self.canvas, r, 2, GRAY);
                self.centered(r, T_META, GRAY, label);
                self.hits.push((r, act));
                tw -= r.w + 20;
                right = r.x - 20;
            }
        }
        match &v.jump.found {
            // What 跳到… found, in place of the line.
            Some((_, said)) => {
                self.text(PAD, y, T_META, BLACK, said, tw);
            }
            None => {
                self.text(PAD, y, T_META, GRAY, &format!("章节（共 {} 话{got}）  {hint}", v.eps.len()), tw);
            }
        }
        // Chapters being downloaded or waiting to be: an empty square, filled once they are in.
        let pending: HashSet<u64> = self
            .dl
            .iter()
            .filter(|d| d.id == c.id)
            .map(|d| &d.orders)
            .chain(self.dl_queue.iter().filter(|q| q.0 == c.id).map(|q| &q.1))
            .flatten()
            .copied()
            .collect();
        y += self.line_h(T_META) + 16;
        // How far each chapter was read (the places kept, read once): all of it when finished
        // (`progress::finished`), else the part up to its page; None with no place kept (never
        // read, or let go to keep the file small) or no page list here to measure it by.
        let table = crate::progress::Table::read(Path::new(&self.state));
        let read_part = |order: u64| -> Option<f32> {
            part_read(table.get(&[format!("pica:{}:{order}", c.id)])?.0, self.chapter_pages(&c.id, order))
        };
        let cw = (w - 2 * PAD - (EPS_COLS - 1) * 20) / EPS_COLS;
        let eps: Box<dyn Iterator<Item = &Ep>> =
            if v.rev { Box::new(v.eps.iter().rev()) } else { Box::new(v.eps.iter()) };
        let shown: Vec<&Ep> = eps.skip(v.screen * per).take(per).collect();
        let parts: Vec<Option<f32>> = shown.iter().map(|e| read_part(e.order)).collect();
        for (k, (e, part)) in shown.into_iter().zip(parts).enumerate() {
            let r = Rect::new(PAD + (k % EPS_COLS) * (cw + 20), y + (k / EPS_COLS) * EPS_ROW, cw, EPS_ROW - 20);
            let dark = Some(e.order) == last;
            self.button(r, &ep_label(e), T_META, Some(Act::Read(e.order)), dark);
            if !dark && v.jump.found.as_ref().is_some_and(|f| f.0 == e.order) {
                // Found by 跳到…: grey, framed thick (a tap still reads it).
                ui::fill(&mut self.canvas, r, LIGHT);
                ui::frame(&mut self.canvas, r, 6, BLACK);
                self.centered(r, T_META, BLACK, &ep_label(e));
            }
            // How far it was read: a line along the bottom, inside the frame.
            if let Some(f) = part {
                let len = ((r.w - 28) as f32 * f.min(1.0)).round() as usize;
                ui::fill(
                    &mut self.canvas,
                    Rect::new(r.x + 14, r.y + r.h - 14, len.max(6), 6),
                    if dark { WHITE } else { BLACK },
                );
            }
            // Downloaded (reads offline): a small square in the corner.
            let mark = Rect::new(r.x + r.w - 26, r.y + 10, 16, 16);
            if v.done.contains(&e.order) {
                ui::fill(&mut self.canvas, mark, if dark { WHITE } else { BLACK });
            } else if v.part.contains(&e.order) && !pending.contains(&e.order) {
                // Part of it here (listed short): the square half filled.
                let ink = if dark { WHITE } else { BLACK };
                ui::frame(&mut self.canvas, mark, 3, ink);
                ui::fill(&mut self.canvas, Rect { w: mark.w / 2, ..mark }, ink);
            } else if pending.contains(&e.order) {
                ui::frame(&mut self.canvas, mark, 3, if dark { WHITE } else { BLACK });
            }
        }
        self.footer(v.screen, v.eps.len().div_ceil(per));
    }

    /// What a long press at `at` on `a` does: on a book of the shelf, with 书架上删书 on, ask
    /// whether to delete it; anything else, what a tap does.
    fn long_press(&self, a: Act, at: (usize, usize)) -> Act {
        match (&a, self.stack.last()) {
            (Act::Open(i), Some(View::List(l)))
                if self.settings.value("shelfdelete") == "on"
                    && l.local.get(*i).is_some_and(|it| matches!(it.kind, shelf::Kind::Book(_))) =>
            {
                Act::AskDelete(*i, at)
            }
            _ => a,
        }
    }

    /// The question before deleting a book: what it is (the whole name, its folder, its size)
    /// and that it cannot be undone; 取消 and 确认删除 at the other end of the screen from where
    /// the long press was.
    fn render_delete(&mut self, v: &DeleteView) {
        let (w, h) = (self.w(), self.h());
        self.header("删除这本书", Some("取消"), "");
        let band = 160;
        // Pressed low: the buttons high, and the other way round.
        let low = v.at.1 > h * 6 / 10;
        let by = if low { HEAD + 40 } else { h - FOOT - band - 20 };
        let mut y = if low { by + band + 60 } else { HEAD + 50 };
        let tw = w - 2 * PAD;
        y += self.para(PAD, y, T_BTN, BLACK, "删除以后不能恢复，这本书的进度和书签也一起删掉。", tw, 3) + 40;
        self.text(PAD, y, T_META, GRAY, "书名", tw);
        y += self.line_h(T_META) + 8;
        y += self.para(PAD, y, T_TITLE, BLACK, &v.name, tw, 5) + 30;
        self.text(PAD, y, T_META, GRAY, &format!("文件夹：{}", v.folder), tw);
        y += self.line_h(T_META) + 12;
        self.text(PAD, y, T_META, GRAY, &format!("大小：{}", size_text(v.plan.size)), tw);
        let half = (tw - 30) / 2;
        self.button(Rect::new(PAD, by, half, band), "取消", T_BTN, Some(Act::Back), false);
        self.button(Rect::new(PAD + half + 30, by, half, band), "确认删除", T_BTN, Some(Act::ConfirmDelete), true);
    }

    /// 跳到…'s keypad below the header: what was typed, how it is found, the keys.
    fn render_pad(&mut self, typed: &str) {
        let w = self.w();
        let mut y = HEAD + 40;
        self.text(PAD, y, T_HEAD, BLACK, "跳到第几话", w - 2 * PAD);
        y += self.line_h(T_HEAD) + 30;
        let field = Rect::new(PAD, y, w - 2 * PAD, 150);
        ui::frame(&mut self.canvas, field, 3, BLACK);
        if typed.is_empty() {
            self.centered(field, T_META, GRAY, "输入数字");
        } else {
            self.centered(field, T_HEAD * 1.3, BLACK, typed);
        }
        y += field.h + 30;
        y += self.para(PAD, y, T_META, GRAY, jump::HINT, w - 2 * PAD, 3) + 40;
        let keys = jump::pad_keys(Rect::new(PAD, y, w - 2 * PAD, self.h().saturating_sub(y + PAD)));
        jump::draw_keys(&self.fonts, &mut self.canvas, &keys, T_HEAD);
        self.hits.extend(keys.into_iter().map(|(r, k)| (r, Act::PadKey(k))));
    }

    // ------------------------------------------------------------------ screen output

    fn view_name(&self) -> &'static str {
        match self.stack.last() {
            Some(View::Home) | None => "home",
            Some(View::List(_)) => "list",
            Some(View::Cats { .. }) => "cats",
            Some(View::Comic(_)) => "comic",
            Some(View::Comments(_)) => "comments",
            Some(View::Settings) => "settings",
            Some(View::Calib) => "calib",
            Some(View::Search(_)) => "search",
            Some(View::Login(_)) => "login",
            Some(View::Message(_)) => "message",
            Some(View::Delete(_)) => "delete",
        }
    }

    /// Name the screen; under test (synthetic taps) also say where everything is, so a script
    /// can tap by name.
    fn announce(&self) {
        outln!("screen {}", self.view_name());
        if std::env::var_os("KPW6_TAP_FIFO").is_some() {
            for (r, a) in &self.hits {
                outln!("hit {a:?} {} {} {} {}", r.x, r.y, r.w, r.h);
            }
        }
    }

    /// Put the canvas on the screen: only the part that differs from what is shown. A large
    /// change (`new_screen` or not) flashes every UI_FLASH_EVERY-th time, and always when the
    /// screen is not known or a dark screen gives way to a light one (ghosting); a small one is
    /// a GC16 update of that part alone.
    fn present(&mut self, new_screen: bool) -> Result<(), String> {
        self.announce();
        // Woken up meanwhile (kpw6-run.sh's SIGUSR1): the screensaver or a banner may be up,
        // which `shown` knows nothing of: all of it, with a flash.
        if crate::REDRAW.swap(false, Ordering::Relaxed) {
            outln!("redraw (SIGUSR1)");
            self.shown = None;
        }
        let Some(d) = self.d.as_mut() else { return Ok(()) };
        let full = Rect::new(0, 0, self.canvas.w, self.canvas.h);
        let changed = match &self.shown {
            Some(s) => changed_box(s, &self.canvas),
            None => Some(full),
        };
        let Some(r) = changed else {
            outln!("present: nothing changed");
            return Ok(());
        };
        let dark = pipeline::dark_permille(&self.canvas);
        let big = new_screen || r.w * r.h * 3 >= full.w * full.h;
        let flash = self.shown.is_none()
            || (big
                && (self.since_flash + 1 >= UI_FLASH_EVERY || (self.prev_dark > 200 && dark + 150 < self.prev_dark)));
        if big {
            d.blit(&self.canvas, 0, 0);
            d.refresh(0, 0, 0, 0, wfm_by_name("GC16").unwrap(), flash, false)?;
            self.since_flash = if flash { 0 } else { self.since_flash + 1 };
        } else {
            push_rect(d, &self.canvas, r, "GC16", false)?;
        }
        outln!("present {} {} {} {} flash={flash}", r.x, r.y, r.w, r.h);
        self.prev_dark = dark;
        match self.shown.as_mut() {
            Some(s) => s.px.copy_from_slice(&self.canvas.px),
            None => self.shown = Some(self.canvas.clone()),
        }
        Ok(())
    }

    /// Push part of the canvas (the rest of the screen stays as it is).
    fn push(&mut self, r: Rect, wfm: &str) -> Result<(), String> {
        let Some(d) = self.d.as_mut() else { return Ok(()) };
        push_rect(d, &self.canvas, r, wfm, false)?;
        if let Some(s) = self.shown.as_mut() {
            copy_rect(&self.canvas, s, r);
        }
        Ok(())
    }

    /// Feedback for a tap: the button turns black at once (DU is the fastest waveform).
    fn highlight(&mut self, r: Rect) -> Result<(), String> {
        ui::invert(&mut self.canvas, r);
        self.push(r, "DU")
    }

    /// A "loading" box in the middle of the screen (left there until the next full redraw).
    fn draw_busy(&mut self, text: &str) -> Rect {
        let (w, h) = (self.w(), self.h());
        let r = Rect::new(w / 6, h / 2 - 110, w * 2 / 3, 220);
        ui::fill(&mut self.canvas, r, WHITE);
        ui::frame(&mut self.canvas, r, 5, BLACK);
        self.centered(r, T_BTN, BLACK, text);
        r
    }

    /// A key on the sign-in screen. Neither field is ever printed: the log gets their lengths.
    fn login_key(&mut self, a: Act) -> Result<Flow, String> {
        let Some(View::Login(v)) = self.stack.last_mut() else { return Err("没有打开登录".into()) };
        let ready = |v: &LoginView| !v.email.trim().is_empty() && !v.pass.is_empty();
        let before = (v.on_pass, v.shift, v.sym, v.show, ready(v));
        let field = if v.on_pass { &mut v.pass } else { &mut v.email };
        match a {
            // No spaces in an email address.
            Act::Key(' ') if !v.on_pass => {}
            Act::Key(c) if field.chars().count() < 100 => {
                field.push(if v.shift { c.to_ascii_uppercase() } else { c });
                v.shift = false;
            }
            Act::Backspace => {
                field.pop();
            }
            Act::ClearText => field.clear(),
            Act::LoginField(p) => v.on_pass = p,
            Act::Shift => v.shift = !v.shift,
            Act::Symbols => {
                v.sym = !v.sym;
                v.shift = false;
            }
            Act::ShowPass => v.show = !v.show,
            _ => {}
        }
        outln!("login email {} chars, password {} chars", v.email.chars().count(), v.pass.chars().count());
        // The keys, the fields' frames and 登录 change look: redraw all; else just the fields.
        if before != (v.on_pass, v.shift, v.sym, v.show, ready(v)) {
            return Ok(Flow::Redraw(false));
        }
        let (er, pr, _) = self.login_rects();
        Ok(Flow::Partial(er.union(&pr)))
    }

    /// Send the email and password to the server; keep only the token it gives back. Then back to
    /// where 登录 was asked for (the hint about logging in goes too).
    fn do_login(&mut self) -> Result<Flow, String> {
        let Some(View::Login(v)) = self.stack.last_mut() else { return Err("没有打开登录".into()) };
        if v.email.trim().is_empty() || v.pass.is_empty() {
            v.note = "先填邮箱和密码。".into();
            return Ok(Flow::Redraw(false));
        }
        let email = v.email.trim().to_string();
        let pass = std::mem::take(&mut v.pass);
        self.busy("正在登录…");
        let got = Client::new(pica_cli::load_net(&self.dir), None)
            .and_then(|c| c.login(&email, &pass))
            .map_err(|e| e.to_string());
        drop(pass);
        let token = match got {
            Ok(t) => t,
            Err(e) => {
                outln!("login failed");
                let wrong = e.contains("1004") || e.contains("invalid email or password");
                if let Some(View::Login(v)) = self.stack.last_mut() {
                    v.on_pass = true;
                    v.note = if wrong {
                        "邮箱或密码不对，再输一次密码试试。".into()
                    } else {
                        format!("登录失败：{e}")
                    };
                }
                return Ok(Flow::Redraw(false));
            }
        };
        pica_cli::save_token(&self.dir, &token)?;
        self.api = pica_cli::client(&self.dir, false)?;
        self.fetch = Arc::new(Images(pica_cli::client(&self.dir, false)?));
        self.profile_rx = None;
        let u = self.api.profile().ok();
        self.user = Some(u.as_ref().map(user_line).unwrap_or_else(|| "已登录".into()));
        self.punched = u.and_then(|u| u.get("isPunched").and_then(|p| p.as_bool()));
        outln!("login ok, token for {} days", pica::token_expires_in(&token).unwrap_or(0) / 86_400);
        self.stack.pop();
        if matches!(self.stack.last(), Some(View::Message(m)) if m.ends_with(LOGIN_HINT)) {
            self.stack.pop();
        }
        // Downloads that stopped for the expired login go on.
        self.start_queued();
        Ok(Flow::Redraw(true))
    }

    fn busy(&mut self, text: &str) {
        let r = self.draw_busy(text);
        let _ = self.push(r, "DU");
    }

    /// Draw covers that have arrived into their places on the current screen.
    fn update_covers(&mut self) -> Result<(), String> {
        let fresh = self.covers.poll();
        let ahead = fresh.iter().filter(|id| !self.slots.iter().any(|s| &s.0 == *id)).count();
        if ahead > 0 {
            outln!("covers ahead: {ahead}");
        }
        for (id, url, r) in self.slots.clone() {
            if fresh.contains(&id) {
                self.cover(&id, &url, r);
                let (d, _, n) = self.cover_dirty.get_or_insert((r, Instant::now(), 0));
                *d = d.union(&r);
                *n += 1;
            }
        }
        // Up when no cover this screen shows is still on its way, or half a second after the
        // first of them came (a slow one does not hold up the rest for long).
        let Some((dirty, since, n)) = self.cover_dirty else { return Ok(()) };
        let waiting = self.slots.iter().any(|(id, ..)| self.covers.pending.contains(id));
        if waiting && since.elapsed() < Duration::from_millis(500) {
            return Ok(());
        }
        self.cover_dirty = None;
        outln!("covers: {n} in one refresh ({} ms after the first)", since.elapsed().as_millis());
        self.push(dirty, "GC16")
    }

    // ------------------------------------------------------------------ data

    fn recent_path(&self) -> PathBuf {
        self.dir.join("recent.tsv")
    }

    /// Recently read comics, newest first (id, title, author, cover URL per line).
    fn recent(&self) -> Vec<Comic> {
        comics_from_tsv(&crate::atomic::read_text(&self.recent_path()).unwrap_or_default())
    }

    /// The book of the local shelf read last that is still there, when it was read after any
    /// comic: its folder and itself.
    fn last_local_in(&self, root: &Path) -> Option<(PathBuf, shelf::Item)> {
        let path = shelf::last_read(Path::new(&self.state), root)?;
        let dir = path.parent()?.to_path_buf();
        let n = book::open(&[path.to_string_lossy().into_owned()]).ok()?.len();
        let name = path.file_name()?.to_string_lossy().into_owned();
        (n > 0).then_some((dir, shelf::Item { path, name, kind: shelf::Kind::Book(n) }))
    }

    /// What 继续阅读 goes on with on the shelf at `root`: the book read last, where it was left;
    /// or, when it was read to the end (`progress::finished`), the next book of its folder (as
    /// reading on from its last page would). The last book of a folder finished: that book,
    /// done ([`Go::Done`]).
    fn continue_local_in(&self, root: &Path) -> Option<(PathBuf, shelf::Item, Go)> {
        let (dir, b) = self.last_local_in(root)?;
        self.continue_from(dir, b)
    }

    /// [`App::continue_local_in`] for the book at `path`: its folder, and it or the next book.
    fn continue_book(&self, path: &Path) -> Option<(PathBuf, shelf::Item, Go)> {
        let path = std::fs::canonicalize(path).ok()?;
        let dir = path.parent()?.to_path_buf();
        let n = book::open(&[path.to_string_lossy().into_owned()]).ok()?.len();
        let name = path.file_name()?.to_string_lossy().into_owned();
        (n > 0).then(|| self.continue_from(dir, shelf::Item { path, name, kind: shelf::Kind::Book(n) }))?
    }

    fn continue_from(&self, dir: PathBuf, b: shelf::Item) -> Option<(PathBuf, shelf::Item, Go)> {
        let done = b.progress(Path::new(&self.state)).is_some_and(|(p, n)| crate::progress::finished(p - 1, n));
        if done {
            let mut kept = shelf::Kept::load(&self.dir.join("shelf-pages.tsv"));
            let books = shelf::reading_order(&shelf::scan_kept(&dir, &mut kept).unwrap_or_default());
            kept.save();
            let real = |p: &Path| std::fs::canonicalize(p).ok();
            let at = books.iter().position(|it| real(&it.path) == real(&b.path));
            if let Some(next) = at.and_then(|i| books.get(i + 1)) {
                return Some((dir, next.clone(), Go::Next));
            }
            return Some((dir, b, Go::Done));
        }
        Some((dir, b, Go::Here))
    }

    /// Open the shelf folder `dir` and read its book `b` (as 继续阅读 does); with the folder
    /// done ([`Go::Done`]), only the folder, to pick what is next.
    fn go_on_local(&mut self, dir: &Path, b: &shelf::Item, go: Go) -> Result<Flow, String> {
        let root = std::fs::canonicalize(shelf::root()).ok();
        let title = if Some(dir) == root.as_deref() {
            "本地漫画".to_string()
        } else {
            dir.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()
        };
        self.open_shelf(dir, &title)?;
        if go == Go::Done {
            outln!("folder done");
            return Ok(Flow::Redraw(true));
        }
        let i = match self.stack.last() {
            Some(View::List(l)) => {
                l.local.iter().position(|it| std::fs::canonicalize(&it.path).ok().as_ref() == Some(&b.path))
            }
            _ => None,
        };
        self.read_local(i.ok_or("书架已经变了")?)
    }

    /// Open comic `id` and read on where it was left (the next chapter when that one was read
    /// to its end), as 继续阅读 does.
    fn go_on_comic(&mut self, id: &str) -> Result<Flow, String> {
        let caught = self.recent().iter().find(|c| c.id == id).is_some_and(|c| self.comic_card(c).1 == Go::Done);
        self.open_comic(id)?;
        if caught {
            // Read to the end of the last chapter there is: the comic's page.
            outln!("comic caught up");
            return Ok(Flow::Redraw(true));
        }
        // As the comic screen's button: a chapter since taken down is not asked for.
        let order = match self.stack.last() {
            Some(View::Comic(v)) => self.resume(id, &v.eps).map(|(e, _)| e.order),
            _ => None,
        };
        self.read(order.ok_or("没有章节")?)
    }

    /// What was read before what 继续阅读 opens, the last first (`shelf::recent_reads`), for
    /// the home screen: comics of a hidden category (屏蔽分类) left out, and those 清空 hid.
    fn recent_reads_in(&self, root: &Path) -> Vec<Recent> {
        let hidden: std::collections::HashSet<String> = crate::atomic::read_text(&self.dir.join(HIDDEN_FILE))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect();
        let comics: HashMap<String, Comic> = self.recent().into_iter().map(|c| (c.id.clone(), c)).collect();
        // The one 继续阅读 opens: a book of the shelf, else the comic read last.
        let first = match self.last_local_in(root) {
            Some((_, b)) => shelf::Read::Book(b.path),
            None => shelf::Read::Comic(self.recent().into_iter().next().map(|c| c.id).unwrap_or_default()),
        };
        shelf::recent_reads(Path::new(&self.state), root, &hidden, 3 * RECENT_ON_HOME)
            .into_iter()
            .filter(|r| {
                *r != first
                    && !matches!(r, shelf::Read::Book(p)
                        if matches!(&first, shelf::Read::Book(f) if std::fs::canonicalize(p).ok().as_ref() == Some(f)))
            })
            .filter_map(|r| match r {
                shelf::Read::Book(p) => Some(Recent::Book(p)),
                shelf::Read::Comic(id) => comics
                    .get(&id)
                    .filter(|c| !c.categories.iter().any(|k| self.blocked.contains(k)))
                    .map(|c| Recent::Comic(c.clone())),
            })
            .take(RECENT_ON_HOME)
            .collect()
    }

    /// The page chapter `order` of comic `id` was left at (0-based) and how many pages its saved
    /// list has (0: not known here).
    fn chapter_place(&self, id: &str, order: u64) -> (Option<usize>, usize) {
        let at =
            crate::progress::Progress::new(Path::new(&self.state), &[format!("pica:{id}:{order}")]).load().map(|s| s.0);
        (at, self.chapter_pages(id, order))
    }

    /// How much of each of chapters `orders` of comic `id` was read ([`part_read`]): for the
    /// reader menu's list.
    fn chapter_parts(&self, id: &str, orders: &[u64]) -> Vec<Option<f32>> {
        let table = crate::progress::Table::read(Path::new(&self.state));
        orders
            .iter()
            .map(|o| part_read(table.get(&[format!("pica:{id}:{o}")])?.0, self.chapter_pages(id, *o)))
            .collect()
    }

    /// How much of each of the local `books` was read ([`part_read`]), the page counts and
    /// places from what the shelf keeps.
    fn book_parts(&self, books: &[shelf::Item]) -> Vec<Option<f32>> {
        let table = crate::progress::Table::read(Path::new(&self.state));
        let mut kept = shelf::Kept::load(&self.dir.join("shelf-pages.tsv"));
        let parts = books.iter().map(|b| kept.progress(b, &table).and_then(|(p, n)| part_read(p - 1, n))).collect();
        kept.save();
        parts
    }

    /// How many pages chapter `order` of comic `id` has in its saved list (0: not known here).
    fn chapter_pages(&self, id: &str, order: u64) -> usize {
        crate::atomic::read_text(&self.dir.join("cache").join(id).join(order.to_string()).join("pages.tsv"))
            .map(|t| t.lines().skip(1).filter(|l| l.contains('\t')).count())
            .unwrap_or(0)
    }

    /// The chapter of comic `id` (of `eps`) to go on with ([`resume_ep`]): when the one read
    /// last was read to its last page (`progress::finished`), the next one listed, as reading on
    /// from that page would.
    fn resume<'e>(&self, id: &str, eps: &'e [Ep]) -> Option<(&'e Ep, bool)> {
        let last = pica_cli::last_ep(&self.dir, id);
        let (e, on) = resume_ep(eps, last)?;
        if on && Some(e.order) == last {
            if let (Some(at), pages) = self.chapter_place(id, e.order) {
                if crate::progress::finished(at, pages) {
                    if let Some(next) = eps.iter().filter(|x| x.order > e.order).min_by_key(|x| x.order) {
                        return Some((next, true));
                    }
                }
            }
        }
        Some((e, on))
    }

    /// What 继续阅读 goes on with in comic `c`, read last: the chapter ([`App::resume`], from the
    /// chapters saved with the comic); its last one read to its end with none after it known
    /// here, that one, [`Go::Done`], or [`Go::New`] when 追更 found more chapters than are saved.
    fn comic_card(&self, c: &Comic) -> (u64, Go) {
        let eps = saved_eps(&self.dir, &c.id);
        let last = pica_cli::last_ep(&self.dir, &c.id);
        let Some((e, _)) = self.resume(&c.id, &eps) else { return (last.unwrap_or(1), Go::Here) };
        if Some(e.order) != last {
            return (e.order, if last.is_some_and(|l| l < e.order) { Go::Next } else { Go::Here });
        }
        let (at, pages) = self.chapter_place(&c.id, e.order);
        let done = at.is_some_and(|at| crate::progress::finished(at, pages));
        if !done || eps.iter().any(|x| x.order > e.order) {
            return (e.order, Go::Here);
        }
        let found = self.updates.borrow().as_ref().and_then(|u| u.get(&c.id).copied());
        (e.order, if found.is_some_and(|n| n > eps.len() as u64) { Go::New } else { Go::Done })
    }

    /// The first line of the 继续阅读 card for comic `c` ([`App::comic_card`]).
    fn card_label(&self, c: &Comic, order: u64, go: Go) -> String {
        match go {
            Go::Done if c.finished => "读完了 · 已完结".to_string(),
            Go::Done => format!("追到最新 · 第 {order} 话"),
            Go::New => "继续阅读 · 有新的一话".to_string(),
            _ => self.continue_label(&c.id, order),
        }
    }

    /// 反色 as the reading menu left it (saved there): for the settings screen and the next book.
    fn sync_invert(&mut self) {
        self.settings = Settings::load(&self.dir);
        self.o.invert = self.settings.value("invert") == "on";
    }

    /// The home screen's line of how long was read ([`crate::readtime::Tally::line`]); None
    /// when nothing was read in the last 7 days, or 阅读时长 is off.
    fn time_line(&self) -> Option<String> {
        if self.settings.value("readtime") == "off" {
            return None;
        }
        let (today, _) = crate::readtime::today()?;
        crate::readtime::Tally::load(&self.dir.join(crate::readtime::FILE)).line(today)
    }

    /// "继续阅读 · 第 3 话 · 12/30 页": where comic `id` was left (its chapter `order`), with the
    /// page when it is known.
    fn continue_label(&self, id: &str, order: u64) -> String {
        let (at, pages) = self.chapter_place(id, order);
        match at.map(|p| p + 1) {
            Some(p) if pages > 0 => format!("继续阅读 · 第 {order} 话 · {}/{pages} 页", p.min(pages)),
            Some(p) => format!("继续阅读 · 第 {order} 话 · 第 {p} 页"),
            None => format!("继续阅读 · 第 {order} 话"),
        }
    }

    /// 最近阅读 shows the last `RECENT_SHOWN`; recent.tsv keeps `RECENT_KEPT`, as many as 追更 looks
    /// through (50 pages of 我的收藏), because 追更 and the lists' 更新 N 话 go by the chapter counts
    /// kept there: reading 100 other comics must not make a favourite read long ago drop off 追更.
    const RECENT_SHOWN: usize = 100;
    const RECENT_KEPT: usize = pica_cli::COMICS_KEPT;

    fn add_recent(&self, c: &Comic, eps: usize) {
        let mut text = comic_tsv(&Comic { eps: eps as u64, ..c.clone() });
        for old in self.recent().iter().filter(|o| o.id != c.id).take(Self::RECENT_KEPT - 1) {
            text += &comic_tsv(old);
        }
        if let Err(e) = pica_cli::save(&self.recent_path(), &text) {
            elog!("recent: {e}");
        }
    }

    /// How many chapters of comic `id` are on the Kindle whole (`pica_cli::complete_eps`),
    /// counted again only when they changed.
    fn chapters_here(&mut self, id: &str) -> usize {
        if id.len() != 24 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return 0;
        }
        let Some((stamp, newest)) = pica_cli::cache_stamp(&self.dir, id) else {
            self.here.remove(id);
            return 0;
        };
        if self.here.is_empty() {
            self.here = load_here(&self.dir.join(HERE_FILE));
        }
        if let Some(&(was, n)) = self.here.get(id) {
            if was == stamp {
                return n;
            }
        }
        self.here_scans += 1;
        let n = pica_cli::complete_eps(&self.dir, id).len();
        // Changed within the last 2 s: not kept, as a filesystem that keeps whole seconds could
        // see the next change (a page list renamed in) without a new time.
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        if now.abs_diff(newest) < 2_000_000_000 {
            return n;
        }
        self.here.insert(id.to_string(), (stamp, n));
        // Kept for the next start too: a comic of hundreds of chapters takes long to count
        // (300 chapters of 30 pages: 0.09 s under qemu-arm).
        let body: String = self.here.iter().map(|(id, ((k, t), n))| format!("{id}\t{k}\t{t}\t{n}\n")).collect();
        if let Err(e) = crate::atomic::write(&self.dir.join(HERE_FILE), body.as_bytes()) {
            elog!("{HERE_FILE}: {e}");
        }
        n
    }

    /// The orders a source can be listed in (the first is the default).
    fn sorts(src: &Source) -> &'static [(&'static str, &'static str)] {
        match src {
            Source::Fav => &pica::SORTS[..2],
            Source::Shelf(_) => SHELF_SORTS,
            Source::Cat(_) | Source::By(..) | Source::Search(_) | Source::All => pica::SORTS,
            _ => &[],
        }
    }

    /// A page of a list as shown: without the comics of hidden categories (屏蔽分类) where the
    /// server chose them (not favourites, history or what is on the Kindle; in a hidden category
    /// opened on purpose, only the other hidden ones go). Also says how many went.
    fn fetch_list(&self, src: &Source, page: u64, sort: &str) -> Result<(Listing, usize), String> {
        let mut l = self.fetch_server(src, page, sort)?;
        let before = l.comics.len();
        let hidden = hide_blocked(&self.blocked, src, &mut l);
        if hidden > 0 {
            outln!("hidden {hidden} of {before} comics");
        }
        // A comic the server lists twice in one reply (it does, now and then) is listed once;
        // one again on a later page is left out by `take_page`. Counted like a hidden one.
        let mut seen = HashSet::new();
        l.comics.retain(|c| seen.insert(c.id.clone()));
        let twice = before - hidden - l.comics.len();
        Ok((l, hidden + twice))
    }

    fn fetch_server(&self, src: &Source, page: u64, sort: &str) -> Result<Listing, String> {
        match src {
            Source::Fav => self.api()?.favourites(page, sort).map_err(err),
            Source::Rank(tt) => self.api()?.ranking(tt).map_err(err),
            Source::Cat(name) => self.api()?.comics_by("c", name, page, sort).map_err(err),
            Source::By(kind, v) => self.api()?.comics_by(kind, v, page, sort).map_err(err),
            Source::Shelf(_) | Source::Found(..) | Source::Cached => Err("本地书架和已下载不分页".into()),
            Source::Search(kw) => self.api()?.search(kw, page, sort).map_err(err),
            Source::All => self.api()?.comics_by("", "", page, sort).map_err(err),
            Source::Random => self.api()?.random().map_err(err),
            Source::Knights => self.api()?.knights().map_err(err),
            Source::Updates => {
                let comics = self.fav_updates()?;
                let total = comics.len() as u64;
                Ok(Listing { comics, page: 1, pages: 1, total })
            }
            Source::Recent => {
                let comics: Vec<Comic> = self.recent().into_iter().take(Self::RECENT_SHOWN).collect();
                let total = comics.len() as u64;
                Ok(Listing { comics, page: 1, pages: 1, total })
            }
        }
    }

    /// 追更: every page of 我的收藏 (4 at a time, at most 50 pages = 1000 comics) and, of the
    /// ones read before, those with more chapters now than when last read (最近阅读 keeps the
    /// count); most new chapters first.
    /// Of the comics on 追更, the new chapters of each (since it was last read, by order) not
    /// here yet, for those not downloading or waiting already.
    fn updates_to_download(&self, items: &[Comic]) -> Vec<(String, Vec<u64>)> {
        let seen: HashMap<String, u64> = self.recent().into_iter().map(|c| (c.id, c.eps)).collect();
        items
            .iter()
            .filter(|c| !self.dl.as_ref().is_some_and(|d| d.id == c.id) && !self.dl_queue.iter().any(|q| q.0 == c.id))
            .filter_map(|c| {
                // (As in find_updates: an unknown count read before tells nothing new.)
                let was = *seen.get(&c.id).filter(|&&w| w > 0)?;
                let done = pica_cli::complete_eps(&self.dir, &c.id);
                let todo: Vec<u64> = (was.saturating_add(1)..=c.eps).filter(|o| !done.contains(o)).collect();
                (!todo.is_empty()).then(|| (c.id.clone(), todo))
            })
            .collect()
    }

    /// For 追更 · N at home: the comics of 追更 still not read since they got new chapters.
    fn news(&self) -> usize {
        self.updates.borrow().as_ref().map_or(0, |up| {
            let seen: HashMap<String, u64> = self.recent().into_iter().map(|c| (c.id, c.eps)).collect();
            up.iter().filter(|(id, eps)| seen.get(*id).is_some_and(|was| was < *eps)).count()
        })
    }

    /// What the look at 追更 begun in the background at the start found, for 追更 · N at home.
    /// Comics taken out of the favourites since it began are left out.
    fn got_updates(&self, up: &[Comic]) {
        let up = up.iter().filter(|c| !self.fav_off.contains(&c.id));
        *self.updates.borrow_mut() = Some(up.map(|c| (c.id.clone(), c.eps)).collect());
    }

    fn fav_updates(&self) -> Result<Vec<Comic>, String> {
        let up = find_updates(self.api()?, &self.recent())?;
        *self.updates.borrow_mut() = Some(up.iter().map(|c| (c.id.clone(), c.eps)).collect());
        Ok(up)
    }

    /// Where the first page of a list is kept for reading it offline (favourites, rankings,
    /// newest; the ones worth having without a network).
    fn saved_list_path(&self, src: &Source) -> Option<PathBuf> {
        let name = match src {
            Source::Fav => "fav".to_string(),
            Source::Rank(tt) => format!("rank-{tt}"),
            Source::All => "all".to_string(),
            _ => return None,
        };
        Some(self.dir.join("cache").join("lists").join(format!("{name}.tsv")))
    }

    /// 收藏 switched on comic `id`: 我的收藏 kept for offline follows, without it, or with
    /// `added` first (newest added first, as it is kept). Nothing kept yet: nothing to change.
    fn keep_offline_favourite(&self, id: &str, added: Option<Comic>) {
        let Some(path) = self.saved_list_path(&Source::Fav) else { return };
        let Ok(text) = crate::atomic::read_text(&path) else { return };
        let mut comics = comics_from_tsv(&text);
        let before = comics.len();
        comics.retain(|c| c.id != id);
        let changed = match added {
            Some(c) => {
                comics.insert(0, c);
                true
            }
            None => comics.len() != before,
        };
        if changed {
            if let Err(e) = pica_cli::save(&path, &comics.iter().map(comic_tsv).collect::<String>()) {
                elog!("save list: {e}");
            }
        }
    }

    /// A list saved by `open_list`, and the header text that says it is (when it was saved).
    fn saved_list(path: &Path, title: &str) -> Option<(Listing, String)> {
        let comics = comics_from_tsv(&crate::atomic::read_text(path).ok()?);
        let when =
            std::fs::metadata(path).and_then(|m| m.modified()).ok().map(crate::menu::day_time).unwrap_or_default();
        outln!("list {title} offline ({} comics, saved {when})", comics.len());
        let n = comics.len() as u64;
        Some((Listing { comics, page: 1, pages: 1, total: n }, format!("离线 · {when}")))
    }

    fn open_list(&mut self, title: &str, src: Source) -> Result<Flow, String> {
        if !matches!(src, Source::Recent | Source::Updates) {
            self.busy("正在加载…");
        }
        let sort = Self::sorts(&src).first().map_or("", |s| s.0);
        let saved = self.saved_list_path(&src);
        // What was left out of the first page (屏蔽分类, a comic listed twice) is not counted.
        let first = self.fetch_list(&src, 1, sort).map(|(mut l, hidden)| {
            l.total = l.total.saturating_sub(hidden as u64);
            l
        });
        let (l, right) = match (first, saved) {
            (Ok(l), Some(path)) => {
                let text: String = l.comics.iter().map(comic_tsv).collect();
                if let Err(e) = std::fs::create_dir_all(path.parent().unwrap())
                    .map_err(|e| e.to_string())
                    .and_then(|_| pica_cli::save(&path, &text))
                {
                    elog!("save list: {e}");
                }
                (l, String::new())
            }
            (Ok(l), None) => (l, String::new()),
            // No network (not a login problem: that needs saying): the list as last seen.
            (Err(e), Some(path)) if e != LOGIN_HINT => match Self::saved_list(&path, title) {
                // Saved before a category was blocked: it goes now.
                Some((mut l, right)) => {
                    hide_blocked(&self.blocked, &src, &mut l);
                    (l, right)
                }
                None => return Err(offline_note(e, true)),
            },
            (Err(e), saved) => return Err(offline_note(e, saved.is_some())),
        };
        let total = (l.total as usize).max(l.comics.len());
        // Offline, the order cannot change: no order chip.
        let sort = if right.is_empty() { sort } else { "" };
        self.stack.push(View::List(ListView {
            title: title.into(),
            src,
            items: l.comics,
            total,
            server_page: l.page.max(1),
            server_pages: l.pages.max(1),
            screen: 0,
            local: Vec::new(),
            right,
            confirm: None,
            sort,
            stamp: None,
            dropped: 0,
        }));
        Ok(Flow::Redraw(true))
    }

    /// A folder of the local shelf as a listing (the shelf's root may not exist yet: then empty).
    fn shelf_view(&self, dir: &Path, title: &str) -> Result<ListView, String> {
        let mut kept = shelf::Kept::load(&self.dir.join("shelf-pages.tsv"));
        let mut local = match shelf::scan_kept(dir, &mut kept) {
            Ok(v) => v,
            Err(_) if dir == shelf::root() => Vec::new(),
            Err(e) => return Err(e),
        };
        let state = Path::new(&self.state);
        match self.shelf_sort {
            "recent" => shelf::sort_recent(&mut local, state, &shelf::root()),
            "arrived" => {
                let mut arrived = shelf::Arrived::load(&self.dir.join("shelf-arrived.tsv"));
                shelf::sort_arrived(&mut local, &shelf::root(), &mut arrived, &mut kept);
                arrived.save();
            }
            _ => {}
        }
        // Under test, the order (the e2e shelf is made-up books; a reader's own stay out of logs).
        if std::env::var_os("KPW6_TAP_FIFO").is_some() {
            outln!(
                "shelf {}: {}",
                self.shelf_sort,
                local.iter().map(|i| i.name.as_str()).collect::<Vec<_>>().join(" | ")
            );
        }
        let table = crate::progress::Table::read(state);
        // Bookmarks per book: the file read once for this folder (its real path found once), not a
        // lookup of every book's path.
        let mark_counts = std::fs::canonicalize(dir)
            .map(|real| crate::marks::counts_in(&crate::marks::beside(state), &real))
            .unwrap_or_default();
        let marks_of = |it: &shelf::Item| -> usize {
            let Some(name) = it.path.file_name() else { return 0 };
            mark_counts.get(&crate::progress::clean(&name.to_string_lossy())).copied().unwrap_or(0)
        };
        let items = Self::shelf_rows(&local, &mut kept, &table, &marks_of, None);
        kept.save();
        let total = items.len();
        Ok(ListView {
            title: title.into(),
            src: Source::Shelf(dir.to_path_buf()),
            items,
            total,
            server_page: 1,
            server_pages: 1,
            screen: 0,
            local,
            right: String::new(),
            confirm: None,
            sort: self.shelf_sort,
            stamp: std::fs::metadata(dir).and_then(|m| m.modified()).ok(),
            dropped: 0,
        })
    }

    /// The rows of shelf items `local`: what each is (a folder of N books, a book of N pages,
    /// how far it was read and its bookmarks, or why it does not open) and its cover. `under`:
    /// a search's folder, each row then saying the subfolder it is in.
    fn shelf_rows(
        local: &[shelf::Item],
        kept: &mut shelf::Kept,
        table: &crate::progress::Table,
        marks_of: &dyn Fn(&shelf::Item) -> usize,
        under: Option<&Path>,
    ) -> Vec<Comic> {
        local
            .iter()
            .map(|it| {
                let (meta, thumb) = match it.kind {
                    shelf::Kind::Folder(n) => (
                        // How many of the books right in it were read to the end (only those
                        // with a place are looked at).
                        match std::fs::canonicalize(&it.path).map(|real| {
                            table
                                .in_folder(&real)
                                .into_iter()
                                .filter(|(name, saved)| {
                                    kept.place(&real.join(name), saved)
                                        .is_some_and(|(p, total)| crate::progress::finished(p - 1, total))
                                })
                                .count()
                        }) {
                            Ok(done) if done > 0 => format!("文件夹 · {n} 本 · 读完 {done} 本"),
                            _ => format!("文件夹 · {n} 本"),
                        },
                        shelf::first_book(&it.path).map(|p| format!("local:{}", p.display())).unwrap_or_default(),
                    ),
                    shelf::Kind::Book(0) => match (book::empty(&it.path), book::other_format(&it.path)) {
                        (Some(why), _) => (format!("打不开（{}）", why.label()), String::new()),
                        _ if book::is_copy_protected(&it.path) => ("打不开（有版权保护）".to_string(), String::new()),
                        _ if book::is_cut_short(&it.path) => ("打不开（没拷完整）".to_string(), String::new()),
                        // A 7z or a TAR is read here: one that does not open is cut short or
                        // broken (else tapping it says what it is packed with).
                        (_, Some("7z" | "TAR")) if !it.path.is_dir() => {
                            let why = book::unreadable(&it.path).unwrap_or_default();
                            let label = if why == crate::sevenz::broken_note() || why == crate::tar::broken_note() {
                                "打不开（没拷完整或者坏了）"
                            } else if why == book::LOCKED_NOTE {
                                "打不开（有密码）"
                            } else if why.starts_with(crate::sevenz::METHOD_NOTE_START) {
                                "打不开（压缩方式读不了）"
                            } else {
                                "打不开（点开看原因）"
                            };
                            (label.to_string(), String::new())
                        }
                        (_, Some(f)) if !it.path.is_dir() => (format!("打不开（{f} 格式）"), String::new()),
                        _ => (
                            match book::unreadable(&it.path) {
                                Some(why) if why == book::LOCKED_NOTE => "打不开（有密码）",
                                Some(why) if why == book::TEXT_EPUB_NOTE => "打不开（文字书）",
                                Some(why) if why.starts_with(book::METHOD_NOTE_START) => "打不开（压缩方式读不了）",
                                _ => "打不开（没有图片，或者不是 ZIP）",
                            }
                            .to_string(),
                            String::new(),
                        ),
                    },
                    shelf::Kind::Book(n) => {
                        let what = if it.path.is_dir() {
                            "图片"
                        } else if book::has_ext(&it.path.to_string_lossy(), &["epub"]) {
                            "EPUB"
                        } else if book::other_format(&it.path) == Some("7z") {
                            "CB7"
                        } else if book::other_format(&it.path) == Some("TAR") {
                            "CBT"
                        } else {
                            "CBZ"
                        };
                        let mut at = match kept.progress(it, table) {
                            Some((p, total)) if crate::progress::finished(p - 1, total) => " · 读完".to_string(),
                            Some((p, _)) => format!(" · 读到 {p}"),
                            None => String::new(),
                        };
                        match marks_of(it) {
                            0 => {}
                            m => at += &format!(" · 书签 {m} 个"),
                        }
                        let meta = if what == "EPUB" && kept.mostly_text(it) {
                            format!("EPUB · {n} 页插图 · 正文看不了{at}")
                        } else {
                            format!("{what} · {n} 页{at}")
                        };
                        (meta, format!("local:{}", it.arg()))
                    }
                };
                // A find: the folder it is in, under the one searched.
                let meta = match under.and_then(|d| it.path.parent()?.strip_prefix(d).ok()) {
                    Some(sub) if !sub.as_os_str().is_empty() => format!("{meta} · {}", sub.display()),
                    _ => meta,
                };
                Comic {
                    id: format!("local:{}", it.arg()),
                    title: it.name.clone(),
                    author: meta,
                    thumb,
                    ..Comic::default()
                }
            })
            .collect()
    }

    /// What a search of the local shelf under `dir` for `kw` found, as a listing.
    fn found_view(&self, dir: &Path, kw: &str) -> ListView {
        let mut kept = shelf::Kept::load(&self.dir.join("shelf-pages.tsv"));
        let local = shelf::find(dir, kw, &mut kept);
        let table = crate::progress::Table::read(Path::new(&self.state));
        let items = Self::shelf_rows(&local, &mut kept, &table, &|_| 0, Some(dir));
        kept.save();
        ListView {
            title: format!("找到 · {kw}"),
            src: Source::Found(kw.to_string()),
            total: items.len(),
            items,
            server_page: 1,
            server_pages: 1,
            screen: 0,
            local,
            right: String::new(),
            confirm: None,
            sort: "name",
            stamp: None,
            dropped: 0,
        }
    }

    /// 已下载, on top, read again (a comic deleted or downloaded): the same screen of it, and a
    /// 确认删除 still on the comic it was on.
    fn refresh_cached(&mut self) {
        let Some(View::List(old)) =
            self.stack.last().filter(|v| matches!(v, View::List(l) if matches!(l.src, Source::Cached)))
        else {
            return;
        };
        let sure = old.confirm.and_then(|i| old.items.get(i)).map(|c| c.id.clone());
        let screen = old.screen;
        let mut v = self.cached_view();
        v.screen = screen.min(v.items.len().saturating_sub(1) / self.rows_per_screen());
        v.confirm = sure.and_then(|id| v.items.iter().position(|c| c.id == id));
        *self.stack.last_mut().unwrap() = View::List(v);
    }

    /// The comics in the cache as a listing: complete chapters and size per comic, the total and
    /// the space left in the header.
    fn cached_view(&self) -> ListView {
        // Only looked at (details saved, no chapter, not downloaded): not downloaded.
        let all: Vec<pica_cli::Cached> = pica_cli::cached(&self.dir)
            .into_iter()
            .filter(|c| {
                c.chapters > 0
                    || c.kept
                    || self.dl.as_ref().is_some_and(|d| d.id == c.comic.id)
                    || self.dl_queue.iter().any(|q| q.0 == c.comic.id)
            })
            .collect();
        // CB7 pages extracted to read them (src/sevenz.rs): one row of their own, first.
        let (books7, bytes7) = crate::sevenz::usage(&crate::sevenz::root_in(&self.dir));
        let total: u64 = all.iter().map(|c| c.bytes).sum::<u64>() + bytes7;
        let free =
            pica_cli::free_bytes(&self.dir).map(|f| format!(" · 剩 {}", pica_cli::human_bytes(f))).unwrap_or_default();
        let sevenz = (bytes7 > 0).then(|| Comic {
            id: SEVENZ_ROW.into(),
            title: "本地 7z 漫画解出来的图片".into(),
            author: format!("{books7} 本 · {} · 删了再读时重新解，正在读的留着", pica_cli::human_bytes(bytes7)),
            ..Comic::default()
        });
        let items: Vec<Comic> = sevenz
            .into_iter()
            .chain(all.into_iter().map(|c| {
                // Still coming in, or waiting to.
                let state = if self.dl.as_ref().is_some_and(|d| d.id == c.comic.id) {
                    "下载中 · "
                } else if self.dl_queue.iter().any(|q| q.0 == c.comic.id) {
                    "排队中 · "
                } else {
                    ""
                };
                let how = if c.kept || !state.is_empty() { "" } else { " · 读过的" };
                let meta = format!("{state}完整 {}/{} 话 · {}{how}", c.done, c.eps, pica_cli::human_bytes(c.bytes));
                Comic { id: c.comic.id, title: c.comic.title, thumb: c.comic.thumb, author: meta, ..Comic::default() }
            }))
            .collect();
        let right = format!("共 {}{free}", pica_cli::human_bytes(total));
        ListView {
            title: "已下载".into(),
            src: Source::Cached,
            total: items.len(),
            items,
            server_page: 1,
            server_pages: 1,
            screen: 0,
            local: Vec::new(),
            right,
            confirm: None,
            sort: "",
            stamp: None,
            dropped: 0,
        }
    }

    /// The shelf listing on top, listed again on the same screen: what was taken off the Kindle
    /// (over USB) goes, and a listing whose folder is gone itself gives way to the one under it.
    fn refresh_shelf(&mut self) {
        while let Some(View::List(l)) = self.stack.last() {
            let Source::Shelf(dir) = &l.src else { return };
            let (dir, title, screen) = (dir.clone(), l.title.clone(), l.screen);
            match self.shelf_view(&dir, &title) {
                Ok(mut v) => {
                    v.screen = screen.min(v.items.len().saturating_sub(1) / self.rows_per_screen());
                    *self.stack.last_mut().unwrap() = View::List(v);
                    return;
                }
                Err(e) if self.stack.len() > 1 => {
                    outln!("shelf folder gone: {e}");
                    self.stack.pop();
                }
                Err(_) => return,
            }
        }
    }

    /// The shelf listing on top was made before its folder last changed (or the folder is gone).
    fn shelf_stale(&self) -> bool {
        match self.stack.last() {
            Some(View::List(l)) => match (&l.src, l.stamp) {
                (Source::Shelf(dir), Some(t)) => std::fs::metadata(dir).and_then(|m| m.modified()).ok() != Some(t),
                _ => false,
            },
            _ => false,
        }
    }

    /// A tapped shelf item that is no longer on the Kindle.
    fn gone_from_shelf(name: &str) -> String {
        format!("「{name}」已经不在 Kindle 上了（在电脑上删掉或改名了），书架已重新列出。")
    }

    fn open_shelf(&mut self, dir: &Path, title: &str) -> Result<Flow, String> {
        let v = self.shelf_view(dir, title)?;
        self.stack.push(View::List(v));
        Ok(Flow::Redraw(true))
    }

    /// Whether book `it` opens at its start rather than where it was left: it was read to the
    /// end (`progress::finished`, the rule of the shelf's 读完), so it is being read again.
    fn read_again(&self, it: &shelf::Item) -> bool {
        it.progress(Path::new(&self.state)).is_some_and(|(p, n)| crate::progress::finished(p - 1, n))
    }

    /// Read local book `i` of the shelf listing on top; at its end go on to the next book there.
    fn read_local(&mut self, i: usize) -> Result<Flow, String> {
        let (books, dir) = match self.stack.last() {
            Some(View::List(l)) => (l.local.clone(), l.src.clone()),
            _ => return Err("没有打开书架".into()),
        };
        // By name, even when the shelf shows 最近读: the next book is the next volume.
        let only = shelf::reading_order(&books);
        let k = only.iter().position(|b| Some(&b.path) == books.get(i).map(|x| &x.path)).ok_or("书架已经变了")?;
        let (Some(mut d), Some(mut t)) = (self.d.take(), self.t.take()) else {
            return Err("没有屏幕（shot 模式不能阅读）".into());
        };
        let again = self.read_again(&only[k]);
        let r = self.local_loop(&mut d, &mut t, &only, k, again);
        self.sync_invert();
        self.d = Some(d);
        self.t = Some(t);
        self.shown = None;
        // Progress changed: list the folder again, on the same screen.
        if matches!(dir, Source::Shelf(_)) {
            self.refresh_shelf();
        }
        self.say_low_space();
        r
    }

    fn local_loop(
        &mut self,
        d: &mut Display,
        t: &mut TouchDevice,
        books: &[shelf::Item],
        mut i: usize,
        again: bool,
    ) -> Result<Flow, String> {
        // A finished book is read again from its start; its place (and 读完) kept until a page
        // is turned, as for the next book that reading on opens.
        let mut from_start = again;
        let mut gen = crate::warm_reset();
        // 回到 another book of the folder (in memory): where the jump from the list left, the
        // place it was left at, and what to do when 回到's book does not open.
        let mut back = crate::ChapterBack::default();
        let left = std::cell::Cell::new((0, 0));
        let mut start_at: Option<crate::Pos> = None;
        let mut returning: Option<(usize, crate::Pos, (usize, crate::Pos))> = None;
        let mut note: Option<String> = None;
        // 反色 switched in the reading menu: kept, and for the next book too.
        let inverted = std::cell::Cell::new(self.o.invert);
        let sdir = self.dir.clone();
        let save_invert = |on: bool| {
            inverted.set(on);
            if let Err(e) = Settings::load(&sdir).set("invert", if on { "on" } else { "off" }) {
                elog!("反色 not saved: {e}");
            }
        };
        loop {
            let b = &books[i];
            self.o.invert = inverted.get();
            let mut o = self.o.clone();
            o.crops = Some(crate::steady::beside(Path::new(&self.state)));
            o.files = vec![b.arg()];
            let came_back = returning.take();
            o.pages = match book::open(&o.files) {
                Ok(pages) => pages,
                // 回到 a book that does not open now: the one read before, where it was, saying why.
                Err(e) => match came_back {
                    Some((j, at, to)) => {
                        elog!("back to {}: {e}", b.name);
                        back.undo(to);
                        note = Some(format!("打不开“{}”：{e}", b.name));
                        (i, start_at, from_start) = (j, Some(at), false);
                        continue;
                    }
                    None => return Err(e),
                },
            };
            o.from_start = from_start;
            o.start_at = start_at.take();
            // Opened by 回到: at the place it was left, and what was saved for it kept until a
            // page is turned (a finished book stays 读完).
            o.hold_place = from_start || o.start_at.is_some();
            // Its folder's direction when one was picked, else what the book says it is.
            let key = local_dir_key(&b.path);
            if let Some(ltr) =
                local_ltr(&mut self.book_dirs, &self.dir, Path::new(&self.state), &b.path, &o.files[0], &o.pages)
            {
                o.ltr = ltr;
            }
            // The next book's first page made ahead, so reading on into it needs no decoding;
            // after this book's first pages are up, not competing with them.
            if let Some(next) = books.get(i + 1) {
                let (arg, dw, dh, oc) = (next.arg(), d.w(), d.h(), o.clone());
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(2));
                    if let Ok(pages) = book::open(&[arg]) {
                        if let Some(first) = pages.first() {
                            crate::warm(first, dw, dh, &oc, gen);
                        }
                    }
                });
            }
            let bm = crate::Bookmark::new(&o, Some(self.state.as_str()));
            outln!("reading local {} ({} files)", b.name, o.pages.len());
            let names: Vec<String> = books.iter().map(|b| b.name.clone()).collect();
            let parts = self.book_parts(books);
            let dls = self.take_downloads();
            let busy = || dls.busy();
            let time_file = self.dir.join(crate::readtime::FILE);
            let ctx = crate::ReadCtx {
                on_invert: Some(&save_invert),
                stop_at_end: true,
                title: &b.name,
                chapters: &names,
                current: i,
                busy: &busy,
                flip_dir: true,
                parts: &parts,
                time_file: Some(&time_file),
                end_note: (i + 1 == books.len()).then_some("读完了：这是这个文件夹的最后一本。再往后翻一页回到书架。"),
                // Not for a book gone from the folder since.
                back_to: back
                    .offer(i)
                    .filter(|(k, _)| books[*k].path.exists())
                    .map(|(k, at)| (books[k].name.as_str(), at)),
                left: Some(&left),
                open_note: note.as_deref(),
            };
            let out = crate::flip_loop(d, t, &o, &bm, &ctx);
            self.put_downloads(dls);
            note = None;
            match out? {
                Outcome::Return => match back.go(i, left.get()) {
                    Some((k, at)) => {
                        outln!("back to {} at file {}", books[k].name, at.0 + 1);
                        returning = Some((i, left.get(), (k, at)));
                        (i, start_at, from_start) = (k, Some(at), false);
                    }
                    None => (start_at, from_start) = (Some(left.get()), false),
                },
                // The other way round, for this folder; the same book again where it was.
                Outcome::Direction => {
                    self.book_dirs.set(&self.dir, &key, !o.ltr);
                    outln!("direction {} for {key}", if o.ltr { "rtl" } else { "ltr" });
                    gen = crate::warm_reset();
                    from_start = false;
                }
                Outcome::Quit => return Ok(Flow::Redraw(true)),
                Outcome::Idle => return Ok(Flow::Exit),
                Outcome::End | Outcome::Chapter(true) if i + 1 < books.len() => (i, from_start) = (i + 1, true),
                Outcome::Chapter(false) if i > 0 => (i, from_start) = (i - 1, true),
                // Picked from the list: where it was left, like opening it from the shelf.
                Outcome::Goto(k) if k < books.len() => {
                    back.jumped(i, left.get());
                    (i, from_start) = (k, false);
                }
                _ => return Ok(Flow::Redraw(true)),
            }
        }
    }

    fn categories(&mut self) -> Result<Vec<String>, String> {
        let path = self.dir.join("cache").join("categories.txt");
        match self.api().and_then(|c| c.categories().map_err(err)) {
            Ok(names) => {
                let _ = pica_cli::save(&path, &names.join("\n"));
                Ok(names)
            }
            Err(e) => match word_lines(&path) {
                names if !names.is_empty() => Ok(names),
                _ => Err(e),
            },
        }
    }

    /// A comic's details and chapters: from the server (saved for later), or from what was saved
    /// when the server cannot be reached.
    fn open_comic(&mut self, id: &str) -> Result<(), String> {
        self.busy("正在加载漫画…");
        let cdir = self.dir.join("cache").join(id);
        // The details and the chapters at the same time (two round trips become one).
        // A chapter list that failed part way (a page after its first did not come): the
        // chapters that came, with the ones saved before for the rest, and nothing saved.
        let online = self.api().and_then(|c| {
            let (info, eps) = std::thread::scope(|s| {
                let eps = s.spawn(|| c.eps_part(id));
                (c.comic(id), eps.join().unwrap_or_else(|_| Err(pica::other("线程崩了"))))
            });
            let (comic, raw) = info.map_err(err)?;
            let (eps, failed) = eps.map_err(err)?;
            if let Some(e) = &failed {
                elog!("{id}: chapter list in part: {e}");
            }
            Ok((comic, raw, eps, failed.is_none()))
        });
        let saved_eps = || saved_eps(&self.dir, id);
        let (comic, raw, eps, offline) = match online {
            // No chapters in the reply (a server hiccup): the ones saved before still show and
            // read, and are not overwritten with nothing.
            Ok((comic, raw, eps, _)) if eps.is_empty() => {
                let _ = pica_cli::save(&cdir.join("comic.json"), &raw.to_string());
                (comic, raw, saved_eps(), false)
            }
            Ok((comic, raw, mut eps, false)) => {
                let _ = pica_cli::save(&cdir.join("comic.json"), &raw.to_string());
                let have: HashSet<u64> = eps.iter().map(|e| e.order).collect();
                eps.extend(saved_eps().into_iter().filter(|e| !have.contains(&e.order)));
                eps.sort_by_key(|e| e.order);
                (comic, raw, eps, false)
            }
            Ok((comic, raw, eps, true)) => {
                let _ = pica_cli::save(&cdir.join("comic.json"), &raw.to_string());
                let _ = pica_cli::save(&cdir.join("eps.tsv"), &pica_cli::eps_text(&eps));
                (comic, raw, eps, false)
            }
            // Offline from what is saved. A comic downloaded without ever being opened online (a
            // 追更 download, or `kpw6 pica get`) has no details or chapter list saved: its
            // complete chapters still read, under the id and the chapters' own titles.
            Err(e) => {
                let raw: serde_json::Value = crate::atomic::read_text(&cdir.join("comic.json"))
                    .ok()
                    .and_then(|t| serde_json::from_str(&t).ok())
                    .filter(|v: &serde_json::Value| v.is_object())
                    .unwrap_or_default();
                let mut eps = saved_eps();
                if eps.is_empty() {
                    // The complete chapters, and those listed short with something come of them
                    // (they read offline too, marked as not complete).
                    let mut here: Vec<u64> = pica_cli::complete_eps(&self.dir, id)
                        .into_iter()
                        .chain(pica_cli::part_eps(&self.dir, id))
                        .collect();
                    here.sort_unstable();
                    here.dedup();
                    eps = here
                        .into_iter()
                        .map(|order| {
                            let edir = cdir.join(order.to_string());
                            let title = crate::atomic::read_text(&edir.join("pages.tsv"))
                                .or_else(|_| crate::atomic::read_text(&edir.join(pica_cli::PART)))
                                .ok()
                                .and_then(|t| t.lines().next()?.strip_prefix("title\t").map(|s| s.trim().to_string()))
                                .filter(|t| !t.is_empty())
                                .unwrap_or_else(|| format!("第 {order} 话"));
                            Ep { order, title }
                        })
                        .collect();
                }
                if eps.is_empty() {
                    return Err(e);
                }
                let comic = pica::comic_from(&raw);
                let title = if comic.title.is_empty() { id.to_string() } else { comic.title.clone() };
                (Comic { id: id.to_string(), title, ..comic }, raw, eps, true)
            }
        };
        let desc = raw.get("description").and_then(|d| d.as_str()).unwrap_or_default().trim().to_string();
        let fav = if offline { None } else { comic.fav };
        let done = pica_cli::complete_eps(&self.dir, id);
        let comments =
            ["totalComments", "commentsCount"].iter().find_map(|k| raw.get(*k).and_then(|n| n.as_u64())).unwrap_or(0);
        let liked = if offline { None } else { raw.get("isLiked").and_then(|l| l.as_bool()) };
        let updated = raw
            .get("updated_at")
            .and_then(|t| t.as_str())
            .and_then(pica::iso_secs)
            .map(|s| updated_label(crate::menu::local_ymd(Some(s)), crate::menu::local_ymd(None)))
            .unwrap_or_default();
        let part = pica_cli::part_eps(&self.dir, id);
        let mut v = ComicView {
            comic,
            desc,
            eps,
            screen: 0,
            offline,
            fav,
            liked,
            done,
            part,
            comments,
            rev: false,
            updated,
            jump: Box::default(),
        };
        self.focus_last(&mut v);
        self.stack.push(View::Comic(v));
        Ok(())
    }

    /// Show the page of chapters that holds the one last read.
    fn focus_last(&self, v: &mut ComicView) {
        if let Some(i) = pica_cli::last_ep(&self.dir, &v.comic.id).and_then(|o| v.eps.iter().position(|e| e.order == o))
        {
            let i = if v.rev { v.eps.len() - 1 - i } else { i };
            v.screen = i / self.eps_per_screen();
        }
    }

    // ------------------------------------------------------------------ actions

    fn act(&mut self, a: Act) -> Result<Flow, String> {
        self.low_note = None;
        // The shelf folder on screen changed since it was listed (books copied in or out with the
        // reader running): listed again first. A tapped row that now holds another book only
        // shows the new listing, so the tap never opens a book it was not aimed at.
        if self.shelf_stale() {
            let was = match (&a, self.stack.last()) {
                (Act::Open(i), Some(View::List(l))) => l.local.get(*i).map(|x| (x.path.clone(), x.name.clone())),
                _ => None,
            };
            self.refresh_shelf();
            outln!("shelf listed again: its folder changed");
            if let (Act::Open(i), Some((path, name))) = (&a, was) {
                let now = match self.stack.last() {
                    Some(View::List(l)) => l.local.get(*i).map(|x| x.path.clone()),
                    _ => None,
                };
                if now.as_ref() != Some(&path) {
                    return if path.exists() { Ok(Flow::Redraw(true)) } else { Err(Self::gone_from_shelf(&name)) };
                }
            }
        }
        let armed = self.armed.take() == Some(a.clone());
        match a {
            // While downloading, the first tap says it would stop the download.
            Act::Quit if !armed && (self.dl.is_some() || !self.dl_queue.is_empty()) => {
                self.armed = Some(Act::Quit);
                outln!("quit armed: downloading");
                Ok(Flow::Redraw(false))
            }
            // 最近阅读 and where each comic was left (the lists' 读到第 N 话) forgotten, on the
            // second tap; downloads stay.
            Act::ClearRecent if !armed => {
                self.armed = Some(Act::ClearRecent);
                outln!("clear recent armed");
                Ok(Flow::Redraw(false))
            }
            Act::ClearRecent => {
                // The home screen's list of what was read before goes too: the shelf's books as
                // they are now are not listed again until read again.
                let local: String = crate::progress::lines(Path::new(&self.state))
                    .into_iter()
                    .filter(|l| !l.starts_with("pica:"))
                    .map(|l| l + "\n")
                    .collect();
                // (Not written, the storage full: the rest is still forgotten, files removed.)
                if let Err(e) = pica_cli::save(&self.dir.join(HIDDEN_FILE), &local) {
                    elog!("recent: {e}");
                }
                let left = self.dir.join("last-ep.txt");
                // How long was read goes with it.
                let time = self.dir.join(crate::readtime::FILE);
                for f in [self.recent_path(), crate::progress::journal_of(&left), left, time] {
                    match std::fs::remove_file(&f) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                            return Err(format!("{}: {e}", f.display()))
                        }
                        _ => {}
                    }
                }
                if let Some(View::List(l)) = self.stack.last_mut() {
                    (l.items, l.total, l.screen) = (Vec::new(), 0, 0);
                }
                outln!("recent cleared");
                Ok(Flow::Redraw(true))
            }
            Act::Quit => Ok(Flow::Exit),
            Act::Back => {
                // The keypad of 跳到… up: back to the chapters.
                if let Some(View::Comic(v)) = self.stack.last_mut() {
                    if v.jump.typed.take().is_some() {
                        return Ok(Flow::Redraw(false));
                    }
                }
                if self.stack.len() > 1 {
                    self.stack.pop();
                    // Back to a shelf folder that changed meanwhile: as it is now.
                    if self.shelf_stale() {
                        self.refresh_shelf();
                    }
                    Ok(Flow::Redraw(true))
                } else {
                    Ok(Flow::Exit)
                }
            }
            Act::Fav => self.open_list("我的收藏", Source::Fav),
            Act::Updates => {
                self.busy("正在查收藏里的更新…");
                self.open_list("追更", Source::Updates)
            }
            Act::Rank(tt) => self.open_list(rank_title(tt), Source::Rank(tt)),
            Act::Cat(name) => self.open_list(&format!("分类 · {name}"), Source::Cat(name)),
            Act::Recent => self.open_list("最近阅读", Source::Recent),
            Act::All => self.open_list("全部漫画", Source::All),
            Act::Cats => {
                self.busy("正在加载分类…");
                let names = self.categories()?;
                self.stack.push(View::Cats { names, screen: 0, block: false });
                Ok(Flow::Redraw(true))
            }
            Act::Open(i) => {
                let local = match self.stack.last() {
                    Some(View::List(l)) => l.local.get(i).cloned(),
                    _ => None,
                };
                if let Some(it) = local {
                    // Taken off the Kindle since the folder was listed: list it again and say so.
                    if !it.path.exists() {
                        self.refresh_shelf();
                        return Err(Self::gone_from_shelf(&it.name));
                    }
                    // A book found by a search: read from its own folder (opened under the
                    // finds), so reading on goes to the next volume there.
                    let found = matches!(self.stack.last(), Some(View::List(l)) if matches!(l.src, Source::Found(..)));
                    if found && matches!(it.kind, shelf::Kind::Book(_)) {
                        let parent = it.path.parent().ok_or("书架已经变了")?.to_path_buf();
                        let title = parent.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                        let v = self.shelf_view(&parent, &title)?;
                        let k = v.local.iter().position(|x| x.path == it.path).ok_or("书架已经变了")?;
                        let n = self.rows_per_screen();
                        self.stack.push(View::List(ListView { screen: k / n, ..v }));
                        return self.act(Act::Open(k));
                    }
                    return match it.kind {
                        shelf::Kind::Folder(_) => self.open_shelf(&it.path, &it.name),
                        // Listed as not opening: listed again (it may have been copied whole
                        // since), else said plainly rather than as the archive's own error.
                        shelf::Kind::Book(0) => {
                            self.refresh_shelf();
                            let again = match self.stack.last() {
                                Some(View::List(l)) => l
                                    .local
                                    .iter()
                                    .position(|x| x.path == it.path && matches!(x.kind, shelf::Kind::Book(n) if n > 0)),
                                _ => None,
                            };
                            match again {
                                Some(k) => self.read_local(k),
                                None => Err(match crate::book::unreadable(&it.path) {
                                    Some(why) => format!("「{}」打不开：{why}。", it.name),
                                    None => format!(
                                        "「{}」打不开：里面没有图片，或者不是完整的 ZIP（可能没拷完，在电脑上重新拷一次试试）。",
                                        it.name
                                    ),
                                }),
                            }
                        }
                        shelf::Kind::Book(_) => self.read_local(i),
                    };
                }
                // 骑士榜: a row is a user; their uploads.
                if let Some(View::List(l)) =
                    self.stack.last().filter(|v| matches!(v, View::List(l) if matches!(l.src, Source::Knights)))
                {
                    let u = l.items.get(i).cloned().ok_or("列表已经变了")?;
                    return self.open_list(&format!("上传者 · {}", u.title), Source::By("ca", u.id));
                }
                let id = match self.stack.last() {
                    Some(View::List(l)) => l.items.get(i).map(|c| c.id.clone()),
                    _ => None,
                };
                if id.as_deref() == Some(SEVENZ_ROW) {
                    // Where those books are.
                    return self.open_shelf(&shelf::root(), "本地漫画");
                }
                self.open_comic(&id.ok_or("列表已经变了")?)?;
                Ok(Flow::Redraw(true))
            }
            Act::Continue => {
                // A local book: its folder of the shelf, and on from where it was left (the next
                // book, when it was finished).
                if let Some((dir, b, go)) = self.continue_local_in(&shelf::root()) {
                    return self.go_on_local(&dir, &b, go);
                }
                let c = self.recent().into_iter().next().ok_or("还没有读过漫画")?;
                self.go_on_comic(&c.id)
            }
            // One of what was read before, under 继续阅读: on with it as 继续阅读 would.
            Act::Again(i) => match self.recent_reads_in(&shelf::root()).into_iter().nth(i) {
                Some(Recent::Book(p)) => {
                    let (dir, b, go) = self.continue_book(&p).ok_or("这本书打不开了")?;
                    self.go_on_local(&dir, &b, go)
                }
                Some(Recent::Comic(c)) => self.go_on_comic(&c.id),
                None => Ok(Flow::Redraw(true)),
            },
            Act::Prev | Act::Next => {
                let fwd = a == Act::Next;
                self.turn(fwd)?;
                Ok(Flow::Redraw(false))
            }
            Act::Read(order) => self.read(order),
            Act::Settings => {
                self.settings_tab = 0;
                self.stack.push(View::Settings);
                Ok(Flow::Redraw(true))
            }
            Act::SettingsTab(t) => {
                self.settings_tab = t.min(crate::settings::TABS.len() - 1);
                outln!("settings tab {}", crate::settings::TABS[self.settings_tab].0);
                Ok(Flow::Redraw(false))
            }
            Act::Calib => {
                self.stack.push(View::Calib);
                Ok(Flow::Redraw(true))
            }
            Act::Comments => {
                let id = self.top_comic()?.id.clone();
                self.busy("正在加载评论…");
                let c = self.api()?.comments(&id, 1).map_err(err)?;
                outln!("comments {id} page 1/{} ({} of {})", c.pages, c.items.len(), c.total);
                self.stack.push(View::Comments(CommentsView {
                    id,
                    replies: false,
                    items: c.items,
                    page: 1,
                    pages: c.pages,
                    total: c.total,
                    starts: vec![0],
                    screen: 0,
                    end: 0,
                }));
                Ok(Flow::Redraw(true))
            }
            Act::Replies(i) => {
                let Some(View::Comments(v)) = self.stack.last() else { return Err("没有打开评论".into()) };
                let parent = v.items.get(i).cloned().ok_or("评论已经变了")?;
                self.busy("正在加载回复…");
                let c = self.api()?.replies(&parent.id, 1).map_err(err)?;
                outln!("replies {} page 1/{} ({} of {})", parent.id, c.pages, c.items.len(), c.total);
                let id = parent.id.clone();
                let items = std::iter::once(pica::Comment { top: false, ..parent }).chain(c.items).collect();
                self.stack.push(View::Comments(CommentsView {
                    id,
                    replies: true,
                    items,
                    page: 1,
                    pages: c.pages,
                    total: c.total,
                    starts: vec![0],
                    screen: 0,
                    end: 0,
                }));
                Ok(Flow::Redraw(true))
            }
            Act::AskDelete(i, at) => {
                let Some(View::List(l)) = self.stack.last() else { return Err("没有打开书架".into()) };
                let it = l.local.get(i).cloned().ok_or("书架已经变了")?;
                // The book being read (继续阅读's, not finished) stays.
                let real = |p: &Path| std::fs::canonicalize(p).ok();
                if let Some((_, b)) = self.last_local_in(&self.shelf_root) {
                    if real(&b.path) == real(&it.path) && !self.read_again(&b) {
                        return Err("这本正在读（继续阅读里的那本）：读完或者读了别的书以后才能删。".into());
                    }
                }
                let plan = shelf::doomed(&self.shelf_root, &it.path)?;
                let name = plan.path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
                let root = real(&self.shelf_root);
                let folder = match (plan.path.parent(), root) {
                    (Some(p), Some(r)) if p == r => "本地漫画（最上层）".to_string(),
                    (Some(p), Some(r)) => {
                        format!("本地漫画 / {}", p.strip_prefix(&r).unwrap_or(p).to_string_lossy().replace('/', " / "))
                    }
                    _ => String::new(),
                };
                outln!("delete ask {name} ({} bytes)", plan.size);
                self.stack.push(View::Delete(Box::new(DeleteView { plan, name, folder, at, shown: Instant::now() })));
                Ok(Flow::Redraw(true))
            }
            Act::ConfirmDelete => {
                let Some(View::Delete(v)) = self.stack.last() else { return Ok(Flow::Redraw(false)) };
                if v.shown.elapsed() < CONFIRM_AFTER {
                    outln!("delete too soon");
                    return Ok(Flow::Redraw(false));
                }
                let Some(View::Delete(v)) = self.stack.pop() else { return Ok(Flow::Redraw(false)) };
                // Known by its path as it is now, before it goes.
                let arg = v.plan.path.to_string_lossy().into_owned();
                let place = crate::progress::Progress::new(Path::new(&self.state), std::slice::from_ref(&arg));
                let marks = crate::marks::Marks::new(&crate::marks::beside(Path::new(&self.state)), &[arg]);
                #[cfg(test)]
                if FAIL_DELETE.with(|f| f.get()) {
                    return Err(format!("{}: 删除失败（测试）", v.plan.path.display()));
                }
                shelf::delete_book(&self.shelf_root, &v.plan)?;
                outln!("deleted {}", v.name);
                if let Err(e) = place.forget() {
                    elog!("place of a deleted book: {e}");
                }
                if let Err(e) = marks.forget() {
                    elog!("bookmarks of a deleted book: {e}");
                }
                self.refresh_shelf();
                Ok(Flow::Redraw(true))
            }
            Act::JumpEp => {
                let Some(View::Comic(v)) = self.stack.last_mut() else { return Err("没有打开漫画".into()) };
                v.jump.typed = Some(String::new());
                outln!("eps pad \"\"");
                Ok(Flow::Redraw(false))
            }
            Act::PadKey(k) => {
                let per = self.eps_per_screen();
                let Some(View::Comic(v)) = self.stack.last_mut() else { return Err("没有打开漫画".into()) };
                let Some(typed) = v.jump.typed.as_mut() else { return Ok(Flow::Redraw(false)) };
                match k {
                    jump::Key::Cancel => v.jump.typed = None,
                    jump::Key::Go => {
                        let labels: Vec<String> = v.eps.iter().map(ep_label).collect();
                        let Some(fd) = jump::find(&labels, typed) else { return Ok(Flow::Redraw(false)) };
                        let said = jump::said(&labels, typed, fd);
                        outln!("eps jump {typed} -> {fd:?} {said}");
                        let i = fd.index();
                        // The screen it is on, in the order shown (倒序: from the newest).
                        let shown = if v.rev { v.eps.len() - 1 - i } else { i };
                        v.screen = shown / per;
                        *v.jump = EpJump { typed: None, found: Some((v.eps[i].order, said)) };
                    }
                    k => {
                        jump::typed(typed, k);
                        outln!("eps pad {typed:?}");
                    }
                }
                Ok(Flow::Redraw(false))
            }
            Act::EpsOrder => {
                let Some(View::Comic(v)) = self.stack.last_mut() else { return Err("没有打开漫画".into()) };
                // Newest first starts at the newest; back to oldest first, at the first.
                (v.rev, v.screen) = (!v.rev, 0);
                v.jump.found = None;
                outln!("eps order {}", if v.rev { "newest first" } else { "oldest first" });
                Ok(Flow::Redraw(false))
            }
            Act::ToggleLike => {
                let id = self.top_comic()?.id.clone();
                let now = self.api()?.like(&id).map_err(err)?;
                if let Some(View::Comic(v)) = self.stack.last_mut() {
                    // The count as the server will have it.
                    if v.liked != Some(now) {
                        v.comic.likes = if now { v.comic.likes + 1 } else { v.comic.likes.saturating_sub(1) };
                    }
                    v.liked = Some(now);
                }
                outln!("like {id} {now}");
                Ok(Flow::Redraw(false))
            }
            Act::ToggleFav => {
                let id = self.top_comic()?.id.clone();
                let now = self.api()?.favourite(&id).map_err(err)?;
                let comic = match self.stack.last_mut() {
                    Some(View::Comic(v)) => {
                        v.fav = Some(now);
                        Some(v.comic.clone())
                    }
                    _ => None,
                };
                // 我的收藏 open below: out of it, or (newest added first) in it first.
                // Out of the favourites: out of 追更 too (its count at home, and its list if
                // open), before 追更 is looked at again. (Back in: the next look finds it.)
                if !now {
                    if let Some(up) = self.updates.borrow_mut().as_mut() {
                        up.remove(&id);
                    }
                    self.fav_off.insert(id.clone());
                } else {
                    self.fav_off.remove(&id);
                }
                let rows = self.rows_per_screen();
                for view in self.stack.iter_mut() {
                    let View::List(l) = view else { continue };
                    // (On the last screen, and it is gone: the one before.)
                    let clamp = |l: &mut ListView| l.screen = l.screen.min(l.items.len().saturating_sub(1) / rows);
                    if matches!(l.src, Source::Updates) && !now {
                        if let Some(k) = l.items.iter().position(|c| c.id == id) {
                            l.items.remove(k);
                            l.total = l.total.saturating_sub(1);
                            l.confirm = None;
                            clamp(l);
                        }
                    }
                    if !matches!(l.src, Source::Fav) {
                        continue;
                    }
                    let at = l.items.iter().position(|c| c.id == id);
                    match (now, at) {
                        (false, Some(k)) => {
                            l.items.remove(k);
                            l.total = l.total.saturating_sub(1);
                            l.dropped += 1;
                            clamp(l);
                        }
                        (true, None) if l.sort == "dd" => {
                            if let Some(c) = &comic {
                                l.items.insert(0, c.clone());
                                l.total += 1;
                            }
                        }
                        (true, None) => l.total += 1,
                        _ => {}
                    }
                    l.confirm = None;
                }
                self.keep_offline_favourite(&id, now.then_some(comic).flatten());
                outln!("favourite {id} {now}");
                Ok(Flow::Redraw(false))
            }
            Act::Download => {
                let (id, todo) = match self.stack.last() {
                    Some(View::Comic(v)) => (
                        v.comic.id.clone(),
                        v.eps.iter().map(|e| e.order).filter(|o| !v.done.contains(o)).collect::<Vec<_>>(),
                    ),
                    _ => return Err("没有打开漫画".into()),
                };
                // Running: stop it (the next in the queue starts). Queued: take it out. Another
                // running: wait in the queue behind it. All here already (read online): kept.
                if todo.is_empty()
                    && !self.dl.as_ref().is_some_and(|d| d.id == id)
                    && !self.dl_queue.iter().any(|q| q.0 == id)
                {
                    pica_cli::mark_kept(&self.dir, &id);
                    outln!("download {id}: all here, kept");
                } else if let Some(dl) = self.dl.take_if(|d| d.id == id) {
                    dl.stop.store(true, Ordering::Relaxed);
                    outln!("download {id} stopped");
                    self.stopping.retain(|d| !d.status().finished);
                    self.stopping.push(dl);
                    self.start_queued();
                } else if let Some(k) = self.dl_queue.iter().position(|q| q.0 == id) {
                    self.dl_queue.remove(k);
                    outln!("download {id} unqueued");
                } else if self.dl.is_some() {
                    self.dl_queue.push_back((id.clone(), todo));
                    outln!("download {id} queued ({} ahead)", self.dl_queue.len());
                } else {
                    self.dl_queue.push_back((id, todo));
                    self.start_queued();
                }
                Ok(Flow::Redraw(false))
            }
            Act::DownloadUpdates => {
                let Some(View::List(l)) = self.stack.last() else { return Err("不在追更".into()) };
                let todo = self.updates_to_download(&l.items);
                outln!(
                    "updates download: {} comics, {} chapters",
                    todo.len(),
                    todo.iter().map(|t| t.1.len()).sum::<usize>()
                );
                self.dl_queue.extend(todo);
                self.start_queued();
                Ok(Flow::Redraw(false))
            }
            Act::DownloadEp(order) => {
                let (id, done) = match self.stack.last() {
                    Some(View::Comic(v)) if !v.offline => (v.comic.id.clone(), v.done.contains(&order)),
                    _ => return Err("没有打开漫画".into()),
                };
                if done || self.dl.as_ref().is_some_and(|d| d.id == id && d.orders.contains(&order)) {
                    // Here already (read online): kept from now on, as asked.
                    if done {
                        pica_cli::mark_kept(&self.dir, &id);
                    }
                    outln!("download {id} chapter {order}: already {}", if done { "here" } else { "downloading" });
                    return Ok(Flow::Redraw(false));
                }
                // With the comic's other waiting chapters, or on its own at the end of the queue.
                match self.dl_queue.iter_mut().find(|q| q.0 == id) {
                    Some(q) if q.1.contains(&order) => {}
                    Some(q) => q.1.push(order),
                    None => self.dl_queue.push_back((id.clone(), vec![order])),
                }
                outln!("download {id} chapter {order} asked");
                self.start_queued();
                Ok(Flow::Redraw(false))
            }
            Act::Author => {
                let a = self.top_comic()?.author.clone();
                self.open_list(&format!("作者 · {a}"), Source::By("a", a))
            }
            Act::Tag(t) => self.open_list(&format!("标签 · {t}"), Source::By("t", t)),
            Act::Uploader => {
                let (id, name) = self.top_comic()?.uploader.clone();
                self.open_list(&format!("上传者 · {name}"), Source::By("ca", id))
            }
            Act::Shelf => self.open_shelf(&shelf::root(), "本地漫画"),
            Act::Random => self.open_list("随机本子", Source::Random),
            Act::Knights => self.open_list("骑士榜", Source::Knights),
            Act::CacheLimit => {
                let i = (pica_cli::cache_limit(&self.dir) + 1) % pica_cli::CACHE_LIMITS.len();
                pica_cli::set_cache_limit(&self.dir, i)?;
                outln!("cache limit {}", pica_cli::CACHE_LIMITS[i].0);
                Ok(Flow::Redraw(false))
            }
            Act::BlockCats => {
                self.busy("正在加载分类…");
                // Hidden ones the server no longer lists stay, so they can be shown again.
                let mut names = self.categories()?;
                names.extend(self.blocked.iter().filter(|b| !names.contains(b)).cloned().collect::<Vec<_>>());
                self.stack.push(View::Cats { names, screen: 0, block: true });
                Ok(Flow::Redraw(true))
            }
            Act::Block(name) => {
                let on = !self.blocked.remove(&name);
                if on {
                    self.blocked.insert(name.clone());
                }
                let text: String = self.blocked.iter().map(|b| format!("{b}\n")).collect();
                pica_cli::save(&self.dir.join("blocked.txt"), &text)?;
                outln!("block {name} {}", if on { "on" } else { "off" });
                Ok(Flow::Redraw(false))
            }
            // The list asked of the server again in place of its offline copy (which stays,
            // with no error, if the server is still out of reach).
            Act::Reload if matches!(self.stack.last(), Some(View::Comic(v)) if v.offline) => {
                let Some(View::Comic(old)) = self.stack.pop() else { unreachable!() };
                let id = old.comic.id.clone();
                match self.open_comic(&id) {
                    Ok(()) => {
                        let fresh = matches!(self.stack.last(), Some(View::Comic(v)) if !v.offline);
                        outln!("reload {id}: {}", if fresh { "online" } else { "still offline" });
                        Ok(Flow::Redraw(true))
                    }
                    Err(e) => {
                        self.stack.push(View::Comic(old));
                        Err(e)
                    }
                }
            }
            Act::Reload => {
                let Some(View::List(l)) = self.stack.last() else { return Ok(Flow::Redraw(false)) };
                let (title, src) = (l.title.clone(), l.src.clone());
                let Some(View::List(old)) = self.stack.pop() else { unreachable!() };
                match self.open_list(&title, src) {
                    Ok(f) => {
                        let fresh = matches!(self.stack.last(), Some(View::List(l)) if l.right.is_empty());
                        outln!("reload {title}: {}", if fresh { "online" } else { "still offline" });
                        Ok(f)
                    }
                    Err(e) => {
                        self.stack.push(View::List(old));
                        Err(e)
                    }
                }
            }
            Act::Sort => {
                let (src, sort) = match self.stack.last() {
                    Some(View::List(l)) => (l.src.clone(), l.sort),
                    _ => return Err("没有打开列表".into()),
                };
                // The shelf: ordered here (by name, or the last read first), the choice kept.
                if let Source::Shelf(dir) = &src {
                    // 名称 → 最近读 → 新拷入 → 名称.
                    let at = SHELF_SORTS.iter().position(|s| s.0 == sort).unwrap_or(0);
                    self.shelf_sort = SHELF_SORTS[(at + 1) % SHELF_SORTS.len()].0;
                    pica_cli::save(&self.dir.join("shelf-sort.txt"), self.shelf_sort)?;
                    let title = match self.stack.last() {
                        Some(View::List(l)) => l.title.clone(),
                        _ => String::new(),
                    };
                    let v = self.shelf_view(dir, &title)?;
                    self.stack.pop();
                    self.stack.push(View::List(v));
                    outln!("sort {}", self.shelf_sort);
                    return Ok(Flow::Redraw(false));
                }
                if matches!(src, Source::Random) {
                    self.busy("正在换一批…");
                    // Not fetched (no network): the batch shown stays.
                    let (got, _) = self.fetch_list(&src, 1, "").map_err(|e| offline_note(e, false))?;
                    outln!("random {} comics", got.comics.len());
                    if let Some(View::List(l)) = self.stack.last_mut() {
                        (l.total, l.items, l.screen) = (got.comics.len(), got.comics, 0);
                    }
                    return Ok(Flow::Redraw(false));
                }
                let sorts = Self::sorts(&src);
                let Some(i) = sorts.iter().position(|s| s.0 == sort) else { return Ok(Flow::Redraw(false)) };
                let (next, label) = sorts[(i + 1) % sorts.len()];
                self.busy(&format!("正在按{label}排序…"));
                // Not fetched (no network): the list stays as it is, in its order.
                let (got, _) = self.fetch_list(&src, 1, next).map_err(sort_note)?;
                if let Some(View::List(l)) = self.stack.last_mut() {
                    l.total = (got.total as usize).max(got.comics.len());
                    (l.items, l.server_page, l.server_pages, l.screen, l.sort) =
                        (got.comics, got.page.max(1), got.pages.max(1), 0, next);
                }
                outln!("sort {next}");
                Ok(Flow::Redraw(false))
            }
            Act::Search => {
                self.busy("正在打开搜索…");
                let hot = self.api().ok().and_then(|c| c.keywords().ok()).unwrap_or_default();
                let recent = self.search_history();
                self.stack.push(View::Search(SearchView {
                    text: String::new(),
                    py: String::new(),
                    cn: true,
                    cand_page: 0,
                    hot,
                    recent,
                    local: None,
                }));
                Ok(Flow::Redraw(true))
            }
            Act::ShelfSearch => {
                let Some(View::List(l)) = self.stack.last() else { return Err("没有打开书架".into()) };
                let Source::Shelf(dir) = &l.src else { return Err("没有打开书架".into()) };
                let dir = dir.clone();
                let recent = self.shelf_search_history();
                self.stack.push(View::Search(SearchView {
                    text: String::new(),
                    py: String::new(),
                    cn: true,
                    cand_page: 0,
                    hot: Vec::new(),
                    recent,
                    local: Some(dir),
                }));
                Ok(Flow::Redraw(true))
            }
            Act::Login => {
                self.stack.push(View::Login(LoginView {
                    email: String::new(),
                    pass: String::new(),
                    on_pass: false,
                    shift: false,
                    sym: false,
                    show: false,
                    note: String::new(),
                }));
                Ok(Flow::Redraw(true))
            }
            Act::Key(_)
            | Act::Backspace
            | Act::ClearText
            | Act::LoginField(_)
            | Act::Shift
            | Act::Symbols
            | Act::ShowPass
                if matches!(self.stack.last(), Some(View::Login(_))) =>
            {
                self.login_key(a)
            }
            Act::LoginField(_) | Act::Shift | Act::Symbols | Act::ShowPass => Ok(Flow::Redraw(false)),
            Act::DoLogin => self.do_login(),
            Act::Punch => {
                self.busy("正在打卡…");
                let r = self.api()?.punch_in().map_err(err)?;
                // "ok", or "fail" when it was done already (on another device, say).
                outln!("punch in: {}", r.pointer("/res/status").and_then(|s| s.as_str()).unwrap_or("?"));
                self.punched = Some(true);
                Ok(Flow::Redraw(false))
            }
            Act::Key(_) | Act::Backspace | Act::ClearText | Act::Pick(_) | Act::CandPage(_) | Act::ToggleCn => {
                // The candidates' screenfuls, for space (the first on screen) and ›.
                let pages = match self.stack.last() {
                    Some(View::Search(v)) if v.cn && !v.py.is_empty() => self.cand_pages(&pinyin::candidates(&v.py)),
                    _ => Vec::new(),
                };
                let Some(View::Search(v)) = self.stack.last_mut() else { return Err("没有打开搜索".into()) };
                let empty = |v: &SearchView| v.text.trim().is_empty() && v.py.is_empty();
                let (was_empty, was_cn) = (empty(v), v.cn);
                let pick = |v: &mut SearchView, i: usize| {
                    if let Some((s, n)) = pinyin::candidates(&v.py).into_iter().nth(i) {
                        v.text.push_str(&s);
                        v.py.drain(..n);
                        v.cand_page = 0;
                    }
                };
                let first_on_screen = pages.get(v.cand_page.min(pages.len().saturating_sub(1))).map_or(0, |r| r.start);
                match a {
                    // Pinyin: letters build it; another key first puts in the first candidate on
                    // screen (space only that).
                    Act::Key(c) if v.cn && c.is_ascii_lowercase() && v.py.len() < 30 => {
                        v.py.push(c);
                        v.cand_page = 0;
                    }
                    Act::Key(c) if v.cn && !v.py.is_empty() => {
                        pick(v, first_on_screen);
                        if c != ' ' && v.py.is_empty() && v.text.chars().count() < 40 {
                            v.text.push(c);
                        }
                    }
                    Act::Key(c)
                        if v.text.chars().count() < 40
                            && !(c == ' ' && (v.text.is_empty() || v.text.ends_with(' '))) =>
                    {
                        v.text.push(c)
                    }
                    Act::Pick(i) => pick(v, i),
                    Act::CandPage(fwd) => {
                        v.cand_page = if fwd {
                            (v.cand_page + 1).min(pages.len().saturating_sub(1))
                        } else {
                            v.cand_page.saturating_sub(1)
                        }
                    }
                    Act::Backspace if !v.py.is_empty() => {
                        v.py.pop();
                        v.cand_page = 0;
                    }
                    Act::Backspace => {
                        v.text.pop();
                    }
                    Act::ClearText => {
                        v.text.clear();
                        v.py.clear();
                    }
                    Act::ToggleCn => {
                        // Pinyin left over stays as letters.
                        let py = std::mem::take(&mut v.py);
                        v.text.push_str(&py);
                        v.cn = !v.cn;
                    }
                    _ => {}
                }
                outln!("search text {:?} py {:?}", v.text, v.py);
                // The 搜索 and 拼音 keys change look: redraw all.
                if was_empty != empty(v) || was_cn != v.cn {
                    return Ok(Flow::Redraw(false));
                }
                Ok(Flow::Partial(self.search_input_rect().union(&self.cand_rect())))
            }
            Act::DoSearch => {
                // Pinyin not turned into characters is searched as letters.
                let kw = match self.stack.last() {
                    Some(View::Search(v)) => format!("{}{}", v.text, v.py),
                    _ => return Err("没有打开搜索".into()),
                };
                self.search(&kw)
            }
            Act::SearchWord(kw) => self.search(&kw),
            Act::Cached => {
                self.busy("正在统计缓存…");
                let v = self.cached_view();
                self.stack.push(View::List(v));
                Ok(Flow::Redraw(true))
            }
            Act::Delete(i) => {
                let Some(View::List(l)) = self.stack.last_mut() else { return Err("没有打开已下载".into()) };
                if l.confirm != Some(i) {
                    l.confirm = Some(i);
                    return Ok(Flow::Redraw(false));
                }
                let id = l.items.get(i).map(|c| c.id.clone()).ok_or("列表已经变了")?;
                if id == SEVENZ_ROW {
                    self.busy("正在删除…");
                    let (n, freed) = crate::sevenz::clear(&crate::sevenz::root_in(&self.dir));
                    outln!("7z pages cleared: {n} books, {}", pica_cli::human_bytes(freed));
                    self.refresh_cached();
                    return Ok(Flow::Redraw(true));
                }
                self.dl_queue.retain(|q| q.0 != id);
                self.stopping.retain(|d| !d.status().finished);
                let stopped = self.stopping.iter().position(|d| d.id == id).map(|k| self.stopping.remove(k));
                if let Some(dl) = self.dl.take_if(|d| d.id == id).or(stopped) {
                    dl.stop.store(true, Ordering::Relaxed);
                    // Let the pages in flight land first, so nothing is written after the delete.
                    let end = Instant::now() + DELETE_WAIT;
                    while !dl.status().finished && Instant::now() < end {
                        std::thread::sleep(Duration::from_millis(DELETE_WAIT.as_millis().min(100) as u64));
                    }
                    // Still writing (a slow page can take minutes): its folder goes again once
                    // it ends (finish_deletes).
                    if !dl.status().finished {
                        self.deleting.push(dl);
                    }
                }
                self.busy("正在删除…");
                let gone = pica_cli::remove_cached(&self.dir, &id);
                // The download stopped here was holding up the queue, or the queue waited for
                // the space this frees (started either way, even if the delete failed).
                self.start_queued();
                gone?;
                outln!("deleted cache {id}");
                self.refresh_cached();
                Ok(Flow::Redraw(true))
            }
            Act::Net(i) => {
                let key = pica_cli::NET_ITEMS.get(i).ok_or("没有这个网络设置")?.0;
                let n = pica_cli::cycle_net(&self.dir, key)?;
                outln!("setting {key}={}", pica_cli::net_value(&n, key));
                // New requests use it (a download under way keeps what it started with).
                self.api = pica_cli::client(&self.dir, false)?;
                self.fetch = Arc::new(Images(pica_cli::client(&self.dir, false)?));
                Ok(Flow::Redraw(false))
            }
            Act::Toggle(i) => {
                // Applied whether or not it is saved (a full Kindle): the page and the reader
                // agree, and the choice lasts until the app quits.
                let saved = self.settings.cycle(i);
                self.settings.apply(&mut self.o);
                outln!("setting {}={}", ITEMS[i].key, self.settings.value(ITEMS[i].key));
                if let Err(e) = saved {
                    elog!("settings not saved: {e}");
                    if !std::mem::replace(&mut self.settings_unsaved_said, true) {
                        return Err(format!(
                            "设置已生效，但没能保存（Kindle 空间满了？），下次打开会恢复原样。\n\n{e}"
                        ));
                    }
                }
                Ok(Flow::Redraw(false))
            }
        }
    }

    fn top_comic(&self) -> Result<&Comic, String> {
        match self.stack.last() {
            Some(View::Comic(v)) => Ok(&v.comic),
            _ => Err("没有打开漫画".into()),
        }
    }

    /// downloads.tsv brought up to date (only written when the downloads changed).
    fn save_downloads(&mut self) {
        let running = self.dl.as_ref().map(|d| (d.id.as_str(), d.orders.as_slice()));
        let list: Vec<(&str, &[u64])> =
            running.into_iter().chain(self.dl_queue.iter().map(|(id, o)| (id.as_str(), o.as_slice()))).collect();
        let text = pica_cli::downloads_text(&list);
        if self.dl_saved.as_deref() != Some(text.as_str()) {
            pica_cli::save_downloads(&self.dir, &text);
            self.dl_saved = Some(text);
        }
    }

    /// Downloads left under way last time (an exit or a crash in the middle): on again, without
    /// the chapters already here. downloads.tsv is rewritten either way (a stale one would bring
    /// back a comic deleted since).
    fn resume_downloads(&mut self) {
        for (id, todo) in pica_cli::load_downloads(&self.dir) {
            outln!("download {id} resumed ({} chapters left)", todo.len());
            self.dl_queue.push_back((id, todo));
        }
        self.start_queued();
        self.save_downloads();
    }

    /// Downloads deleted while still writing that have ended since: their comic's folder goes
    /// again (what they wrote after the delete), unless the comic is being downloaded again or
    /// is open.
    fn finish_deletes(&mut self) -> Result<(), String> {
        if self.deleting.iter().all(|d| !d.status().finished) {
            return Ok(());
        }
        let (ended, left): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.deleting).into_iter().partition(|d| d.status().finished);
        self.deleting = left;
        for d in ended {
            let again = self.dl.as_ref().is_some_and(|x| x.id == d.id)
                || self.dl_queue.iter().any(|q| q.0 == d.id)
                || pica_cli::is_kept(&self.dir, &d.id)
                || self.stack.iter().any(|v| matches!(v, View::Comic(c) if c.comic.id == d.id));
            if again || !self.dir.join("cache").join(&d.id).exists() {
                continue;
            }
            match pica_cli::remove_cached(&self.dir, &d.id) {
                Ok(()) => outln!("deleted cache {} again (written after the delete)", d.id),
                Err(e) => elog!("{e}"),
            }
        }
        if matches!(self.stack.last(), Some(View::List(l)) if matches!(l.src, Source::Cached)) {
            self.refresh_cached();
            self.render();
            return self.present(false);
        }
        Ok(())
    }

    /// Start the first queued download that starts (none while one runs).
    fn start_queued(&mut self) {
        self.held = None;
        if start_next(&self.dir, &mut self.dl, &mut self.dl_queue, &self.wifi) {
            (self.dl_seen, self.dl_at) = (None, Instant::now());
        }
    }

    /// The downloads, handed to the reader (which moves the queue on while it is open: see
    /// ReaderDownloads); given back with `put_downloads`.
    fn take_downloads(&mut self) -> ReaderDownloads {
        ReaderDownloads {
            dir: self.dir.clone(),
            cell: RefCell::new((self.dl.take(), std::mem::take(&mut self.dl_queue))),
            ended: RefCell::new(Vec::new()),
            wifi: self.wifi.clone(),
            held: std::cell::Cell::new(self.held),
        }
    }

    /// The downloads back from the reader. One that ran out of space meanwhile says so (as
    /// update_download would have), on top of the screen the reader returns to.
    fn put_downloads(&mut self, r: ReaderDownloads) {
        self.held = r.held.get();
        let (dl, q) = r.cell.into_inner();
        (self.dl, self.dl_queue) = (dl, q);
        (self.dl_seen, self.dl_at) = (None, Instant::now());
        for (_, st) in r.ended.into_inner() {
            if st.low_space || st.no_write {
                self.low_space = Some(st.eps_done);
                self.no_write = st.no_write;
            }
            if st.logged_out {
                self.logged_out = true;
            }
        }
    }

    /// Show how the background download is going: the comic screen's button in place every few
    /// seconds, the whole screen (chapter marks) when it ends. Downloads waiting for Wi-Fi go on
    /// once it is back.
    fn update_download(&mut self) -> Result<(), String> {
        if self.dl.is_none() && self.held == Some(Hold::Wifi) && !self.dl_queue.is_empty() && !(self.wifi.down)() {
            outln!("Wi-Fi back: downloads go on");
            self.start_queued();
        }
        let Some(dl) = &self.dl else { return Ok(()) };
        let st = dl.status();
        if self.dl_seen.as_ref() == Some(&st) || (!st.finished && self.dl_at.elapsed() < Duration::from_secs(3)) {
            return Ok(());
        }
        let id = dl.id.clone();
        self.dl_at = Instant::now();
        self.dl_seen = Some(st.clone());
        outln!(
            "download {id} {}/{} chapters, {} failed, {} pages{}",
            st.eps_done,
            st.eps_total,
            st.eps_failed,
            st.pages,
            if st.finished { ", done" } else { "" }
        );
        if st.finished && st.logged_out {
            if let Some(d) = self.dl.take() {
                requeue(&self.dir, &d, &mut self.dl_queue, "a login");
            }
            self.held = Some(Hold::Login);
            self.say_logged_out();
            self.render();
            return self.present(false);
        }
        if st.finished {
            if let Some(h) = Hold::of(&st) {
                // The ones waiting would stop at once too (or wait out the same Wi-Fi): they wait
                // (with what this one did not get) for space freed or for Wi-Fi, kept in
                // downloads.tsv.
                if let Some(d) = self.dl.take() {
                    requeue(&self.dir, &d, &mut self.dl_queue, h.what());
                }
                self.held = Some(h);
            } else {
                self.dl = None;
                self.start_queued();
            }
        }
        // 已下载 on screen: a comic done (and the next one started) changes it.
        let cached = st.finished && matches!(self.stack.last(), Some(View::List(l)) if matches!(l.src, Source::Cached));
        if cached {
            self.refresh_cached();
            outln!("cached list refreshed");
        }
        // Out of space: said whatever is on screen (the download stopped for it).
        if st.finished && (st.low_space || st.no_write) {
            self.low_space = Some(st.eps_done);
            self.no_write = st.no_write;
            self.say_low_space();
        }
        if cached || (st.finished && (st.low_space || st.no_write)) {
            self.render();
            return self.present(false);
        }
        // The home screen's last line says how far it is (only that line goes up).
        if matches!(self.stack.last(), Some(View::Home)) {
            self.render();
            return self.present(false);
        }
        let on_top = matches!(self.stack.last(), Some(View::Comic(v)) if v.comic.id == id);
        if !on_top {
            return Ok(());
        }
        if st.finished {
            let (done, part) = (pica_cli::complete_eps(&self.dir, &id), pica_cli::part_eps(&self.dir, &id));
            if let Some(View::Comic(v)) = self.stack.last_mut() {
                (v.done, v.part) = (done, part);
            }
            self.render();
            return self.present(false);
        }
        self.render();
        match self.dl_rect {
            Some(r) => self.push(r, "GC16"),
            None => Ok(()),
        }
    }

    /// Next/previous screen of the current list, categories or chapters.
    fn turn(&mut self, fwd: bool) -> Result<(), String> {
        let (rows, cats, eps) = (self.rows_per_screen(), self.cats_per_screen(), self.eps_per_screen());
        let step = |s: usize, n: usize| if fwd { (s + 1).min(n.saturating_sub(1)) } else { s.saturating_sub(1) };
        // Comments: the next screen starts where this one ended (the server's next page first,
        // when this one ran out).
        if let Some(View::Comments(v)) = self.stack.last() {
            if !fwd {
                if let Some(View::Comments(v)) = self.stack.last_mut() {
                    v.screen = v.screen.saturating_sub(1);
                }
                return Ok(());
            }
            if v.end >= v.items.len() && v.page < v.pages {
                let (id, page, replies) = (v.id.clone(), v.page + 1, v.replies);
                self.busy("正在加载评论…");
                let api = self.api()?;
                let got = if replies { api.replies(&id, page) } else { api.comments(&id, page) }.map_err(err)?;
                if let Some(View::Comments(v)) = self.stack.last_mut() {
                    // (The pinned ones came with the first page.)
                    let seen: HashSet<String> = v.items.iter().map(|c| c.id.clone()).collect();
                    let before = v.items.len();
                    v.items.extend(got.items.into_iter().filter(|c| c.id.is_empty() || !seen.contains(&c.id)));
                    (v.page, v.pages) = (got.page.max(page), got.pages.max(page));
                    outln!("comments {id} page {page}/{} ({} more)", v.pages, v.items.len() - before);
                }
            }
            if let Some(View::Comments(v)) = self.stack.last_mut() {
                if v.end < v.items.len() && v.end > v.starts[v.screen] {
                    v.starts.truncate(v.screen + 1);
                    v.starts.push(v.end);
                    v.screen += 1;
                }
            }
            return Ok(());
        }
        // Comics taken out of the list since: the ones that moved up onto the pages fetched
        // already are fetched again first (from the last page back, up to 5 pages).
        let refetch = match self.stack.last() {
            Some(View::List(l)) if fwd && l.dropped > 0 && (l.screen + 2) * rows > l.items.len() => {
                Some((l.src.clone(), l.server_page, l.sort, l.dropped))
            }
            _ => None,
        };
        if let Some((src, last, sort, dropped)) = refetch {
            self.busy("正在加载…");
            let mut found = 0;
            for page in (1..=last).rev().take(5) {
                let (got, _) = self.fetch_list(&src, page, sort)?;
                if let Some(View::List(l)) = self.stack.last_mut() {
                    let before = l.items.len();
                    let seen: HashSet<String> = l.items.iter().map(|c| c.id.clone()).collect();
                    l.items.extend(got.comics.into_iter().filter(|c| !seen.contains(&c.id)));
                    found += l.items.len() - before;
                }
                if found >= dropped {
                    break;
                }
            }
            if let Some(View::List(l)) = self.stack.last_mut() {
                l.dropped = 0;
            }
        }
        // A server-paged list may need its next page first; or the one after, when 屏蔽分类 hid
        // a whole page (up to 5 pages a tap, so the tap always shows something new if it can).
        for k in 0..5 {
            let more = match self.stack.last() {
                Some(View::List(l))
                    if fwd && (l.screen + 2) * rows > l.items.len() && l.server_page < l.server_pages =>
                {
                    Some((l.src.clone(), l.server_page + 1, l.sort))
                }
                _ => None,
            };
            let Some((src, page, sort)) = more else { break };
            if k == 0 {
                self.busy("正在加载…");
            }
            let (got, hidden) = self.fetch_list(&src, page, sort)?;
            if let Some(View::List(l)) = self.stack.last_mut() {
                l.take_page(got, hidden, page);
            }
        }
        match self.stack.last_mut() {
            Some(View::List(l)) => {
                l.confirm = None;
                l.screen = step(l.screen, l.total.max(l.items.len()).div_ceil(rows).min(l.items.len().div_ceil(rows)));
            }
            Some(View::Cats { names, screen, block }) => {
                *screen = step(*screen, (names.len() + usize::from(!*block)).div_ceil(cats))
            }
            Some(View::Comic(v)) => v.screen = step(v.screen, v.eps.len().div_ceil(eps)),
            _ => {}
        }
        Ok(())
    }

    /// Read from chapter `order` of the comic on top; at the end of a chapter go on to the next.
    fn read(&mut self, order: u64) -> Result<Flow, String> {
        let (comic, orders, labels) = match self.stack.last() {
            Some(View::Comic(v)) => (
                v.comic.clone(),
                v.eps.iter().map(|e| e.order).collect::<Vec<_>>(),
                v.eps.iter().map(ep_label).collect::<Vec<_>>(),
            ),
            _ => return Err("没有打开漫画".into()),
        };
        let (Some(mut d), Some(mut t)) = (self.d.take(), self.t.take()) else {
            return Err("没有屏幕（shot 模式不能阅读）".into());
        };
        let r = self.read_loop(&mut d, &mut t, &comic, &orders, &labels, order);
        self.sync_invert();
        self.d = Some(d);
        self.t = Some(t);
        self.shown = None;
        self.after_reading();
        r
    }

    /// Back from the reader: the comic screen brought up to date, then what the downloads had
    /// to say meanwhile on top of it.
    fn after_reading(&mut self) {
        if let Some(View::Comic(mut v)) = self.stack.pop() {
            self.focus_last(&mut v);
            // Chapters read in full (or downloaded meanwhile) are here now.
            v.done = pica_cli::complete_eps(&self.dir, &v.comic.id);
            v.part = pica_cli::part_eps(&self.dir, &v.comic.id);
            self.stack.push(View::Comic(v));
        }
        self.say_low_space();
        if std::mem::take(&mut self.logged_out) {
            self.say_logged_out();
        }
    }

    /// Downloads stopped for an expired login: the login hint, once (a new login goes on).
    fn say_logged_out(&mut self) {
        if !matches!(self.stack.last(), Some(View::Message(m)) if m.ends_with(LOGIN_HINT)) {
            self.stack.push(View::Message(format!("下载停了：{}", LOGIN_HINT)));
        }
    }

    /// The message update_download gives when a download runs out of space, for one that did
    /// while the reader was open.
    fn say_low_space(&mut self) {
        if let Some(n) = self.low_space.take() {
            if std::mem::take(&mut self.no_write) {
                let msg = format!("Kindle 的存储现在写不进去（可能接着电脑，或者出了错），下载停了（已下完 {n} 话）。\n\n没下完的会在下次打开时接着下。");
                self.stack.push(View::Message(msg));
                return;
            }
            let msg = format!("Kindle 剩余空间不到 {}，下载停了（已下完 {n} 话）。\n\n可以在主页“已下载”里删掉不看的漫画，没下完的会接着下（下次打开时也会）。", pica_cli::human_bytes(pica_cli::MIN_FREE));
            self.stack.push(View::Message(msg));
        }
    }

    fn read_loop(
        &mut self,
        d: &mut Display,
        t: &mut TouchDevice,
        comic: &Comic,
        orders: &[u64],
        labels: &[String],
        mut order: u64,
    ) -> Result<Flow, String> {
        let id = &comic.id;
        let mut from_start = false;
        // Pages made ahead before (with settings that may have changed since) are dropped.
        let mut gen = crate::warm_reset();
        // 反色 switched in the reading menu: kept, and for the next chapter too.
        let inverted = std::cell::Cell::new(self.o.invert);
        let sdir = self.dir.clone();
        let save_invert = |on: bool| {
            inverted.set(on);
            if let Err(e) = Settings::load(&sdir).set("invert", if on { "on" } else { "off" }) {
                elog!("反色 not saved: {e}");
            }
        };
        loop {
            let r = self.draw_busy(&format!("正在打开第 {order} 话…"));
            let _ = push_rect(d, &self.canvas, r, "DU", false);
            let (title, list) = pica_cli::chapter(self.api().ok(), &self.dir, id, order)
                .map_err(|e| chapter_error(e, self.api.logged_in()))?;
            if list.is_empty() {
                return Err(format!("第 {order} 话没有图片"));
            }
            pica_cli::touch_chapter(&self.dir, id, order);
            self.o.invert = inverted.get();
            let mut o = self.o.clone();
            o.crops = Some(crate::steady::beside(Path::new(&self.state)));
            o.files = vec![format!("pica:{id}:{order}")];
            o.pages = pica_cli::remote_pages(&self.dir, id, order, &list, self.fetch.clone());
            o.from_start = from_start;
            let key = format!("pica:{id}");
            if let Some(ltr) = self.book_dirs.get(&self.dir, &key) {
                o.ltr = ltr;
            }
            let bm = crate::Bookmark::new(&o, Some(self.state.as_str()));
            // Once this chapter is in, the next one's list and first pages.
            let next = orders.iter().filter(|&&n| n > order).min().copied();
            let (dir, idc, fetch) = (self.dir.clone(), id.clone(), self.fetch.clone());
            let (dw, dh, oc) = (d.w(), d.h(), o.clone());
            let stop = pica_cli::background_then(&o.pages, bm.position(&o).map_or(0, |p| p.0), 2, move |stop| {
                if let Some(n) = next {
                    // Its first page made ready too, so turning into it needs no decoding.
                    if let Some(first) = pica_cli::prefetch_chapter(&dir, &idc, n, 3, fetch, stop) {
                        if !stop.load(Ordering::Relaxed) {
                            crate::warm(&first, dw, dh, &oc, gen);
                        }
                    }
                }
            });
            // Not worth refusing the chapter over: a full Kindle still reads what is cached.
            if let Err(e) = pica_cli::last_ep_store(&self.dir, id).save(order as usize, 0, &title) {
                elog!("last chapter not saved: {e}");
            }
            self.add_recent(comic, orders.len());
            outln!("reading {id} chapter {order} ({} pages)", o.pages.len());
            let parts = self.chapter_parts(id, orders);
            let dls = self.take_downloads();
            let busy = || dls.busy();
            let time_file = self.dir.join(crate::readtime::FILE);
            let ctx = crate::ReadCtx {
                on_invert: Some(&save_invert),
                busy: &busy,
                stop_at_end: true,
                title: &format!(
                    "{} · {}",
                    if title.trim().is_empty() { format!("第 {order} 话") } else { title.trim().to_string() },
                    comic.title
                ),
                chapters: labels,
                current: orders.iter().position(|&n| n == order).unwrap_or(0),
                flip_dir: true,
                parts: &parts,
                time_file: Some(&time_file),
                back_to: None,
                left: None,
                open_note: None,
                end_note: orders.iter().all(|&n| n <= order).then_some(if comic.finished {
                    "读完了：这是最后一话。再往后翻一页回到漫画。"
                } else {
                    "这是目前最后一话。再往后翻一页回到漫画。"
                }),
            };
            let out = crate::flip_loop(d, t, &o, &bm, &ctx);
            self.put_downloads(dls);
            stop.store(true, Ordering::Relaxed);
            match out? {
                Outcome::Quit => return Ok(Flow::Redraw(true)),
                Outcome::Idle => return Ok(Flow::Exit),
                // (Not offered here yet: the same chapter again, where it was.)
                Outcome::Return => from_start = false,
                // The other way round, for this comic; the same chapter again where it was.
                Outcome::Direction => {
                    self.book_dirs.set(&self.dir, &key, !o.ltr);
                    outln!("direction {} for {key}", if o.ltr { "rtl" } else { "ltr" });
                    gen = crate::warm_reset();
                    from_start = false;
                }
                Outcome::End | Outcome::Chapter(true) => match orders.iter().filter(|&&n| n > order).min() {
                    Some(&n) => {
                        order = n;
                        from_start = true;
                    }
                    None => return Ok(Flow::Redraw(true)),
                },
                Outcome::Chapter(false) => match orders.iter().filter(|&&n| n < order).max() {
                    Some(&n) => {
                        order = n;
                        from_start = true;
                    }
                    None => return Ok(Flow::Redraw(true)),
                },
                // Picked from the list: where it was left, like opening it from the comic screen.
                Outcome::Goto(i) => match orders.get(i) {
                    Some(&n) => {
                        order = n;
                        from_start = false;
                    }
                    None => return Ok(Flow::Redraw(true)),
                },
            }
        }
    }

    // ------------------------------------------------------------------ main loop

    /// How long the event loop sleeps for a tap, `quiet` into an idle timeout of `idle`. Short
    /// waits only while covers or the profile are on their way; a download is looked at every
    /// second; otherwise it sleeps until a tap, a signal or the idle timeout.
    fn idle_wait(&self, idle: Duration, quiet: Duration) -> Duration {
        if self.profile_rx.is_some() || self.updates_rx.is_some() || self.covers.busy() {
            Duration::from_millis(100)
        } else if self.dl.is_some() || !self.deleting.is_empty() {
            Duration::from_secs(1)
        } else if self.held == Some(Hold::Wifi) {
            // Downloads waiting for Wi-Fi: looked at now and then (the idle timeout still
            // counts; they go on at the next start).
            Duration::from_secs(5).min(idle.saturating_sub(quiet))
        } else {
            idle.saturating_sub(quiet)
        }
    }

    /// The event loop (the first screen is up).
    fn run(&mut self) -> Result<(), String> {
        // The cover thumbnails on disk kept within bounds, and the pages read online (not
        // downloaded) and the CB7 pages extracted within the limit chosen in 设置; in the
        // background (it reads them all),
        // and only here: not for `pica shot` or the tests.
        let dir = self.dir.clone();
        std::thread::spawn(move || {
            let (n, freed) =
                pica_cli::trim_dir(&dir.join("cache").join("covers"), pica_cli::COVERS_MAX, pica_cli::COVERS_TO);
            if n > 0 {
                outln!("covers trimmed: {n} files, {}", pica_cli::human_bytes(freed));
            }
            let (n, freed) = pica_cli::trim_reading_cache(&dir, pica_cli::CACHE_LIMITS[pica_cli::cache_limit(&dir)].2);
            if n > 0 {
                outln!("reading cache trimmed: {n} chapters, {}", pica_cli::human_bytes(freed));
            }
            // CB7 pages extracted (src/sevenz.rs): books gone or replaced, and past the same limit.
            let max = pica_cli::CACHE_LIMITS[pica_cli::cache_limit(&dir)].2;
            let (n, freed) = crate::sevenz::sweep(&crate::sevenz::root_in(&dir), max);
            if n > 0 {
                outln!("7z pages cleaned: {n} books, {}", pica_cli::human_bytes(freed));
            }
        });
        self.resume_downloads();
        // 追更 looked at once in the background, for the count on 追更 at home.
        if self.api.logged_in() && !pica::wifi_down() {
            let (tx, rx) = mpsc::channel();
            let (c, recent) = (pica_cli::client(&self.dir, false), self.recent());
            std::thread::spawn(move || {
                if let Ok(up) = c.and_then(|c| find_updates(&c, &recent)) {
                    let _ = tx.send(up);
                }
            });
            self.updates_rx = Some(rx);
        }
        let idle = Duration::from_secs(self.o.secs.max(60));
        let mut last_input = Instant::now();
        let mut down: Option<(usize, usize, Duration)> = None;
        // The idle timeout counts from the later of the last tap and the end of a download (a
        // long one would otherwise be cut off with the app).
        let mut awake_at = Instant::now();
        loop {
            if self.dl.is_some() {
                awake_at = Instant::now();
                crate::note_activity();
            }
            let quiet = last_input.elapsed().min(awake_at.elapsed());
            if quiet >= idle {
                outln!("idle timeout ({}s)", idle.as_secs());
                return Ok(());
            }
            let wait = self.idle_wait(idle, quiet);
            let evs = self.t.as_mut().ok_or("no touch")?.poll(wait).map_err(|e| e.to_string())?;
            if crate::REDRAW.swap(false, Ordering::Relaxed) {
                outln!("redraw (SIGUSR1)");
                self.render();
                self.shown = None;
                self.present(true)?;
            }
            let profile = match self.profile_rx.as_ref().map(|rx| rx.try_recv()) {
                Some(Ok(u)) => Some(u),
                // Failed (the sender is gone): stop waiting for it.
                Some(Err(mpsc::TryRecvError::Disconnected)) => {
                    self.profile_rx = None;
                    None
                }
                _ => None,
            };
            if let Some((u, p)) = profile {
                self.profile_rx = None;
                (self.user, self.punched) = (Some(u), p);
                if matches!(self.stack.last(), Some(View::Home)) {
                    self.render();
                    self.present(false)?;
                }
            }
            match self.updates_rx.as_ref().map(|rx| rx.try_recv()) {
                Some(Ok(up)) => {
                    self.updates_rx = None;
                    self.got_updates(&up);
                    if matches!(self.stack.last(), Some(View::Home)) {
                        self.render();
                        self.present(false)?;
                    }
                }
                Some(Err(mpsc::TryRecvError::Disconnected)) => self.updates_rx = None,
                _ => {}
            }
            self.update_covers()?;
            self.update_download()?;
            self.finish_deletes()?;
            self.save_downloads();
            for ev in evs {
                let (mx, my) = match (self.t.as_ref(), self.d.as_ref()) {
                    (Some(t), Some(d)) => crate::map_touch(t, d, &ev),
                    _ => continue,
                };
                match ev.phase {
                    Phase::Down => {
                        down = Some((mx, my, ev.ts));
                        continue;
                    }
                    Phase::Move => continue,
                    Phase::Up => {}
                }
                let Some((x0, y0, t0)) = down.take() else { continue };
                let held = ev.ts.saturating_sub(t0) >= Duration::from_millis(500);
                let (dx, dy) = (mx as i64 - x0 as i64, my as i64 - y0 as i64);
                let swipe = dx.abs() > (self.w() / 8) as i64 && dx.abs() > 2 * dy.abs();
                let hit = if swipe {
                    // Swipe left = next screen, like turning a page.
                    let a = if dx < 0 { Act::Next } else { Act::Prev };
                    self.hits.iter().any(|(_, h)| *h == a).then_some((None, a))
                } else {
                    self.hits
                        .iter()
                        .find(|(r, _)| r.contains(mx, my) && r.contains(x0, y0))
                        .map(|(r, a)| (Some(*r), a.clone()))
                };
                let Some((rect, a)) = hit else { continue };
                // A long press on a chapter: download it (a tap reads it).
                let a = match a {
                    Act::Read(order) if held && matches!(self.stack.last(), Some(View::Comic(v)) if !v.offline) => {
                        Act::DownloadEp(order)
                    }
                    a if held => self.long_press(a, (x0, y0)),
                    a => a,
                };
                if !crate::accept_tap(&mut last_input) {
                    continue;
                }
                match (&a, self.stack.last()) {
                    (Act::Key(_), Some(View::Login(_))) => outln!("tap Key"),
                    _ => outln!("tap {a:?}"),
                }
                if let Some(r) = rect {
                    self.highlight(r)?;
                }
                let flow = self.act(a).unwrap_or_else(|e| {
                    elog!("error: {e}");
                    self.stack.push(View::Message(crate::explain(e)));
                    Flow::Redraw(true)
                });
                match flow {
                    Flow::Exit => {
                        self.save_downloads();
                        return Ok(());
                    }
                    Flow::Redraw(flash) => {
                        self.render();
                        self.present(flash)?;
                    }
                    Flow::Partial(r) => {
                        self.render();
                        self.announce();
                        // The tapped key (inverted by highlight), then the changed part.
                        if let Some(k) = rect {
                            self.push(k, "DU")?;
                        }
                        self.push(r, "GC16")?;
                    }
                }
                last_input = Instant::now();
                // The screen changed: the rest of this batch was aimed at the old one.
                break;
            }
        }
    }
}

/// One comic per line, as recent.tsv and the saved lists keep them: id, title, author, cover URL,
/// chapters, pages, finished (0/1), likes.
fn comic_tsv(c: &Comic) -> String {
    let clean = |s: &str| s.replace(['\t', '\n'], " ");
    // (Categories last, comma-separated: 屏蔽分类 applies to lists read back offline too.)
    let cats = c.categories.iter().map(|k| clean(k).replace(',', " ")).collect::<Vec<_>>().join(",");
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{cats}\n",
        c.id,
        clean(&c.title),
        clean(&c.author),
        c.thumb,
        c.eps,
        c.pages,
        c.finished as u8,
        c.likes
    )
}

/// The non-empty lines of a small list file (blocked categories, searches, categories), trimmed.
/// A line with a damaged byte (a flash or FAT error) is left out; the others stay.
fn word_lines(path: &Path) -> Vec<String> {
    crate::atomic::read_text(path)
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.contains('\u{FFFD}'))
        .map(String::from)
        .collect()
}

/// The comics of `comic_tsv` lines (older files have only the first four or five fields).
/// What 继续阅读 does with what was read last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Go {
    /// Goes on with it, where it was left.
    Here,
    /// It was read to its end: goes on with the next one (book, chapter), from its start.
    Next,
    /// It was read to its end and nothing after it is known here (the last book of its folder,
    /// the last chapter there is): opens its folder or the comic's page instead.
    Done,
    /// The comic's last chapter was read to its end, and 追更 found more chapters than are saved
    /// here: opens the comic, which goes on with the new one.
    New,
}

fn comics_from_tsv(text: &str) -> Vec<Comic> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            let num = |i: usize| f.get(i).and_then(|n| n.parse().ok()).unwrap_or(0);
            let id_ok = f[0].len() == 24 && f[0].bytes().all(|b| b.is_ascii_hexdigit());
            (f.len() >= 4 && id_ok).then(|| Comic {
                id: f[0].into(),
                title: f[1].into(),
                author: f[2].into(),
                thumb: f[3].into(),
                eps: pica::eps_count(num(4)),
                pages: num(5),
                finished: f.get(6) == Some(&"1"),
                likes: num(7),
                categories: f
                    .get(8)
                    .map(|c| c.split(',').filter(|k| !k.is_empty()).map(String::from).collect())
                    .unwrap_or_default(),
                ..Comic::default()
            })
        })
        .collect()
}

/// The chapter to go on with: the one last read while it is still listed, else the last one
/// listed before it (a chapter taken down moves the later ones up, so the one read last may now
/// have a smaller number or none), else the first; with whether it goes on (继续阅读) or starts
/// (开始阅读).
fn resume_ep(eps: &[Ep], last: Option<u64>) -> Option<(&Ep, bool)> {
    let Some(last) = last else { return eps.first().map(|e| (e, false)) };
    eps.iter()
        .find(|e| e.order == last)
        .or_else(|| eps.iter().filter(|e| e.order < last).max_by_key(|e| e.order))
        .map(|e| (e, true))
        .or_else(|| eps.first().map(|e| (e, false)))
}

/// How much of a book or chapter of `pages` pages left on page `at` (0-based) was read: 1.0
/// when finished (`progress::finished`); None with the page count not known.
fn part_read(at: usize, pages: usize) -> Option<f32> {
    match pages {
        0 => None,
        _ if crate::progress::finished(at, pages) => Some(1.0),
        _ => Some((at + 1) as f32 / pages as f32),
    }
}

/// The chapters of comic `id` as saved when its details were last fetched.
fn saved_eps(dir: &Path, id: &str) -> Vec<Ep> {
    crate::atomic::read_text(&dir.join("cache").join(id).join("eps.tsv"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('\t').and_then(|(o, t)| Some(Ep { order: o.parse().ok()?, title: t.into() })))
        .collect()
}

/// "12.3 MB", "850 KB".
fn size_text(n: u64) -> String {
    match n {
        n if n >= 1 << 30 => format!("{:.1} GB", n as f64 / (1u64 << 30) as f64),
        n if n >= 1 << 20 => format!("{:.1} MB", n as f64 / (1u64 << 20) as f64),
        n => format!("{} KB", n.div_ceil(1024)),
    }
}

fn ep_label(e: &Ep) -> String {
    let t = e.title.trim();
    if t.is_empty() {
        format!("第 {} 话", e.order)
    } else {
        t.to_string()
    }
}

/// `kpw6 pica ui [reader options]`: run under kpw6-run.sh (it takes the screen over).
pub fn run(dir: &Path, args: &[String]) -> Result<(), String> {
    crate::install_redraw_handler();
    let t0 = Instant::now();
    let mut o = crate::parse(args)?;
    if !args.iter().any(|a| a == "--secs") {
        o.secs = 900;
    }
    let d = Display::open(false)?;
    let t = crate::open_touch(&o)?;
    let t1 = t0.elapsed();
    let mut app = App::new(dir, Some(d), Some(t), o)?;
    let t2 = t0.elapsed();
    app.render();
    let t3 = t0.elapsed();
    app.present(true)?;
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    outln!(
        "start: devices {:.0} ms, app {:.0} ms, drawn {:.0} ms, on screen {:.0} ms",
        ms(t1),
        ms(t2 - t1),
        ms(t3 - t2),
        ms(t0.elapsed() - t3)
    );
    app.run()
}

/// `kpw6 pica shot VIEW OUT.png [--no-covers]`.
pub fn shot(dir: &Path, args: &[String]) -> Result<(), String> {
    let (Some(view), Some(out)) = (args.first(), args.get(1)) else {
        return Err("用法：kpw6 pica shot home|fav|rank|cats|cat:名称|recent|all|comic:ID|shelf[:子文件夹]|cached|search|settings|calib|msg 输出.png [--no-covers] [--next N]".into());
    };
    let mut app = App::new(dir, None, None, crate::parse(&[])?)?;
    app.no_covers = args.iter().any(|a| a == "--no-covers");
    if let Some(rx) = app.profile_rx.take() {
        if let Ok((u, p)) = rx.recv_timeout(Duration::from_secs(20)) {
            (app.user, app.punched) = (Some(u), p);
        }
    }
    let a = match view.as_str() {
        "home" => None,
        "fav" => Some(Act::Fav),
        "rank" => Some(Act::Rank("H24")),
        "knights" => Some(Act::Knights),
        "updates" => Some(Act::Updates),
        "cats" => Some(Act::Cats),
        "recent" => Some(Act::Recent),
        "all" => Some(Act::All),
        "settings" => Some(Act::Settings),
        "cached" => Some(Act::Cached),
        "search" => Some(Act::Search),
        "shelf-search" => Some(Act::ShelfSearch),
        "calib" => {
            app.stack.push(View::Settings);
            Some(Act::Calib)
        }
        "msg" => {
            app.stack.push(View::Message(LOGIN_HINT.into()));
            None
        }
        "login" => Some(Act::Login),
        v => {
            if let Some(name) = v.strip_prefix("cat:") {
                Some(Act::Cat(name.into()))
            } else if let Some(id) = v.strip_prefix("comic:") {
                app.open_comic(id).map_err(|e| e.to_string())?;
                None
            } else if v == "shelf" {
                Some(Act::Shelf)
            } else if let Some(sub) = v.strip_prefix("shelf:") {
                app.open_shelf(&shelf::root().join(sub), sub)?;
                None
            } else {
                return Err(format!("不认识的画面 {v}"));
            }
        }
    };
    if let Some(a) = a {
        if let Err(e) = app.act(a) {
            app.stack.push(View::Message(e));
        }
    }
    let next: usize = args.iter().position(|a| a == "--next").and_then(|i| args.get(i + 1)?.parse().ok()).unwrap_or(0);
    for _ in 0..next {
        app.turn(true)?;
    }
    app.render();
    let until = Instant::now() + Duration::from_secs(30);
    while app.covers.busy() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
        app.update_covers()?;
    }
    app.update_covers()?;
    ui::write_png(&app.canvas, out)?;
    outln!("{out}: {} 个可点区域", app.hits.len());
    for (r, a) in &app.hits {
        outln!("  {a:?} @ {},{} {}x{}", r.x, r.y, r.w, r.h);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_renamed_keeps_the_direction_picked_for_it() {
        let d = std::env::temp_dir().join(format!("kpw6-dir-moved-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let (app, root) = (d.join("app"), d.join("comics"));
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(root.join("Tintin")).unwrap();
        std::fs::create_dir_all(root.join("Other")).unwrap();
        let state = app.join("progress.txt");
        let zip = |tag: u8| {
            let pages: Vec<(String, Vec<u8>)> = (1..=3).map(|i| (format!("p{i}.jpg"), vec![tag, i])).collect();
            let entries: Vec<(&str, &[u8], bool)> =
                pages.iter().map(|(n, b)| (n.as_str(), b.as_slice(), false)).collect();
            crate::book::tests::zip(&entries)
        };
        std::fs::write(root.join("Tintin/1.cbz"), zip(1)).unwrap();
        std::fs::write(root.join("Tintin/2.cbz"), zip(2)).unwrap();
        let ltr = |dirs: &mut settings::BookDirs, p: &Path, save: bool| {
            let arg = p.to_string_lossy().into_owned();
            let pages = book::open(std::slice::from_ref(&arg)).unwrap();
            let got = local_ltr(dirs, &app, &state, p, &arg, &pages);
            if save {
                crate::progress::Progress::new(&state, &[arg])
                    .with_id(book::identity(&pages))
                    .save(1, 0, &pages[1].name())
                    .unwrap();
            }
            got
        };
        // Read both, left to right picked for the folder.
        let mut dirs = settings::BookDirs::default();
        assert_eq!(ltr(&mut dirs, &root.join("Tintin/1.cbz"), true), None);
        dirs.set(&app, &local_dir_key(&root.join("Tintin/1.cbz")), true);
        assert_eq!(ltr(&mut dirs, &root.join("Tintin/2.cbz"), true), Some(true));
        // The folder renamed, in a new session: its books still read left to right, and so does
        // one of them never read before, once the folder's pick has been carried over.
        std::fs::rename(root.join("Tintin"), root.join("丁丁历险记")).unwrap();
        std::fs::write(root.join("丁丁历险记/3.cbz"), zip(3)).unwrap();
        let mut dirs = settings::BookDirs::default();
        assert_eq!(ltr(&mut dirs, &root.join("丁丁历险记/3.cbz"), false), None);
        assert_eq!(ltr(&mut dirs, &root.join("丁丁历险记/2.cbz"), true), Some(true));
        let mut dirs = settings::BookDirs::default();
        assert_eq!(ltr(&mut dirs, &root.join("丁丁历险记/3.cbz"), false), Some(true));
        // A book taken out of a folder that is still there reads as its new folder does.
        assert_eq!(ltr(&mut dirs, &root.join("丁丁历险记/1.cbz"), true), Some(true));
        std::fs::rename(root.join("丁丁历险记/1.cbz"), root.join("Other/1.cbz")).unwrap();
        assert_eq!(ltr(&mut dirs, &root.join("Other/1.cbz"), false), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn comic(i: usize) -> Comic {
        Comic {
            id: format!("{i:024x}"),
            title: format!("第{i}本 很长很长的标题 with some Latin words 和日本語のタイトルも入っています {i}"),
            author: "作者".into(),
            eps: 3,
            pages: 60,
            finished: i.is_multiple_of(2),
            likes: 10 * i as u64,
            categories: vec!["長篇".into(), "全彩".into()],
            tags: vec!["标签一".into(), "標籤二".into()],
            fav: Some(i % 2 == 1),
            thumb: String::new(),
            uploader: Default::default(),
        }
    }

    /// Signing in on the screen, against a local fake server: every printable character can be
    /// typed, a wrong password says so and keeps nothing, the right one keeps the token only and
    /// goes back to where 登录 was asked for.
    #[test]
    fn login_on_screen() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = crate::pica_cli::tests::fake();
        let dir = std::env::temp_dir().join(format!("kpw6-pica-login-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("net.conf"), format!("api={}\n", f.api)).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.render();
        check_hits(&a);
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Login), "home offers 登录");
        // From the hint a server error shows.
        a.stack.push(View::Message(LOGIN_HINT.into()));
        a.render();
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Login));
        a.act(Act::Login).unwrap();
        a.render();
        check_hits(&a);
        let typed = |a: &App| {
            a.hits.iter().filter_map(|(_, x)| if let Act::Key(c) = x { Some(*c) } else { None }).collect::<Vec<_>>()
        };
        let mut all: std::collections::HashSet<char> = typed(&a).into_iter().collect();
        all.extend(typed(&a).iter().filter(|c| c.is_ascii_lowercase()).map(|c| c.to_ascii_uppercase()));
        a.act(Act::Symbols).unwrap();
        a.render();
        check_hits(&a);
        all.extend(typed(&a));
        a.act(Act::Symbols).unwrap();
        let missing: String = (' '..='~').filter(|c| !all.contains(c)).collect();
        assert!(missing.is_empty(), "cannot type {missing:?}");
        let login = |a: &App| match a.stack.last() {
            Some(View::Login(v)) => (v.email.clone(), v.pass.clone(), v.on_pass, v.note.clone()),
            _ => panic!("not on the sign-in screen"),
        };
        for c in "me@example.com ".chars() {
            a.act(Act::Key(c)).unwrap();
        }
        a.act(Act::LoginField(true)).unwrap();
        a.act(Act::Shift).unwrap();
        a.act(Act::Key('p')).unwrap();
        a.act(Act::Key('w')).unwrap();
        assert_eq!(login(&a), ("me@example.com".into(), "Pw".into(), true, String::new()));
        a.render();
        check_hits(&a);
        a.act(Act::DoLogin).unwrap();
        let (_, pass, on_pass, note) = login(&a);
        assert!(pass.is_empty() && on_pass && note.contains("邮箱或密码不对"), "{note}");
        assert!(!dir.join("token").exists());
        a.render();
        check_hits(&a);
        a.act(Act::Key('p')).unwrap();
        a.act(Act::Key('w')).unwrap();
        // Favourites saved for offline (perhaps another account's) go with the new login.
        let saved = dir.join("cache").join("lists").join("fav.tsv");
        std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
        std::fs::write(&saved, "x\n").unwrap();
        a.act(Act::DoLogin).unwrap();
        assert!(!saved.exists());
        assert_eq!(std::fs::read_to_string(dir.join("token")).unwrap(), "TOKEN123");
        assert_eq!((a.stack.len(), a.user.as_deref()), (1, Some("tester  Lv.3")));
        assert!(a.api.logged_in());
        a.render();
        check_hits(&a);
        assert!(!a.hits.iter().any(|(_, x)| *x == Act::Login));
        // Not checked in today: 打卡 is in the header until it is done (after a long name too).
        assert_eq!(a.punched, Some(false));
        let name = a.user.replace("一个很长很长很长很长的账号名字  Lv.12".into());
        let right = a.home_right();
        assert!(right.ends_with("…  · 打卡") || right.ends_with("… · 打卡"), "{right}");
        assert!(a.fonts.width(T_META, &right) <= a.w() / 3);
        a.user = name;
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Punch));
        a.act(Act::Punch).unwrap();
        a.render();
        assert_eq!(a.punched, Some(true));
        assert!(!a.hits.iter().any(|(_, x)| *x == Act::Punch));
        // Settings: the account, and logging in as someone else (on the last tab).
        a.act(Act::Settings).unwrap();
        a.act(Act::SettingsTab(crate::settings::TABS.len() - 1)).unwrap();
        a.render();
        check_hits(&a);
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Login));
        a.act(Act::Back).unwrap();
        // Nothing else was written: the password is in no file.
        let files: Vec<_> =
            std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        for name in &files {
            let text = std::fs::read(dir.join(name)).unwrap_or_default();
            assert!(!text.windows(2).any(|w| w == b"pw"), "{name}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_changed_part_goes_up() {
        let a = Gray::new(40, 30, WHITE);
        let mut b = a.clone();
        assert_eq!(changed_box(&a, &b), None);
        b.px[5 * 40 + 7] = 0;
        assert_eq!(changed_box(&a, &b), Some(Rect::new(7, 5, 1, 1)));
        b.px[20 * 40 + 3] = 0;
        b.px[12 * 40 + 39] = 0;
        assert_eq!(changed_box(&a, &b), Some(Rect::new(3, 5, 37, 16)));
        assert_eq!(changed_box(&a, &Gray::new(40, 31, WHITE)), Some(Rect::new(0, 0, 40, 31)));
        // What is copied over is the box, nothing around it.
        let mut c = a.clone();
        copy_rect(&b, &mut c, Rect::new(3, 5, 5, 16));
        assert_eq!(changed_box(&c, &b), Some(Rect::new(39, 12, 1, 1)));
        copy_rect(&b, &mut c, Rect::new(30, 10, 50, 50));
        assert_eq!(changed_box(&c, &b), None);
    }

    #[test]
    fn a_list_that_needs_the_network_says_what_there_is_offline() {
        let net = "网络错误（试了 1 次）：picaapi.picacomic.com: Network is unreachable (os error 101)";
        let none = offline_note(net.into(), false);
        assert!(none.starts_with(net) && none.contains("不存离线副本") && none.contains("已下载"), "{none}");
        let not_yet = offline_note(net.into(), true);
        assert!(not_yet.starts_with(net) && not_yet.contains("还没有离线副本"), "{not_yet}");
        // Not a network problem: said as it is.
        assert_eq!(offline_note(LOGIN_HINT.into(), false), LOGIN_HINT);
        assert_eq!(offline_note("服务器：down".into(), true), "服务器：down");
    }

    #[test]
    fn chapter_errors_offer_login() {
        let auth = pica::Error::Auth("服务器：unauthorized".into()).to_string();
        assert_eq!(chapter_error(auth, true), LOGIN_HINT);
        let off = chapter_error("没有缓存的页面列表，需要联网".into(), false);
        assert!(off.starts_with("没有缓存的页面列表") && off.ends_with(LOGIN_HINT));
        assert_eq!(chapter_error("网络错误".into(), true), "网络错误");
    }

    #[test]
    fn updated_dates() {
        assert_eq!(updated_label(Some((2026, 12, 1)), Some((2026, 12, 15))), "12-01 更新");
        assert_eq!(updated_label(Some((2025, 3, 4)), Some((2026, 12, 15))), "2025-03-04 更新");
        assert_eq!(updated_label(Some((2025, 3, 4)), None), "2025-03-04 更新");
        assert_eq!(updated_label(None, Some((2026, 12, 15))), "");
    }

    #[test]
    fn rows_say_how_far_and_what_is_new() {
        let c = pica::Comic { author: "作者".into(), eps: 12, pages: 240, likes: 7, ..comic(1) };
        assert_eq!(row_meta(&c, None, None, false, 0), "作者 · 12 话 · 240 页 · ♥7");
        assert_eq!(row_meta(&c, Some(9), Some(9), false, 0), "作者 · 读到第 9/12 话 · 更新 3 话 · 240 页 · ♥7");
        // As many as then (or fewer, or not known): nothing new.
        for seen in [Some(12), Some(20), Some(0), None] {
            assert_eq!(row_meta(&c, Some(12), seen, false, 0), "作者 · 读到第 12/12 话 · 240 页 · ♥7");
        }
        // The last chapter read to its last page: up to date while it goes on, 读完 once the
        // server says it is complete; a new chapter since, how far again.
        assert_eq!(row_meta(&c, Some(12), Some(12), true, 0), "作者 · 已追到最新 · 240 页 · ♥7");
        let done = pica::Comic { finished: true, ..c.clone() };
        assert_eq!(row_meta(&done, Some(12), Some(12), true, 0), "作者 · 读完 · 240 页 · 完结 · ♥7");
        let more = pica::Comic { eps: 13, ..c.clone() };
        assert_eq!(row_meta(&more, Some(12), Some(12), true, 0), "作者 · 读到第 12/13 话 · 更新 1 话 · 240 页 · ♥7");
        // Chapters not known (a list without them): as before.
        let unknown = pica::Comic { eps: 0, ..c.clone() };
        assert_eq!(row_meta(&unknown, Some(12), None, true, 0), "作者 · 读到第 12 话 · 240 页 · ♥7");
        // Chapters on the Kindle whole (#338: one listed short does not count): how many of
        // them, or 已下载 when all are.
        assert_eq!(
            row_meta(&c, Some(9), Some(9), false, 5),
            "作者 · 读到第 9/12 话 · 更新 3 话 · 已下载 5/12 话 · 240 页 · ♥7"
        );
        assert_eq!(row_meta(&c, None, None, false, 12), "作者 · 12 话 · 已下载 · 240 页 · ♥7");
        assert_eq!(row_meta(&done, Some(12), Some(12), true, 12), "作者 · 读完 · 已下载 · 240 页 · 完结 · ♥7");
        assert_eq!(
            row_meta(&more, Some(12), Some(12), true, 12),
            "作者 · 读到第 12/13 话 · 更新 1 话 · 已下载 12/13 话 · 240 页 · ♥7"
        );
        assert_eq!(row_meta(&unknown, None, None, false, 3), "作者 · 已下载 3 话 · 240 页 · ♥7");
    }

    /// The lists' 已下载 count is worked out once per comic and again only when its chapters on
    /// the Kindle change (a chapter or a page added or removed: each is renamed into place), so
    /// turning a list's screens reads no page lists again.
    #[test]
    fn the_chapters_here_are_counted_once_until_they_change() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-here-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let id = "cccccccccccccccccccccccc";
        let jpg = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/jpeg/huff.jpg")).unwrap();
        let chapter = |order: u64, list: &str| {
            let e = dir.join("cache").join(id).join(order.to_string());
            std::fs::create_dir_all(&e).unwrap();
            std::fs::write(e.join("0001.jpg"), &jpg).unwrap();
            let tmp = e.join(".list.tmp");
            std::fs::write(&tmp, "title\tT\n0001.jpg\thttps://img.example/1.jpg\n").unwrap();
            std::fs::rename(&tmp, e.join(list)).unwrap();
        };
        // Folders changed a while ago (counts of a change within 2 s are not kept).
        let age = || {
            for o in 1..=3 {
                let e = dir.join("cache").join(id).join(o.to_string());
                if let Ok(f) = std::fs::File::open(&e) {
                    let _ = f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60 * o));
                }
            }
        };
        chapter(1, "pages.tsv");
        chapter(2, "pages.tsv");
        chapter(3, pica_cli::PART);
        age();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        assert_eq!(a.chapters_here(id), 2, "the short chapter does not count");
        assert_eq!(a.chapters_here(id), 2);
        assert_eq!(a.here_scans, 1, "counted again with nothing changed");
        // Chapter 3's whole list comes.
        chapter(3, "pages.tsv");
        // Just now: counted, not kept.
        assert_eq!(a.chapters_here(id), 3);
        assert_eq!(a.chapters_here(id), 3);
        assert_eq!(a.here_scans, 3);
        age();
        assert_eq!(a.chapters_here(id), 3);
        assert_eq!(a.chapters_here(id), 3);
        assert_eq!(a.here_scans, 4);
        // A comic with nothing here costs no count.
        assert_eq!(a.chapters_here("dddddddddddddddddddddddd"), 0);
        assert_eq!(a.here_scans, 4);
        // Nor does the next start.
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        assert_eq!((a.chapters_here(id), a.here_scans), (3, 0));
        // A damaged count file (a bad line, a count that no longer fits the folders): counted
        // again, not believed.
        std::fs::write(dir.join(HERE_FILE), format!("{id}\t3\t1\t99\n\u{fffd}junk\n")).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        assert_eq!((a.chapters_here(id), a.here_scans), (3, 1));
        // A chapter deleted (the reading cache made room), then the whole comic (已下载's 删除).
        std::fs::remove_dir_all(dir.join("cache").join(id).join("2")).unwrap();
        assert_eq!(a.chapters_here(id), 2);
        std::fs::remove_dir_all(dir.join("cache").join(id)).unwrap();
        assert_eq!(a.chapters_here(id), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A row's second line fits the row at the Kindle's width with the longest marks there are
    /// (and narrower, as the Kindle's own fonts are wider than these): the author's name, likes,
    /// pages and 完结 give way first, then the marks take short forms; how far it was read,
    /// what is new and 已下载 stay. On the shelf, how far, the bookmarks and a find's folder stay.
    #[test]
    fn a_long_second_line_keeps_what_matters() {
        let Some(f) = Fonts::for_test() else { return };
        let c = pica::Comic {
            author: "某某某某某某某某某某（汉化组名字也很长）".into(),
            eps: 456,
            pages: 3456,
            likes: 12345,
            finished: true,
            ..comic(1)
        };
        let parts = row_parts(&c, Some(123), Some(444), false, 123);
        let full = row_meta(&c, Some(123), Some(444), false, 123);
        assert!(f.width(T_META, &full) > ROW_TEXT_W, "the longest line fits anyway: {full}");
        for w in [ROW_TEXT_W, 800, 650, 520] {
            let m = fit_parts(&f, T_META, &parts, ROW_STEPS, w);
            assert!(f.width(T_META, &m) <= w, "{w}: {m}");
            assert!(!m.ends_with('…'), "{w}: cut short: {m}");
            for want in ["123/456", "12 话", "已下"] {
                assert!(m.contains(want), "{w}: no {want}: {m}");
            }
        }
        // What fits stays as it is.
        let short = pica::Comic { author: "作者".into(), eps: 12, pages: 240, likes: 7, ..comic(1) };
        let parts = row_parts(&short, Some(9), Some(9), false, 5);
        assert_eq!(
            fit_parts(&f, T_META, &parts, ROW_STEPS, ROW_TEXT_W),
            "作者 · 读到第 9/12 话 · 更新 3 话 · 已下载 5/12 话 · 240 页 · ♥7"
        );
        // The shelf: an EPUB with pictures in a find, read halfway, with bookmarks.
        let meta = "EPUB · 1234 页插图 · 正文看不了 · 读到 1234 · 书签 12 个 · 某系列名字很长很长/第二部/番外篇";
        for w in [ROW_TEXT_W, 800, 650, 520] {
            let (parts, steps) = shelf_parts(meta);
            let m = fit_parts(&f, T_META, &parts, &steps, w);
            assert!(f.width(T_META, &m) <= w, "{w}: {m}");
            for want in ["读到 1234", "书签 12", "番外篇"] {
                assert!(m.contains(want), "{w}: no {want}: {m}");
            }
        }
        let (parts, steps) = shelf_parts("CBZ · 24 页 · 读完");
        assert_eq!(fit_parts(&f, T_META, &parts, &steps, ROW_TEXT_W), "CBZ · 24 页 · 读完");
    }

    /// 设置 in three tabs (画面 / 阅读 / 书架与网络), so every row stays tall enough to read and
    /// tap as more settings come: each setting is on exactly one tab, the rows are at least
    /// 100 px tall, a tap on a tab shows its rows, and the page opens on the first tab.
    #[test]
    fn settings_come_in_tabs_with_tall_rows() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-settings-tabs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.act(Act::Settings).unwrap();
        let mut seen: Vec<Act> = Vec::new();
        for t in 0..crate::settings::TABS.len() {
            a.act(Act::SettingsTab(t)).unwrap();
            a.render();
            check_hits(&a);
            let tabs: Vec<_> = a.hits.iter().filter(|(_, x)| matches!(x, Act::SettingsTab(_))).collect();
            assert_eq!(tabs.len(), crate::settings::TABS.len(), "every tab offered on tab {t}");
            let rows: Vec<_> = a
                .hits
                .iter()
                .filter(|(_, x)| {
                    matches!(x, Act::Toggle(_) | Act::Net(_) | Act::BlockCats | Act::CacheLimit | Act::Login)
                })
                .cloned()
                .collect();
            assert!(!rows.is_empty(), "tab {t} has rows");
            for (r, x) in &rows {
                assert!(r.h >= 100, "{x:?} on tab {t} only {} px tall", r.h);
                assert!(!seen.contains(x), "{x:?} on two tabs");
                seen.push(x.clone());
            }
            if t == 0 {
                a.act(Act::Calib).unwrap();
                a.act(Act::Back).unwrap();
                a.render();
                let first = rows[0].1.clone();
                assert!(a.hits.iter().any(|(_, x)| *x == first), "back from the test page to the same tab");
            }
        }
        for (i, it) in ITEMS.iter().enumerate() {
            assert!(seen.contains(&Act::Toggle(i)), "{} on no tab", it.key);
        }
        for (i, n) in pica_cli::NET_ITEMS.iter().enumerate() {
            assert!(seen.contains(&Act::Net(i)), "{} on no tab", n.0);
        }
        for x in [Act::BlockCats, Act::CacheLimit, Act::Login] {
            assert!(seen.contains(&x), "{x:?} on no tab");
        }
        // Left and opened again: the first tab.
        a.act(Act::Back).unwrap();
        a.act(Act::Settings).unwrap();
        a.render();
        let first = crate::settings::TABS[0].1[0];
        let i = ITEMS.iter().position(|it| it.key == first).unwrap();
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Toggle(i)), "opens on the first tab");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A full Kindle: settings.txt cannot be saved. A tap still applies the choice; the first
    /// says it was not saved, the next ones just work.
    #[test]
    fn settings_apply_when_they_cannot_be_saved() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-pica-settings-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("settings.txt")).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        let dir_i = ITEMS.iter().position(|it| it.key == "direction").unwrap();
        assert!(!a.o.ltr);
        let e = a.act(Act::Toggle(dir_i)).err().unwrap_or_default();
        assert!(a.o.ltr && e.contains("没能保存"), "applied and said: {e:?}");
        assert!(a.act(Act::Toggle(dir_i)).is_ok(), "said once");
        assert!(!a.o.ltr && a.settings.value("direction") == ITEMS[dir_i].choices[0].0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn downloads_resume_after_a_restart_without_what_is_here() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-resume");
        let id = "bbbbbbbbbbbbbbbbbbbbbbbb";
        let tsv = dir.join("downloads.tsv");
        // Chapter 1 came before the app quit; chapter 2 did not.
        let d = Download::start(&dir, id, vec![1]).unwrap();
        assert_eq!(pica_cli::tests::finish(&d, 20).eps_done, 1);
        let before = f.image_hits.lock().unwrap().len();
        std::fs::write(&tsv, format!("{id}\t1,2\n")).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.resume_downloads();
        let dl = a.dl.as_ref().expect("resumed");
        assert_eq!((dl.id.as_str(), dl.orders.as_slice()), (id, &[2][..]));
        assert_eq!(std::fs::read_to_string(&tsv).unwrap(), format!("{id}\t2\n"));
        let st = pica_cli::tests::finish(dl, 20);
        assert_eq!((st.eps_done, st.eps_failed, st.pages), (1, 0, 2));
        let mut hits = f.image_hits.lock().unwrap()[before..].to_vec();
        hits.sort();
        assert_eq!(hits, ["b2p0.jpg", "b2p1.jpg"], "only chapter 2 is fetched");
        // Left over from a run that ended before it was brought up to date: everything in it
        // is here, so nothing resumes, and it goes (a comic deleted later must not come back).
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.resume_downloads();
        assert!(a.dl.is_none() && a.dl_queue.is_empty());
        assert!(!tsv.exists(), "stale downloads.tsv left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_damaged_net_conf_still_opens_and_says_so() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-pica-net-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("net.conf"), "proxy=socks5://127.0.0.1:1080\nip=1\nquality=best\n").unwrap();
        let a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        match a.stack.last() {
            Some(View::Message(m)) => assert!(m.contains("net.conf") && m.contains("best"), "{m}"),
            _ => panic!("not said"),
        }
        assert!(matches!(a.stack.first(), Some(View::Home)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn blocked_categories_leave_the_lists() {
        let with = |cats: &[&str]| pica::Comic { categories: cats.iter().map(|c| c.to_string()).collect(), ..comic(1) };
        let listing = || Listing {
            comics: vec![with(&["全彩", "長篇"]), with(&["短篇"]), with(&["生肉", "全彩"]), with(&[])],
            page: 1,
            pages: 3,
            total: 50,
        };
        let blocked: BTreeSet<String> = ["全彩".to_string(), "生肉".to_string()].into();
        let ids = |l: &Listing| l.comics.iter().map(|c| c.categories.join("+")).collect::<Vec<_>>();
        for src in
            [Source::All, Source::Rank("H24"), Source::Search("x".into()), Source::Random, Source::By("t", "x".into())]
        {
            let mut l = listing();
            assert_eq!(hide_blocked(&blocked, &src, &mut l), 2);
            assert_eq!((ids(&l), l.total), (vec!["短篇".to_string(), String::new()], 48));
        }
        // Not in what the user keeps; a hidden category opened on purpose keeps its own.
        for src in [Source::Fav, Source::Recent, Source::Cached] {
            let mut l = listing();
            assert_eq!(hide_blocked(&blocked, &src, &mut l), 0);
        }
        let mut l = listing();
        assert_eq!(hide_blocked(&blocked, &Source::Cat("全彩".into()), &mut l), 1);
        assert_eq!(ids(&l), vec!["全彩+長篇", "短篇", ""]);
        assert_eq!(hide_blocked(&BTreeSet::new(), &Source::All, &mut listing()), 0);
    }

    fn app() -> Option<App> {
        Fonts::for_test()?;
        let dir = std::env::temp_dir().join(format!("kpw6-pica-ui-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        Some(a)
    }

    /// Every tappable area lies on the canvas, and buttons do not overlap.
    fn check_hits(a: &App) {
        for (i, (r, act)) in a.hits.iter().enumerate() {
            assert!(r.w > 0 && r.h > 0 && r.x + r.w <= a.w() && r.y + r.h <= a.h(), "{act:?} {r:?}");
            for (q, b) in &a.hits[i + 1..] {
                let apart = r.x + r.w <= q.x || q.x + q.w <= r.x || r.y + r.h <= q.y || q.y + q.h <= r.y;
                assert!(apart, "{act:?} {r:?} overlaps {b:?} {q:?}");
            }
        }
    }

    /// Deleting the comic being downloaded moves the queue on: the next comic starts.
    #[test]
    fn deleting_the_running_download_starts_the_next_one() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = crate::pica_cli::tests::fake();
        let dir = std::env::temp_dir().join(format!("kpw6-dl-delete-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("net.conf"), format!("api={}\n", f.api)).unwrap();
        std::fs::write(dir.join("token"), "TOKEN123").unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let (running, queued) = ("aaaaaaaaaaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbbbbbbbbbb");
        let cdir = dir.join("cache").join(running).join("1");
        std::fs::create_dir_all(&cdir).unwrap();
        std::fs::write(cdir.join("0001.jpg"), [0u8; 100]).unwrap();
        a.dl = Some(pica_cli::Download {
            id: running.into(),
            orders: vec![1],
            status: Arc::new(std::sync::Mutex::new(DlStatus { finished: true, ..Default::default() })),
            stop: Default::default(),
        });
        a.dl_queue.push_back((queued.into(), vec![1]));
        a.act(Act::Cached).unwrap();
        let i = match a.stack.last() {
            Some(View::List(l)) => l.items.iter().position(|c| c.id == running).unwrap(),
            _ => panic!("not a list"),
        };
        a.act(Act::Delete(i)).unwrap();
        a.act(Act::Delete(i)).unwrap();
        a.update_download().unwrap();
        assert_eq!(a.dl.as_ref().map(|d| d.id.as_str()), Some(queued), "the queued comic did not start");
        assert!(a.dl_queue.is_empty());
        // Let it end before the folder goes.
        let dl = a.dl.take().unwrap();
        dl.stop.store(true, Ordering::Relaxed);
        let end = Instant::now() + Duration::from_secs(30);
        while !dl.status().finished && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A comic deleted while its download is still writing: what the download writes after the
    /// delete goes once it ends, so the comic does not come back to 已下载.
    #[test]
    fn pages_written_after_a_delete_do_not_bring_the_comic_back() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-dl-late-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let id = "aaaaaaaaaaaaaaaaaaaaaaaa";
        let cdir = dir.join("cache").join(id);
        std::fs::create_dir_all(cdir.join("1")).unwrap();
        std::fs::write(cdir.join("1").join("0001.jpg"), [0u8; 100]).unwrap();
        let running = |status: &Arc<std::sync::Mutex<DlStatus>>| pica_cli::Download {
            id: id.into(),
            orders: vec![1],
            status: status.clone(),
            stop: Default::default(),
        };
        let status = Arc::new(std::sync::Mutex::new(DlStatus::default()));
        a.dl = Some(running(&status));
        a.act(Act::Cached).unwrap();
        let i = match a.stack.last() {
            Some(View::List(l)) => l.items.iter().position(|c| c.id == id).unwrap(),
            _ => panic!("not a list"),
        };
        a.act(Act::Delete(i)).unwrap();
        a.act(Act::Delete(i)).unwrap();
        assert!(!cdir.exists() && a.dl.is_none() && a.deleting.len() == 1);
        // A page in flight lands after the delete; nothing goes while the download still runs.
        std::fs::create_dir_all(cdir.join("1")).unwrap();
        std::fs::write(cdir.join("1").join("0002.jpg"), [0u8; 100]).unwrap();
        a.finish_deletes().unwrap();
        assert!(cdir.exists() && a.deleting.len() == 1);
        status.lock().unwrap().finished = true;
        a.finish_deletes().unwrap();
        assert!(!cdir.exists() && a.deleting.is_empty());
        assert!(pica_cli::cached(&dir).iter().all(|c| c.comic.id != id));
        match a.stack.last() {
            Some(View::List(l)) => assert!(l.items.iter().all(|c| c.id != id)),
            _ => panic!("not a list"),
        }
        // Downloaded again since the delete: its folder stays.
        a.deleting.push(running(&Arc::new(std::sync::Mutex::new(DlStatus { finished: true, ..Default::default() }))));
        pica_cli::mark_kept(&dir, id);
        a.finish_deletes().unwrap();
        assert!(cdir.exists() && a.deleting.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A download the expired login stopped: its chapters wait at the front of the queue (the
    /// next comic is not started, it would fail the same way), and the login hint says why.
    #[test]
    fn a_download_stopped_by_an_expired_login_waits_for_a_new_one() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = crate::pica_cli::tests::fake();
        let dir = std::env::temp_dir().join(format!("kpw6-dl-expired-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("net.conf"), format!("api={}\n", f.api)).unwrap();
        std::fs::write(dir.join("token"), "EXPIRED").unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let (first, next) = ("aaaaaaaaaaaaaaaaaaaaaaaa", "bbbbbbbbbbbbbbbbbbbbbbbb");
        a.dl_queue.push_back((first.into(), vec![1, 2]));
        a.dl_queue.push_back((next.into(), vec![1]));
        a.dl_queue.push_back((first.into(), vec![2, 3]));
        a.start_queued();
        let d = a.dl.as_ref().expect("started");
        assert!(pica_cli::tests::finish(d, 20).logged_out);
        a.update_download().unwrap();
        assert!(a.dl.is_none(), "the next comic started");
        let q: Vec<_> = a.dl_queue.iter().cloned().collect();
        assert_eq!(q, [(first.to_string(), vec![1, 2, 3]), (next.to_string(), vec![1])]);
        assert!(matches!(a.stack.last(), Some(View::Message(m)) if m.ends_with(LOGIN_HINT)));
        // Nor in the reader, on its taps (each would ask the server with the expired login).
        let r = a.take_downloads();
        assert!(!r.busy() && !r.busy(), "started in the reader with the login expired");
        a.put_downloads(r);
        assert!(a.dl.is_none());
        a.save_downloads();
        assert_eq!(std::fs::read_to_string(dir.join("downloads.tsv")).unwrap(), format!("{first}\t1,2,3\n{next}\t1\n"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A chapter taken down on the server since it was queued: it fails (tried once more at the
    /// end, as any failure is) and its download ends, the comics after it in the queue are
    /// downloaded, and nothing is left in downloads.tsv to come back at the next start.
    #[test]
    fn a_queued_chapter_taken_down_since_does_not_hold_up_the_queue() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-gone-ep");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let (first, next) = ("bbbbbbbbbbbbbbbbbbbbbbbb", "aaaaaaaaaaaaaaaaaaaaaaaa");
        a.dl_queue.push_back((first.into(), vec![99, 2]));
        a.dl_queue.push_back((next.into(), vec![1]));
        a.start_queued();
        let st = pica_cli::tests::finish(a.dl.as_ref().expect("started"), 20);
        assert_eq!((st.eps_done, st.eps_failed, st.finished, st.logged_out), (1, 1, true, false));
        a.update_download().unwrap();
        let d = a.dl.as_ref().expect("the next comic started");
        assert_eq!((d.id.as_str(), d.orders.as_slice()), (next, &[1][..]));
        assert!(a.dl_queue.is_empty());
        let st = pica_cli::tests::finish(d, 20);
        assert_eq!((st.eps_done, st.eps_failed), (1, 0));
        a.update_download().unwrap();
        assert!(a.dl.is_none() && a.dl_queue.is_empty());
        a.save_downloads();
        assert!(!dir.join("downloads.tsv").exists(), "the gone chapter would come back at the next start");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.resume_downloads();
        assert!(a.dl.is_none() && a.dl_queue.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Wi-Fi gone for longer than a download waits for it: the comic and those queued behind it
    /// wait for Wi-Fi (in downloads.tsv too), with the app open or the reader, rather than each
    /// waiting out the same Wi-Fi and failing in turn; once it is back they go on by themselves.
    #[test]
    fn downloads_stopped_for_no_wifi_go_on_when_it_is_back() {
        if Fonts::for_test().is_none() {
            return;
        }
        use std::sync::atomic::{AtomicBool, Ordering};
        let f = pica_cli::tests::fake();
        let down = Arc::new(AtomicBool::new(true));
        let wifi = || {
            let d = down.clone();
            pica_cli::Wifi {
                down: Arc::new(move || d.load(Ordering::SeqCst)),
                wait: Duration::from_millis(50),
                poll: Duration::from_millis(5),
            }
        };
        let (first, next) = ("bbbbbbbbbbbbbbbbbbbbbbbb", "aaaaaaaaaaaaaaaaaaaaaaaa");
        let want = [(first.to_string(), vec![1, 2]), (next.to_string(), vec![1])];
        let dir = pica_cli::tests::dl_dir(&f, "pica-no-wifi");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.wifi = wifi();
        a.dl_queue.push_back((first.into(), vec![1, 2]));
        a.dl_queue.push_back((next.into(), vec![1]));
        a.start_queued();
        let st = pica_cli::tests::finish(a.dl.as_ref().expect("started"), 20);
        assert!(st.no_wifi && st.eps_failed == 0, "{st:?}");
        a.update_download().unwrap();
        assert!(a.dl.is_none(), "the next comic would only wait out the same Wi-Fi");
        assert_eq!(a.dl_queue.iter().cloned().collect::<Vec<_>>(), want);
        a.save_downloads();
        assert_eq!(std::fs::read_to_string(dir.join("downloads.tsv")).unwrap(), format!("{first}\t1,2\n{next}\t1\n"));
        a.update_download().unwrap();
        assert!(a.dl.is_none(), "started with Wi-Fi still down");
        down.store(false, Ordering::SeqCst);
        a.update_download().unwrap();
        let d = a.dl.as_ref().expect("on again once Wi-Fi is back");
        assert_eq!((d.id.as_str(), d.orders.as_slice()), (first, &[1, 2][..]));
        assert_eq!(pica_cli::tests::finish(d, 20).eps_done, 2);
        a.update_download().unwrap();
        assert_eq!(pica_cli::tests::finish(a.dl.as_ref().expect("the next one"), 20).eps_done, 1);
        a.update_download().unwrap();
        a.save_downloads();
        assert!(a.dl.is_none() && a.dl_queue.is_empty() && !dir.join("downloads.tsv").exists());
        // The same while the reader is open: nothing starts on a tap until Wi-Fi is back.
        down.store(true, Ordering::SeqCst);
        let dir2 = pica_cli::tests::dl_dir(&f, "pica-no-wifi-reader");
        let mut b = App::new(&dir2, None, None, crate::parse(&[]).unwrap()).unwrap();
        b.wifi = wifi();
        b.dl_queue.push_back((first.into(), vec![1]));
        b.dl_queue.push_back((next.into(), vec![1]));
        b.start_queued();
        pica_cli::tests::finish(b.dl.as_ref().expect("started"), 20);
        let r = b.take_downloads();
        assert!(!r.busy() && !r.busy(), "started with Wi-Fi still down");
        down.store(false, Ordering::SeqCst);
        assert!(r.busy(), "not on again once Wi-Fi is back");
        b.put_downloads(r);
        let d = b.dl.as_ref().expect("running");
        assert_eq!((d.id.as_str(), d.orders.as_slice()), (first, &[1][..]));
        assert_eq!(b.dl_queue.iter().cloned().collect::<Vec<_>>(), want[1..]);
        pica_cli::tests::finish(d, 20);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    /// The Kindle running low on space stops a download: what it did not get and the comics
    /// queued behind it wait (in downloads.tsv too), with the app open or the reader, and go on
    /// at the next start, instead of being dropped.
    #[test]
    fn downloads_stopped_for_space_wait_for_it() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-low-space");
        let (first, next) = ("bbbbbbbbbbbbbbbbbbbbbbbb", "aaaaaaaaaaaaaaaaaaaaaaaa");
        // A download as one that ran out of space ends (free space can't be made low here).
        let out_of_space = |id: &str, orders: Vec<u64>| Download {
            id: id.into(),
            orders: orders.clone(),
            status: Arc::new(std::sync::Mutex::new(pica_cli::DlStatus {
                eps_total: orders.len(),
                finished: true,
                low_space: true,
                ..Default::default()
            })),
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let want = [(first.to_string(), vec![1, 2, 3]), (next.to_string(), vec![1])];
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.dl = Some(out_of_space(first, vec![1, 2]));
        a.dl_queue.push_back((next.into(), vec![1]));
        a.dl_queue.push_back((first.into(), vec![3]));
        a.update_download().unwrap();
        assert!(a.dl.is_none(), "nothing starts while space is low");
        assert_eq!(a.dl_queue.iter().cloned().collect::<Vec<_>>(), want);
        // Nor when the reader opens and its taps ask how the downloads are going.
        let r = a.take_downloads();
        assert!(!r.busy() && !r.busy(), "started in the reader while space is low");
        a.put_downloads(r);
        assert!(a.dl.is_none());
        assert!(matches!(a.stack.last(), Some(View::Message(m)) if m.contains("接着下")));
        a.save_downloads();
        assert_eq!(std::fs::read_to_string(dir.join("downloads.tsv")).unwrap(), format!("{first}\t1,2,3\n{next}\t1\n"));
        // The same while the reader is open.
        let mut b = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        b.dl = Some(out_of_space(first, vec![1, 2]));
        b.dl_queue.push_back((next.into(), vec![1]));
        b.dl_queue.push_back((first.into(), vec![3]));
        let r = b.take_downloads();
        assert!(!r.busy() && !r.busy(), "nothing starts while space is low");
        b.put_downloads(r);
        assert!(b.dl.is_none());
        assert_eq!(b.dl_queue.iter().cloned().collect::<Vec<_>>(), want);
        assert_eq!(b.low_space, Some(0));
        // The next start goes on with them.
        let mut c = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        c.resume_downloads();
        let d = c.dl.as_ref().expect("resumed");
        assert_eq!((d.id.as_str(), d.orders.as_slice()), (first, &[1, 2, 3][..]));
        assert_eq!(c.dl_queue.iter().cloned().collect::<Vec<_>>(), want[1..]);
        pica_cli::tests::finish(d, 20);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A comic whose chapter list fails part way (its second page of 40 does not come): it
    /// opens online with the chapters that came, and those saved before fill the rest; the part
    /// that came is not saved as the whole list.
    #[test]
    fn a_chapter_list_that_fails_part_way_still_opens() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-eps-part");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let id = "e".repeat(24);
        let orders = |a: &App| match a.stack.last() {
            Some(View::Comic(v)) => (v.offline, v.eps.iter().map(|e| e.order).collect::<Vec<_>>()),
            _ => panic!("not on the comic"),
        };
        a.open_comic(&id).unwrap();
        assert_eq!(orders(&a), (false, (6..=45).collect::<Vec<_>>()));
        let eps_file = dir.join("cache").join(&id).join("eps.tsv");
        assert!(!eps_file.exists(), "part of the list saved as all of it");
        // With the whole list saved before: all 45, and the saved list is left as it was.
        let all: Vec<pica::Ep> = (1..=45).map(|o| pica::Ep { order: o, title: format!("第{o}话") }).collect();
        pica_cli::save(&eps_file, &pica_cli::eps_text(&all)).unwrap();
        a.act(Act::Back).unwrap();
        a.open_comic(&id).unwrap();
        assert_eq!(orders(&a), (false, (1..=45).collect::<Vec<_>>()));
        assert_eq!(std::fs::read_to_string(&eps_file).unwrap(), pica_cli::eps_text(&all));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 追更 pages through 我的收藏, one request for 20 favourites (it cannot know which have new
    /// chapters without them all). A page of them that does not come costs only its 20: what the
    /// others show is still found.
    #[test]
    fn updates_found_though_a_page_of_favourites_fails() {
        use std::io::{Read, Write};
        use std::sync::atomic::AtomicUsize;
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}/", l.local_addr().unwrap());
        let asked = Arc::new(AtomicUsize::new(0));
        let n = asked.clone();
        let id = |i: usize| format!("{i:024x}");
        std::thread::spawn(move || {
            for mut s in l.incoming().flatten() {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => buf.extend_from_slice(&tmp[..k]),
                    }
                }
                n.fetch_add(1, Ordering::SeqCst);
                let head = String::from_utf8_lossy(&buf);
                let page: usize =
                    head.split("page=").nth(1).and_then(|t| t.split(' ').next()?.parse().ok()).unwrap_or(1);
                // 60 favourites, each now at 5 chapters; page 2 never comes.
                let (status, body) = if page == 2 {
                    (500, r#"{"code":500,"message":"oops"}"#.to_string())
                } else {
                    let docs: Vec<serde_json::Value> = ((page - 1) * 20..page * 20)
                        .map(|i| serde_json::json!({ "_id": format!("{i:024x}"), "title": format!("收藏 {i}"), "epsCount": 5 }))
                        .collect();
                    let data = serde_json::json!({ "comics": { "docs": docs, "page": page, "pages": 3, "total": 60 } });
                    (200, serde_json::json!({ "code": 200, "message": "success", "data": data }).to_string())
                };
                let resp =
                    format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
            }
        });
        let c = pica::Client::new(pica::Net { api, ..pica::Net::default() }, Some("t".into())).unwrap();
        // Read at 3 chapters: one on each page.
        let recent: Vec<Comic> = [5, 25, 45].iter().map(|&i| Comic { id: id(i), eps: 3, ..Comic::default() }).collect();
        let up = find_updates(&c, &recent).unwrap();
        let mut got: Vec<String> = up.into_iter().map(|c| c.id).collect();
        got.sort();
        assert_eq!(got, [id(5), id(45)]);
        assert_eq!(asked.load(Ordering::SeqCst), 3, "one request a page of 20");
    }

    /// A download stopped because the storage takes no writes: the queue waits (as for low
    /// space, until the next start), and the message says what happened, not that space is low.
    #[test]
    fn a_download_stopped_by_storage_that_takes_no_writes_holds_the_queue() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-no-write");
        let (first, next) = ("bbbbbbbbbbbbbbbbbbbbbbbb", "aaaaaaaaaaaaaaaaaaaaaaaa");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.dl = Some(Download {
            id: first.into(),
            orders: vec![1, 2],
            status: Arc::new(std::sync::Mutex::new(pica_cli::DlStatus {
                eps_total: 2,
                finished: true,
                no_write: true,
                ..Default::default()
            })),
            stop: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        });
        a.dl_queue.push_back((next.into(), vec![1]));
        a.update_download().unwrap();
        assert!(a.dl.is_none(), "the next download started");
        assert_eq!(
            a.dl_queue.iter().cloned().collect::<Vec<_>>(),
            [(first.to_string(), vec![1, 2]), (next.to_string(), vec![1])]
        );
        assert!(matches!(a.stack.last(), Some(View::Message(m)) if m.contains("写不进去") && !m.contains("剩余空间")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A comic only opened to its details online (no chapter read or downloaded): not in 已下载,
    /// and its folder (details and chapter list) is cleaned away later, while one downloading or
    /// queued, one downloaded and one with a chapter read are kept.
    #[test]
    fn a_comic_only_looked_at_is_not_downloaded() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-looked-at");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let id = "aaaaaaaaaaaaaaaaaaaaaaaa";
        a.open_comic(id).unwrap();
        let cdir = dir.join("cache").join(id);
        assert!(cdir.join("comic.json").is_file() && cdir.join("eps.tsv").is_file());
        let listed = |a: &App| a.cached_view().items.iter().map(|c| c.id.clone()).collect::<Vec<_>>();
        assert!(listed(&a).is_empty(), "only looked at, yet in 已下载");
        // Queued for download: listed (as waiting).
        a.dl_queue.push_back((id.into(), vec![1, 2]));
        assert_eq!(listed(&a), [id]);
        a.dl_queue.clear();
        // Others: downloaded on purpose (no chapter in yet), and one with a chapter read online.
        let (kept, read) = ("c".repeat(24), "d".repeat(24));
        pica_cli::mark_kept(&dir, &kept);
        std::fs::write(dir.join("cache").join(&kept).join("comic.json"), "{}").unwrap();
        std::fs::create_dir_all(dir.join("cache").join(&read).join("3")).unwrap();
        std::fs::write(dir.join("cache").join(&read).join("3").join("pages.tsv"), "").unwrap();
        pica_cli::touch_chapter(&dir, &read, 3);
        // Cleaned once it is old (not while it may be on screen).
        std::fs::write(dir.join("cache").join(".kept-v1"), b"").unwrap();
        pica_cli::trim_reading_cache(&dir, u64::MAX);
        assert!(cdir.exists(), "cleaned while it may still be open");
        let old = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
        for p in [cdir.join("comic.json"), cdir.join("eps.tsv"), cdir.clone()] {
            std::fs::File::open(&p).unwrap().set_modified(old).unwrap();
        }
        pica_cli::trim_reading_cache(&dir, u64::MAX);
        assert!(!cdir.exists(), "only looked at, its folder stays for good");
        assert!(dir.join("cache").join(&kept).join("comic.json").exists());
        assert!(dir.join("cache").join(&read).join("3").exists());
        let mut l = listed(&a);
        l.sort();
        assert_eq!(l, [kept, read]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A local book copied over with the reader running: its cover is read again, both when the
    /// old one showed and when the old copy (half copied) had none.
    /// 我的收藏 paged from the server, and a comic on its first page taken out of the favourites:
    /// it leaves the list, and 下一页 still brings every other favourite once, though the
    /// server's later pages moved up a place (the one that moved onto page 1 is not skipped).
    /// One added back goes first again, and is not listed twice.
    #[test]
    fn favourites_paged_on_after_one_is_taken_out() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-fav-out");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.act(Act::Fav).unwrap();
        let ids = |a: &App| match a.stack.last() {
            Some(View::List(l)) => l.items.iter().map(|c| c.id.clone()).collect::<Vec<_>>(),
            _ => panic!("not on the list"),
        };
        let fav = |i: usize| format!("f{i:023x}");
        assert_eq!(ids(&a).len(), 20);
        // Take the 3rd one out from its own screen, as a tap on 收藏 there does.
        let mut c = match a.stack.last() {
            Some(View::List(l)) => l.items[2].clone(),
            _ => unreachable!(),
        };
        c.id = fav(3);
        let view = |c: Comic| {
            View::Comic(ComicView {
                comic: c,
                desc: String::new(),
                eps: Vec::new(),
                screen: 0,
                offline: false,
                fav: Some(true),
                liked: None,
                done: HashSet::new(),
                part: HashSet::new(),
                comments: 0,
                rev: false,
                updated: String::new(),
                jump: Box::default(),
            })
        };
        a.stack.push(view(c.clone()));
        a.act(Act::ToggleFav).unwrap();
        a.act(Act::Back).unwrap();
        assert!(!ids(&a).contains(&fav(3)), "taken out of the list");
        let to_end = |a: &mut App| {
            for _ in 0..50 {
                a.render();
                check_hits(a);
                if !a.hits.iter().any(|(_, x)| *x == Act::Next) {
                    return;
                }
                a.act(Act::Next).unwrap();
            }
            panic!("下一页 never ends");
        };
        to_end(&mut a);
        let want: Vec<String> = (1..=45).filter(|&i| i != 3).map(fav).collect();
        assert_eq!(ids(&a), want, "every other favourite, once, in order");
        // Added back (from 我的收藏 opened again): first, and once.
        a.act(Act::Back).unwrap();
        a.act(Act::Fav).unwrap();
        a.stack.push(view(c));
        a.act(Act::ToggleFav).unwrap();
        a.act(Act::Back).unwrap();
        to_end(&mut a);
        let mut want: Vec<String> = vec![fav(3)];
        want.extend((1..=45).filter(|&i| i != 3).map(fav));
        assert_eq!(ids(&a), want, "added back first, nothing twice");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 我的收藏 kept for reading offline follows 收藏: a comic taken out of the favourites is
    /// not in it, one added back is first in it, though 我的收藏 was not opened online since.
    #[test]
    fn the_offline_favourites_follow_a_change() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-fav-offline");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let fav = |i: usize| format!("f{i:023x}");
        let mut c = comic(3);
        c.id = fav(3);
        let switch = |a: &mut App, c: &Comic| {
            a.stack.truncate(1);
            a.stack.push(View::Comic(ComicView {
                comic: c.clone(),
                desc: String::new(),
                eps: Vec::new(),
                screen: 0,
                offline: false,
                fav: None,
                liked: None,
                done: HashSet::new(),
                part: HashSet::new(),
                comments: 0,
                rev: false,
                updated: String::new(),
                jump: Box::default(),
            }));
            a.act(Act::ToggleFav).unwrap();
            a.stack.truncate(1);
        };
        // 我的收藏 seen online once (so kept), then a comic out of it from its own screen
        // (opened from somewhere else, 我的收藏 not open).
        a.act(Act::Fav).unwrap();
        a.stack.truncate(1);
        switch(&mut a, &c);
        // What 我的收藏 shows with no network (the copy kept, as open_list reads it back).
        let offline = |a: &App| {
            let (l, right) = App::saved_list(&a.saved_list_path(&Source::Fav).unwrap(), "我的收藏").unwrap();
            assert!(right.starts_with("离线"), "{right}");
            l.comics.into_iter().map(|c| c.id).collect::<Vec<_>>()
        };
        let kept = offline(&a);
        assert!(!kept.contains(&fav(3)), "taken out, still kept: {kept:?}");
        assert_eq!(kept.len(), 19);
        // Added back: first.
        switch(&mut a, &c);
        let kept = offline(&a);
        assert_eq!((kept.len(), kept[0].as_str()), (20, fav(3).as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A list shown from its offline copy (no network when it was opened) can be had again in
    /// place once the network is back: its 离线 mark is a button, and with the server still out
    /// of reach the copy stays.
    #[test]
    fn an_offline_list_is_loaded_again_in_place() {
        if Fonts::for_test().is_none() {
            return;
        }
        use std::sync::atomic::Ordering;
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-list-reload");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let top = |a: &App| match a.stack.last() {
            Some(View::List(l)) => (l.right.clone(), l.items.len(), l.total, a.stack.len()),
            _ => panic!("no list on top"),
        };
        // Seen online once: kept.
        a.act(Act::Fav).unwrap();
        let (right, n, total, _) = top(&a);
        assert!(right.is_empty() && n == 20 && total == 45, "{right} {n} {total}");
        a.stack.truncate(1);
        // Opened with the server out of reach: the copy, marked, with a button to try again.
        f.down.store(true, Ordering::SeqCst);
        a.act(Act::Fav).unwrap();
        let (right, n, total, depth) = top(&a);
        assert!(right.starts_with("离线") && n == 20 && total == 20, "{right} {n} {total}");
        a.render();
        check_hits(&a);
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Reload));
        // Tried again, still out of reach: the copy stays, no error, nothing more on the stack.
        a.act(Act::Reload).unwrap();
        let (right, _, _, d) = top(&a);
        assert!(right.starts_with("离线") && d == depth, "{right}");
        // The network back: the list as the server has it now, in its place.
        f.down.store(false, Ordering::SeqCst);
        a.act(Act::Reload).unwrap();
        let (right, n, total, d) = top(&a);
        assert!(right.is_empty() && n == 20 && total == 45 && d == depth, "{right} {n} {total} {d}");
        a.render();
        check_hits(&a);
        assert!(!a.hits.iter().any(|(_, x)| *x == Act::Reload));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A comic's details opened with no network (from what is saved) can be had again in place
    /// once the network is back: its 离线 mark is a button, and with the server still out of
    /// reach the saved details stay.
    #[test]
    fn a_crowded_details_page_stays_in_its_place() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-crowded");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let cover_end = HEAD + 30 + BIG_COVER.1;
        for id in ["8".repeat(24), "9".repeat(24)] {
            a.open_comic(&id).unwrap();
            a.render();
            check_hits(&a);
            let chips: Vec<Rect> =
                a.hits.iter().filter(|(_, x)| matches!(x, Act::Cat(_) | Act::Tag(_))).map(|(r, _)| *r).collect();
            // Tags beside the cover, never down into the description under it.
            assert!(chips.iter().all(|r| r.y >= HEAD + 30 && r.y + r.h <= cover_end + 10), "{id} {chips:?}");
            // The author and uploader links, however long the names, stay in the column too.
            for (r, x) in &a.hits {
                if matches!(x, Act::Author | Act::Uploader) {
                    assert!(r.x >= PAD + BIG_COVER.0 && r.y + r.h <= cover_end + 30, "{id} {x:?} {r:?}");
                }
            }
            assert!(chips.len() >= 5, "{id}: only {} tags shown", chips.len());
            a.stack.truncate(1);
        }
    }

    #[test]
    fn another_order_that_fails_leaves_the_list_as_it_was() {
        if Fonts::for_test().is_none() {
            return;
        }
        use std::sync::atomic::Ordering;
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-sort-offline");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_list("分类", Source::Cat("长篇".into())).unwrap();
        let state = |a: &App| match a.stack.last() {
            Some(View::List(l)) => (l.sort, l.items.iter().map(|c| c.id.clone()).collect::<Vec<_>>(), a.stack.len()),
            _ => panic!("no list"),
        };
        let before = state(&a);
        a.render();
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Sort), "no order chip");
        // The server out of reach: the order chip fails, the list and its order stay.
        f.down.store(true, Ordering::SeqCst);
        let Err(e) = a.act(Act::Sort) else { panic!("another order offline did not fail") };
        assert!(!e.is_empty());
        assert_eq!(state(&a), before);
        // Back: the next order.
        f.down.store(false, Ordering::SeqCst);
        a.act(Act::Sort).unwrap();
        assert_ne!(state(&a).0, before.0);
        // Said for a network error, not for others.
        let net = "网络错误（试了 1 次）：host: Network is unreachable (os error 101)";
        assert!(sort_note(net.into()).starts_with(net) && sort_note(net.into()).contains("原来的顺序"));
        assert_eq!(sort_note(LOGIN_HINT.into()), LOGIN_HINT);
    }

    #[test]
    fn another_random_batch_replaces_the_last_or_keeps_it_offline() {
        if Fonts::for_test().is_none() {
            return;
        }
        use std::sync::atomic::Ordering;
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-random");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_list("随机本子", Source::Random).unwrap();
        let ids = |a: &App| match a.stack.last() {
            Some(View::List(l)) => (l.items.iter().map(|c| c.id.clone()).collect::<Vec<_>>(), l.total, l.screen),
            _ => panic!("no list"),
        };
        let (first, total, _) = ids(&a);
        assert_eq!((first.len(), total), (20, 20));
        a.render();
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Sort), "no 换一批");
        a.act(Act::Next).unwrap();
        // 换一批: the new batch in place of the last, from its first screen, none of the last kept.
        a.act(Act::Sort).unwrap();
        let (second, total, screen) = ids(&a);
        assert_eq!((second.len(), total, screen), (20, 20, 0));
        assert!(second.iter().all(|id| !first.contains(id)), "the last batch mixed in");
        // No network: the batch shown stays, and the error says there is no copy to show.
        f.down.store(true, Ordering::SeqCst);
        let Err(e) = a.act(Act::Sort) else { panic!("换一批 offline did not fail") };
        assert!(!e.is_empty());
        assert_eq!(ids(&a).0, second);
        a.render();
        check_hits(&a);
    }

    #[test]
    fn a_comic_the_server_lists_twice_is_listed_once() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-dup-pages");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        // The fake search lists one comic twice on page 1, and page 1's last again on page 2.
        a.open_list("搜索", Source::Search("x".into())).unwrap();
        for _ in 0..10 {
            a.act(Act::Next).unwrap();
        }
        let Some(View::List(l)) = a.stack.last() else { panic!("no list") };
        assert_eq!(l.server_page, 2, "page 2 not loaded");
        let ids: HashSet<&str> = l.items.iter().map(|c| c.id.as_str()).collect();
        assert_eq!((l.items.len(), ids.len()), (38, 38), "a comic listed twice");
        assert_eq!(l.total, 38, "counted twice");
        a.render();
        check_hits(&a);
    }

    #[test]
    fn text_cut_between_paragraphs_ends_in_an_ellipsis() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-wrap-para-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        let wide = 1000;
        let cut = |s: &str, w: usize, n: usize| a.wrap_para_cut(T_META, s, w, n);
        // More paragraphs than lines: the last line shown says there is more.
        let (l, more) = cut("第一段\n第二段\n第三段\n第四段", wide, 3);
        assert_eq!((l, more), (vec!["第一段".into(), "第二段".into(), "第三段…".into()], true));
        // Blank lines just before the cut are not what the reader is left on.
        assert_eq!(cut("第一段\n\n\n第二段", wide, 2), (vec!["第一段…".to_string()], true));
        // Everything shown, trailing blank lines or not: no ellipsis.
        assert!(!cut("一\n二\n三", wide, 3).1);
        let (l, more) = cut("一\n二\n三\n\n", wide, 3);
        assert!(!more && !l.iter().any(|l| l.contains('…')), "{l:?}");
        // One long paragraph cut: one ellipsis, not two.
        let long = "很长的一段评论".repeat(40);
        let (l, more) = cut(&long, 400, 2);
        assert!(more && l.len() == 2 && l[1].ends_with('…') && !l[1].ends_with("……"), "{l:?}");
        // A last line that fills the width: shortened to make room for the ellipsis.
        let tight = a.fonts.width(T_META, "第三段");
        let (l, more) = cut("第一段\n第二段\n第三段\n第四段", tight, 3);
        assert!(more && l[2].ends_with('…'), "{l:?}");
        assert!(l.iter().all(|x| a.fonts.width(T_META, x) <= tight), "{l:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 继续阅读 of a comic whose chapter read last was read to its last page: the next chapter
    /// (as reading on from that page would); a chapter not finished, the last one, or one whose
    /// page count is not known here, that chapter.
    /// The chapter list marks how far each chapter was read: a line along the bottom of its
    /// button, whole when finished, part of the way when not; nothing for one with no record
    /// (never read, or read so long ago that its place was let go).
    #[test]
    fn the_chapter_list_shows_how_far_each_chapter_was_read() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-ep-marks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let c = comic(1);
        for (order, page) in [(1u64, 9usize), (2, 4)] {
            crate::progress::Progress::new(Path::new(&a.state), &[format!("pica:{}:{order}", c.id)])
                .save(page, 0, &format!("{:04}.jpg", page + 1))
                .unwrap();
            let d = a.dir.join("cache").join(&c.id).join(order.to_string());
            std::fs::create_dir_all(&d).unwrap();
            let t = (1..=10).fold("title\tx\n".to_string(), |t, k| t + &format!("{k:04}.jpg\thttp://x/{k}\n"));
            std::fs::write(d.join("pages.tsv"), t).unwrap();
        }
        // Chapter 3: a place, but no page list here: how far is not known.
        crate::progress::Progress::new(Path::new(&a.state), &[format!("pica:{}:3", c.id)])
            .save(2, 0, "0003.jpg")
            .unwrap();
        a.stack.push(View::Comic(ComicView {
            comic: c.clone(),
            desc: String::new(),
            eps: (1..=4).map(|o| Ep { order: o, title: format!("第{o}话") }).collect(),
            screen: 0,
            offline: false,
            fav: None,
            liked: None,
            done: HashSet::new(),
            part: HashSet::new(),
            comments: 0,
            rev: false,
            updated: String::new(),
            jump: Box::default(),
        }));
        a.render();
        let w = a.canvas.w;
        // The chapter's own button (the last target that reads it: 开始阅读 comes first).
        let rect = |o: u64| a.hits.iter().rev().find(|(_, h)| *h == Act::Read(o)).map(|(r, _)| *r).unwrap();
        let bar = |o: u64, f: f32| {
            let r = rect(o);
            let x = r.x + 14 + ((r.w - 28) as f32 * f) as usize;
            a.canvas.px[(r.y + r.h - 12) * w + x.min(r.x + r.w - 15)]
        };
        assert_eq!((bar(1, 0.05), bar(1, 0.95)), (BLACK, BLACK), "finished: all along");
        assert_eq!((bar(2, 0.05), bar(2, 0.3), bar(2, 0.9)), (BLACK, BLACK, WHITE), "page 5 of 10: half way");
        assert_ne!(bar(3, 0.05), BLACK, "how far not known: nothing");
        assert_ne!(bar(4, 0.05), BLACK, "never read: nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The reader menu's list knows how far each chapter (online) or book (a local folder) was
    /// read: finished, part of the way, or not known.
    #[test]
    fn the_reader_list_knows_how_far_each_was_read() {
        let dir = std::env::temp_dir().join(format!("kpw6-menu-parts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        let state = Path::new(&a.state);
        for (o, at) in [(1u64, 9usize), (2, 4), (3, 1)] {
            crate::progress::Progress::new(state, &[format!("pica:cc:{o}")]).save(at, 0, "x").unwrap();
            if o < 3 {
                let d = a.dir.join("cache").join("cc").join(o.to_string());
                std::fs::create_dir_all(&d).unwrap();
                let t = (1..=10).fold("title\tx\n".to_string(), |t, k| t + &format!("{k:04}.jpg\thttp://x/{k}\n"));
                std::fs::write(d.join("pages.tsv"), t).unwrap();
            }
        }
        assert_eq!(a.chapter_parts("cc", &[1, 2, 3, 4]), [Some(1.0), Some(0.5), None, None]);
        let z = crate::book::tests::zip(&[("1.png", &b"x"[..], false), ("2.png", &b"y"[..], false)]);
        let books: Vec<shelf::Item> = ["a", "b", "c"]
            .iter()
            .map(|n| {
                let p = dir.join(format!("{n}.cbz"));
                std::fs::write(&p, &z).unwrap();
                shelf::Item { path: p, name: n.to_string(), kind: shelf::Kind::Book(2) }
            })
            .collect();
        crate::progress::Progress::new(state, &[books[0].arg()]).save(1, 0, "a.cbz:2.png").unwrap();
        crate::progress::Progress::new(state, &[books[1].arg()]).save(0, 0, "b.cbz:1.png").unwrap();
        assert_eq!(a.book_parts(&books), [Some(1.0), Some(0.5), None]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn going_on_with_the_next_chapter_when_the_last_was_finished() {
        let dir = std::env::temp_dir().join(format!("kpw6-next-ep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        let id = "c0ffee";
        let eps: Vec<Ep> = [1, 2, 3].iter().map(|&o| Ep { order: o, title: String::new() }).collect();
        let left = |order: u64, page: usize| {
            pica_cli::last_ep_store(&a.dir, id).save(order as usize, 0, "").unwrap();
            crate::progress::Progress::new(Path::new(&a.state), &[format!("pica:{id}:{order}")])
                .save(page, 0, &format!("{:04}.jpg", page + 1))
                .unwrap();
        };
        let list = |order: u64| {
            let d = a.dir.join("cache").join(id).join(order.to_string());
            std::fs::create_dir_all(&d).unwrap();
            let t = (1..=10).fold("title\tx\n".to_string(), |t, k| t + &format!("{k:04}.jpg\thttp://x/{k}\n"));
            std::fs::write(d.join("pages.tsv"), t).unwrap();
        };
        let goes = |a: &App| a.resume(id, &eps).map(|(e, on)| (e.order, on));
        left(2, 9);
        assert_eq!(goes(&a), Some((2, true)), "pages not known: that chapter");
        list(2);
        list(3);
        assert_eq!(goes(&a), Some((3, true)));
        // The home screen's card says so, from the chapters saved with the comic.
        std::fs::write(a.dir.join("cache").join(id).join("eps.tsv"), "1\t一\n2\t二\n3\t三\n").unwrap();
        let o = a.resume(id, &saved_eps(&a.dir, id)).map(|(e, _)| e.order);
        assert_eq!(o.map(|o| a.continue_label(id, o)).as_deref(), Some("继续阅读 · 第 3 话"));
        left(2, 4);
        assert_eq!(goes(&a), Some((2, true)), "not finished");
        left(3, 9);
        assert_eq!(goes(&a), Some((3, true)), "the last chapter");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 继续阅读 of a comic read to the end of its last chapter: caught up (the card says so and
    /// opens the comic), finished (完结) or not; back to going on once a chapter after it is
    /// saved with the comic, or 追更 found more chapters than are saved here.
    #[test]
    fn a_comic_read_to_its_last_chapter_is_caught_up() {
        let dir = std::env::temp_dir().join(format!("kpw6-caught-up-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        let mut c = comic(1);
        let left = |order: u64, page: usize| {
            pica_cli::last_ep_store(&a.dir, &c.id).save(order as usize, 0, "").unwrap();
            crate::progress::Progress::new(Path::new(&a.state), &[format!("pica:{}:{order}", c.id)])
                .save(page, 0, &format!("{:04}.jpg", page + 1))
                .unwrap();
            let d = a.dir.join("cache").join(&c.id).join(order.to_string());
            std::fs::create_dir_all(&d).unwrap();
            let t = (1..=10).fold("title\tx\n".to_string(), |t, k| t + &format!("{k:04}.jpg\thttp://x/{k}\n"));
            std::fs::write(d.join("pages.tsv"), t).unwrap();
        };
        let eps = |n: u64| {
            let t = (1..=n).fold(String::new(), |t, k| t + &format!("{k}\t第{k}话\n"));
            std::fs::write(a.dir.join("cache").join(&c.id).join("eps.tsv"), t).unwrap();
        };
        left(3, 4);
        eps(3);
        assert_eq!(a.comic_card(&c), (3, Go::Here));
        left(2, 9);
        assert_eq!(a.comic_card(&c), (3, Go::Next));
        left(3, 9);
        assert_eq!(a.comic_card(&c), (3, Go::Done));
        assert_eq!(a.card_label(&c, 3, Go::Done), "追到最新 · 第 3 话");
        c.finished = true;
        assert_eq!(a.card_label(&c, 3, Go::Done), "读完了 · 已完结");
        c.finished = false;
        // 追更 found a fourth chapter, not saved here yet: going on again.
        a.got_updates(&[Comic { eps: 4, ..c.clone() }]);
        assert_eq!(a.comic_card(&c), (3, Go::New));
        assert_eq!(a.card_label(&c, 3, Go::New), "继续阅读 · 有新的一话");
        // Saved with the comic (its page was opened): the next chapter.
        eps(4);
        assert_eq!(a.comic_card(&c), (4, Go::Next));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn going_on_with_a_comic_whose_last_chapter_was_taken_down() {
        let eps: Vec<Ep> = [1, 2, 3].iter().map(|&o| Ep { order: o, title: String::new() }).collect();
        let at = |last| resume_ep(&eps, last).map(|(e, on)| (e.order, on));
        assert_eq!(at(None), Some((1, false)));
        assert_eq!(at(Some(2)), Some((2, true)));
        // Read up to chapter 5 of 5; two were taken down since: the last one there now.
        assert_eq!(at(Some(5)), Some((3, true)));
        // Only later chapters listed (numbering starts higher): the first.
        let later: Vec<Ep> = [4, 5].iter().map(|&o| Ep { order: o, title: String::new() }).collect();
        assert_eq!(resume_ep(&later, Some(2)).map(|(e, on)| (e.order, on)), Some((4, false)));
        assert!(resume_ep(&[], Some(2)).is_none());
        // On the comic screen: the button goes on with the last chapter there, not back to the first.
        if Fonts::for_test().is_none() {
            return;
        }
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-resume-gone");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let id = "aaaaaaaaaaaaaaaaaaaaaaaa";
        pica_cli::last_ep_store(&dir, id).save(5, 0, "").unwrap();
        a.open_comic(id).unwrap();
        a.render();
        // The big button is the first chapter to tap (the chapter list comes under it).
        let first = a.hits.iter().find_map(|(_, x)| if let Act::Read(o) = x { Some(*o) } else { None });
        assert_eq!(first, Some(2));
    }

    #[test]
    fn an_offline_comic_is_loaded_again_in_place() {
        if Fonts::for_test().is_none() {
            return;
        }
        use std::sync::atomic::Ordering;
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-comic-reload");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let id = "aaaaaaaaaaaaaaaaaaaaaaaa";
        let top = |a: &App| match a.stack.last() {
            Some(View::Comic(v)) => (v.offline, v.eps.len(), a.stack.len()),
            _ => panic!("no comic on top"),
        };
        // Seen online once: details and chapters saved.
        a.open_comic(id).unwrap();
        let (offline, eps, _) = top(&a);
        assert!(!offline && eps == 2);
        a.stack.truncate(1);
        // Opened with the server out of reach: what is saved, marked, with a button to try again.
        f.down.store(true, Ordering::SeqCst);
        a.open_comic(id).unwrap();
        let (offline, eps, depth) = top(&a);
        assert!(offline && eps == 2);
        a.render();
        check_hits(&a);
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Reload));
        assert!(!a.hits.iter().any(|(_, x)| *x == Act::ToggleFav));
        // Tried again, still out of reach: the saved details stay, nothing more on the stack.
        a.act(Act::Reload).unwrap();
        let (offline, _, d) = top(&a);
        assert!(offline && d == depth);
        // The network back: the details as the server has them now, in their place.
        f.down.store(false, Ordering::SeqCst);
        a.act(Act::Reload).unwrap();
        let (offline, eps, d) = top(&a);
        assert!(!offline && eps == 2 && d == depth);
        a.render();
        check_hits(&a);
        assert!(!a.hits.iter().any(|(_, x)| *x == Act::Reload));
        assert!(a.hits.iter().any(|(_, x)| *x == Act::ToggleFav));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 收藏 or 喜欢 tapped while the server cannot be had: an error, and nothing shows as switched
    /// (the button, the count, 我的收藏 open below and its offline copy, 追更); tapped again with
    /// the server back, it switches.
    #[test]
    fn a_favourite_or_like_that_fails_switches_nothing() {
        if Fonts::for_test().is_none() {
            return;
        }
        use std::sync::atomic::Ordering;
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-toggle-fails");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let id = "aaaaaaaaaaaaaaaaaaaaaaaa";
        // 我的收藏 open (and kept for offline), the comic's details on top of it.
        a.act(Act::Fav).unwrap();
        let kept = a.saved_list_path(&Source::Fav).unwrap();
        let kept_before = std::fs::read_to_string(&kept).unwrap();
        a.open_comic(id).unwrap();
        let state = |a: &App| {
            let Some(View::Comic(v)) = a.stack.last() else { panic!("no comic on top") };
            let fav_list = a.stack.iter().find_map(|v| match v {
                View::List(l) if matches!(l.src, Source::Fav) => Some((l.items.len(), l.total)),
                _ => None,
            });
            (v.fav, v.liked, v.comic.likes, fav_list, a.fav_off.len())
        };
        let before = state(&a);
        f.down.store(true, Ordering::SeqCst);
        let Err(e) = a.act(Act::ToggleFav) else { panic!("switched with the server out of reach") };
        assert!(!e.is_empty());
        assert!(a.act(Act::ToggleLike).is_err());
        assert_eq!(state(&a), before);
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), kept_before);
        a.render();
        check_hits(&a);
        assert!(a.hits.iter().any(|(_, x)| *x == Act::ToggleFav), "still offered");
        // The server back: 收藏 switches, and 我的收藏 below has it first.
        f.down.store(false, Ordering::SeqCst);
        a.act(Act::ToggleFav).unwrap();
        let after = state(&a);
        assert_eq!(after.0, Some(true));
        assert_eq!(after.3, before.3.map(|(n, t)| (n + 1, t + 1)));
        assert_eq!(comics_from_tsv(&std::fs::read_to_string(&kept).unwrap())[0].id, id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A comic with new chapters taken out of the favourites is no longer counted in 追更 · N on
    /// the home screen, nor listed in 追更 if that is open, before 追更 is looked at again.
    #[test]
    fn a_comic_taken_out_of_the_favourites_leaves_the_follow_count() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-fav-updates");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let fav = |i: usize| format!("f{i:023x}");
        let (mut c3, mut c4) = (comic(3), comic(4));
        (c3.id, c4.id) = (fav(3), fav(4));
        // Both read at 2 chapters; the favourites have 5 now (as 追更 found them).
        a.add_recent(&Comic { eps: 2, ..c3.clone() }, 2);
        a.add_recent(&Comic { eps: 2, ..c4.clone() }, 2);
        *a.updates.borrow_mut() = Some([(fav(3), 5), (fav(4), 5)].into_iter().collect());
        assert_eq!(a.news(), 2);
        // 追更 open on its last screen, where only this comic is.
        let rows = a.rows_per_screen();
        let mut listed = vec![Comic { eps: 5, ..c4.clone() }];
        listed.extend((10..9 + rows).map(comic));
        listed.push(Comic { eps: 5, ..c3.clone() });
        let left: Vec<String> = listed[..rows].iter().map(|c| c.id.clone()).collect();
        a.stack.push(View::List(ListView {
            title: "追更".into(),
            src: Source::Updates,
            total: listed.len(),
            items: listed,
            server_page: 1,
            server_pages: 1,
            screen: 1,
            local: vec![],
            right: String::new(),
            confirm: None,
            sort: "",
            stamp: None,
            dropped: 0,
        }));
        a.stack.push(View::Comic(ComicView {
            comic: c3,
            desc: String::new(),
            eps: Vec::new(),
            screen: 0,
            offline: false,
            fav: Some(true),
            liked: None,
            done: HashSet::new(),
            part: HashSet::new(),
            comments: 0,
            rev: false,
            updated: String::new(),
            jump: Box::default(),
        }));
        a.act(Act::ToggleFav).unwrap();
        a.act(Act::Back).unwrap();
        match a.stack.last() {
            Some(View::List(l)) => {
                assert_eq!(l.items.iter().map(|c| c.id.clone()).collect::<Vec<_>>(), left);
                assert_eq!((l.total, l.screen), (rows, 0), "back to the screen left");
            }
            _ => panic!("not on 追更"),
        }
        assert_eq!(a.news(), 1, "追更 · N counts only the favourite left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 跳到… on a comic's page: a keypad in place of the chapters; the number found in the
    /// chapter names (`jump::find`), the list moved to its screen (倒序 too) and the chapter
    /// marked, not opened; what was found said over the list; 取消 changes nothing.
    #[test]
    fn jumping_to_a_chapter_on_the_comic_page() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-ep-jump-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let mut eps: Vec<Ep> = (1..=60).map(|o| Ep { order: o, title: format!("第{o}话") }).collect();
        eps.insert(10, Ep { order: 61, title: "第10.5话 番外".into() });
        let n = eps.len();
        a.stack.push(View::Comic(ComicView {
            comic: comic(1),
            desc: String::new(),
            eps,
            screen: 0,
            offline: true,
            fav: None,
            liked: None,
            done: HashSet::new(),
            part: HashSet::new(),
            comments: 0,
            rev: false,
            updated: String::new(),
            jump: Box::default(),
        }));
        let per = a.eps_per_screen();
        let depth = a.stack.len();
        let has = |a: &App, x: &Act| a.hits.iter().any(|(_, h)| h == x);
        let view = |a: &App| match a.stack.last() {
            Some(View::Comic(v)) => (v.screen, v.jump.typed.clone(), v.jump.found.clone()),
            _ => panic!("not on the comic"),
        };
        let typing = |a: &mut App, keys: &str| {
            a.act(Act::JumpEp).unwrap();
            a.render();
            check_hits(a);
            assert!(!has(a, &Act::Read(1)), "the keypad in place of the chapters");
            for c in keys.chars() {
                let k = if c == '.' { jump::Key::Dot } else { jump::Key::Digit(c) };
                a.act(Act::PadKey(k)).unwrap();
            }
            a.render();
        };
        a.render();
        check_hits(&a);
        assert!(has(&a, &Act::JumpEp));
        typing(&mut a, "45");
        assert_eq!(view(&a).1.as_deref(), Some("45"));
        a.act(Act::PadKey(jump::Key::Go)).unwrap();
        a.render();
        check_hits(&a);
        // 第45话 is the 46th (第10.5话 before it).
        assert_eq!(view(&a), (45 / per, None, Some((45, "第45话".to_string()))));
        assert!(has(&a, &Act::Read(45)), "on the screen shown, not opened");
        assert_eq!(a.stack.len(), depth);
        // No 第7.5话: the nearest, said; 10.5 by its name.
        typing(&mut a, "7.5");
        a.act(Act::PadKey(jump::Key::Go)).unwrap();
        assert_eq!(view(&a).2, Some((7, "没有第 7.5 话，最近的是“第7话”".to_string())));
        typing(&mut a, "10.5");
        a.act(Act::PadKey(jump::Key::Go)).unwrap();
        assert_eq!(view(&a).2.map(|f| f.0), Some(61));
        // 倒序: counted from the newest.
        a.act(Act::EpsOrder).unwrap();
        assert_eq!(view(&a).2, None, "a new order: nothing marked");
        typing(&mut a, "45");
        a.act(Act::PadKey(jump::Key::Go)).unwrap();
        assert_eq!(view(&a).0, (n - 1 - 45) / per);
        // 取消: as it was.
        let before = view(&a);
        typing(&mut a, "3");
        a.act(Act::PadKey(jump::Key::Cancel)).unwrap();
        assert_eq!(view(&a), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 已下载 with one comic on its last screen: deleting it there goes back to the screen
    /// before, not to a blank one.
    #[test]
    fn deleting_the_only_comic_on_the_last_cached_screen_goes_back_a_screen() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-del-last-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let rows = a.rows_per_screen();
        for i in 0..=rows {
            let cdir = dir.join("cache").join(format!("{i:024x}"));
            std::fs::create_dir_all(cdir.join("1")).unwrap();
            std::fs::write(cdir.join("1").join("0001.jpg"), [0u8; 100]).unwrap();
            std::fs::write(cdir.join("1").join("pages.tsv"), "#\n0001.jpg\thttp://x/1\n").unwrap();
            std::fs::write(cdir.join("eps.tsv"), "1\t第一话\n").unwrap();
        }
        a.act(Act::Cached).unwrap();
        a.render();
        check_hits(&a);
        a.act(Act::Next).unwrap();
        a.render();
        check_hits(&a);
        let state = |a: &App| match a.stack.last() {
            Some(View::List(l)) => (l.items.len(), l.screen),
            _ => panic!("not on 已下载"),
        };
        assert_eq!(state(&a), (rows + 1, 1));
        let rows_shown = |a: &App| a.hits.iter().filter(|(_, x)| matches!(x, Act::Delete(_))).count();
        assert_eq!(rows_shown(&a), 1, "one comic on the last screen");
        a.act(Act::Delete(rows)).unwrap();
        a.act(Act::Delete(rows)).unwrap();
        a.render();
        check_hits(&a);
        assert_eq!(state(&a), (rows, 0));
        assert_eq!(rows_shown(&a), rows, "the screen before, full");
        assert!(!a.hits.iter().any(|(_, x)| *x == Act::Next), "no screen after it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A comic taken out of the favourites while 追更 is looked at in the background (from the
    /// start: it goes through every page of 我的收藏) is not counted in 追更 · N when that look
    /// comes back with it; one added back is, as the look found it.
    #[test]
    fn a_follow_check_under_way_does_not_bring_back_a_comic_taken_out() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-fav-race");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let fav = |i: usize| format!("f{i:023x}");
        let (mut c3, mut c4) = (comic(3), comic(4));
        (c3.id, c4.id) = (fav(3), fav(4));
        a.add_recent(&Comic { eps: 2, ..c3.clone() }, 2);
        a.add_recent(&Comic { eps: 2, ..c4.clone() }, 2);
        let switch = |a: &mut App, c: &Comic| {
            a.stack.truncate(1);
            a.stack.push(View::Comic(ComicView {
                comic: c.clone(),
                desc: String::new(),
                eps: Vec::new(),
                screen: 0,
                offline: false,
                fav: None,
                liked: None,
                done: HashSet::new(),
                part: HashSet::new(),
                comments: 0,
                rev: false,
                updated: String::new(),
                jump: Box::default(),
            }));
            a.act(Act::ToggleFav).unwrap();
            a.stack.truncate(1);
        };
        // The look found both with 5 chapters, but the 3rd left the favourites before it came back.
        let found = [Comic { eps: 5, ..c3.clone() }, Comic { eps: 5, ..c4.clone() }];
        switch(&mut a, &c3);
        a.got_updates(&found);
        assert_eq!(a.news(), 1, "only the favourite left");
        // Back in the favourites (before the look came back): counted again.
        switch(&mut a, &c3);
        a.got_updates(&found);
        assert_eq!(a.news(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The search history: a word searched again goes back on top, once; 12 are kept, the
    /// oldest going first; a word listed twice (a file edited by hand) is kept once.
    #[test]
    fn the_search_history_keeps_each_word_once_and_the_newest_12() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-search-history");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        // (The fake server has no search: only the history matters here.)
        let search = |a: &mut App, kw: &str| {
            let _ = a.search(kw);
            a.stack.truncate(1);
        };
        for i in 1..=13 {
            search(&mut a, &format!("w{i}"));
        }
        let want = |ws: &[usize]| ws.iter().map(|i| format!("w{i}")).collect::<Vec<_>>();
        assert_eq!(a.search_history(), want(&[13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2]), "the newest 12");
        search(&mut a, " w5 ");
        assert_eq!(a.search_history(), want(&[5, 13, 12, 11, 10, 9, 8, 7, 6, 4, 3, 2]), "on top, once");
        std::fs::write(dir.join("search.txt"), "a\nb\na\nc\nb\n").unwrap();
        search(&mut a, "d");
        assert_eq!(a.search_history(), ["d", "a", "b", "c"], "each once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A category listed twice in blocked.txt (a file edited by hand) is blocked once: one tap on
    /// it in 屏蔽分类 shows its comics again, and blocked.txt keeps it no more.
    #[test]
    fn a_category_blocked_twice_is_shown_again_with_one_tap() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-blocked-twice-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("blocked.txt"), "全彩\n分类2\n全彩\n").unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        assert_eq!(a.blocked.len(), 2);
        let hidden = |a: &App| {
            let mut l = Listing { comics: (1..=3).map(comic).collect(), page: 1, pages: 1, total: 3 };
            hide_blocked(&a.blocked, &Source::All, &mut l)
        };
        assert_eq!(hidden(&a), 3);
        a.act(Act::Block("全彩".into())).unwrap();
        assert_eq!(hidden(&a), 0, "全彩 comics listed again");
        assert_eq!(std::fs::read_to_string(dir.join("blocked.txt")).unwrap(), "分类2\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Comments that fill their last page exactly: 下一页 goes through both pages, every comment
    /// shows once, and at the end there is no 下一页 and nothing more is asked for (the server
    /// has no page 3; asking for it would fail).
    #[test]
    fn comments_that_fill_the_last_page_exactly_end_there() {
        if Fonts::for_test().is_none() {
            return;
        }
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-comments-exact");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.stack.push(View::Comic(ComicView {
            comic: Comic { id: "cccccccccccccccccccccccc".into(), ..comic(3) },
            desc: String::new(),
            eps: Vec::new(),
            screen: 0,
            offline: false,
            fav: None,
            liked: None,
            done: HashSet::new(),
            part: HashSet::new(),
            comments: 40,
            rev: false,
            updated: String::new(),
            jump: Box::default(),
        }));
        a.act(Act::Comments).unwrap();
        let state = |a: &App| match a.stack.last() {
            Some(View::Comments(v)) => (v.items.len(), v.page, v.pages, v.end),
            _ => panic!("not on the comments"),
        };
        assert_eq!(state(&a), (20, 1, 2, 0));
        let mut taps = 0;
        loop {
            a.render();
            check_hits(&a);
            if !a.hits.iter().any(|(_, x)| *x == Act::Next) {
                break;
            }
            a.act(Act::Next).unwrap();
            taps += 1;
            assert!(taps < 100, "下一页 never ends");
        }
        let (n, page, pages, end) = state(&a);
        assert_eq!((n, page, pages, end), (40, 2, 2, 40), "both pages, all shown");
        let ids: HashSet<String> = match a.stack.last() {
            Some(View::Comments(v)) => v.items.iter().map(|c| c.id.clone()).collect(),
            _ => unreachable!(),
        };
        assert_eq!(ids.len(), 40, "each comment once");
        // A 下一页 swipe past the end asks for nothing and stays put.
        a.act(Act::Next).unwrap();
        a.render();
        assert_eq!(state(&a), (40, 2, 2, 40));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn covers_of_a_screen_left_are_not_fetched_and_failed_ones_wait() {
        use std::sync::atomic::{AtomicBool, Ordering};
        // A network that answers only when the test lets it, and then not at all (offline).
        struct Gate(std::sync::Mutex<Vec<String>>, AtomicBool);
        impl Fetch for Gate {
            fn fetch(&self, url: &str) -> Result<Vec<u8>, String> {
                self.0.lock().unwrap().push(url.to_string());
                while !self.1.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Err("network is unreachable".into())
            }
        }
        let dir = std::env::temp_dir().join(format!("kpw6-cover-queue-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let net = Arc::new(Gate(std::sync::Mutex::new(Vec::new()), AtomicBool::new(false)));
        let mut c = Covers::new(dir.join("covers"), net.clone());
        let n = Covers::THREADS;
        let ids: Vec<String> = (0..n + 4).map(|i| format!("{i:024x}")).collect();
        let url = |id: &str| format!("http://x/{id}.jpg");
        let asked = |net: &Gate| {
            let mut a = net.0.lock().unwrap().clone();
            a.sort();
            a
        };
        // A screen of n + 2 covers: n downloading (slowly: the network hangs), 2 waiting.
        for id in &ids[..n + 2] {
            c.want(id, &url(id));
        }
        assert_eq!((c.running.len(), c.queue.len()), (n, 2));
        // Turned to the next screen (a redraw drops the 2 waiting): its 2 covers start at once,
        // not after the slow downloads of the screen left.
        c.drop_queue();
        for id in &ids[n + 2..] {
            c.want(id, &url(id));
        }
        assert_eq!((c.running.len(), c.stale.len(), c.queue.len()), (2, n, 0));
        while net.0.lock().unwrap().len() < n + 2 {
            std::thread::sleep(Duration::from_millis(2));
        }
        net.1.store(true, Ordering::SeqCst);
        for _ in 0..2000 {
            c.poll();
            if !c.busy() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!c.busy());
        let mut want: Vec<String> = ids[..n].iter().chain(&ids[n + 2..]).map(|id| url(id)).collect();
        want.sort();
        assert_eq!(asked(&net), want, "the covers left waiting were fetched");
        // Offline: each failed cover waits before it is asked for again, however often the
        // screen is drawn.
        for _ in 0..5 {
            c.drop_queue();
            for id in &ids[n + 2..] {
                c.want(id, &url(id));
            }
            c.poll();
        }
        assert_eq!(net.0.lock().unwrap().len(), n + 2, "failed covers asked for again at once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn covers_download_together_but_decode_two_at_a_time() {
        // Downloads that all finish at the same moment, so their decodes would overlap.
        struct Png(Vec<u8>, std::sync::Barrier);
        impl Fetch for Png {
            fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
                self.1.wait();
                Ok(self.0.clone())
            }
        }
        let dir = std::env::temp_dir().join(format!("kpw6-cover-decodes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("c.png");
        let px = (0..1600 * 2400).map(|i| (i * 7 % 251) as u8).collect();
        ui::write_png(&Gray { w: 1600, h: 2400, px }, f.to_str().unwrap()).unwrap();
        let n = Covers::THREADS;
        let png = Png(std::fs::read(&f).unwrap(), std::sync::Barrier::new(n));
        let mut c = Covers::new(dir.join("covers"), Arc::new(png));
        let ids: Vec<String> = (0..2 * n).map(|i| format!("{i:024x}")).collect();
        for id in &ids {
            c.want(id, &format!("http://x/{id}.png"));
        }
        for _ in 0..2000 {
            c.poll();
            if !c.busy() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(ids.iter().all(|id| c.mem.contains_key(id)), "not every cover came");
        let peak = COVERS_DECODING_PEAK.load(Ordering::SeqCst);
        // Two at most (a large cover's decode peaks at ~27 MB on the PW6).
        assert!((1..=2).contains(&peak), "{peak} covers decoding at once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_local_cover_is_read_again_after_the_book_is_copied_over() {
        struct NoNet;
        impl Fetch for NoNet {
            fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
                Err("no network".into())
            }
        }
        let dir = std::env::temp_dir().join(format!("kpw6-cover-again-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let png = |w: usize| {
            let f = dir.join("p.png");
            ui::write_png(&Gray { w, h: w, px: vec![255; w * w] }, f.to_str().unwrap()).unwrap();
            std::fs::read(f).unwrap()
        };
        let book = dir.join("a.cbz");
        let (id, url) = ("local:a".to_string(), format!("local:{}", book.display()));
        let mut c = Covers::new(dir.join("covers"), Arc::new(NoNet));
        let load = |c: &mut Covers| {
            c.fresh(&id, &url);
            c.want(&id, &url);
            for _ in 0..500 {
                c.poll();
                if !c.busy() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            c.mem.get(&id).map(|g| g.w)
        };
        // Half copied: no cover, and asked for again it stays none.
        std::fs::write(&book, b"half a zip").unwrap();
        assert_eq!(load(&mut c), None);
        assert_eq!(load(&mut c), None);
        // Copied whole: its first page.
        std::fs::write(&book, crate::book::tests::zip(&[("1.png", &png(8), false)])).unwrap();
        assert_eq!(load(&mut c), Some(8));
        // A new version over it: the new first page, not the one kept in memory.
        std::fs::write(&book, crate::book::tests::zip(&[("1.png", &png(16), false)])).unwrap();
        assert_eq!(load(&mut c), Some(16));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A local book's cover is kept on disk, made small: the shelf opened again (after a new
    /// start too) shows it without decoding the book's first page again. It goes with the book
    /// when the book is moved or renamed, and a new version copied over gets its own.
    /// The covers kept on disk are trimmed oldest first, by when each was last shown: a cover
    /// still shown (a local book's, made from its first page, or one downloaded) outlives one
    /// made later and not shown since.
    #[test]
    fn covers_still_shown_outlive_the_trim() {
        let dir = std::env::temp_dir().join(format!("kpw6-cover-used-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let png = |shade: u8| {
            let f = dir.join("p.png");
            ui::write_png(&Gray { w: 8, h: 8, px: vec![shade; 64] }, f.to_str().unwrap()).unwrap();
            std::fs::read(f).unwrap()
        };
        struct Serve(Vec<u8>);
        impl Fetch for Serve {
            fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
                Ok(self.0.clone())
            }
        }
        let book = dir.join("a.cbz");
        std::fs::write(&book, crate::book::tests::zip(&[("1.png", &png(200), false)])).unwrap();
        let covers = dir.join("covers");
        let fetch: Arc<dyn Fetch> = Arc::new(Serve(png(50)));
        let load = |c: &mut Covers, id: &str, url: &str| {
            c.fresh(id, url);
            c.want(id, url);
            for _ in 0..500 {
                c.poll();
                if !c.busy() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(c.mem.contains_key(id), "{id} not loaded");
        };
        let local = format!("local:{}", book.display());
        let online = ("c".repeat(24), "https://img.test/c.jpg".to_string());
        let mut c = Covers::new(covers.clone(), fetch.clone());
        load(&mut c, &local, &local);
        load(&mut c, &online.0, &online.1);
        // Both made three days ago; one other cover made two days ago, not shown since.
        let ago = |days: u64| std::time::SystemTime::now() - Duration::from_secs(days * 86400);
        let files: Vec<PathBuf> = std::fs::read_dir(&covers).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(files.len(), 2);
        for f in &files {
            std::fs::File::open(f).unwrap().set_modified(ago(3)).unwrap();
        }
        let unused = covers.join("d".repeat(24));
        std::fs::write(&unused, png(9)).unwrap();
        std::fs::File::open(&unused).unwrap().set_modified(ago(2)).unwrap();
        // A new start shows the two again, from the copies on disk.
        let mut c = Covers::new(covers.clone(), fetch.clone());
        load(&mut c, &local, &local);
        load(&mut c, &online.0, &online.1);
        assert_eq!(c.local_decodes.load(Ordering::SeqCst), 0, "not from the copy on disk");
        let size = |p: &Path| std::fs::metadata(p).unwrap().len();
        let total: u64 = files.iter().map(|f| size(f)).sum::<u64>() + size(&unused);
        assert_eq!(pica_cli::trim_dir(&covers, total - 1, total - size(&unused)).0, 1);
        assert!(!unused.exists(), "the cover not shown since was kept");
        assert!(files.iter().all(|f| f.exists()), "a cover still shown was trimmed");
        // Made before the clock went back (its time a month ahead): shown, it is now again.
        let later = std::time::SystemTime::now() + Duration::from_secs(30 * 86400);
        for f in &files {
            std::fs::File::open(f).unwrap().set_modified(later).unwrap();
        }
        let mut c = Covers::new(covers.clone(), fetch.clone());
        load(&mut c, &local, &local);
        load(&mut c, &online.0, &online.1);
        for f in &files {
            let t = std::fs::metadata(f).unwrap().modified().unwrap();
            assert!(t < std::time::SystemTime::now() + Duration::from_secs(60), "{} left ahead", f.display());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_local_cover_is_kept_on_disk_and_follows_the_book() {
        struct NoNet;
        impl Fetch for NoNet {
            fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
                Err("no network".into())
            }
        }
        let dir = std::env::temp_dir().join(format!("kpw6-cover-kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Series")).unwrap();
        let png = |w: usize, shade: u8| {
            let f = dir.join("p.png");
            ui::write_png(&Gray { w, h: w, px: vec![shade; w * w] }, f.to_str().unwrap()).unwrap();
            std::fs::read(f).unwrap()
        };
        let book = |w: usize, shade: u8| {
            crate::book::tests::zip(&[("1.png", &png(w, shade), false), ("2.png", &png(4, 9), false)])
        };
        let covers = dir.join("covers");
        let load = |c: &mut Covers, path: &Path| {
            let (id, url) = (format!("local:{}", path.display()), format!("local:{}", path.display()));
            c.fresh(&id, &url);
            c.want(&id, &url);
            for _ in 0..500 {
                c.poll();
                if !c.busy() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            c.mem.get(&id).map(|g| (g.w, g.px[0]))
        };
        let kept = || {
            std::fs::read_dir(&covers)
                .map_or(0, |rd| rd.flatten().filter(|e| !e.file_name().to_string_lossy().starts_with('.')).count())
        };
        let a = dir.join("a.cbz");
        std::fs::write(&a, book(8, 255)).unwrap();
        let mut c = Covers::new(covers.clone(), Arc::new(NoNet));
        assert_eq!(load(&mut c, &a), Some((8, 255)));
        assert_eq!(c.local_decodes.load(Ordering::SeqCst), 1);
        assert_eq!(kept(), 1, "not kept on disk");
        // A new start: from the copy on disk.
        let mut c = Covers::new(covers.clone(), Arc::new(NoNet));
        assert_eq!(load(&mut c, &a), Some((8, 255)));
        assert_eq!(c.local_decodes.load(Ordering::SeqCst), 0, "the first page decoded again");
        // Moved into a folder and renamed: still the copy on disk, no second one.
        let b = dir.join("Series").join("第1卷.cbz");
        std::fs::rename(&a, &b).unwrap();
        let mut c = Covers::new(covers.clone(), Arc::new(NoNet));
        assert_eq!(load(&mut c, &b), Some((8, 255)));
        assert_eq!((c.local_decodes.load(Ordering::SeqCst), kept()), (0, 1));
        // A new version over it: its own cover, not the one kept.
        std::fs::write(&b, book(16, 0)).unwrap();
        assert_eq!(load(&mut c, &b), Some((16, 0)));
        assert_eq!(c.local_decodes.load(Ordering::SeqCst), 1);
        // A kept copy damaged on disk: made again from the book.
        for e in std::fs::read_dir(&covers).unwrap().flatten() {
            std::fs::write(e.path(), b"KPW6COV1 damaged").unwrap();
        }
        let mut c = Covers::new(covers.clone(), Arc::new(NoNet));
        assert_eq!(load(&mut c, &b), Some((16, 0)));
        assert_eq!(c.local_decodes.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An online cover kept on disk that does not decode (a whole-looking file with damage
    /// inside, or not a picture at all) is downloaded again, not shown blank on every visit; one
    /// cut short is downloaded again too.
    #[test]
    fn a_broken_online_cover_on_disk_is_downloaded_again() {
        struct Png(Vec<u8>, std::sync::atomic::AtomicUsize);
        impl Fetch for Png {
            fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
                self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(self.0.clone())
            }
        }
        let dir = std::env::temp_dir().join(format!("kpw6-cover-broken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("covers")).unwrap();
        let f = dir.join("p.png");
        ui::write_png(&Gray { w: 8, h: 8, px: vec![255; 64] }, f.to_str().unwrap()).unwrap();
        let net = Arc::new(Png(std::fs::read(&f).unwrap(), std::sync::atomic::AtomicUsize::new(0)));
        let load = |id: &str| {
            // A new Covers each time: as on the next start of the reader.
            let mut c = Covers::new(dir.join("covers"), net.clone());
            c.want(id, "https://img.example/cover.jpg");
            for _ in 0..500 {
                c.poll();
                if !c.busy() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            c.mem.get(id).map(|g| g.w)
        };
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
        jpeg.extend_from_slice(&[0x55; 300]);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        let cases: [(&str, Vec<u8>); 3] = [
            ("damaged", jpeg),
            ("garbage", b"not a picture at all".to_vec()),
            ("cut", net.0[..net.0.len() / 2].to_vec()),
        ];
        for (id, bytes) in cases {
            std::fs::write(dir.join("covers").join(id), &bytes).unwrap();
            let before = net.1.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(load(id), Some(8), "{id}");
            assert_eq!(net.1.load(std::sync::atomic::Ordering::SeqCst), before + 1, "{id}");
            // Kept whole now: the next start shows it with no download.
            assert_eq!(load(id), Some(8), "{id}");
            assert_eq!(net.1.load(std::sync::atomic::Ordering::SeqCst), before + 1, "{id}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cover whose JPEG data ends early (a piece missing: gray from there, though its end marker
    /// is there) is downloaded once more, kept or just downloaded, and shown whole; with the
    /// server's own copy like that, it is shown as it is and not downloaded on every start.
    #[test]
    fn a_cover_missing_a_piece_is_downloaded_again_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;
        struct Net(Mutex<Vec<Vec<u8>>>, AtomicUsize);
        impl Fetch for Net {
            fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
                self.1.fetch_add(1, Ordering::SeqCst);
                let mut q = self.0.lock().unwrap();
                Ok(if q.len() > 1 { q.remove(0) } else { q[0].clone() })
            }
        }
        let dir = std::env::temp_dir().join(format!("kpw6-cover-short-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("covers")).unwrap();
        let good = include_bytes!("../testdata/jpeg/huff.jpg").to_vec();
        let short = pica_cli::tests::short_jpeg();
        let net = Arc::new(Net(Mutex::new(vec![good.clone()]), AtomicUsize::new(0)));
        // As on a new start of the reader: a new Covers each time.
        let load = |id: &str| {
            let mut c = Covers::new(dir.join("covers"), net.clone());
            c.want(id, "https://img.example/cover.jpg");
            for _ in 0..500 {
                c.poll();
                if !c.busy() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            c.mem.get(id).map(|g| g.px.clone())
        };
        let hits = || net.1.load(Ordering::SeqCst);
        let whole = load("good").unwrap();
        assert_eq!(hits(), 1);
        let reply = |v: Vec<Vec<u8>>| *net.0.lock().unwrap() = v;
        // Kept short: downloaded once more, shown whole, kept whole.
        std::fs::write(dir.join("covers").join("kept"), &short).unwrap();
        assert!(load("kept").unwrap() == whole, "kept: still gray");
        assert_eq!(hits(), 2);
        assert_eq!(std::fs::read(dir.join("covers").join("kept")).unwrap(), good);
        // Downloaded short once (a glitch): asked again at once, shown whole.
        reply(vec![short.clone(), good.clone()]);
        assert!(load("glitch").unwrap() == whole, "glitch: still gray");
        assert_eq!(hits(), 4);
        // The server's copy is short: shown as it is, and not asked for again.
        reply(vec![short.clone()]);
        let gray = load("broken").unwrap();
        assert!(gray != whole, "the short copy decoded whole");
        assert_eq!(hits(), 6);
        assert!(load("broken").unwrap() == gray);
        assert_eq!(hits(), 6, "downloaded again on every start");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cover that failed to download (Wi-Fi off, the server busy) is not asked for again on
    /// every screen drawn, but is once a while has passed: with the network back it shows
    /// without restarting the reader.
    #[test]
    fn a_cover_that_failed_offline_is_downloaded_once_back_online() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        struct Net(Vec<u8>, AtomicBool, AtomicUsize);
        impl Fetch for Net {
            fn fetch(&self, _: &str) -> Result<Vec<u8>, String> {
                self.2.fetch_add(1, Ordering::SeqCst);
                if self.1.load(Ordering::SeqCst) {
                    Ok(self.0.clone())
                } else {
                    Err("network is unreachable".into())
                }
            }
        }
        let dir = std::env::temp_dir().join(format!("kpw6-cover-offline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("p.png");
        ui::write_png(&Gray { w: 8, h: 8, px: vec![255; 64] }, f.to_str().unwrap()).unwrap();
        let net = Arc::new(Net(std::fs::read(&f).unwrap(), AtomicBool::new(false), AtomicUsize::new(0)));
        let mut c = Covers::new(dir.join("covers"), net.clone());
        let load = |c: &mut Covers| {
            c.want("a", "https://img.example/a.jpg");
            for _ in 0..500 {
                c.poll();
                if !c.busy() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            c.mem.get("a").map(|g| g.w)
        };
        // Offline: no cover, and drawn again at once it is not asked for again.
        assert_eq!(load(&mut c), None);
        let tries = net.2.load(Ordering::SeqCst);
        assert!(tries >= 1);
        assert_eq!(load(&mut c), None);
        assert_eq!(net.2.load(Ordering::SeqCst), tries);
        // Back online, and a while later: drawn again, it comes.
        net.1.store(true, Ordering::SeqCst);
        c.retry = Duration::from_millis(50);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(load(&mut c), Some(8));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The shelf's order chip goes 名称 → 最近读 → 新拷入 → 名称, kept for the next start; in
    /// 新拷入 a book copied in since comes first.
    #[test]
    fn the_shelf_can_list_the_books_copied_in_last_first() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-arrived-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        let book = |p: &str| {
            std::fs::create_dir_all(shelf.join(p)).unwrap();
            std::fs::write(shelf.join(p).join("1.jpg"), p.as_bytes()).unwrap();
        };
        book("S/s1");
        book("b");
        book("c");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        let state = |a: &App| match a.stack.last() {
            Some(View::List(l)) => (l.sort, l.local.iter().map(|i| i.name.clone()).collect::<Vec<_>>()),
            _ => ("", Vec::new()),
        };
        assert_eq!(state(&a), ("name", vec!["S".into(), "b".into(), "c".into()]));
        a.act(Act::Sort).unwrap();
        assert_eq!(state(&a).0, "recent");
        a.act(Act::Sort).unwrap();
        assert_eq!(state(&a), ("arrived", vec!["S".into(), "b".into(), "c".into()]));
        a.render();
        check_hits(&a);
        assert!(App::sorts(&Source::Shelf(shelf.clone())).contains(&("arrived", "新拷入")));
        book("a");
        a.act(Act::Back).unwrap();
        a.open_shelf(&shelf, "本地漫画").unwrap();
        assert_eq!(state(&a), ("arrived", vec!["a".into(), "S".into(), "b".into(), "c".into()]));
        assert_eq!(std::fs::read_to_string(dir.join("shelf-sort.txt")).unwrap().trim(), "arrived");
        // The next start lists it so too; one more tap is 名称 again.
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        assert_eq!(state(&a).0, "arrived");
        a.act(Act::Sort).unwrap();
        assert_eq!(state(&a), ("name", vec!["S".into(), "a".into(), "b".into(), "c".into()]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Books copied onto the Kindle with a shelf folder on screen (over USB, the reader still
    /// running): the next tap lists the folder again, and a tap on a row that now holds another
    /// book opens nothing; back into a folder that changed meanwhile shows it as it is now.
    #[test]
    fn a_shelf_folder_changed_while_listed_is_listed_again() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-new-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        let book = |p: &str| {
            std::fs::create_dir_all(shelf.join(p)).unwrap();
            std::fs::write(shelf.join(p).join("1.jpg"), b"x").unwrap();
        };
        book("S/s1");
        book("b");
        book("c");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        let names = |a: &App| match a.stack.last() {
            Some(View::List(l)) => l.local.iter().map(|i| i.name.clone()).collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        assert_eq!(names(&a), ["S", "b", "c"]);
        let depth = a.stack.len();
        // "a" copied in: row 1 (b) now holds a. The tap only shows the new listing.
        book("a");
        assert!(matches!(a.act(Act::Open(1)), Ok(Flow::Redraw(true))));
        assert_eq!((a.stack.len(), names(&a)), (depth, vec!["S".into(), "a".into(), "b".into(), "c".into()]));
        // Into S; "d" copied into the shelf meanwhile: back shows it.
        a.act(Act::Open(0)).unwrap();
        assert_eq!(names(&a), ["s1"]);
        book("d");
        a.act(Act::Back).unwrap();
        assert_eq!(names(&a), ["S", "a", "b", "c", "d"]);
        // "e" copied in after the last row: row 1 is still a, and the tap opens it (here, with no
        // screen to read on).
        book("e");
        let e = a.act(Act::Open(1)).err().unwrap();
        assert!(e.contains("没有屏幕"), "{e}");
        assert_eq!(names(&a), ["S", "a", "b", "c", "d", "e"]);
        a.render();
        check_hits(&a);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Left on the home screen, or on the shelf once its covers are up (a book's, a folder's and
    /// one that cannot be made, from a broken archive), the app sleeps until a tap or the idle
    /// timeout: no short waits go on (#302 looked at the reader and the online screens).
    #[test]
    fn home_and_shelf_left_alone_sleep_until_a_tap() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-idle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        std::fs::create_dir_all(shelf.join("S")).unwrap();
        let png = |shade: u8| {
            let f = dir.join("p.png");
            ui::write_png(&Gray { w: 8, h: 8, px: vec![shade; 64] }, f.to_str().unwrap()).unwrap();
            std::fs::read(f).unwrap()
        };
        std::fs::write(shelf.join("a.cbz"), crate::book::tests::zip(&[("1.png", &png(9), false)])).unwrap();
        std::fs::write(shelf.join("S/1.cbz"), crate::book::tests::zip(&[("1.png", &png(99), false)])).unwrap();
        std::fs::write(shelf.join("broken.cbz"), crate::book::tests::zip(&[("1.png", b"not a picture", false)]))
            .unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        let (idle, quiet) = (Duration::from_secs(600), Duration::from_secs(30));
        a.render();
        assert_eq!(a.idle_wait(idle, quiet), idle - quiet, "home");
        a.open_shelf(&shelf, "本地漫画").unwrap();
        a.render();
        let until = Instant::now() + Duration::from_secs(10);
        while a.covers.busy() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
            a.update_covers().unwrap();
        }
        a.update_covers().unwrap();
        assert!(a.covers.mem.len() >= 2, "covers not made: {:?}", a.covers.mem.keys().collect::<Vec<_>>());
        assert_eq!(a.idle_wait(idle, quiet), idle - quiet, "shelf with its covers up");
        // Drawn again (as after a tap elsewhere): the cover that failed is not asked for again
        // at once, so nothing keeps the loop awake.
        a.render();
        a.update_covers().unwrap();
        assert_eq!(a.idle_wait(idle, quiet), idle - quiet, "shelf drawn again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A broken or half-copied archive on the shelf (listed as not opening): tapping it says so in
    /// plain words, and once it is copied whole it opens from the same listing.
    #[test]
    fn a_broken_archive_on_the_shelf_says_so() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-broken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        std::fs::create_dir_all(&shelf).unwrap();
        std::fs::write(shelf.join("a.cbz"), b"half a zip").unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        let depth = a.stack.len();
        let e = a.act(Act::Open(0)).err().unwrap();
        assert!(e.starts_with("「a」打不开"), "{e}");
        assert_eq!(a.stack.len(), depth);
        // Copied again, whole: it is listed again and opened (here, with no screen to read on).
        std::fs::write(shelf.join("a.cbz"), crate::book::tests::zip(&[("1.png", b"png", false)])).unwrap();
        let e = a.act(Act::Open(0)).err().unwrap();
        assert!(e.contains("没有屏幕"), "{e}");
        // Packed with a compression it cannot read: tapped, it says which and what to do.
        let z = crate::book::tests::zip(&[("1.png", b"png", false)]);
        let mut z = z;
        for i in 0..z.len() - 4 {
            match u32::from_le_bytes([z[i], z[i + 1], z[i + 2], z[i + 3]]) {
                0x0403_4b50 => z[i + 8..i + 10].copy_from_slice(&12u16.to_le_bytes()),
                0x0201_4b50 => z[i + 10..i + 12].copy_from_slice(&12u16.to_le_bytes()),
                _ => {}
            }
        }
        std::fs::write(shelf.join("a.cbz"), &z).unwrap();
        a.refresh_shelf();
        let e = a.act(Act::Open(0)).err().unwrap();
        assert!(e.starts_with("「a」打不开") && e.contains("bzip2") && e.contains("重新打包"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A CBZ cut short while it was copied (a ZIP from its start, its directory at the end
    /// missing): listed as not copied whole, and tapped, said so, with what to do; a file that is
    /// no ZIP at all keeps the plain line.
    #[test]
    fn a_half_copied_cbz_says_it_was_not_copied_whole() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-cut-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        std::fs::create_dir_all(&shelf).unwrap();
        let mut z = crate::book::tests::zip(&[("1.png", &[7u8; 400], false), ("2.png", &[8u8; 400], false)]);
        z.truncate(z.len() / 2);
        std::fs::write(shelf.join("a.cbz"), &z).unwrap();
        std::fs::write(shelf.join("b.cbz"), b"not a zip at all").unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        let Some(View::List(l)) = a.stack.last() else { panic!("no shelf") };
        let rows: Vec<String> = l.items.iter().map(|c| c.author.clone()).collect();
        assert_eq!(rows, ["打不开（没拷完整）", "打不开（没有图片，或者不是 ZIP）"]);
        let e = a.act(Act::Open(0)).err().unwrap();
        assert_eq!(e, format!("「a」打不开：{}。", crate::book::CUT_NOTE));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 搜索 on the shelf finds books and folders by name in it and its folders, typed on the
    /// screen keyboard; a book found opens from its own folder.
    #[test]
    fn the_shelf_finds_books_by_name() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-search-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        let z = crate::book::tests::zip(&[("1.png", &[7u8; 40][..], false), ("2.png", &[8u8; 40][..], false)]);
        for p in ["One Piece/Vol 01.cbz", "One Piece/Vol 02.cbz", "杂志/ＯＮＥ ＰＩＥＣＥ 特别篇.cbz", "Naruto.cbz"]
        {
            let f = shelf.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, &z).unwrap();
        }
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        a.render();
        assert!(a.hits.iter().any(|(_, x)| *x == Act::ShelfSearch), "the shelf offers 搜索");
        a.act(Act::ShelfSearch).unwrap();
        a.render();
        a.act(Act::ToggleCn).unwrap();
        for c in "piece".chars() {
            a.act(Act::Key(c)).unwrap();
        }
        a.act(Act::DoSearch).unwrap();
        let Some(View::List(l)) = a.stack.last() else { panic!("no finds") };
        assert_eq!(l.title, "找到 · piece");
        let rows: Vec<(String, String)> = l.items.iter().map(|c| (c.title.clone(), c.author.clone())).collect();
        assert_eq!(
            rows,
            [
                ("One Piece".to_string(), "文件夹 · 2 本".to_string()),
                ("ＯＮＥ ＰＩＥＣＥ 特别篇".to_string(), "CBZ · 2 页 · 杂志".to_string())
            ]
        );
        a.render();
        // The word is kept for next time; a word found nowhere says so.
        assert_eq!(a.shelf_search_history(), ["piece"]);
        // A book found: its own folder opens under the finds (no screen here to read it on).
        let e = a.act(Act::Open(1)).err().unwrap();
        assert!(e.contains("没有屏幕"), "{e}");
        let Some(View::List(l)) = a.stack.last() else { panic!("no folder") };
        assert!(matches!(&l.src, Source::Shelf(d) if *d == shelf.join("杂志")), "{:?}", l.src);
        a.act(Act::Back).unwrap();
        a.act(Act::Back).unwrap();
        let Some(View::Search(v)) = a.stack.last() else { panic!("no search") };
        assert!(v.local.is_some());
        a.act(Act::SearchWord("bleach".into())).unwrap();
        let Some(View::List(l)) = a.stack.last() else { panic!("no finds") };
        assert!(l.items.is_empty());
        a.render();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A book left on its last page says 读完 on the shelf (read from the start again, it says
    /// how far again); a longer edition put in its place is read to where it was, not finished.
    #[test]
    fn a_finished_book_says_so_on_the_shelf() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-finished-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        std::fs::create_dir_all(&shelf).unwrap();
        let pages = |n: usize| -> Vec<u8> {
            let names: Vec<String> = (1..=n).map(|i| format!("{i}.png")).collect();
            let all: Vec<(&str, &[u8], bool)> = names.iter().map(|n| (n.as_str(), &b"x"[..], false)).collect();
            crate::book::tests::zip(&all)
        };
        std::fs::write(shelf.join("a.cbz"), pages(3)).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let book = shelf.join("a.cbz").to_string_lossy().into_owned();
        let state = a.state.clone();
        let at = |file: usize, sub: usize, name: &str| {
            crate::progress::Progress::new(Path::new(&state), std::slice::from_ref(&book))
                .save(file, sub, name)
                .unwrap()
        };
        let line = |a: &mut App| -> String {
            a.open_shelf(&shelf, "本地漫画").unwrap();
            let Some(View::List(l)) = a.stack.pop() else { panic!("no shelf") };
            l.items[0].author.clone()
        };
        at(1, 0, "a.cbz:2.png");
        assert_eq!(line(&mut a), "CBZ · 3 页 · 读到 2");
        at(2, 0, "a.cbz:3.png");
        assert_eq!(line(&mut a), "CBZ · 3 页 · 读完");
        // The last page a spread, left on either half of it: finished.
        at(2, 1, "a.cbz:3.png");
        assert_eq!(line(&mut a), "CBZ · 3 页 · 读完");
        // Read from the start again.
        at(0, 0, "a.cbz:1.png");
        assert_eq!(line(&mut a), "CBZ · 3 页 · 读到 1");
        // Finished, then a longer edition in its place: where it was is not its end now.
        at(2, 0, "a.cbz:3.png");
        std::fs::write(shelf.join("a.cbz"), pages(5)).unwrap();
        assert_eq!(line(&mut a), "CBZ · 5 页 · 读到 3");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A folder says how many of the books in it were read to the end, by the rule a book's
    /// own 读完 goes by.
    #[test]
    fn a_folder_says_how_many_books_were_finished() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-folder-done-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        let series = shelf.join("S");
        std::fs::create_dir_all(&series).unwrap();
        let z = crate::book::tests::zip(&[("1.png", &b"x"[..], false), ("2.png", &b"y"[..], false)]);
        for b in ["a", "b", "c"] {
            std::fs::write(series.join(format!("{b}.cbz")), &z).unwrap();
        }
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let line = |a: &mut App| -> String {
            a.open_shelf(&shelf, "本地漫画").unwrap();
            let Some(View::List(l)) = a.stack.pop() else { panic!("no shelf") };
            l.items[0].author.clone()
        };
        assert_eq!(line(&mut a), "文件夹 · 3 本");
        let state = a.state.clone();
        let save = |b: &str, file: usize, name: &str| {
            let arg = series.join(format!("{b}.cbz")).to_string_lossy().into_owned();
            crate::progress::Progress::new(Path::new(&state), &[arg])
                .save(file, 0, &format!("{b}.cbz:{name}"))
                .unwrap();
        };
        save("a", 1, "2.png");
        save("b", 0, "1.png");
        assert_eq!(line(&mut a), "文件夹 · 3 本 · 读完 1 本");
        save("c", 1, "2.png");
        save("b", 1, "2.png");
        assert_eq!(line(&mut a), "文件夹 · 3 本 · 读完 3 本");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Under 继续阅读 on the home screen, what was read before it, the last first: books of the
    /// shelf and comics read online together, each once, not the one 继续阅读 opens. A book gone
    /// is passed over, one moved or renamed is where it is now, a comic of a hidden category is
    /// left out, and 清空 (最近阅读) empties it until a book is read again. A tap goes on with it
    /// as 继续阅读 would: the next book of its folder when it was finished.
    /// The home screen has the clock and the battery beside its title, and says once when the
    /// battery is low: the note stays until the next tap, and does not come back at the same
    /// level.
    #[test]
    fn home_says_once_when_the_battery_is_low() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-home-low-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bat = dir.join("power").join("bd71827_bat");
        std::fs::create_dir_all(&bat).unwrap();
        std::fs::write(bat.join("capacity"), "18\n").unwrap();
        std::fs::write(bat.join("charging"), "0\n").unwrap();
        crate::power::TEST_ROOT.with(|r| *r.borrow_mut() = Some(dir.join("power")));
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.render();
        check_hits(&a);
        assert_eq!(a.low_note.as_deref(), Some("电量只剩 18%，记得充电"));
        // Drawn again (a cover came, say): still there.
        a.render();
        assert!(a.low_note.is_some());
        let dark =
            |a: &App| (HEAD + 40..HEAD + 90).any(|y| (PAD..PAD + 300).any(|x| a.canvas.px[y * a.canvas.w + x] < 128));
        assert!(dark(&a), "the note is drawn under the header");
        a.act(Act::Search).unwrap();
        assert_eq!(a.low_note, None, "a tap ends it");
        a.stack.truncate(1);
        a.render();
        assert_eq!(a.low_note, None, "said once at this level");
        crate::power::TEST_ROOT.with(|r| *r.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The clock and the battery in the header of every screen, after its title, only where
    /// they fit whole: never over the title, the back button or what is on the right. The low
    /// battery note stays the home screen's.
    #[test]
    fn every_header_has_the_clock_and_battery_where_they_fit() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-head-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let bat = dir.join("power").join("bd71827_bat");
        std::fs::create_dir_all(&bat).unwrap();
        std::fs::write(bat.join("capacity"), "15\n").unwrap();
        crate::power::TEST_ROOT.with(|r| *r.borrow_mut() = Some(dir.join("power")));
        let shelf = dir.join("comics");
        std::fs::create_dir_all(&shelf).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        a.render();
        check_hits(&a);
        let shown = a.head_status.clone().expect("on the shelf's header");
        assert!(shown.ends_with("电量 15%"), "{shown}");
        assert_eq!(a.low_note, None, "the note is the home screen's");
        // Where it is: after the title, clear of the back button and the right end.
        let r = a.head_status_at.unwrap();
        assert!(r.x >= 280 + a.fonts.width(T_HEAD, "本地漫画") && r.x + r.w <= a.w() - PAD, "{r:?}");
        assert!(a.hits.iter().all(|(h, _)| h.y >= HEAD || h.x + h.w <= r.x || h.x >= r.x + r.w), "over a button");
        // A title that takes the room: left out, the title whole.
        let long = "很长很长很长很长很长很长很长很长的书架文件夹名字";
        a.stack.pop();
        a.open_shelf(&shelf, long).unwrap();
        a.render();
        assert_eq!(a.head_status, None, "no room after a long title");
        // The home screen: once, beside its title; its low battery note still comes.
        a.stack.truncate(1);
        a.render();
        assert!(a.head_status.is_some());
        assert!(a.low_note.is_some(), "the note on the home screen");
        crate::power::TEST_ROOT.with(|r| *r.borrow_mut() = None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The home screen's line of how long was read: today and the last 7 days, from the
    /// reader's file; hidden by its setting; gone with 清空 of 最近阅读.
    #[test]
    fn home_says_how_long_was_read() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-home-time-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        assert_eq!(a.time_line(), None, "nothing read");
        let (today, _) = crate::readtime::today().unwrap();
        let (y, m, d) = today;
        std::fs::write(dir.join(crate::readtime::FILE), format!("{y:04}-{m:02}-{d:02}\t725\n")).unwrap();
        assert_eq!(a.time_line().as_deref(), Some("今天读了 12 分钟 · 近 7 天 12 分钟"));
        a.render();
        check_hits(&a);
        let i = crate::settings::ITEMS.iter().position(|i| i.key == "readtime").expect("a 阅读时长 setting");
        while a.settings.value("readtime") != "off" {
            a.settings.cycle(i).unwrap();
        }
        assert_eq!(a.time_line(), None, "hidden");
        while a.settings.value("readtime") != "on" {
            a.settings.cycle(i).unwrap();
        }
        // 清空, then 确认.
        a.act(Act::ClearRecent).unwrap();
        a.act(Act::ClearRecent).unwrap();
        assert_eq!(a.time_line(), None, "cleared with 最近阅读");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn home_lists_what_was_read_before() {
        let dir = std::env::temp_dir().join(format!("kpw6-home-recent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        std::fs::create_dir_all(shelf.join("S")).unwrap();
        let zip =
            |tag: u8| crate::book::tests::zip(&[("1.png", &[tag, 1][..], false), ("2.png", &[tag, 2][..], false)]);
        for (i, b) in ["S/v1.cbz", "S/v2.cbz", "a.cbz", "gone.cbz", "old.cbz"].iter().enumerate() {
            std::fs::write(shelf.join(b), zip(i as u8)).unwrap();
        }
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        let state = a.state.clone();
        let read_book = |b: &str, file: usize| {
            let arg = shelf.join(b).to_string_lossy().into_owned();
            let pages = crate::book::open(std::slice::from_ref(&arg)).unwrap();
            let name = pages[file].name();
            crate::progress::Progress::new(Path::new(&state), &[arg])
                .with_id(crate::book::identity(&pages))
                .save(file, 0, &name)
                .unwrap();
        };
        let read_comic = |a: &App, c: &Comic| {
            a.add_recent(c, c.eps as usize);
            crate::progress::Progress::new(Path::new(&a.state), &[format!("pica:{}:1", c.id)]).save(0, 0, "").unwrap();
        };
        let hidden = Comic { categories: vec!["分类1".into()], ..comic(3) };
        // Oldest first: old, gone, a comic of a hidden category, v1 to its end, comic 2, a, comic 1.
        read_book("old.cbz", 0);
        read_book("gone.cbz", 0);
        read_comic(&a, &hidden);
        read_book("S/v1.cbz", 1);
        read_comic(&a, &comic(2));
        read_book("a.cbz", 0);
        read_comic(&a, &comic(1));
        a.blocked.insert("分类1".into());
        std::fs::remove_file(shelf.join("gone.cbz")).unwrap();
        std::fs::rename(shelf.join("old.cbz"), shelf.join("S/old 改名.cbz")).unwrap();
        let names = |a: &App| a.recent_reads_in(&shelf).iter().map(Recent::name).collect::<Vec<_>>();
        // Comic 1 is what 继续阅读 opens.
        assert_eq!(names(&a), ["a", comic(2).title.as_str(), "v1", "old 改名"]);
        // On the home screen, below its buttons, a tile each (here the shelf of the home screen
        // is not this one: the comic only).
        if Fonts::for_test().is_some() {
            a.no_covers = true;
            a.render();
            check_hits(&a);
            if let Ok(p) = std::env::var("KPW6_SHOT") {
                ui::write_png(&a.canvas, &p).unwrap();
            }
            let tiles: Vec<usize> =
                a.hits.iter().filter_map(|(_, x)| if let Act::Again(i) = x { Some(*i) } else { None }).collect();
            assert_eq!(tiles, [0]);
        }
        // v1 was finished: a tap goes on with v2, as 继续阅读 would.
        match a.recent_reads_in(&shelf).get(2) {
            Some(Recent::Book(p)) => {
                let (_, b, next) = a.continue_book(p).unwrap();
                assert_eq!((b.name.as_str(), next), ("v2", Go::Next));
            }
            other => panic!("{:?}", other.map(Recent::name)),
        }
        // A book read last: 继续阅读 is that book, not listed below it.
        read_book("S/old 改名.cbz", 1);
        assert_eq!(names(&a)[0], comic(1).title);
        assert!(!names(&a).contains(&"old 改名".to_string()));
        // 清空: nothing listed, until a book is read again.
        a.stack.push(View::List(ListView {
            title: "最近阅读".into(),
            src: Source::Recent,
            total: 0,
            items: vec![],
            server_page: 1,
            server_pages: 1,
            screen: 0,
            local: vec![],
            right: String::new(),
            confirm: None,
            sort: "",
            stamp: None,
            dropped: 0,
        }));
        a.act(Act::ClearRecent).unwrap();
        a.act(Act::ClearRecent).unwrap();
        assert!(names(&a).is_empty(), "{:?}", names(&a));
        read_book("a.cbz", 1);
        read_book("S/v2.cbz", 0);
        assert_eq!(names(&a), ["a"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 清空 with the Kindle's storage full (or gone read-only): 最近阅读 and where each comic was
    /// left are still forgotten (only files are removed); what hides the home screen's
    /// 之前读的 could not be written, so that row is not hidden then.
    #[test]
    fn clearing_recent_works_with_the_disk_full() {
        let dir = std::env::temp_dir().join(format!("kpw6-clear-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.add_recent(&comic(1), 3);
        pica_cli::last_ep_store(&a.dir, &comic(1).id).save(2, 0, "").unwrap();
        a.stack.push(View::List(ListView {
            title: "最近阅读".into(),
            src: Source::Recent,
            total: 1,
            items: a.recent(),
            server_page: 1,
            server_pages: 1,
            screen: 0,
            local: vec![],
            right: String::new(),
            confirm: None,
            sort: "",
            stamp: None,
            dropped: 0,
        }));
        a.act(Act::ClearRecent).unwrap();
        crate::atomic::READ_ONLY.lock().unwrap().push(dir.clone());
        let r = a.act(Act::ClearRecent);
        crate::atomic::READ_ONLY.lock().unwrap().retain(|p| *p != dir);
        assert!(r.is_ok(), "{:?}", r.err());
        assert!(a.recent().is_empty());
        assert_eq!(pica_cli::last_ep(&a.dir, &comic(1).id), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 继续阅读, with the book read last finished: the next book of its folder, from its start;
    /// a book not finished, that book; the folder's last book finished, the folder is done
    /// (the card says so and opens the folder), until a new volume is copied in after it.
    #[test]
    fn continue_goes_on_to_the_next_book_when_the_last_was_finished() {
        let dir = std::env::temp_dir().join(format!("kpw6-continue-next-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        let series = shelf.join("S");
        std::fs::create_dir_all(&series).unwrap();
        let z = crate::book::tests::zip(&[("1.png", &b"x"[..], false), ("2.png", &b"y"[..], false)]);
        for b in ["v1", "v2", "v10"] {
            std::fs::write(series.join(format!("{b}.cbz")), &z).unwrap();
        }
        let a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        let save = |b: &str, file: usize| {
            let arg = series.join(format!("{b}.cbz")).to_string_lossy().into_owned();
            crate::progress::Progress::new(Path::new(&a.state), &[arg])
                .save(file, 0, &format!("{b}.cbz:{}.png", file + 1))
                .unwrap();
        };
        let goes = |a: &App| a.continue_local_in(&shelf).map(|(_, b, go)| (b.name, go));
        save("v1", 0);
        assert_eq!(goes(&a), Some(("v1.cbz".into(), Go::Here)));
        save("v1", 1);
        assert_eq!(goes(&a), Some(("v2".into(), Go::Next)));
        // In reading order (v2 before v10).
        save("v2", 1);
        assert_eq!(goes(&a), Some(("v10".into(), Go::Next)));
        save("v10", 1);
        assert_eq!(goes(&a), Some(("v10.cbz".into(), Go::Done)));
        // A new volume copied in after it: that one.
        std::fs::write(series.join("v11.cbz"), &z).unwrap();
        assert_eq!(goes(&a), Some(("v11".into(), Go::Next)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A shelf with books a.cbz, b.cbz (b read to its end, with a bookmark), folder S, and an
    /// app whose shelf is it, open on its listing.
    fn shelf_to_delete(tag: &str) -> (PathBuf, PathBuf, App) {
        let dir = std::env::temp_dir().join(format!("kpw6-del-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        std::fs::create_dir_all(shelf.join("S")).unwrap();
        let z = crate::book::tests::zip(&[("1.png", &b"x"[..], false), ("2.png", &b"y"[..], false)]);
        for b in ["a.cbz", "b.cbz", "S/v1.cbz"] {
            std::fs::write(shelf.join(b), &z).unwrap();
        }
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.shelf_root = shelf.clone();
        let arg = shelf.join("b.cbz").to_string_lossy().into_owned();
        crate::progress::Progress::new(Path::new(&a.state), std::slice::from_ref(&arg))
            .save(1, 0, "b.cbz:2.png")
            .unwrap();
        crate::marks::Marks::new(&crate::marks::beside(Path::new(&a.state)), &[arg])
            .toggle("2.png", &["1.png".into(), "2.png".into()])
            .unwrap();
        a.open_shelf(&shelf, "本地漫画").unwrap();
        a.render();
        (dir, shelf, a)
    }

    fn row_of(a: &App, name: &str) -> usize {
        match a.stack.last() {
            Some(View::List(l)) => l.local.iter().position(|i| i.name == name).expect(name),
            _ => panic!("not on the shelf"),
        }
    }

    fn turn_on_deleting(a: &mut App) {
        let i = crate::settings::ITEMS.iter().position(|i| i.key == "shelfdelete").expect("a 书架上删书 setting");
        while a.settings.value("shelfdelete") != "on" {
            a.settings.cycle(i).unwrap();
        }
    }

    /// Deleting a book on the shelf is off unless its setting is on: a long press then is a tap.
    /// On, a long press on a book (not a folder) asks.
    #[test]
    fn a_long_press_deletes_nothing_unless_turned_on() {
        if Fonts::for_test().is_none() {
            return;
        }
        let (dir, _, mut a) = shelf_to_delete("off");
        assert_eq!(a.settings.value("shelfdelete"), "off", "off at first");
        let b = row_of(&a, "b");
        assert_eq!(a.long_press(Act::Open(b), (300, 600)), Act::Open(b));
        turn_on_deleting(&mut a);
        assert_eq!(a.long_press(Act::Open(b), (300, 600)), Act::AskDelete(b, (300, 600)));
        let s = row_of(&a, "S");
        assert_eq!(a.long_press(Act::Open(s), (300, 600)), Act::Open(s), "a folder");
        assert_eq!(a.long_press(Act::Back, (300, 600)), Act::Back);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The question shows the whole name, the folder and the size; its 确认删除 is never where
    /// the long press was (pressed low or high); a tap on it too soon after, or tapped twice,
    /// deletes once at most; the file goes, and its place and bookmarks with it.
    #[test]
    fn deleting_a_book_asks_away_from_the_finger_and_only_once() {
        if Fonts::for_test().is_none() {
            return;
        }
        let (dir, shelf, mut a) = shelf_to_delete("ask");
        turn_on_deleting(&mut a);
        let depth = a.stack.len();
        let b = row_of(&a, "b");
        for at in [(300, 1400), (300, 300), (1100, 900)] {
            a.act(Act::AskDelete(b, at)).unwrap();
            a.render();
            check_hits(&a);
            match a.stack.last() {
                Some(View::Delete(v)) => {
                    assert_eq!(v.name, "b.cbz");
                    assert_eq!(v.plan.size, std::fs::metadata(shelf.join("b.cbz")).unwrap().len());
                }
                _ => panic!("no question"),
            }
            let ok = a.hits.iter().find(|(_, x)| *x == Act::ConfirmDelete).expect("确认删除").0;
            assert!(!ok.contains(at.0, at.1), "确认删除 under the finger at {at:?}: {ok:?}");
            assert!(
                a.hits.iter().any(|(r, x)| *x == Act::Back && r.contains(at.0, at.1))
                    || !a.hits.iter().any(|(r, _)| r.contains(at.0, at.1)),
                "the finger's place cancels or does nothing"
            );
            a.act(Act::Back).unwrap();
            assert_eq!(a.stack.len(), depth, "取消");
        }
        assert!(crate::progress::lines(Path::new(&a.state)).join("\n").contains("b.cbz"), "a place to forget");
        a.act(Act::AskDelete(b, (300, 1400))).unwrap();
        // At once, and again: too soon.
        a.act(Act::ConfirmDelete).unwrap();
        a.act(Act::ConfirmDelete).unwrap();
        assert!(shelf.join("b.cbz").exists(), "a tap right after the long press deletes nothing");
        if let Some(View::Delete(v)) = a.stack.last_mut() {
            v.shown -= CONFIRM_AFTER;
        }
        a.act(Act::ConfirmDelete).unwrap();
        a.act(Act::ConfirmDelete).unwrap();
        assert!(!shelf.join("b.cbz").exists());
        assert!(shelf.join("a.cbz").exists() && shelf.join("S/v1.cbz").exists(), "only that one");
        assert_eq!(a.stack.len(), depth, "back on the shelf");
        assert!(matches!(a.stack.last(), Some(View::List(l)) if !l.local.iter().any(|i| i.name == "b")));
        let had = |a: &App| crate::progress::lines(Path::new(&a.state)).join("\n");
        assert!(!had(&a).contains("b.cbz"), "its place forgotten: {}", had(&a));
        let marks = std::fs::read_to_string(crate::marks::beside(Path::new(&a.state))).unwrap_or_default();
        assert!(!marks.contains("b.cbz"), "its bookmarks forgotten: {marks}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Nothing is deleted when the file changed since the question, is a link, a folder or
    /// outside the comics folder, is the book being read, or the delete fails (then its place
    /// and bookmarks stay).
    #[test]
    fn deleting_a_book_refuses_what_it_should_not_touch() {
        if Fonts::for_test().is_none() {
            return;
        }
        let (dir, shelf, mut a) = shelf_to_delete("refuse");
        turn_on_deleting(&mut a);
        let confirm = |a: &mut App| {
            if let Some(View::Delete(v)) = a.stack.last_mut() {
                v.shown -= CONFIRM_AFTER;
            }
            a.act(Act::ConfirmDelete)
        };
        // Changed after the question: kept.
        let b = row_of(&a, "b");
        a.act(Act::AskDelete(b, (300, 1400))).unwrap();
        let z = crate::book::tests::zip(&[("1.png", &b"x"[..], false), ("2.png", &b"yy"[..], false)]);
        std::fs::write(shelf.join("b.cbz"), z).unwrap();
        assert!(confirm(&mut a).is_err());
        assert!(shelf.join("b.cbz").exists());
        a.stack.truncate(2);
        // The delete fails: place and bookmarks kept.
        a.refresh_shelf();
        let b = row_of(&a, "b");
        a.act(Act::AskDelete(b, (300, 1400))).unwrap();
        FAIL_DELETE.with(|f| f.set(true));
        assert!(confirm(&mut a).is_err());
        FAIL_DELETE.with(|f| f.set(false));
        assert!(shelf.join("b.cbz").exists());
        assert!(crate::progress::lines(Path::new(&a.state)).join("\n").contains("b.cbz"));
        assert!(std::fs::read_to_string(crate::marks::beside(Path::new(&a.state))).unwrap().contains("b.cbz"));
        a.stack.truncate(2);
        // The book being read (read last, not finished): not asked.
        let arg = shelf.join("a.cbz").to_string_lossy().into_owned();
        crate::progress::Progress::new(Path::new(&a.state), &[arg]).save(0, 0, "a.cbz:1.png").unwrap();
        a.refresh_shelf();
        let i = row_of(&a, "a");
        assert!(a.act(Act::AskDelete(i, (300, 1400))).is_err());
        assert!(!matches!(a.stack.last(), Some(View::Delete(_))));
        // Not a regular file in the comics folder.
        let out = dir.join("outside.cbz");
        std::fs::write(&out, b"x").unwrap();
        assert!(shelf::doomed(&shelf, &out).is_err(), "outside");
        assert!(shelf::doomed(&shelf, &shelf.join("S")).is_err(), "a folder");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&out, shelf.join("link.cbz")).unwrap();
            assert!(shelf::doomed(&shelf, &shelf.join("link.cbz")).is_err(), "a link");
            std::os::unix::fs::symlink(&dir, shelf.join("up")).unwrap();
            assert!(shelf::doomed(&shelf, &shelf.join("up/outside.cbz")).is_err(), "out through a link");
        }
        assert!(shelf::doomed(&shelf, &shelf.join("../outside.cbz")).is_err());
        let plan = shelf::doomed(&shelf, &shelf.join("a.cbz")).unwrap();
        std::fs::create_dir_all(dir.join("other")).unwrap();
        assert!(shelf::delete_book(&dir.join("other"), &plan).is_err(), "not in that comics folder");
        assert!(shelf.join("a.cbz").exists() && out.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A finished book opens at its start (held: its place kept until a page is turned); one
    /// half read, or never read, where it was left.
    #[test]
    fn a_finished_book_is_read_again_from_its_start() {
        let dir = std::env::temp_dir().join(format!("kpw6-read-again-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let book = dir.join("a.cbz");
        std::fs::write(&book, crate::book::tests::zip(&[("1.png", &b"x"[..], false), ("2.png", &b"y"[..], false)]))
            .unwrap();
        let a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        let it = shelf::Item { path: book.clone(), name: "a".into(), kind: shelf::Kind::Book(2) };
        assert!(!a.read_again(&it), "never read");
        let p = crate::progress::Progress::new(Path::new(&a.state), &[book.to_string_lossy().into_owned()]);
        p.save(0, 0, "a.cbz:1.png").unwrap();
        assert!(!a.read_again(&it), "half read");
        p.save(1, 0, "a.cbz:2.png").unwrap();
        assert!(a.read_again(&it), "finished");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A book with bookmarks says how many on its shelf line, after how far it was read; the
    /// longest such line still fits beside the cover.
    #[test]
    fn a_bookmarked_book_says_so_on_the_shelf() {
        let Some(fonts) = Fonts::for_test() else { return };
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-marks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        std::fs::create_dir_all(&shelf).unwrap();
        let pages =
            [("1.png", &[7u8; 40][..], false), ("2.png", &[8u8; 40][..], false), ("3.png", &[9u8; 40][..], false)];
        std::fs::write(shelf.join("a.cbz"), crate::book::tests::zip(&pages)).unwrap();
        std::fs::write(shelf.join("b.cbz"), crate::book::tests::zip(&pages)).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let names: Vec<String> = ["1.png", "2.png", "3.png"].map(String::from).to_vec();
        let book = shelf.join("a.cbz").to_string_lossy().into_owned();
        let m = crate::marks::Marks::new(&crate::marks::beside(Path::new(&a.state)), &[book]);
        m.toggle("1.png", &names).unwrap();
        m.toggle("3.png", &names).unwrap();
        a.open_shelf(&shelf, "本地漫画").unwrap();
        let Some(View::List(l)) = a.stack.last() else { panic!("no shelf") };
        let rows: Vec<String> = l.items.iter().map(|c| c.author.clone()).collect();
        assert_eq!(rows, ["CBZ · 3 页 · 书签 2 个", "CBZ · 3 页"]);
        let tw = 1272 - 2 * PAD - COVER.0 - 30;
        let longest = "EPUB · 9999 页插图 · 正文看不了 · 读到 9999 · 书签 99 个";
        assert_eq!(fonts.fit(T_META, longest, tw), longest);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A CBZ whose pictures carry a password, or are packed in a way not read here, says so on
    /// the shelf, and so does a text EPUB (a novel); tapped, it says what to do. A novel with
    /// many illustrations opens as them, and its line says the text is not shown.
    #[test]
    fn a_locked_or_oddly_packed_cbz_says_why_on_the_shelf() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-locked-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        std::fs::create_dir_all(&shelf).unwrap();
        let locked = crate::book::tests::zip_raw(&[
            (b"1.png", &[7u8; 400], false, 1, &[]),
            (b"2.png", &[8u8; 400], false, 1, &[]),
        ]);
        std::fs::write(shelf.join("a.cbz"), &locked).unwrap();
        // Stored pictures marked as BZip2 (12), in the local headers and the central directory.
        let mut bz = crate::book::tests::zip(&[("1.png", &[7u8; 400], false), ("2.png", &[8u8; 400], false)]);
        for i in 0..bz.len() - 4 {
            match &bz[i..i + 4] {
                b"PK\x03\x04" => bz[i + 8] = 12,
                b"PK\x01\x02" => bz[i + 10] = 12,
                _ => {}
            }
        }
        std::fs::write(shelf.join("b.cbz"), &bz).unwrap();
        std::fs::write(shelf.join("c.epub"), crate::book::tests::epub_of(12, 1)).unwrap();
        std::fs::write(shelf.join("d.epub"), crate::book::tests::epub_of(20, 30)).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        let Some(View::List(l)) = a.stack.last() else { panic!("no shelf") };
        let rows: Vec<String> = l.items.iter().map(|c| c.author.clone()).collect();
        assert_eq!(
            rows,
            ["打不开（有密码）", "打不开（压缩方式读不了）", "打不开（文字书）", "EPUB · 30 页插图 · 正文看不了"]
        );
        let e = a.act(Act::Open(2)).err().unwrap();
        assert_eq!(e, format!("「c」打不开：{}。", crate::book::TEXT_EPUB_NOTE));
        let e = a.act(Act::Open(0)).err().unwrap();
        assert_eq!(e, format!("「a」打不开：{}。", crate::book::LOCKED_NOTE));
        let e = a.act(Act::Open(1)).err().unwrap();
        assert!(e.starts_with("「b」打不开：图片用 ") && e.contains("压缩"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A CB7 that has a password, or pictures packed in a way not read here, says so on the shelf
    /// as a CBZ does; one that is empty or no 7z at all is broken (7z is read here), on the shelf
    /// and tapped, not "7z 格式这里读不了".
    #[test]
    fn locked_odd_and_broken_cb7s_say_why_on_the_shelf() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-cb7why-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        std::fs::create_dir_all(&shelf).unwrap();
        let td = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/7z");
        std::fs::copy(td.join("locked.cb7"), shelf.join("a.cb7")).unwrap();
        std::fs::copy(td.join("ppmd.cb7"), shelf.join("b.cb7")).unwrap();
        std::fs::write(shelf.join("c.cb7"), b"").unwrap();
        std::fs::write(shelf.join("d.cb7"), b"not a 7z at all").unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        let Some(View::List(l)) = a.stack.last() else { panic!("no shelf") };
        let rows: Vec<String> = l.items.iter().map(|c| c.author.clone()).collect();
        assert_eq!(
            rows,
            [
                "打不开（有密码）",
                "打不开（压缩方式读不了）",
                "打不开（没拷完整或者坏了）",
                "打不开（没拷完整或者坏了）"
            ]
        );
        for (k, t) in ["c", "d"].iter().enumerate() {
            let e = a.act(Act::Open(k + 2)).err().unwrap();
            assert_eq!(e, format!("「{t}」打不开：{}。", crate::sevenz::broken_note()));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 已下载 lists the space CB7 pages take in a row of its own, first, and that row's 删除
    /// (two taps, as for a comic) frees it, but for the pages of a book open now.
    #[test]
    fn cached_shows_cb7_pages_and_deletes_them_but_the_open_books() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-cached-7z-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // One book read before and closed (its folder as the extraction leaves it), one open.
        let root = crate::sevenz::root_in(&dir);
        let closed = root.join("1-0123456789abcdef");
        std::fs::create_dir_all(&closed).unwrap();
        std::fs::write(closed.join("0"), vec![0u8; 5000]).unwrap();
        let book = dir.join("open.cb7");
        std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/7z/other2.cb7"), &book).unwrap();
        let (b, pages) = crate::sevenz::open_in(&book, &root).unwrap();
        b.read(&pages[0]).unwrap();
        let open = b.dir().to_path_buf();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.act(Act::Cached).unwrap();
        let row = |a: &App| match a.stack.last() {
            Some(View::List(l)) => l.items.first().filter(|c| c.id == SEVENZ_ROW).map(|c| c.author.clone()),
            _ => None,
        };
        let meta = row(&a).expect("the 7z row first");
        assert!(meta.contains(" 本 · ") && meta.contains("正在读的留着"), "{meta}");
        a.act(Act::Delete(0)).unwrap();
        assert!(closed.exists(), "one tap only asks");
        a.act(Act::Delete(0)).unwrap();
        assert!(!closed.exists(), "deleted");
        assert!(open.exists(), "the open book's pages stay");
        assert!(row(&a).is_some(), "and are still counted");
        drop((b, pages));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Books copied over as RAR archives (CBR), a CBZ that is really a RAR inside, or a CB7 or
    /// CBT cut short: listed on the shelf, said there not to open and why, and tapped, what to
    /// do. A CBR that is a ZIP inside (common) opens as one, a whole CB7 as a 7z and a whole CBT
    /// as a TAR.
    #[test]
    fn rar_and_broken_7z_books_on_the_shelf_say_they_cannot_be_read() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-rar-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        std::fs::create_dir_all(shelf.join("Series")).unwrap();
        let rar = b"Rar!\x1a\x07\x01\x00 the rest of a RAR archive";
        std::fs::write(shelf.join("b.cbr"), rar).unwrap();
        std::fs::write(shelf.join("c.cb7"), b"7z\xbc\xaf\x27\x1c the rest of a 7-Zip archive").unwrap();
        std::fs::write(shelf.join("d.cbr"), crate::book::tests::zip(&[("1.png", b"png", false)])).unwrap();
        std::fs::write(shelf.join("e.cbz"), rar).unwrap();
        std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/7z/book.cb7"), shelf.join("f.cb7")).unwrap();
        let t = crate::tar::tests::tar(&[(b"p2.png", b"png", b'0'), (b"p1.png", b"png", b'0')]);
        std::fs::write(shelf.join("g.cbt"), t).unwrap();
        let mut cut = crate::tar::tests::tar(&[(b"p1.png", &[1u8; 900], b'0')]);
        cut.truncate(1000);
        std::fs::write(shelf.join("h.cbt"), cut).unwrap();
        // A folder holding only RAR books is still a folder on the shelf.
        std::fs::write(shelf.join("Series").join("v1.rar"), rar).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        let Some(View::List(l)) = a.stack.last() else { panic!("no shelf") };
        let rows: Vec<(String, String)> = l.items.iter().map(|c| (c.title.clone(), c.author.clone())).collect();
        let names: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(names, ["Series", "b", "c", "d", "e", "f", "g", "h"], "{rows:?}");
        // A RAR: its format is what it is not read for. A 7z or TAR is read here: one that does
        // not open is broken or cut short, not of the wrong format.
        assert_eq!(rows[2].1, "打不开（没拷完整或者坏了）", "{rows:?}");
        for (k, f) in [(1, "RAR"), (2, "7z"), (4, "RAR")] {
            assert!(k == 2 || rows[k].1.contains(&format!("{f} 格式")), "{rows:?}");
            let e = a.act(Act::Open(k)).err().unwrap();
            assert!(e.starts_with(&format!("「{}」打不开", rows[k].0)) && e.contains(f) && e.contains(".cbz"), "{e}");
        }
        assert!(rows[3].1.contains("1 页"), "{rows:?}");
        let e = a.act(Act::Open(3)).err().unwrap();
        assert!(e.contains("没有屏幕"), "{e}");
        assert!(rows[5].1.starts_with("CB7 · 3 页"), "{rows:?}");
        let e = a.act(Act::Open(5)).err().unwrap();
        assert!(e.contains("没有屏幕"), "{e}");
        // A TAR opens; one cut short says so.
        assert!(rows[6].1.starts_with("CBT · 2 页"), "{rows:?}");
        let e = a.act(Act::Open(6)).err().unwrap();
        assert!(e.contains("没有屏幕"), "{e}");
        assert_eq!(rows[7].1, "打不开（没拷完整或者坏了）", "{rows:?}");
        let e = a.act(Act::Open(7)).err().unwrap();
        assert!(e.contains("TAR 文件不完整") && e.contains(".cbz"), "{e}");
        // A whole 7z packed in a way it cannot read: not called broken.
        std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/7z/ppmd.cb7"), shelf.join("i.cb7")).unwrap();
        a.refresh_shelf();
        let Some(View::List(l)) = a.stack.last() else { panic!("no shelf") };
        let row = l.items.iter().find(|c| c.title == "i").unwrap();
        assert_eq!(row.author, "打不开（压缩方式读不了）");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A PDF copied into comics/ (named .pdf, or a .cbz that is a PDF inside): listed on the
    /// shelf as a PDF that does not open here, and tapped, where it does open (the Kindle's own
    /// reader) or how to make it a CBZ. A .pdf that is a ZIP inside opens as one.
    #[test]
    fn pdfs_on_the_shelf_say_where_they_can_be_read() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-pdf-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        std::fs::create_dir_all(shelf.join("Series")).unwrap();
        let pdf = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n1 0 obj << /Type /Catalog >> endobj\n";
        std::fs::write(shelf.join("a.pdf"), pdf).unwrap();
        std::fs::write(shelf.join("b.PDF"), pdf).unwrap();
        std::fs::write(shelf.join("c.cbz"), pdf).unwrap();
        std::fs::write(shelf.join("d.pdf"), crate::book::tests::zip(&[("1.png", b"png", false)])).unwrap();
        // A folder holding only PDFs is still a folder on the shelf.
        std::fs::write(shelf.join("Series").join("v1.pdf"), pdf).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        let Some(View::List(l)) = a.stack.last() else { panic!("no shelf") };
        let rows: Vec<(String, String)> = l.items.iter().map(|c| (c.title.clone(), c.author.clone())).collect();
        let names: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(names, ["Series", "a", "b", "c", "d"], "{rows:?}");
        assert!(rows[0].1.contains("1 本"), "{rows:?}");
        for k in 1..=3 {
            assert!(rows[k].1.contains("PDF 格式"), "{rows:?}");
            let e = a.act(Act::Open(k)).err().unwrap();
            assert!(e.starts_with(&format!("「{}」打不开", rows[k].0)), "{e}");
            assert!(e.contains("documents") && e.contains(".cbz") && !e.contains("解压"), "{e}");
        }
        assert!(rows[4].1.contains("1 页"), "{rows:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Books whose pictures are all in a format read nowhere here (HEIC from an iPhone, AVIF,
    /// BMP, TIFF): a folder, a CBZ, a CBT and a CB7 of them are listed as not opening, with the
    /// format, and tapped, say how to make them readable. A folder with one JPEG among them
    /// opens as usual.
    #[test]
    fn books_of_unread_picture_formats_say_which_format() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-heic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        for (d, names) in [("a", &["1.HEIC", "2.heic"][..]), ("e", &["1.bmp", "2.jpg"][..])] {
            std::fs::create_dir_all(shelf.join(d)).unwrap();
            for n in names {
                std::fs::write(shelf.join(d).join(n), b"pic").unwrap();
            }
        }
        std::fs::write(shelf.join("b.cbz"), crate::book::tests::zip(&[("x/1.avif", b"pic", false)])).unwrap();
        std::fs::write(shelf.join("c.cbt"), crate::tar::tests::tar(&[(b"1.tif", b"pic", b'0')])).unwrap();
        std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/7z/heic.cb7"), shelf.join("d.cb7")).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        let Some(View::List(l)) = a.stack.last() else { panic!("no shelf") };
        let rows: Vec<(String, String)> = l.items.iter().map(|c| (c.title.clone(), c.author.clone())).collect();
        let names: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
        assert_eq!(names, ["a", "b", "c", "d", "e"], "{rows:?}");
        for (k, f) in [(0, "HEIC"), (1, "AVIF"), (2, "TIFF"), (3, "HEIC")] {
            assert_eq!(rows[k].1, format!("打不开（图片是 {f} 格式）"), "{rows:?}");
            let e = a.act(Act::Open(k)).err().unwrap();
            assert!(e.starts_with(&format!("「{}」打不开：图片是 {f} 格式", rows[k].0)), "{e}");
            assert!(e.contains("JPEG 或 PNG"), "{e}");
        }
        assert!(rows[4].1.contains("1 页"), "{rows:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A ZIP, TAR or 7z that holds other books rather than pictures (a set of volumes packed
    /// for download): listed with how many books are inside, and tapped, says to unpack it on a
    /// computer and copy the books in one by one.
    #[test]
    fn a_pack_of_books_says_to_unpack_it() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-pack-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        std::fs::create_dir_all(&shelf).unwrap();
        let vol = crate::book::tests::zip(&[("1.png", b"png", false)]);
        let pack = crate::book::tests::zip(&[
            ("Set/v1.cbz", &vol, false),
            ("Set/v2.CBZ", &vol, false),
            ("Set/v3.cb7", b"7z", false),
            ("Set/readme.txt", b"hi", false),
        ]);
        std::fs::write(shelf.join("a.zip"), pack).unwrap();
        std::fs::write(
            shelf.join("b.cbt"),
            crate::tar::tests::tar(&[(b"v1.cbz", &vol, b'0'), (b"v2.zip", &vol, b'0')]),
        )
        .unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        let Some(View::List(l)) = a.stack.last() else { panic!("no shelf") };
        let rows: Vec<(String, String)> = l.items.iter().map(|c| (c.title.clone(), c.author.clone())).collect();
        assert_eq!(rows.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["a", "b"], "{rows:?}");
        for (k, n) in [(0, 3), (1, 2)] {
            assert_eq!(rows[k].1, format!("打不开（里面是 {n} 本书）"), "{rows:?}");
            let e = a.act(Act::Open(k)).err().unwrap();
            assert!(e.starts_with(&format!("「{}」打不开：里面是 {n} 本书", rows[k].0)), "{e}");
            assert!(e.contains("解开") && e.contains("comics"), "{e}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Kindle's own formats copied into comics/ (KCC makes them: .mobi, .azw3, .azw, .kfx, or a
    /// .cbz that is a MOBI inside): listed as such, and tapped, where they do open (the Kindle's
    /// own reader, from documents/).
    #[test]
    fn kindle_books_on_the_shelf_say_where_they_can_be_read() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-mobi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        std::fs::create_dir_all(&shelf).unwrap();
        // A PalmDB header: its name, then "BOOKMOBI" as type and creator at byte 60.
        let mut mobi = vec![0u8; 78];
        mobi[..6].copy_from_slice(b"Vol 01");
        mobi[60..68].copy_from_slice(b"BOOKMOBI");
        for n in ["a.mobi", "b.AZW3", "c.azw", "d.cbz"] {
            std::fs::write(shelf.join(n), &mobi).unwrap();
        }
        std::fs::write(shelf.join("e.kfx"), b"\xeaDRMION\xee and the rest").unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        let Some(View::List(l)) = a.stack.last() else { panic!("no shelf") };
        let rows: Vec<(String, String)> = l.items.iter().map(|c| (c.title.clone(), c.author.clone())).collect();
        assert_eq!(rows.iter().map(|r| r.0.as_str()).collect::<Vec<_>>(), ["a", "b", "c", "d", "e"], "{rows:?}");
        for (k, row) in rows.iter().enumerate() {
            assert_eq!(row.1, "打不开（Kindle 格式）", "{rows:?}");
            let e = a.act(Act::Open(k)).err().unwrap();
            assert!(e.starts_with(&format!("「{}」打不开", row.0)), "{e}");
            assert!(e.contains("documents") && e.contains("Kindle 自带的阅读器") && !e.contains(".cbz"), "{e}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An EPUB with copy protection (its pages encrypted): listed as such, and tapped, said so.
    #[test]
    fn a_copy_protected_epub_on_the_shelf_says_so() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-drm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        std::fs::create_dir_all(&shelf).unwrap();
        let enc = br#"<encryption><EncryptedData><EncryptionMethod Algorithm="http://www.w3.org/2001/04/xmlenc#aes128-cbc"/></EncryptedData></encryption>"#;
        let z = crate::book::tests::zip(&[("META-INF/encryption.xml", enc, false), ("1.jpg", b"x", false)]);
        std::fs::write(shelf.join("a.epub"), z).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        let Some(View::List(l)) = a.stack.last() else { panic!("no shelf") };
        assert_eq!(l.items[0].author, "打不开（有版权保护）");
        let e = a.act(Act::Open(0)).err().unwrap();
        assert_eq!(e, format!("「a」打不开：{}。", crate::book::DRM_NOTE));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A book or folder taken off the Kindle (over USB) while its folder was listed: tapping it
    /// says so plainly and lists the folder again, and a listed folder that is gone itself gives
    /// way to the one it was in.
    #[test]
    fn a_shelf_item_gone_since_listed_is_listed_again() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-shelf-gone-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shelf = dir.join("comics");
        std::fs::create_dir_all(shelf.join("S")).unwrap();
        for f in ["S/x.cbz", "b.cbz", "c.cbz"] {
            std::fs::write(shelf.join(f), b"x").unwrap();
        }
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        a.open_shelf(&shelf, "本地漫画").unwrap();
        let names = |a: &App| match a.stack.last() {
            Some(View::List(l)) => l.local.iter().map(|i| i.name.clone()).collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        assert_eq!(names(&a), ["S", "b", "c"]);
        let depth = a.stack.len();
        std::fs::remove_file(shelf.join("b.cbz")).unwrap();
        let e = a.act(Act::Open(1)).err().unwrap();
        assert!(e.contains("「b」已经不在"), "{e}");
        assert_eq!(names(&a), ["S", "c"]);
        // Into S; S then deleted whole: back to the shelf, listed without it.
        a.act(Act::Open(0)).unwrap();
        assert_eq!(names(&a), ["x"]);
        std::fs::remove_dir_all(shelf.join("S")).unwrap();
        let e = a.act(Act::Open(0)).err().unwrap();
        assert!(e.contains("「x」已经不在"), "{e}");
        assert_eq!(a.stack.len(), depth);
        assert_eq!(names(&a), ["c"]);
        a.render();
        check_hits(&a);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A download the expired login stopped while the reader was open: the hint comes up over
    /// the comic screen once the reader is closed (not lost with the reader's screen).
    #[test]
    fn an_expired_login_while_reading_is_said_after() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-read-expired-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let c = comic(7);
        a.stack.push(View::Comic(ComicView {
            comic: c.clone(),
            desc: String::new(),
            eps: vec![Ep { order: 1, title: String::new() }],
            screen: 0,
            offline: false,
            fav: None,
            liked: None,
            done: HashSet::new(),
            part: HashSet::new(),
            comments: 0,
            rev: false,
            updated: String::new(),
            jump: Box::default(),
        }));
        let r = a.take_downloads();
        r.ended.borrow_mut().push((c.id.clone(), DlStatus { finished: true, logged_out: true, ..Default::default() }));
        a.put_downloads(r);
        a.after_reading();
        assert!(matches!(a.stack.last(), Some(View::Message(m)) if m.ends_with(LOGIN_HINT)));
        let under = &a.stack[a.stack.len() - 2];
        assert!(matches!(under, View::Comic(v) if v.comic.id == c.id), "the comic screen went");
        // Said once.
        a.stack.pop();
        a.after_reading();
        assert!(matches!(a.stack.last(), Some(View::Comic(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A download stopped with a tap and its comic deleted while pages are still in flight: the
    /// delete waits for them as for the running download, so the comic does not come back.
    #[test]
    fn a_stopped_download_still_writing_is_waited_for_by_a_delete() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-dl-stopped-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let c = comic(7);
        let cdir = dir.join("cache").join(&c.id);
        std::fs::create_dir_all(cdir.join("1")).unwrap();
        std::fs::write(cdir.join("1").join("0001.jpg"), [0u8; 100]).unwrap();
        let status = Arc::new(std::sync::Mutex::new(DlStatus::default()));
        a.dl = Some(pica_cli::Download {
            id: c.id.clone(),
            orders: vec![1, 2],
            status: status.clone(),
            stop: Default::default(),
        });
        a.stack.push(View::Comic(ComicView {
            comic: c.clone(),
            desc: String::new(),
            eps: (1..=2).map(|o| Ep { order: o, title: String::new() }).collect(),
            screen: 0,
            offline: false,
            fav: None,
            liked: None,
            done: HashSet::new(),
            part: HashSet::new(),
            comments: 0,
            rev: false,
            updated: String::new(),
            jump: Box::default(),
        }));
        a.act(Act::Download).unwrap();
        assert!(a.dl.is_none() && a.stopping.len() == 1);
        a.stack.truncate(1);
        a.act(Act::Cached).unwrap();
        let i = match a.stack.last() {
            Some(View::List(l)) => l.items.iter().position(|x| x.id == c.id).unwrap(),
            _ => panic!("not a list"),
        };
        a.act(Act::Delete(i)).unwrap();
        a.act(Act::Delete(i)).unwrap();
        assert!(!cdir.exists() && a.stopping.is_empty() && a.deleting.len() == 1);
        // The page in flight lands after the delete; it goes once the download ends.
        std::fs::create_dir_all(cdir.join("1")).unwrap();
        std::fs::write(cdir.join("1").join("0002.jpg"), [0u8; 100]).unwrap();
        status.lock().unwrap().finished = true;
        a.finish_deletes().unwrap();
        assert!(!cdir.exists() && a.deleting.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn updates_download_their_new_chapters() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-updates-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.no_covers = true;
        let with = |i: usize, eps: u64| Comic { eps, ..comic(i) };
        // Read at 7 of now 10 chapters; at 4 of 6 (and downloading); at 2 of 2.
        for (i, was) in [(1, 7), (2, 4), (3, 2)] {
            a.add_recent(&comic(i), was);
        }
        a.dl = Some(pica_cli::Download {
            id: comic(2).id,
            orders: vec![5, 6],
            status: Default::default(),
            stop: Default::default(),
        });
        let items = vec![with(1, 10), with(2, 6), with(3, 2)];
        a.stack.push(View::List(ListView {
            title: "追更".into(),
            src: Source::Updates,
            total: 3,
            items,
            server_page: 1,
            server_pages: 1,
            screen: 0,
            local: vec![],
            right: String::new(),
            confirm: None,
            sort: "",
            stamp: None,
            dropped: 0,
        }));
        a.render();
        check_hits(&a);
        assert!(a.hits.iter().any(|(_, x)| *x == Act::DownloadUpdates));
        assert!(matches!(a.act(Act::DownloadUpdates), Ok(Flow::Redraw(false))));
        assert_eq!(a.dl_queue.iter().cloned().collect::<Vec<_>>(), vec![(comic(1).id, vec![8, 9, 10])]);
        // All on their way: nothing more to tap.
        a.render();
        assert!(!a.hits.iter().any(|(_, x)| *x == Act::DownloadUpdates));
        // 追更 · N at home: 2 with new chapters; one read up to date, 1.
        *a.updates.borrow_mut() = Some([(comic(1).id, 10), (comic(2).id, 6)].into_iter().collect());
        assert_eq!(a.news(), 2);
        a.add_recent(&comic(1), 10);
        assert_eq!(a.news(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A damaged byte in blocked.txt or search.txt costs that line only: the other blocked
    /// categories stay hidden, the other searches stay, and the next save drops the bad line.
    #[test]
    fn a_damaged_line_in_blocked_or_searches_loses_only_itself() {
        let dir = std::env::temp_dir().join(format!("kpw6-words-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("blocked.txt"),
            "分类1\n分\u{7c7b}2\n".as_bytes().iter().chain(b"x\xff\n").copied().collect::<Vec<u8>>(),
        )
        .unwrap();
        std::fs::write(dir.join("search.txt"), b"one\nt\xfeo\nthree\n").unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        assert_eq!(a.blocked.iter().map(String::as_str).collect::<Vec<_>>(), ["分类1", "分类2"]);
        assert_eq!(a.search_history(), ["one", "three"]);
        a.no_covers = true;
        a.stack.push(View::Cats { names: vec!["分类3".into()], screen: 0, block: true });
        a.act(Act::Block("分类3".into())).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("blocked.txt")).unwrap(), "分类1\n分类2\n分类3\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A reply with no chapters (a server hiccup) leaves a comic's saved chapters showing and
    /// keeps them for reading offline.
    #[test]
    fn a_reply_with_no_chapters_keeps_the_saved_ones() {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let api = format!("http://{}/", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(mut s) = s else { continue };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(k) => buf.extend_from_slice(&tmp[..k]),
                    }
                }
                let data = if String::from_utf8_lossy(&buf).contains("/eps") {
                    serde_json::json!({ "eps": { "docs": [], "total": 0, "limit": 40, "page": 1, "pages": 1 } })
                } else {
                    serde_json::json!({ "comic": { "_id": "x", "title": "T", "epsCount": 2 } })
                };
                let body = serde_json::json!({ "code": 200, "message": "success", "data": data }).to_string();
                let resp =
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.write_all(resp.as_bytes());
            }
        });
        let dir = std::env::temp_dir().join(format!("kpw6-no-eps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("token"), "t").unwrap();
        std::fs::write(dir.join("net.conf"), format!("api={api}\n")).unwrap();
        let id = comic(1).id;
        let cdir = dir.join("cache").join(&id);
        std::fs::create_dir_all(&cdir).unwrap();
        std::fs::write(cdir.join("eps.tsv"), "1\t第一话\n2\t第二话\n").unwrap();
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.open_comic(&id).unwrap();
        let Some(View::Comic(v)) = a.stack.last() else { panic!("no comic view") };
        assert_eq!(v.eps.iter().map(|e| e.order).collect::<Vec<_>>(), [1, 2]);
        assert!(!v.offline);
        assert_eq!(std::fs::read_to_string(cdir.join("eps.tsv")).unwrap(), "1\t第一话\n2\t第二话\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A comic downloaded without ever being opened online (no details or chapter list saved)
    /// still opens offline, with its complete chapters under their own titles.
    #[test]
    fn a_downloaded_comic_with_no_details_opens_offline() {
        if Fonts::for_test().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("kpw6-no-details-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let id = "abcdefabcdefabcdefabcdef";
        let cdir = dir.join("cache").join(id);
        for (order, title) in [(1, "title\t序章\n"), (3, "title\t \n")] {
            let edir = cdir.join(order.to_string());
            std::fs::create_dir_all(&edir).unwrap();
            std::fs::write(edir.join("0001.jpg"), [0u8; 3000]).unwrap();
            std::fs::write(edir.join("pages.tsv"), format!("{title}0001.jpg\thttp://x/1\n")).unwrap();
        }
        // Started, not finished: not offered.
        std::fs::create_dir_all(cdir.join("2")).unwrap();
        std::fs::write(cdir.join("2").join("pages.tsv"), "title\tB\n0001.jpg\thttp://x/2\n").unwrap();
        std::fs::write(cdir.join("comic.json"), "{damaged").unwrap();
        // Listed short (an image the server gave without media): what came reads, so it is
        // offered, marked as not complete; one listed short with nothing come is not.
        for (order, have) in [(4, true), (5, false)] {
            let edir = cdir.join(order.to_string());
            std::fs::create_dir_all(&edir).unwrap();
            if have {
                std::fs::write(edir.join("0001.jpg"), [0u8; 3000]).unwrap();
            }
            std::fs::write(edir.join(pica_cli::PART), "title\t缺页\n0001.jpg\thttp://x/4\n").unwrap();
        }
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.open_comic(id).unwrap();
        let Some(View::Comic(v)) = a.stack.last() else { panic!("no comic view") };
        assert!(v.offline && v.comic.title == id);
        let eps: Vec<(u64, &str)> = v.eps.iter().map(|e| (e.order, e.title.as_str())).collect();
        assert_eq!(eps, [(1, "序章"), (3, "第 3 话"), (4, "缺页")]);
        assert_eq!((v.done.contains(&4), v.part.iter().copied().collect::<Vec<_>>()), (false, vec![4]));
        a.render();
        check_hits(&a);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A server that counts more pages than it has: the first empty page ends the list, so a tap
    /// at its end fetches nothing more and the footer stops at the screens there are. A page whose
    /// comics 屏蔽分类 all hid is not the end.
    #[test]
    fn an_empty_server_page_ends_the_list() {
        let page = |comics: Vec<Comic>| Listing { comics, page: 2, pages: 1_000_000, total: 0 };
        let mut l = ListView {
            title: String::new(),
            src: Source::All,
            items: (0..20).map(comic).collect(),
            total: 20_000_000,
            server_page: 1,
            server_pages: 1_000_000,
            screen: 0,
            local: vec![],
            right: String::new(),
            confirm: None,
            sort: "",
            stamp: None,
            dropped: 0,
        };
        l.take_page(page(vec![]), 20, 2);
        assert_eq!((l.items.len(), l.total, l.server_page, l.server_pages), (20, 19_999_980, 2, 1_000_000));
        l.take_page(page((20..25).map(comic).collect()), 0, 3);
        assert_eq!((l.items.len(), l.server_page, l.server_pages), (25, 3, 1_000_000));
        l.take_page(page(vec![]), 0, 4);
        assert_eq!((l.items.len(), l.total, l.server_page, l.server_pages), (25, 25, 4, 4));
    }

    /// A chapter count no comic has (a broken reply, or a damaged digit in recent.tsv) is taken as
    /// unknown: 追更 neither lists it as new nor queues billions of chapters to fetch.
    #[test]
    fn an_impossible_chapter_count_starts_no_download() {
        let dir = std::env::temp_dir().join(format!("kpw6-eps-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        let (id1, id2) = (comic(1).id, comic(2).id);
        let line = |id: &str, eps: &str| format!("{id}\tT\tA\t\t{eps}\t0\t0\t0\t\n");
        let text = line(&id1, "18446744073709551615") + &line(&id2, "7");
        std::fs::write(a.recent_path(), &text).unwrap();
        assert_eq!(a.recent().iter().map(|c| c.eps).collect::<Vec<_>>(), [0, 7]);
        let row = |eps: u64| pica::comic_from(&serde_json::json!({ "_id": id2, "epsCount": eps }));
        assert_eq!(row(pica::MAX_EPS).eps, pica::MAX_EPS);
        assert_eq!(row(pica::MAX_EPS + 1).eps, 0);
        let now = vec![Comic { eps: 10, ..comic(1) }, row(4_000_000_000_000), Comic { eps: 9, ..comic(2) }];
        assert_eq!(a.updates_to_download(&now), vec![(id2, vec![8, 9])]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 追更 goes by the chapter counts in recent.tsv: a favourite read long ago, then 150 other
    /// comics, still has its new chapters found; 最近阅读 shows only the last 100.
    #[test]
    fn many_comics_read_since_do_not_drop_a_favourite_from_updates() {
        let dir = std::env::temp_dir().join(format!("kpw6-recent-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.add_recent(&comic(1), 7);
        for i in 2..152 {
            a.add_recent(&comic(i), 3);
        }
        let now = vec![Comic { eps: 10, ..comic(1) }];
        assert_eq!(a.updates_to_download(&now), vec![(comic(1).id, vec![8, 9, 10])]);
        *a.updates.borrow_mut() = Some([(comic(1).id, 10)].into_iter().collect());
        assert_eq!(a.news(), 1);
        let (shown, _) = a.fetch_list(&Source::Recent, 1, "").unwrap();
        assert_eq!(shown.comics.len(), App::RECENT_SHOWN);
        assert_eq!(shown.comics[0].id, comic(151).id);
        // The file stops at RECENT_KEPT: the oldest falls off then.
        let more: String = (152..152 + App::RECENT_KEPT).rev().map(|i| comic_tsv(&comic(i))).collect();
        let text = std::fs::read_to_string(a.recent_path()).unwrap();
        std::fs::write(a.recent_path(), more + &text).unwrap();
        a.add_recent(&comic(5000), 3);
        assert_eq!(a.recent().len(), App::RECENT_KEPT);
        assert!(a.updates_to_download(&now).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn screens_render_and_page() {
        let Some(mut a) = app() else { return };
        a.render();
        check_hits(&a);
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Fav) && a.hits.iter().any(|(_, x)| *x == Act::Quit));
        // A list of 20 shown 6 at a time, with a second server page of 5 more.
        let items: Vec<Comic> = (0..20).map(comic).collect();
        a.stack.push(View::List(ListView {
            title: "测试".into(),
            src: Source::Recent,
            items,
            total: 25,
            server_page: 1,
            server_pages: 1,
            screen: 0,
            local: vec![],
            right: String::new(),
            confirm: None,
            sort: "",
            stamp: None,
            dropped: 0,
        }));
        a.render();
        check_hits(&a);
        assert_eq!(a.hits.iter().filter(|(_, x)| matches!(x, Act::Open(_))).count(), a.rows_per_screen());
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Next) && !a.hits.iter().any(|(_, x)| *x == Act::Prev));
        // Recent has no server order; a category has four, favourites two.
        assert!(!a.hits.iter().any(|(_, x)| *x == Act::Sort));
        assert_eq!(
            (
                App::sorts(&Source::Cat("x".into())).len(),
                App::sorts(&Source::Fav).len(),
                App::sorts(&Source::Cached).len()
            ),
            (4, 2, 0)
        );
        if let Some(View::List(l)) = a.stack.last_mut() {
            (l.src, l.sort) = (Source::Cat("x".into()), "ld");
        }
        a.render();
        check_hits(&a);
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Sort));
        if let Some(View::List(l)) = a.stack.last_mut() {
            (l.src, l.sort) = (Source::Recent, "");
        }
        for _ in 0..10 {
            a.turn(true).unwrap();
        }
        a.render();
        check_hits(&a);
        let Some(View::List(l)) = a.stack.last() else { panic!() };
        // Only 20 items exist locally (the server has no page 2 here): the last screen holds them.
        assert_eq!(l.screen, 20usize.div_ceil(a.rows_per_screen()) - 1);
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Open(19)));
        a.act(Act::Back).unwrap();
        // Categories and a comic with many chapters.
        a.stack.push(View::Cats { names: (0..40).map(|i| format!("分类{i}")).collect(), screen: 0, block: false });
        a.render();
        check_hits(&a);
        // 随机本子 first; every category is on some screen.
        assert_eq!(
            a.hits.iter().find(|(_, x)| matches!(x, Act::Random | Act::Cat(_))).map(|h| h.1.clone()),
            Some(Act::Random)
        );
        assert_eq!(a.hits.iter().filter(|(_, x)| matches!(x, Act::Cat(_))).count(), a.cats_per_screen() - 1);
        let mut seen = 0;
        for _ in 0..41usize.div_ceil(a.cats_per_screen()) {
            a.render();
            seen += a.hits.iter().filter(|(_, x)| matches!(x, Act::Cat(_))).count();
            a.act(Act::Next).unwrap();
        }
        assert_eq!(seen, 40);
        a.stack.pop();
        // 屏蔽分类: dark when hidden, a tap hides or shows, kept in blocked.txt; no 随机本子 here.
        a.stack.push(View::Cats { names: (0..5).map(|i| format!("分类{i}")).collect(), screen: 0, block: true });
        a.act(Act::Block("分类2".into())).unwrap();
        a.act(Act::Block("分类4".into())).unwrap();
        a.act(Act::Block("分类4".into())).unwrap();
        assert_eq!(std::fs::read_to_string(a.dir.join("blocked.txt")).unwrap(), "分类2\n");
        a.render();
        check_hits(&a);
        assert_eq!(a.hits.iter().filter(|(_, x)| matches!(x, Act::Block(_))).count(), 5);
        assert!(!a.hits.iter().any(|(_, x)| *x == Act::Random));
        a.stack.pop();
        a.act(Act::Block("分类2".into())).unwrap();
        assert!(a.blocked.is_empty());
        let eps: Vec<Ep> = (1..=30).map(|o| Ep { order: o, title: format!("第{o}話") }).collect();
        let done: HashSet<u64> = [1, 3].into_iter().collect();
        a.stack.push(View::Comic(ComicView {
            comic: comic(7),
            desc: "简介 ".repeat(80),
            eps: eps.clone(),
            screen: 0,
            offline: true,
            fav: Some(true),
            liked: None,
            done: done.clone(),
            part: HashSet::new(),
            comments: 12,
            rev: false,
            updated: String::new(),
            jump: Box::default(),
        }));
        a.render();
        check_hits(&a);
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Read(1)));
        assert!(!a.hits.iter().any(|(_, x)| *x == Act::Comments), "offline: no comments");
        assert!(!a.hits.iter().any(|(_, x)| matches!(x, Act::ToggleLike | Act::ToggleFav)), "offline: no 喜欢, 收藏");
        // Online: a 评论 chip, which needs a login here.
        let up = Comic { uploader: ("ab0000000000000000000001".into(), "上传者".into()), ..comic(7) };
        a.stack.push(View::Comic(ComicView {
            comic: up,
            desc: String::new(),
            eps: eps.clone(),
            screen: 0,
            offline: false,
            fav: Some(true),
            liked: Some(false),
            done,
            part: HashSet::new(),
            comments: 12,
            rev: false,
            updated: "12-01 更新".into(),
            jump: Box::default(),
        }));
        a.render();
        check_hits(&a);
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Comments));
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Author) && a.hits.iter().any(|(_, x)| *x == Act::Uploader));
        assert!(a.hits.iter().any(|(_, x)| *x == Act::ToggleLike) && a.hits.iter().any(|(_, x)| *x == Act::ToggleFav));
        // 30 chapters are more than a screen: 倒序 puts the newest first, and back.
        assert!(30 > a.eps_per_screen() && a.hits.iter().any(|(_, x)| *x == Act::EpsOrder));
        let first_ep =
            |a: &App| a.hits.iter().filter_map(|(_, x)| if let Act::Read(o) = x { Some(*o) } else { None }).nth(1);
        assert_eq!(first_ep(&a), Some(1));
        a.act(Act::EpsOrder).unwrap();
        a.render();
        check_hits(&a);
        assert_eq!(first_ep(&a), Some(30));
        a.act(Act::EpsOrder).unwrap();
        a.render();
        assert_eq!(first_ep(&a), Some(1));
        assert!(a.act(Act::Comments).err().unwrap().contains("pica login"));
        // A long press on chapters: they wait behind the download running (another comic's), this
        // comic's together and once each; one already in the cache is not asked for again.
        a.dl = Some(pica_cli::Download {
            id: comic(1).id,
            orders: vec![1],
            status: Default::default(),
            stop: Default::default(),
        });
        for o in [2, 5, 2, 1] {
            assert!(matches!(a.act(Act::DownloadEp(o)), Ok(Flow::Redraw(false))));
        }
        assert_eq!(a.dl_queue.iter().cloned().collect::<Vec<_>>(), vec![(comic(7).id, vec![2, 5])]);
        a.render();
        check_hits(&a);
        // Their marks: an empty square while waiting, a full one when in.
        let mark = |o: u64| {
            let r = a.hits.iter().rev().find(|(_, x)| *x == Act::Read(o)).unwrap().0;
            let px = |x: usize, y: usize| a.canvas.px[y * a.w() + x];
            let (mx, my) = (r.x + r.w - 26, r.y + 10);
            (px(mx + 1, my + 8) != px(mx - 4, my + 8), px(mx + 8, my + 8) != px(mx - 4, my + 8))
        };
        assert_eq!((mark(2), mark(5), mark(1), mark(4)), ((true, false), (true, false), (true, true), (false, false)));
        a.dl = None;
        a.dl_queue.clear();
        // Every chapter in the cache from reading online: still 下载全部, and a tap keeps it
        // from the reading-cache limit (then 已下载, nothing to tap).
        if let Some(View::Comic(v)) = a.stack.last_mut() {
            v.done = v.eps.iter().map(|e| e.order).collect();
            v.offline = false;
        }
        a.render();
        assert!(!a.hits.iter().any(|(_, x)| *x == Act::Download), "the long press on 1 (here) kept it");
        std::fs::remove_file(a.dir.join("cache").join(comic(7).id).join(pica_cli::KEEP)).unwrap();
        a.render();
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Download));
        assert!(!pica_cli::is_kept(&a.dir, &comic(7).id));
        assert!(matches!(a.act(Act::Download), Ok(Flow::Redraw(false))) && a.dl.is_none() && a.dl_queue.is_empty());
        assert!(pica_cli::is_kept(&a.dir, &comic(7).id));
        a.render();
        assert!(!a.hits.iter().any(|(_, x)| *x == Act::Download));
        if let Some(View::Comic(v)) = a.stack.last_mut() {
            (v.done, v.offline) = ([1, 3].into_iter().collect(), true);
        }
        // Comments: as many to a screen as fit, the next screen from where it ended, and back.
        let says = |k: usize| {
            ["短。".to_string(), "很长的评论，".repeat(20 + k % 7), "两段。\n第二段。".to_string()][k % 3].clone()
        };
        let items: Vec<pica::Comment> = (0..30)
            .map(|k| pica::Comment {
                id: format!("m{k}"),
                user: format!("读者{k}"),
                level: 3,
                content: says(k),
                date: "2026-11-03".into(),
                likes: k as u64,
                replies: 1,
                top: k == 0,
            })
            .collect();
        a.stack.push(View::Comments(CommentsView {
            id: comic(7).id,
            replies: false,
            items,
            page: 1,
            pages: 1,
            total: 30,
            starts: vec![0],
            screen: 0,
            end: 0,
        }));
        let mut seen = 0;
        for k in 0..30 {
            a.render();
            check_hits(&a);
            let Some(View::Comments(v)) = a.stack.last() else { panic!() };
            assert!(v.end > v.starts[v.screen], "screen {k} shows something");
            assert_eq!(v.starts[v.screen], seen, "each comment once, in order");
            seen = v.end;
            if v.end == 30 {
                assert!(!a.hits.iter().any(|(_, x)| *x == Act::Next));
                break;
            }
            a.act(Act::Next).unwrap();
        }
        assert_eq!(seen, 30);
        a.act(Act::Prev).unwrap();
        a.render();
        assert!(matches!(a.stack.last(), Some(View::Comments(v)) if v.screen + 2 == v.starts.len()));
        // A comment longer than a screen is cut short rather than skipped.
        // Every comment here has replies: each opens them (a login is needed for that here).
        let first = match a.stack.last() {
            Some(View::Comments(v)) => v.starts[v.screen],
            _ => panic!(),
        };
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Replies(first)));
        assert!(a.act(Act::Replies(first)).err().unwrap().contains("pica login"));
        a.stack.push(View::Comments(CommentsView {
            id: comic(7).id,
            replies: false,
            items: vec![pica::Comment { content: "长".repeat(5000), ..pica::Comment::default() }],
            page: 1,
            pages: 1,
            total: 1,
            starts: vec![0],
            screen: 0,
            end: 0,
        }));
        a.render();
        assert!(matches!(a.stack.last(), Some(View::Comments(v)) if v.end == 1));
        a.stack.truncate(a.stack.len() - 3);
        a.turn(true).unwrap();
        a.render();
        check_hits(&a);
        let per = a.eps_per_screen();
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Read(per as u64 + 1)));
        a.stack.push(View::Message(LOGIN_HINT.into()));
        a.render();
        check_hits(&a);
        // A shelf folder that does not exist is an error; an empty one shows the how-to.
        assert!(a.shelf_view(Path::new("/nonexistent/kpw6-shelf"), "x").is_err());
        let empty = std::env::temp_dir().join(format!("kpw6-shelf-ui-{}", std::process::id()));
        std::fs::create_dir_all(&empty).unwrap();
        let v = a.shelf_view(&empty, "本地漫画").unwrap();
        assert!(v.items.is_empty() && v.local.is_empty());
        a.stack.push(View::List(v));
        a.render();
        check_hits(&a);
        a.stack.pop();
        let _ = std::fs::remove_dir_all(&empty);
        // Recently read: newest first, no duplicates, survives a reload.
        a.add_recent(&comic(1), 3);
        a.add_recent(&comic(2), 3);
        a.add_recent(&comic(1), 3);
        let r = a.recent();
        assert_eq!(r.iter().map(|c| c.id.clone()).collect::<Vec<_>>(), vec![comic(1).id, comic(2).id]);
        assert_eq!(r[0].title, comic(1).title);
        a.stack.truncate(1);
        a.render();
        check_hits(&a);
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Continue));
        // The chapter each comic was left at, for the lists' "读到第 N 话".
        let id = comic(1).id;
        pica_cli::last_ep_store(&a.dir, &id).save(3, 0, "").unwrap();
        pica_cli::last_ep_store(&a.dir, &comic(2).id).save(1, 0, "").unwrap();
        let eps = pica_cli::last_eps(&a.dir);
        assert_eq!((eps.len(), eps[&id], eps[&comic(2).id]), (2, 3, 1));
        for f in ["last-ep.txt", "last-ep.txt.journal"] {
            let _ = std::fs::remove_file(a.dir.join(f));
        }
        // Where it was left: the chapter, then the page of the chapter's saved list.
        assert_eq!(a.continue_label(&id, 2), "继续阅读 · 第 2 话");
        crate::progress::Progress::new(Path::new(&a.state), &[format!("pica:{id}:2")]).save(4, 0, "0005.jpg").unwrap();
        assert_eq!(a.continue_label(&id, 2), "继续阅读 · 第 2 话 · 第 5 页");
        let edir = a.dir.join("cache").join(&id).join("2");
        std::fs::create_dir_all(&edir).unwrap();
        std::fs::write(
            edir.join("pages.tsv"),
            (1..=10).fold("title\t第二话\n".to_string(), |t, k| t + &format!("{k:04}.jpg\thttp://x/{k}\n")),
        )
        .unwrap();
        assert_eq!(a.continue_label(&id, 2), "继续阅读 · 第 2 话 · 5/10 页");
        std::fs::remove_dir_all(a.dir.join("cache").join(&id)).unwrap();
        // 最近阅读's 清空: the first tap asks; the second forgets the list and where each comic
        // was left, and the home screen's card goes with them.
        pica_cli::last_ep_store(&a.dir, &id).save(3, 0, "").unwrap();
        a.act(Act::Recent).unwrap();
        a.render();
        check_hits(&a);
        assert!(a.hits.iter().any(|(_, x)| *x == Act::ClearRecent));
        a.act(Act::ClearRecent).unwrap();
        assert_eq!((a.recent().len(), a.armed.clone()), (2, Some(Act::ClearRecent)), "the first tap only asks");
        a.act(Act::ClearRecent).unwrap();
        assert!(a.recent().is_empty() && pica_cli::last_eps(&a.dir).is_empty());
        a.render();
        check_hits(&a);
        assert!(!a.hits.iter().any(|(_, x)| *x == Act::ClearRecent));
        a.act(Act::Back).unwrap();
        a.render();
        assert!(!a.hits.iter().any(|(_, x)| *x == Act::Continue));
        // Home leads to settings; a tap there changes the choice, the reader options and the
        // home screen's hint.
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Settings));
        a.act(Act::Settings).unwrap();
        a.render();
        check_hits(&a);
        // (Each tab's rows: settings_come_in_tabs_with_tall_rows.)
        assert!(a.hits.iter().any(|(_, x)| matches!(x, Act::Toggle(_))));
        // Every choice fits beside its label.
        let shown = ITEMS.iter().flat_map(|it| it.choices.iter().map(|c| c.1));
        for v in shown.chain(pica_cli::NET_ITEMS.iter().flat_map(|i| i.2.iter().map(|c| c.1))) {
            assert!(a.fonts.width(T_BTN, v) <= a.w() - 2 * PAD - 360, "{v}");
        }
        // Network settings: each tap the next choice, kept in net.conf; round to the start.
        let net_conf = a.dir.join("net.conf");
        let conf = || std::fs::read_to_string(&net_conf).unwrap_or_default();
        for want in ["high", "medium", "low", "original"] {
            a.act(Act::Net(0)).unwrap();
            assert!(conf().contains(&format!("quality={want}\n")), "{}", conf());
        }
        a.act(Act::Net(1)).unwrap();
        assert!(conf().contains(&format!("ip={}\n", pica::LINES[0])), "{}", conf());
        a.act(Act::Net(1)).unwrap();
        a.act(Act::Net(1)).unwrap();
        assert!(conf().contains("ip=off\n"));
        // With a proxy the line does not apply: said, not changed.
        std::fs::write(a.dir.join("net.conf"), "proxy=socks5://127.0.0.1:1080\n").unwrap();
        assert!(a.act(Act::Net(1)).err().unwrap().contains("代理"));
        std::fs::remove_file(a.dir.join("net.conf")).unwrap();
        let dir_i = ITEMS.iter().position(|it| it.key == "direction").unwrap();
        assert!(!a.o.ltr);
        a.act(Act::Toggle(dir_i)).unwrap();
        assert!(a.o.ltr && a.settings.read_hint().contains("点右侧下一页"));
        // The chapter line has room for the short hint, even with long counts.
        let longest = format!("章节（共 999 话，已下载 999 话）  {EPS_HINT}");
        assert!(a.fonts.width(T_META, &longest) <= a.w() - 2 * PAD, "{longest}");
        // The gray-scale test page: all 16 levels in its patch rows, one target that goes back.
        a.act(Act::Calib).unwrap();
        a.render();
        check_hits(&a);
        assert_eq!(a.view_name(), "calib");
        assert_eq!(a.hits.len(), 1);
        let row = |y: usize| a.canvas.px[y * a.w()..(y + 1) * a.w()].to_vec();
        let mut levels: Vec<u8> =
            [HEAD + 80, HEAD + 170].iter().flat_map(|&y| row(y)).filter(|v| v % 17 == 0).collect();
        levels.sort();
        levels.dedup();
        assert_eq!(levels.len(), 16, "{levels:?}");
        a.act(Act::Back).unwrap();
        assert_eq!(a.view_name(), "settings");
        a.act(Act::Back).unwrap();
        a.act(Act::Toggle(dir_i)).unwrap();
        assert!(!a.o.ltr);
        // 已下载: one cached comic, deleted with two taps on its 删除.
        let cdir = a.dir.join("cache").join("abc123");
        std::fs::create_dir_all(cdir.join("1")).unwrap();
        std::fs::write(cdir.join("1").join("0001.jpg"), [0u8; 3000]).unwrap();
        std::fs::write(cdir.join("1").join("pages.tsv"), "#\n0001.jpg\thttp://x/1\n").unwrap();
        std::fs::write(cdir.join("eps.tsv"), "1\t第一话\n2\t第二话\n").unwrap();
        // Offline (this app is not logged in): favourites as last saved, marked, no order chip.
        let saved =
            (0..3).map(comic).map(|c| comic_tsv(&Comic { eps: 4, pages: 48, finished: true, ..c })).collect::<String>();
        assert_eq!(comics_from_tsv(&saved)[2].pages, 48);
        // Categories come back, so 屏蔽分类 applies offline too; older lines without them still read.
        assert_eq!(comics_from_tsv(&saved)[2].categories, comic(2).categories);
        let mut back = Listing { comics: comics_from_tsv(&saved), page: 1, pages: 1, total: 3 };
        assert_eq!(hide_blocked(&["全彩".to_string()].into(), &Source::Rank("H24"), &mut back), 3);
        let old = comics_from_tsv("aaaaaaaaaaaaaaaaaaaaaaaa\tT\tA\t\t3\n");
        assert!(old.len() == 1 && old[0].categories.is_empty());
        // A saved line whose id is not 24 hex digits (it names a cover file) is dropped.
        let odd = comics_from_tsv(
            "/tmp/aaaaaaaaaaaaaaaaaaa\tT\tA\t\n../../../aaaaaaaaaaaaaaa\tT\tA\t\nzzzzzzzzzzzzzzzzzzzzzzzz\tT\tA\t\n",
        );
        assert!(odd.is_empty(), "{odd:?}");
        let lists = a.dir.join("cache").join("lists");
        std::fs::create_dir_all(&lists).unwrap();
        std::fs::write(lists.join("fav.tsv"), &saved).unwrap();
        let (l, right) = App::saved_list(&a.saved_list_path(&Source::Fav).unwrap(), "我的收藏").unwrap();
        assert!(l.comics.len() == 3 && l.comics[1].finished && right.starts_with("离线 · "), "{right}");
        a.stack.truncate(1);
        a.stack.push(View::List(ListView {
            title: "我的收藏".into(),
            src: Source::Fav,
            items: l.comics,
            total: 3,
            server_page: 1,
            server_pages: 1,
            screen: 0,
            local: vec![],
            right,
            confirm: None,
            sort: "",
            stamp: None,
            dropped: 0,
        }));
        a.render();
        check_hits(&a);
        assert!(!a.hits.iter().any(|(_, x)| *x == Act::Sort));
        a.stack.truncate(1);
        // Waiting to download its other chapter: marked, and taken out of the queue when deleted.
        a.dl_queue.push_back(("abc123".into(), vec![2]));
        // 退出 while downloading: the first tap says so; another tap in between takes it back.
        assert!(matches!(a.act(Act::Quit), Ok(Flow::Redraw(false))) && a.armed == Some(Act::Quit));
        a.render();
        check_hits(&a);
        a.act(Act::Settings).unwrap();
        assert!(a.armed.is_none());
        a.act(Act::Back).unwrap();
        a.act(Act::Quit).unwrap();
        assert!(matches!(a.act(Act::Quit), Ok(Flow::Exit)));
        a.act(Act::Cached).unwrap();
        a.render();
        check_hits(&a);
        match a.stack.last() {
            Some(View::List(l)) => {
                assert_eq!((l.items.len(), l.items[0].author.as_str()), (1, "排队中 · 完整 1/2 话 · 3 KB"))
            }
            _ => panic!("not a list"),
        }
        a.act(Act::Delete(0)).unwrap();
        assert!(cdir.exists(), "the first tap only asks");
        a.render();
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Delete(0)));
        a.act(Act::Delete(0)).unwrap();
        assert!(!cdir.exists() && a.dl_queue.is_empty());
        assert!(matches!(a.stack.last(), Some(View::List(l)) if l.items.is_empty()));
        a.render();
        a.act(Act::Back).unwrap();
        // Search: typing changes only the box (until there is something to search), searches are
        // remembered newest first.
        a.stack.truncate(1);
        a.act(Act::Search).unwrap();
        a.render();
        check_hits(&a);
        assert!(a.hits.iter().any(|(_, x)| *x == Act::Key('q')) && a.hits.iter().any(|(_, x)| *x == Act::DoSearch));
        // Pinyin first: "man" + the 3rd candidate (漫), "hua" + the 4th (画), "zh" + next screen.
        for c in "man".chars() {
            a.act(Act::Key(c)).unwrap();
        }
        a.render();
        check_hits(&a);
        assert!(
            a.hits.iter().any(|(_, x)| *x == Act::Pick(3)) && a.hits.iter().any(|(_, x)| *x == Act::CandPage(true))
        );
        a.act(Act::Pick(2)).unwrap();
        for c in "hua".chars() {
            a.act(Act::Key(c)).unwrap();
        }
        a.act(Act::Pick(3)).unwrap();
        a.act(Act::Key('z')).unwrap();
        a.act(Act::Key('h')).unwrap();
        a.act(Act::CandPage(true)).unwrap();
        a.render();
        check_hits(&a);
        assert!(a.hits.iter().any(|(_, x)| *x == Act::CandPage(false)));
        assert!(
            matches!(a.stack.last(), Some(View::Search(v)) if v.text == "漫画" && v.py == "zh" && v.cand_page == 1)
        );
        a.act(Act::Backspace).unwrap();
        a.act(Act::Backspace).unwrap();
        a.act(Act::Backspace).unwrap();
        a.act(Act::Backspace).unwrap();
        assert!(matches!(a.stack.last(), Some(View::Search(v)) if v.text.is_empty() && v.py.is_empty()));
        // Words: space puts in the first; a digit after pinyin puts in the first, then itself.
        for c in "zhongguo".chars() {
            a.act(Act::Key(c)).unwrap();
        }
        a.render();
        check_hits(&a);
        a.act(Act::Key(' ')).unwrap();
        for c in "ren2".chars() {
            a.act(Act::Key(c)).unwrap();
        }
        assert!(
            matches!(a.stack.last(), Some(View::Search(v)) if v.text == "中国人2" && v.py.is_empty()),
            "{:?}",
            a.stack.last().map(|_| ())
        );
        a.act(Act::ClearText).unwrap();
        // Letters: "拼音" off, then the 搜索 key turns dark with the first one.
        assert!(matches!(a.act(Act::ToggleCn).unwrap(), Flow::Redraw(false)));
        assert!(matches!(a.act(Act::Key('a')).unwrap(), Flow::Redraw(false)), "搜索 turns dark");
        assert!(matches!(a.act(Act::Key('b')).unwrap(), Flow::Partial(_)));
        a.act(Act::Key(' ')).unwrap();
        a.act(Act::Key(' ')).unwrap();
        a.act(Act::Key('c')).unwrap();
        a.act(Act::Backspace).unwrap();
        assert!(matches!(a.stack.last(), Some(View::Search(v)) if v.text == "ab " && !v.cn));
        a.render();
        assert!(a.act(Act::DoSearch).err().unwrap().contains("pica login"), "no token: how to log in");
        a.act(Act::SearchWord("zz".into())).err().unwrap();
        assert_eq!(a.search_history(), ["zz", "ab"]);
        a.act(Act::ClearText).unwrap();
        a.render();
        check_hits(&a);
        // Without a token, network screens explain how to log in instead.
        let e = a.act(Act::Fav).err().unwrap();
        assert!(e.contains("pica login"), "{e}");
        std::fs::remove_dir_all(&a.dir).unwrap();
    }

    /// A long online session (list after list with covers never seen before, comics opened,
    /// chapters downloaded) does not keep taking more memory: after a warm-up, twice as many
    /// rounds again add less than 8 MB. Measured in a process of its own
    /// (`browsing_churn_child`), since other tests share this one.
    #[test]
    fn a_long_online_session_does_not_keep_growing() {
        let (grew, text) = crate::tests::memory_grew_in_child("pica_ui::tests::browsing_churn_child");
        assert!(grew < 8 << 10, "memory grew by {grew} KB\n{text}");
    }

    /// The measurement for a long online session, run alone in its own process: 随机本子 batch
    /// after batch (each with 20 covers never seen before), every screen of each with its covers
    /// waited for, a comic's details opened and left, and a chapter downloaded and deleted.
    /// Prints the lowest memory over the last rounds of a warm-up and of a longer run after it.
    #[test]
    #[ignore = "run by a_long_online_session_does_not_keep_growing, in a process of its own"]
    fn browsing_churn_child() {
        fn rss_kb() -> usize {
            std::fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|s| s.lines().find(|l| l.starts_with("VmRSS"))?.split_whitespace().nth(1)?.parse().ok())
                .unwrap_or(0)
        }
        // On the Kindle build, what Rust holds in the allocator (see crate::tests::Counting):
        // the armv7 tests run under qemu-arm, where the resident size grows with every thread
        // started (covers are downloaded on threads of their own) whatever the program does.
        #[cfg(target_env = "musl")]
        fn used_kb() -> usize {
            crate::tests::LIVE.load(std::sync::atomic::Ordering::Relaxed) >> 10
        }
        #[cfg(not(target_env = "musl"))]
        fn used_kb() -> usize {
            rss_kb()
        }
        if Fonts::for_test().is_none() {
            outln!("memory grew KB 0");
            return;
        }
        let rounds: usize = std::env::var("KPW6_CHURN_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(40);
        let f = pica_cli::tests::fake();
        let dir = pica_cli::tests::dl_dir(&f, "pica-churn");
        let mut a = App::new(&dir, None, None, crate::parse(&[]).unwrap()).unwrap();
        a.open_list("随机本子", Source::Random).unwrap();
        let round = |a: &mut App, k: usize| {
            for _ in 0..20usize.div_ceil(a.rows_per_screen()) {
                a.render();
                let until = Instant::now() + Duration::from_secs(10);
                while a.covers.busy() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(5));
                    a.update_covers().unwrap();
                }
                a.update_covers().unwrap();
                a.act(Act::Next).unwrap();
            }
            a.act(Act::Sort).unwrap();
            let id = if k.is_multiple_of(2) { "8".repeat(24) } else { "9".repeat(24) };
            a.open_comic(&id).unwrap();
            a.render();
            a.act(Act::Back).unwrap();
            let d = Download::start(&dir, "bbbbbbbbbbbbbbbbbbbbbbbb", vec![1, 2]).unwrap();
            pica_cli::tests::finish(&d, 20);
            let _ = std::fs::remove_dir_all(dir.join("bbbbbbbbbbbbbbbbbbbbbbbb"));
        };
        let low = |a: &mut App, from: usize, n: usize| {
            let mut low = usize::MAX;
            for k in from..from + n {
                round(a, k);
                if k + n / 4 >= from + n {
                    low = low.min(used_kb());
                }
                if std::env::var_os("KPW6_CHURN_TRACE").is_some() {
                    outln!("round {k} used {} rss {}", used_kb(), rss_kb());
                }
            }
            low
        };
        let before = low(&mut a, 0, rounds);
        let after = low(&mut a, rounds, rounds * 2);
        outln!("memory from KB {before}");
        outln!("memory grew KB {}", after.saturating_sub(before));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
