//! 跳到第几话: a number typed on a keypad, found among chapter (or book) names.

use crate::img::pipeline::Gray;
use crate::ui::{self, Fonts, Rect};

/// What the screen says about how a number is found.
pub const HINT: &str = "按名字里的数字找（第 12.5 话就输入 12.5）；没有正好的，就停在最近的一个。";

/// How many characters can be typed.
pub const MAX_TYPED: usize = 7;

/// The number in a chapter or book name: the one after 第 where there is one, else the first;
/// full-width digits count, and a decimal part.
pub fn label_number(s: &str) -> Option<f64> {
    let s: String = s
        .chars()
        .map(|c| match c {
            '０'..='９' => char::from_u32(c as u32 - '０' as u32 + '0' as u32).unwrap_or(c),
            '．' => '.',
            _ => c,
        })
        .collect();
    let number_at = |t: &str| {
        let t = t.trim_start();
        let n: String = t.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
        let n = n.trim_end_matches('.');
        n.chars().next().filter(char::is_ascii_digit)?;
        n.parse::<f64>().ok()
    };
    if let Some(n) = s.match_indices('第').find_map(|(i, d)| number_at(&s[i + d.len()..])) {
        return Some(n);
    }
    let i = s.find(|c: char| c.is_ascii_digit())?;
    number_at(&s[i..])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    /// A name with that number.
    Exact(usize),
    /// None has it: the one whose number is nearest.
    Nearest(usize),
    /// No name has a number: by place in the list (1 the first).
    Place(usize),
}

impl Found {
    pub fn index(self) -> usize {
        match self {
            Found::Exact(i) | Found::Nearest(i) | Found::Place(i) => i,
        }
    }
}

/// Where `typed` lands among `labels` (None: nothing typed that is a number, or no labels).
pub fn find(labels: &[String], typed: &str) -> Option<Found> {
    let typed = typed.trim_end_matches('.');
    let want: f64 = typed.parse().ok().filter(|n: &f64| n.is_finite())?;
    if labels.is_empty() {
        return None;
    }
    let numbered: Vec<(usize, f64)> =
        labels.iter().enumerate().filter_map(|(i, l)| label_number(l).map(|n| (i, n))).collect();
    if numbered.is_empty() {
        let k = (want.max(1.0) as usize).saturating_sub(1);
        return Some(Found::Place(k.min(labels.len() - 1)));
    }
    if let Some(&(i, _)) = numbered.iter().find(|(_, n)| *n == want) {
        return Some(Found::Exact(i));
    }
    let mut best = numbered[0];
    for &(i, n) in &numbered[1..] {
        let (d, bd) = ((n - want).abs(), (best.1 - want).abs());
        if d < bd || d == bd && n < best.1 {
            best = (i, n);
        }
    }
    Some(Found::Nearest(best.0))
}

/// The unit the names count in ("第3卷": 卷), the one most of them use; 话 when none shows one.
fn unit(labels: &[String]) -> &'static str {
    let mut n: [(&str, usize); 6] = [("话", 0), ("卷", 0), ("册", 0), ("集", 0), ("回", 0), ("章", 0)];
    for l in labels {
        for (i, _) in l.match_indices('第') {
            let rest = l[i + '第'.len_utf8()..].trim_start();
            let after = rest.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || ('０'..='９').contains(&c));
            if after.len() == rest.len() {
                continue;
            }
            let u = match after.trim_start().chars().next() {
                Some('话' | '話') => "话",
                Some('卷') => "卷",
                Some('册' | '冊') => "册",
                Some('集') => "集",
                Some('回') => "回",
                Some('章') => "章",
                _ => continue,
            };
            if let Some(e) = n.iter_mut().find(|e| e.0 == u) {
                e.1 += 1;
            }
            break;
        }
    }
    // The most used; 话 first among equals (and with none).
    n.iter().fold(("话", 0), |best, &e| if e.1 > best.1 { e } else { best }).0
}

/// What the list says after a jump: the name, and why it is that one when not exact.
pub fn said(labels: &[String], typed: &str, found: Found) -> String {
    let typed = typed.trim_end_matches('.');
    let name = labels.get(found.index()).map(String::as_str).unwrap_or_default();
    match found {
        Found::Exact(_) => name.to_string(),
        Found::Nearest(_) => format!("没有第 {typed} {}，最近的是“{name}”", unit(labels)),
        Found::Place(i) if typed.parse::<f64>().is_ok_and(|n| n > labels.len() as f64) && i + 1 == labels.len() => {
            format!("名字里没有数字，只有 {} 个，停在最后一个：“{name}”", labels.len())
        }
        Found::Place(i) => format!("名字里没有数字，按顺序第 {} 个：“{name}”", i + 1),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Digit(char),
    Dot,
    Back,
    Cancel,
    Go,
}

impl Key {
    fn label(self) -> String {
        match self {
            Key::Digit(c) => c.to_string(),
            Key::Dot => ".".into(),
            Key::Back => "删".into(),
            Key::Cancel => "取消".into(),
            Key::Go => "跳过去".into(),
        }
    }
}

/// The keypad in box `r`: 1 to 9, then . 0 删, then 取消 and 跳过去.
pub fn pad_keys(r: Rect) -> Vec<(Rect, Key)> {
    let gap = 24;
    let kw = (r.w - 2 * gap) / 3;
    let kh = (r.h - 4 * gap) / 5;
    let at = |col: usize, row: usize, cols: usize| {
        let w = kw * cols + gap * (cols - 1);
        Rect::new(r.x + col * (kw + gap), r.y + row * (kh + gap), w, kh)
    };
    let mut keys: Vec<(Rect, Key)> = (1..=9u8)
        .map(|d| (at((d as usize - 1) % 3, (d as usize - 1) / 3, 1), Key::Digit((b'0' + d) as char)))
        .collect();
    keys.push((at(0, 3, 1), Key::Dot));
    keys.push((at(1, 3, 1), Key::Digit('0')));
    keys.push((at(2, 3, 1), Key::Back));
    keys.push((at(0, 4, 1), Key::Cancel));
    keys.push((at(1, 4, 2), Key::Go));
    keys
}

/// Draw the keys of [`pad_keys`] (跳过去 dark: it is what the pad is for).
pub fn draw_keys(f: &Fonts, g: &mut Gray, keys: &[(Rect, Key)], size: f32) {
    for &(r, k) in keys {
        let dark = k == Key::Go;
        if dark {
            ui::fill(g, r, 0);
        } else {
            ui::frame(g, r, 3, 0);
        }
        let label = k.label();
        let tw = f.width(size, &label);
        let em = f.ascent(size) - f.descent(size);
        let y = (r.y as f32 + (r.h as f32 - em) / 2.0).max(0.0) as usize;
        f.draw(g, r.x + r.w.saturating_sub(tw) / 2, y, size, if dark { 255 } else { 0 }, &label, r);
    }
}

/// `k` typed into `t`: a digit, one decimal point (not first), 删 the last; at most
/// [`MAX_TYPED`] characters.
pub fn typed(t: &mut String, k: Key) {
    match k {
        Key::Digit(c) if t.len() < MAX_TYPED => t.push(c),
        Key::Dot if !t.is_empty() && !t.contains('.') && t.len() < MAX_TYPED => t.push('.'),
        Key::Back => {
            t.pop();
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// The number of a name: the one after 第 where there is one ("Vol.2 第12话" is 12), else
    /// the first; full-width digits and a decimal part count; none in "番外篇".
    #[test]
    fn the_number_in_a_name() {
        assert_eq!(label_number("第12话 出发"), Some(12.0));
        assert_eq!(label_number("第 12.5 话"), Some(12.5));
        assert_eq!(label_number("Vol.2 第12話"), Some(12.0));
        assert_eq!(label_number("第１２话"), Some(12.0));
        assert_eq!(label_number("v10"), Some(10.0));
        assert_eq!(label_number("番外篇"), None);
        assert_eq!(label_number("第话"), None);
    }

    /// By the number in the names, not the place in the list (extras and 12.5 move the rest);
    /// no exact match: the nearest, the earlier of two as near; names with no numbers at all:
    /// by place, the last when there are fewer.
    #[test]
    fn a_typed_number_is_found_by_name_then_nearest() {
        let l = names(&["番外 序章", "第1话", "第2话", "第2.5话 特别篇", "第3话", "第10话"]);
        assert_eq!(find(&l, "2"), Some(Found::Exact(2)));
        assert_eq!(find(&l, "2.5"), Some(Found::Exact(3)));
        assert_eq!(find(&l, "3"), Some(Found::Exact(4)));
        assert_eq!(find(&l, "7"), Some(Found::Nearest(5)));
        assert_eq!(find(&l, "6"), Some(Found::Nearest(4)));
        assert_eq!(find(&l, "6.5"), Some(Found::Nearest(4)), "as near: the earlier");
        assert_eq!(find(&l, "99"), Some(Found::Nearest(5)));
        assert_eq!(find(&l, "0"), Some(Found::Nearest(1)));
        assert_eq!(find(&l, "2."), Some(Found::Exact(2)), "a point left at the end");
        assert_eq!(find(&l, ""), None);
        assert_eq!(find(&l, "."), None);
        let plain = names(&["序", "上", "下"]);
        assert_eq!(find(&plain, "2"), Some(Found::Place(1)));
        assert_eq!(find(&plain, "9"), Some(Found::Place(2)));
        assert_eq!(find(&plain, "0"), Some(Found::Place(0)));
        assert_eq!(find(&[], "2"), None);
    }

    /// The unit is the one the names use (第3卷, 第2册, 第5集, 第7话/話); none to be seen: 话.
    #[test]
    fn the_jump_says_the_names_unit() {
        let vols = names(&["第 1 卷", "第 2 卷", "第 10 卷"]);
        assert_eq!(said(&vols, "5", Found::Nearest(1)), "没有第 5 卷，最近的是“第 2 卷”");
        assert_eq!(said(&names(&["第1册", "第3册"]), "2", Found::Nearest(0)), "没有第 2 册，最近的是“第1册”");
        assert_eq!(said(&names(&["第1集", "第3集"]), "2", Found::Nearest(0)), "没有第 2 集，最近的是“第1集”");
        assert_eq!(said(&names(&["第1話", "第3話"]), "2", Found::Nearest(0)), "没有第 2 话，最近的是“第1話”");
        assert_eq!(said(&names(&["v1", "v3"]), "2", Found::Nearest(0)), "没有第 2 话，最近的是“v1”");
        // Mixed: the unit most of them use.
        let mixed = names(&["第1卷", "第2卷", "番外 第1话", "第4卷"]);
        assert_eq!(said(&mixed, "3", Found::Nearest(1)), "没有第 3 卷，最近的是“第2卷”");
    }

    #[test]
    fn what_the_jump_says() {
        let l = names(&["第1话", "第2话", "第2.5话 特别篇", "第10话"]);
        assert_eq!(said(&l, "2", Found::Exact(1)), "第2话");
        assert_eq!(said(&l, "7", Found::Nearest(3)), "没有第 7 话，最近的是“第10话”");
        assert_eq!(said(&l, "7.", Found::Nearest(3)), "没有第 7 话，最近的是“第10话”");
        assert_eq!(said(&names(&["序", "上"]), "2", Found::Place(1)), "名字里没有数字，按顺序第 2 个：“上”");
        assert_eq!(said(&names(&["序", "上"]), "5", Found::Place(1)), "名字里没有数字，只有 2 个，停在最后一个：“上”");
    }

    /// The keypad's keys sit inside its box, apart, each once; typing keeps to a number.
    #[test]
    fn the_keypad() {
        let keys = pad_keys(Rect::new(40, 400, 1192, 1000));
        assert_eq!(keys.len(), 14);
        for (i, (r, _)) in keys.iter().enumerate() {
            assert!(r.x >= 40 && r.y >= 400 && r.x + r.w <= 1232 && r.y + r.h <= 1400, "{r:?}");
            for (s, _) in &keys[i + 1..] {
                assert!(r.x + r.w <= s.x || s.x + s.w <= r.x || r.y + r.h <= s.y || s.y + s.h <= r.y);
            }
        }
        let mut t = String::new();
        for k in [Key::Digit('1'), Key::Dot, Key::Digit('5'), Key::Dot, Key::Digit('2')] {
            typed(&mut t, k);
        }
        assert_eq!(t, "1.52");
        typed(&mut t, Key::Back);
        assert_eq!(t, "1.5");
        for _ in 0..10 {
            typed(&mut t, Key::Digit('9'));
        }
        assert_eq!(t.len(), MAX_TYPED);
    }
}
