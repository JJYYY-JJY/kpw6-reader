//! Pinyin to Chinese for the search screen's keyboard. Two tables: for each syllable its
//! characters, most frequent first (assets/pinyin.txt, made by tools/gen_pinyin.py from the m17n
//! database), and about 29000 words with their pinyin, most frequent first
//! (assets/pinyin_words.txt, tools/gen_pinyin_words.py, from libime). "v" stands for ü (lv, nve).

use std::collections::HashMap;
use std::sync::OnceLock;

static TABLE: &str = include_str!("../assets/pinyin.txt");
static WORDS: &str = include_str!("../assets/pinyin_words.txt");

fn table() -> &'static HashMap<&'static str, &'static str> {
    static T: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    T.get_or_init(|| TABLE.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split_once('\t')).collect())
}

/// Words and their pinyin, most frequent first.
fn words() -> &'static [(&'static str, &'static str)] {
    static W: OnceLock<Vec<(&'static str, &'static str)>> = OnceLock::new();
    W.get_or_init(|| WORDS.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split_once('\t')).collect())
}

/// The first letters of the readings of character `c` in the table, as bits (a: 1, b: 2, ...;
/// 长 is chang and zhang: c and z); 0 for a character it does not have. Traditional characters
/// are in the table too (樂: le, yue...).
pub fn initials(c: char) -> u32 {
    static I: OnceLock<HashMap<char, u32>> = OnceLock::new();
    let map = I.get_or_init(|| {
        let mut m: HashMap<char, u32> = HashMap::new();
        for (syl, chars) in table() {
            let Some(b) = syl.bytes().next().filter(u8::is_ascii_lowercase) else { continue };
            for ch in chars.chars() {
                *m.entry(ch).or_insert(0) |= 1 << (b - b'a');
            }
        }
        m
    });
    map.get(&c).copied().unwrap_or(0)
}

/// Words shown for pinyin longer than a word spelled in full ("zhongguo" also offers 中国人…).
const MORE_WORDS: usize = 40;

/// Candidates for the start of `buf` (lowercase letters), each with how many letters of it it
/// stands for. First words, when `buf` goes past its first syllable: those spelled by all of it,
/// those it is the start of ("manh": 漫画), then those spelled by less of it, the longest first
/// ("jinjide": 紧急, 进击…); then the characters of the longest syllable at the start ("zhongguo":
/// zhong, 5). With no whole syllable, `buf` is taken as the start of one ("zh": every zh…
/// syllable, their first characters first). Nothing when no syllable starts that way.
pub fn candidates(buf: &str) -> Vec<(String, usize)> {
    let t = table();
    let syl = (1..=buf.len().min(6)).rev().find(|&n| buf.is_char_boundary(n) && t.contains_key(&buf[..n]));
    let Some(syl) = syl else {
        return start_of_syllable(buf).into_iter().map(|c| (c.to_string(), buf.len())).collect();
    };
    let mut out: Vec<(String, usize)> = Vec::new();
    if buf.len() > syl {
        let (mut whole, mut more, mut part) = (Vec::new(), Vec::new(), Vec::new());
        for (w, k) in words() {
            if *k == buf {
                whole.push(w);
            } else if k.len() > buf.len() && k.starts_with(buf) && more.len() < MORE_WORDS {
                more.push(w);
            } else if k.len() > syl && k.len() < buf.len() && buf.starts_with(k) {
                part.push((k.len(), *w));
            }
        }
        // Longest first, each length in frequency order (the sort is stable).
        part.sort_by_key(|p| std::cmp::Reverse(p.0));
        out.extend(whole.into_iter().chain(more).map(|w| (w.to_string(), buf.len())));
        out.extend(part.into_iter().map(|(n, w)| (w.to_string(), n)));
    }
    out.extend(t[&buf[..syl]].chars().map(|c| (c.to_string(), syl)));
    out
}

/// The characters of every syllable `buf` begins, round robin, so each one's most frequent come
/// early.
fn start_of_syllable(buf: &str) -> Vec<char> {
    let t = table();
    let mut lists: Vec<(&str, Vec<char>)> =
        t.iter().filter(|(s, _)| s.starts_with(buf)).map(|(s, c)| (*s, c.chars().collect())).collect();
    if buf.is_empty() || lists.is_empty() {
        return Vec::new();
    }
    lists.sort_by_key(|(s, _)| *s);
    let mut out = Vec::new();
    let longest = lists.iter().map(|(_, c)| c.len()).max().unwrap_or(0);
    for k in 0..longest {
        for (_, c) in &lists {
            if let Some(&ch) = c.get(k) {
                if !out.contains(&ch) {
                    out.push(ch);
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(buf: &str) -> Vec<String> {
        candidates(buf).into_iter().map(|c| c.0).collect()
    }

    fn at(buf: &str, s: &str) -> Option<usize> {
        candidates(buf).iter().position(|c| c.0 == s)
    }

    #[test]
    fn syllables_prefixes_and_order() {
        assert!(table().len() > 400);
        let c = candidates("guo");
        assert_eq!(c[0], ("国".into(), 3));
        // Simplified first: 满慢漫…, then 滿饅….
        assert_eq!(at("man", "漫"), Some(2));
        assert!(at("man", "滿") > at("man", "鳗"));
        assert_eq!(texts("hua")[3], "画");
        assert_eq!(texts("lv")[0], "律");
        // An unfinished syllable: every syllable it starts, the common characters first.
        let c = texts("zh");
        assert!(c[..12].contains(&"中".into()) && c[..12].contains(&"这".into()), "{:?}", &c[..12]);
        assert!(candidates("zh").iter().all(|c| c.1 == 2));
        assert!(candidates("v").is_empty() && candidates("").is_empty());
    }

    #[test]
    fn words_first() {
        assert!(words().len() > 20000);
        // A word spelled in full, then longer ones it starts, then the first syllable's characters.
        let c = candidates("zhongguo");
        assert_eq!(c[0], ("中国".into(), 8));
        assert!(c[1].0.starts_with("中国") && c[1].0.chars().count() > 2, "{:?}", &c[..4]);
        assert_eq!(c.iter().find(|c| c.0 == "中").map(|c| c.1), Some(5));
        assert_eq!(texts("shijian")[..3], ["时间", "事件", "实践"]);
        // Part of a word typed: the words it starts.
        assert_eq!(texts("manh")[0], "漫画");
        // Words for the start of a longer pinyin, the longest first.
        let c = candidates("jinjidejuren");
        assert!(c[0].1 == 5 && at("jinjidejuren", "进击").is_some(), "{:?}", &c[..4]);
        // One syllable alone: no words, its characters ("xian" is 现, 先…, not 西安).
        assert_eq!(texts("xian")[0], "现");
        assert!(candidates("xian").iter().all(|c| c.0.chars().count() == 1));
    }
}
