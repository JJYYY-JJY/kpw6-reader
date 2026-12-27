//! Reader settings chosen on the device (the 设置 page of `pica ui`), kept as `key=value` lines
//! in settings.txt in the app's data directory. Each item cycles through a fixed list of
//! choices; the first choice is the reader's built-in default, so an empty file changes nothing.

use std::path::{Path, PathBuf};

use crate::img::pipeline::Dither;
use crate::Opts;

pub struct Item {
    pub key: &'static str,
    pub label: &'static str,
    /// (stored value, what the page shows)
    pub choices: &'static [(&'static str, &'static str)],
}

/// The settings page's tabs, each a name and its rows in order. A plain key is an [`ITEMS`] row,
/// "net:" and a key a network row (`pica_cli::NET_ITEMS`), and "blocked", "cache" and "account"
/// the rows the app keeps itself. Every row is on exactly one tab.
pub const TABS: &[(&str, &[&str])] = &[
    ("画面", &["color", "levels", "sharpen", "gamma", "dither", "flash", "crop", "invert", "net:quality"]),
    ("阅读", &["direction", "taps", "split", "strip", "pagenum", "progress", "readtime"]),
    ("书架与网络", &["shelfdelete", "net:ip", "blocked", "cache", "account"]),
];

pub const ITEMS: &[Item] = &[
    Item { key: "color", label: "彩色页", choices: &[("on", "保留颜色差别"), ("off", "只按亮度转灰")] },
    Item { key: "levels", label: "自动色阶", choices: &[("on", "开：纸变白、墨变黑"), ("off", "关")] },
    Item { key: "sharpen", label: "锐化", choices: &[("0.5", "中"), ("1.0", "强"), ("0", "关"), ("0.25", "弱")] },
    Item {
        key: "gamma",
        label: "灰度",
        choices: &[("1.0", "标准"), ("1.25", "深一点"), ("1.5", "更深"), ("0.85", "浅一点")],
    },
    Item {
        key: "dither",
        label: "抖动",
        choices: &[("fs", "误差扩散"), ("bn", "蓝噪声"), ("bayer", "网格"), ("none", "不抖动")],
    },
    Item {
        key: "direction", label: "翻页", choices: &[("rtl", "点左侧下一页（日漫）"), ("ltr", "点右侧下一页")]
    },
    Item {
        key: "flash",
        label: "全屏刷新",
        choices: &[("8", "每 8 页"), ("4", "每 4 页"), ("16", "每 16 页"), ("never", "只在黑页之后")],
    },
    Item {
        key: "split",
        label: "横向跨页",
        choices: &[("on", "拆成两页"), ("off", "整张缩小"), ("rotate", "转 90° 整张看（Kindle 向右转）")],
    },
    Item { key: "strip", label: "长条漫", choices: &[("on", "按屏切开"), ("off", "整张缩小")] },
    Item { key: "crop", label: "白边", choices: &[("on", "裁掉"), ("off", "保留")] },
    Item {
        key: "pagenum",
        label: "页码",
        choices: &[("off", "不显示"), ("on", "右下角显示第几页"), ("clock", "第几页和时间")],
    },
    Item {
        key: "readtime", label: "阅读时长", choices: &[("on", "主页显示今天读了多久"), ("off", "不显示")]
    },
    Item {
        key: "shelfdelete", label: "书架上删书", choices: &[("off", "关"), ("on", "长按一本书可以删除")]
    },
    Item { key: "invert", label: "反色", choices: &[("off", "关"), ("on", "黑底白画（夜间）")] },
    Item {
        key: "taps",
        label: "点按翻页",
        choices: &[("sides", "两边各管一个方向"), ("forward", "单手：两边都是下一页")],
    },
    Item { key: "progress", label: "进度线", choices: &[("off", "不显示"), ("on", "页面底边一条细线")] },
];

/// The quantizer a stored "dither" value stands for.
pub fn dither_of(v: &str) -> Dither {
    match v {
        "bn" => Dither::BlueNoise,
        "bayer" => Dither::Bayer,
        "none" => Dither::None,
        _ => Dither::Fs,
    }
}

/// The (stored value, shown name) choices of setting `key`.
pub fn choices(key: &str) -> &'static [(&'static str, &'static str)] {
    ITEMS.iter().find(|it| it.key == key).expect("known setting").choices
}

/// The page direction picked for one comic or folder (book-dirs.tsv, "key TAB ltr|rtl"), over
/// the 翻页 setting: Some(true) left to right.
pub fn book_dir(dir: &Path, key: &str) -> Option<bool> {
    let text = crate::atomic::read_text(&dir.join("book-dirs.tsv")).ok()?;
    let v = text
        .lines()
        .rev()
        .find_map(|l| l.split_once('\t').filter(|(k, _)| *k == key).map(|(_, v)| v.trim().to_string()))?;
    match v.as_str() {
        "ltr" => Some(true),
        "rtl" => Some(false),
        _ => None,
    }
}

/// How many page directions book-dirs.tsv keeps, the ones picked last.
const MAX_BOOK_DIRS: usize = 1000;

/// Save `ltr` as the page direction for `key`, as its newest pick: the file keeps the last
/// `MAX_BOOK_DIRS` picked, and is not written when `key` already reads that way.
pub fn set_book_dir(dir: &Path, key: &str, ltr: bool) -> Result<(), String> {
    let key = key.replace(['\t', '\n'], " ");
    if book_dir(dir, &key) == Some(ltr) {
        return Ok(());
    }
    let path = dir.join("book-dirs.tsv");
    let mut lines: Vec<String> = crate::atomic::read_text(&path)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.split_once('\t').is_none_or(|(k, _)| k != key))
        .map(String::from)
        .collect();
    lines.push(format!("{key}\t{}", if ltr { "ltr" } else { "rtl" }));
    let over = lines.len().saturating_sub(MAX_BOOK_DIRS);
    lines.drain(..over);
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    crate::atomic::write(&path, text.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))
}

/// The page directions picked while reading, over book-dirs.tsv: a pick holds for the rest of
/// the session even when the file cannot be saved (a full Kindle), instead of ending the read.
#[derive(Default)]
pub struct BookDirs(Vec<(String, bool)>);

impl BookDirs {
    pub fn get(&self, dir: &Path, key: &str) -> Option<bool> {
        self.0.iter().find(|(k, _)| k == key).map(|&(_, ltr)| ltr).or_else(|| book_dir(dir, key))
    }

    pub fn set(&mut self, dir: &Path, key: &str, ltr: bool) {
        self.0.retain(|(k, _)| k != key);
        self.0.push((key.to_string(), ltr));
        if let Err(e) = set_book_dir(dir, key, ltr) {
            elog!("page direction not saved: {e}");
        }
    }
}

pub struct Settings {
    path: PathBuf,
    /// Index into ITEMS[i].choices.
    pub sel: Vec<usize>,
}

impl Settings {
    /// Unknown keys and values are ignored (a newer or hand-edited file still loads).
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("settings.txt");
        let mut sel = vec![0; ITEMS.len()];
        for line in crate::atomic::read_text(&path).unwrap_or_default().lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            if let Some(i) = ITEMS.iter().position(|it| it.key == k.trim()) {
                if let Some(j) = ITEMS[i].choices.iter().position(|c| c.0 == v.trim()) {
                    sel[i] = j;
                }
            }
        }
        Settings { path, sel }
    }

    pub fn value(&self, key: &str) -> &'static str {
        let i = ITEMS.iter().position(|it| it.key == key).expect("known setting");
        ITEMS[i].choices[self.sel[i]].0
    }

    pub fn shown(&self, i: usize) -> &'static str {
        ITEMS[i].choices[self.sel[i]].1
    }

    /// Setting `key` to `value` (one of its choices), saved at once.
    pub fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        let i = ITEMS.iter().position(|it| it.key == key).ok_or(format!("no setting {key}"))?;
        self.sel[i] = ITEMS[i].choices.iter().position(|c| c.0 == value).ok_or(format!("{key}: no {value}"))?;
        self.save()
    }

    /// Next choice of item `i`, saved at once (see `atomic::write`).
    pub fn cycle(&mut self, i: usize) -> Result<(), String> {
        self.sel[i] = (self.sel[i] + 1) % ITEMS[i].choices.len();
        self.save()
    }

    fn save(&self) -> Result<(), String> {
        let body: String =
            ITEMS.iter().zip(&self.sel).map(|(it, &j)| format!("{}={}\n", it.key, it.choices[j].0)).collect();
        crate::atomic::write(&self.path, body.as_bytes()).map_err(|e| format!("{}: {e}", self.path.display()))
    }

    pub fn apply(&self, o: &mut Opts) {
        o.color = self.value("color") == "on";
        o.levels = self.value("levels") == "on";
        o.sharpen = self.value("sharpen").parse().unwrap_or(0.5);
        o.gamma = self.value("gamma").parse().unwrap_or(1.0);
        o.dither = dither_of(self.value("dither"));
        o.ltr = self.value("direction") == "ltr";
        o.flash_every = self.value("flash").parse().unwrap_or(u32::MAX);
        o.split = self.value("split") == "on";
        o.rotate = self.value("split") == "rotate";
        o.strip = self.value("strip") == "on";
        o.crop = self.value("crop") == "on";
        o.page_number = self.value("pagenum") != "off";
        o.page_clock = self.value("pagenum") == "clock";
        o.invert = self.value("invert") == "on";
        o.one_hand = self.value("taps") == "forward";
        o.progress_line = self.value("progress") == "on";
    }

    /// How to turn pages, for the home screen.
    pub fn read_hint(&self) -> &'static str {
        if self.value("taps") == "forward" {
            "阅读时：点两边都是下一页，往回滑上一页，点顶部中间返回，长按放大"
        } else if self.value("direction") == "ltr" {
            "阅读时：点右侧下一页，点左侧上一页，点顶部中间返回，长按放大"
        } else {
            "阅读时：点左侧下一页，点右侧上一页，点顶部中间返回，长按放大"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_setting_is_on_one_tab() {
        let all: Vec<&str> = TABS.iter().flat_map(|t| t.1.iter().copied()).collect();
        for it in ITEMS {
            assert_eq!(all.iter().filter(|&&k| k == it.key).count(), 1, "{}", it.key);
        }
        let others = ["net:quality", "net:ip", "blocked", "cache", "account"];
        assert_eq!(all.len(), ITEMS.len() + others.len(), "{all:?}");
        assert!(others.iter().all(|k| all.contains(k)));
    }

    #[test]
    fn a_comic_keeps_its_own_direction() {
        let dir = std::env::temp_dir().join(format!("kpw6-bookdirs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(book_dir(&dir, "pica:a"), None);
        set_book_dir(&dir, "pica:a", true).unwrap();
        set_book_dir(&dir, "local:/mnt/us/comics/系列 A", false).unwrap();
        set_book_dir(&dir, "pica:a", false).unwrap();
        assert_eq!(
            (book_dir(&dir, "pica:a"), book_dir(&dir, "local:/mnt/us/comics/系列 A"), book_dir(&dir, "pica:b")),
            (Some(false), Some(false), None)
        );
        assert_eq!(std::fs::read_to_string(dir.join("book-dirs.tsv")).unwrap().lines().count(), 2, "one line per key");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_directions_kept_stay_bounded() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("kpw6-bookdirs-many-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("book-dirs.tsv");
        for i in 0..MAX_BOOK_DIRS + 5 {
            set_book_dir(&dir, &format!("pica:{i}"), i % 2 == 0).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), MAX_BOOK_DIRS);
        // The oldest picks go; the newest stay.
        assert_eq!((book_dir(&dir, "pica:4"), book_dir(&dir, "pica:5")), (None, Some(false)));
        assert_eq!(book_dir(&dir, &format!("pica:{}", MAX_BOOK_DIRS + 4)), Some(true));
        // Picked again the way it already is: the file is left as it is.
        let ino = std::fs::metadata(&path).unwrap().ino();
        set_book_dir(&dir, "pica:5", false).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().ino(), ino, "not written again");
        set_book_dir(&dir, "pica:5", true).unwrap();
        assert_eq!(book_dir(&dir, "pica:5"), Some(true));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_damaged_line_loses_only_itself() {
        let dir = std::env::temp_dir().join(format!("kpw6-settings-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        set_book_dir(&dir, "pica:a", true).unwrap();
        let mut raw = std::fs::read(dir.join("book-dirs.tsv")).unwrap();
        raw.extend_from_slice(b"pica:\xff\tltr\n");
        std::fs::write(dir.join("book-dirs.tsv"), raw).unwrap();
        set_book_dir(&dir, "pica:b", false).unwrap();
        assert_eq!((book_dir(&dir, "pica:a"), book_dir(&dir, "pica:b")), (Some(true), Some(false)));

        let mut s = Settings::load(&dir);
        let last = ITEMS.len() - 1;
        s.cycle(last).unwrap();
        let mut raw = std::fs::read(dir.join("settings.txt")).unwrap();
        raw.splice(0..0, b"\xff\xfe=1\n".iter().copied());
        std::fs::write(dir.join("settings.txt"), raw).unwrap();
        assert_eq!(Settings::load(&dir).sel[last], 1, "the other settings still load");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_direction_picked_on_a_full_disk_still_holds() {
        let dir = std::env::temp_dir().join(format!("kpw6-bookdirs-full-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut dirs = BookDirs::default();
        dirs.set(&dir, "pica:a", true);
        assert_eq!((dirs.get(&dir, "pica:a"), book_dir(&dir, "pica:a")), (Some(true), Some(true)), "saved");
        // book-dirs.tsv can no longer be replaced: the pick holds for this session anyway.
        std::fs::remove_file(dir.join("book-dirs.tsv")).unwrap();
        std::fs::create_dir(dir.join("book-dirs.tsv")).unwrap();
        dirs.set(&dir, "pica:a", false);
        dirs.set(&dir, "pica:b", true);
        assert_eq!(
            (dirs.get(&dir, "pica:a"), dirs.get(&dir, "pica:b"), dirs.get(&dir, "pica:c")),
            (Some(false), Some(true), None)
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn defaults_match_the_reader_and_choices_round_trip() {
        let dir = std::env::temp_dir().join(format!("kpw6-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(dir.join("settings.txt"));
        // No file: applying changes nothing.
        let def = crate::parse(&[]).unwrap();
        let mut o = def.clone();
        Settings::load(&dir).apply(&mut o);
        assert_eq!(
            (o.color, o.levels, o.sharpen, o.gamma, o.dither, o.ltr, o.flash_every, o.split, o.rotate, o.crop, o.strip),
            (
                def.color,
                def.levels,
                def.sharpen,
                def.gamma,
                def.dither,
                def.ltr,
                def.flash_every,
                def.split,
                def.rotate,
                def.crop,
                def.strip
            )
        );
        // Every choice of every item parses, survives a reload, and the cycle wraps.
        let mut s = Settings::load(&dir);
        for (i, item) in ITEMS.iter().enumerate() {
            for _ in 0..item.choices.len() {
                s.cycle(i).unwrap();
                let r = Settings::load(&dir);
                assert_eq!(r.sel, s.sel);
                r.apply(&mut o);
            }
            assert_eq!(s.sel[i], 0);
        }
        s.cycle(5).unwrap();
        s.cycle(6).unwrap();
        s.cycle(6).unwrap();
        s.cycle(6).unwrap();
        Settings::load(&dir).apply(&mut o);
        assert!(o.ltr && o.flash_every == u32::MAX);
        assert!(s.read_hint().contains("点右侧下一页"));
        std::fs::write(dir.join("settings.txt"), "junk\ngamma=9\nnew=1\nsharpen=1.0\n").unwrap();
        let r = Settings::load(&dir);
        assert_eq!((r.value("gamma"), r.value("sharpen")), ("1.0", "1.0"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
