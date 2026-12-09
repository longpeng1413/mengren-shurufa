//! 单字拼音反查索引与语音同音/模糊音比对。

use std::collections::HashMap;

use qingjian_dictionary::Dictionary;

/// 汉字 → 它在词库里出现过的无调全拼音节列表（按词频从高到低排）。
#[derive(Debug, Default, Clone)]
pub struct CharPinyinMap {
    readings: HashMap<char, Vec<Box<str>>>,
}

impl CharPinyinMap {
    /// 从主词库扫描单音节单字条构建反查表。
    pub fn from_dictionary(dictionary: &Dictionary) -> Self {
        let mut raw: HashMap<char, Vec<(Box<str>, u32)>> = HashMap::new();
        for entry in dictionary.entries() {
            if entry.pinyin.contains(' ') {
                continue;
            }
            let mut chars = entry.text.chars();
            let Some(ch) = chars.next() else {
                continue;
            };
            if chars.next().is_some() || !crate::sentence::is_han(ch) {
                continue;
            }
            let list = raw.entry(ch).or_default();
            if let Some(existing) = list.iter_mut().find(|(s, _)| s.as_ref() == entry.pinyin) {
                if entry.frequency > existing.1 {
                    existing.1 = entry.frequency;
                }
            } else {
                list.push((entry.pinyin.into(), entry.frequency));
            }
        }
        let readings = raw
            .into_iter()
            .map(|(ch, mut list)| {
                list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                let syllables = list.into_iter().map(|(s, _)| s).collect();
                (ch, syllables)
            })
            .collect();
        Self { readings }
    }

    /// 返回某个汉字的全部全拼音节。
    pub fn exact_readings(&self, ch: char) -> &[Box<str>] {
        self.readings.get(&ch).map_or(&[], Vec::as_slice)
    }

    /// 语音模糊音归一化：归并 ASR 最常见的平翘舌（`zh/ch/sh ↔ z/c/s`）与前后鼻音（`ang/eng/ing ↔ an/en/in`）。
    pub fn fuzzy_syllable(syllable: &str) -> String {
        let s = if let Some(rest) = syllable.strip_prefix("zh") {
            format!("z{rest}")
        } else if let Some(rest) = syllable.strip_prefix("ch") {
            format!("c{rest}")
        } else if let Some(rest) = syllable.strip_prefix("sh") {
            format!("s{rest}")
        } else {
            syllable.to_owned()
        };
        if let Some(stem) = s.strip_suffix("ang") {
            format!("{stem}an")
        } else if let Some(stem) = s.strip_suffix("eng") {
            format!("{stem}en")
        } else if let Some(stem) = s.strip_suffix("ing") {
            format!("{stem}in")
        } else {
            s
        }
    }

    /// 两个等长汉字序列是否同音（`fuzzy == true` 时允许平翘舌与前后鼻音模糊匹配）。
    pub fn is_homophone(&self, a: &[char], b: &[char], fuzzy: bool) -> bool {
        if a.len() != b.len() || a.is_empty() {
            return false;
        }
        a.iter()
            .zip(b.iter())
            .all(|(&ca, &cb)| self.char_matches(ca, cb, fuzzy))
    }

    /// 两个不同汉字是否共享同一声母（用于单字近音改错，如 `某` vs `猛`）。
    pub fn shares_initial(&self, a: char, b: char) -> bool {
        if a == b {
            return false;
        }
        let ra = self.exact_readings(a);
        let rb = self.exact_readings(b);
        ra.iter().any(|sa| {
            let ia = initial_of(sa);
            !ia.is_empty() && rb.iter().any(|sb| initial_of(sb) == ia)
        })
    }

    /// 汉字的声母是否与 ASCII 字母发音相近（支持唇音 `b/p` 互认，用于 `B安`/`p安` 等混排错词匹配 `币安`）。
    pub fn first_initial_matches_ascii(&self, ch: char, ascii_letter: char) -> bool {
        if !ascii_letter.is_ascii_alphabetic() {
            return false;
        }
        let letter = ascii_letter.to_ascii_lowercase();
        let readings = self.exact_readings(ch);
        if readings.is_empty() {
            return false;
        }
        readings.iter().any(|syllable| {
            let init = initial_of(syllable);
            let first = init
                .as_bytes()
                .first()
                .copied()
                .or_else(|| syllable.as_bytes().first().copied());
            match first {
                Some(b) => {
                    let b = b as char;
                    b == letter || matches!((b, letter), ('b', 'p') | ('p', 'b'))
                }
                None => false,
            }
        })
    }

    /// 宽松近音匹配：除精确/模糊同音外，允许 `>=2` 字词在其余字相同且仅 1 字不同时，该字共享声母（如 `某人` vs `猛人`）。
    pub fn is_near_homophone(&self, a: &[char], b: &[char]) -> bool {
        if self.is_homophone(a, b, true) {
            return true;
        }
        if a.len() != b.len() || a.len() < 2 {
            return false;
        }
        let mut diff_idx = None;
        for i in 0..a.len() {
            if a[i] != b[i] {
                if diff_idx.is_some() {
                    return false;
                }
                diff_idx = Some(i);
            }
        }
        let Some(idx) = diff_idx else {
            return false;
        };
        let (ca, cb) = (a[idx], b[idx]);
        self.char_matches(ca, cb, true) || self.shares_initial(ca, cb)
    }

    fn char_matches(&self, a: char, b: char, fuzzy: bool) -> bool {
        if a == b {
            return true;
        }
        let ra = self.exact_readings(a);
        let rb = self.exact_readings(b);
        if ra.is_empty() || rb.is_empty() {
            return false;
        }
        if ra.iter().any(|sa| rb.iter().any(|sb| sa == sb)) {
            return true;
        }
        if !fuzzy {
            return false;
        }
        ra.iter().any(|sa| {
            let fa = Self::fuzzy_syllable(sa);
            rb.iter().any(|sb| fa == Self::fuzzy_syllable(sb))
        })
    }
}

fn initial_of(syllable: &str) -> &str {
    for prefix in ["zh", "ch", "sh"] {
        if syllable.starts_with(prefix) {
            return prefix;
        }
    }
    match syllable.as_bytes().first().copied() {
        Some(
            b'b' | b'p' | b'm' | b'f' | b'd' | b't' | b'n' | b'l' | b'g' | b'k' | b'h' | b'j'
            | b'q' | b'x' | b'r' | b'z' | b'c' | b's' | b'y' | b'w',
        ) => &syllable[..1],
        _ => "",
    }
}
