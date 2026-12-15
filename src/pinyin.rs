//! Pinyin to Chinese characters for the search screen's keyboard. The table (assets/pinyin.txt,
//! made by tools/gen_pinyin.py from the m17n database) lists, for each syllable, its characters
//! most frequent first; "v" stands for ü (lv, nve).

use std::collections::HashMap;
use std::sync::OnceLock;

static TABLE: &str = include_str!("../assets/pinyin.txt");

fn table() -> &'static HashMap<&'static str, &'static str> {
    static T: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    T.get_or_init(|| TABLE.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split_once('\t')).collect())
}

/// Candidates for the start of `buf` (lowercase letters), and how many letters of it they stand
/// for. The longest whole syllable at the start wins ("zhongguo": zhong, 5); with none, `buf`
/// is taken as the start of a syllable ("zh": every zh… syllable, their first characters first).
/// Nothing when no syllable starts that way.
pub fn candidates(buf: &str) -> (usize, Vec<char>) {
    let t = table();
    if let Some(n) = (1..=buf.len().min(6)).rev().find(|&n| buf.is_char_boundary(n) && t.contains_key(&buf[..n])) {
        return (n, t[&buf[..n]].chars().collect());
    }
    let mut lists: Vec<(&str, Vec<char>)> = t.iter().filter(|(s, _)| s.starts_with(buf)).map(|(s, c)| (*s, c.chars().collect())).collect();
    if buf.is_empty() || lists.is_empty() {
        return (0, Vec::new());
    }
    lists.sort_by_key(|(s, _)| *s);
    // Round robin over the syllables: each one's most frequent characters come early.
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
    (buf.len(), out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syllables_prefixes_and_order() {
        assert!(table().len() > 400);
        let (n, c) = candidates("zhongguo");
        assert_eq!((n, c[0]), (5, '中'));
        let (n, c) = candidates("guo");
        assert_eq!((n, c[0]), (3, '国'));
        let (n, c) = candidates("man");
        // Simplified first: 满慢漫…, then 滿饅….
        assert_eq!((n, c.iter().position(|&x| x == '漫')), (3, Some(2)));
        assert!(c.iter().position(|&x| x == '滿') > c.iter().position(|&x| x == '鳗'));
        assert_eq!(candidates("hua").1[3], '画');
        assert_eq!(candidates("lv").1[0], '律');
        // An unfinished syllable: every syllable it starts, the common characters first.
        let (n, c) = candidates("zh");
        assert_eq!(n, 2);
        assert!(c[..12].contains(&'中') && c[..12].contains(&'这'), "{:?}", &c[..12]);
        assert_eq!(candidates("v"), (0, vec![]));
        assert_eq!(candidates(""), (0, vec![]));
    }
}
