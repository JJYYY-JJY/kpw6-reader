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

pub const ITEMS: &[Item] = &[
    Item { key: "color", label: "彩色页", choices: &[("on", "保留颜色差别"), ("off", "只按亮度转灰")] },
    Item { key: "levels", label: "自动色阶", choices: &[("on", "开：纸变白、墨变黑"), ("off", "关")] },
    Item { key: "sharpen", label: "锐化", choices: &[("0.5", "中"), ("1.0", "强"), ("0", "关"), ("0.25", "弱")] },
    Item { key: "gamma", label: "灰度", choices: &[("1.0", "标准"), ("1.25", "深一点"), ("1.5", "更深"), ("0.85", "浅一点")] },
    Item { key: "dither", label: "抖动", choices: &[("fs", "误差扩散"), ("bn", "蓝噪声"), ("bayer", "网格"), ("none", "不抖动")] },
    Item { key: "direction", label: "翻页", choices: &[("rtl", "点左侧下一页（日漫）"), ("ltr", "点右侧下一页")] },
    Item { key: "flash", label: "全屏刷新", choices: &[("8", "每 8 页"), ("4", "每 4 页"), ("16", "每 16 页"), ("never", "只在黑页之后")] },
    Item { key: "split", label: "横向跨页", choices: &[("on", "拆成两页"), ("off", "整张缩小"), ("rotate", "转 90° 整张看（Kindle 向右转）")] },
    Item { key: "strip", label: "长条漫", choices: &[("on", "按屏切开"), ("off", "整张缩小")] },
    Item { key: "crop", label: "白边", choices: &[("on", "裁掉"), ("off", "保留")] },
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
        for line in std::fs::read_to_string(&path).unwrap_or_default().lines() {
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

    /// Next choice of item `i`, saved at once (write to a temporary file, then rename).
    pub fn cycle(&mut self, i: usize) -> Result<(), String> {
        self.sel[i] = (self.sel[i] + 1) % ITEMS[i].choices.len();
        let body: String = ITEMS.iter().zip(&self.sel).map(|(it, &j)| format!("{}={}\n", it.key, it.choices[j].0)).collect();
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, &self.path)).map_err(|e| format!("{}: {e}", self.path.display()))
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
    }

    /// How to turn pages, for the home screen.
    pub fn read_hint(&self) -> &'static str {
        if self.value("direction") == "ltr" {
            "阅读时：点右侧下一页，点左侧上一页，点顶部中间返回，长按放大"
        } else {
            "阅读时：点左侧下一页，点右侧上一页，点顶部中间返回，长按放大"
        }
    }

    /// The same in one short line (beside the chapter count).
    pub fn read_hint_short(&self) -> &'static str {
        if self.value("direction") == "ltr" {
            "点右侧下一页 · 顶部中间返回 · 长按放大"
        } else {
            "点左侧下一页 · 顶部中间返回 · 长按放大"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_reader_and_choices_round_trip() {
        let dir = std::env::temp_dir().join(format!("kpw6-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(dir.join("settings.txt"));
        // No file: applying changes nothing.
        let def = crate::parse(&[]).unwrap();
        let mut o = def.clone();
        Settings::load(&dir).apply(&mut o);
        assert_eq!((o.color, o.levels, o.sharpen, o.gamma, o.dither, o.ltr, o.flash_every, o.split, o.rotate, o.crop, o.strip),
            (def.color, def.levels, def.sharpen, def.gamma, def.dither, def.ltr, def.flash_every, def.split, def.rotate, def.crop, def.strip));
        // Every choice of every item parses, survives a reload, and the cycle wraps.
        let mut s = Settings::load(&dir);
        for i in 0..ITEMS.len() {
            for _ in 0..ITEMS[i].choices.len() {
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
