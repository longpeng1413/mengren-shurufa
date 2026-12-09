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
