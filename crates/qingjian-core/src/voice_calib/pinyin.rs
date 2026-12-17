//! 单字拼音反查索引与语音同音/模糊音/收紧近音比对。
//!
//! 保留各读音在主词库中的最高词频以区分主读音（如 `的=de`）与罕见多音字读音（如 `的=di`）：
//! 自动词表只允许主读音精确同音；显式语音词库支持常见模糊音与收紧后的声学近音。

use std::collections::HashMap;

use qingjian_dictionary::Dictionary;

/// 次要读音占比不低于最高频读音的 1/16（6.25%）时视作并列主读音：
/// 既 100% 封死 `的=di (0.21%)` 与全部 `5.0%` 合成罕见音，又保留 `血/乐/重/觉/弹/得/差/行 (7.4%~19.8%)` 等高频合法二音。
const PRIMARY_RATIO_DENOM: u32 = 16;

#[derive(Debug, Clone)]
struct CharReadings {
    all: Vec<Box<str>>,
    frequencies: Vec<u32>,
    primary_len: usize,
}

/// 汉字 → 它在词库里出现过的无调全拼音节列表（按最高词频从高到低排，并区分主读音前缀）。
#[derive(Debug, Default, Clone)]
pub struct CharPinyinMap {
    readings: HashMap<char, CharReadings>,
}

impl CharPinyinMap {
    /// 从主词库扫描单音节单字条构建反查表，保留每个读音的最高词频。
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
                let max_freq = list.first().map_or(0, |(_, freq)| *freq);
                let primary_len = if max_freq == 0 {
                    list.len().min(1)
                } else {
                    list.iter()
                        .take_while(|(_, freq)| {
                            u64::from(*freq) * u64::from(PRIMARY_RATIO_DENOM) >= u64::from(max_freq)
                        })
                        .count()
                        .max(1)
                };
                let (all, frequencies): (Vec<Box<str>>, Vec<u32>) = list.into_iter().unzip();
                (
                    ch,
                    CharReadings {
                        all,
                        frequencies,
                        primary_len,
                    },
                )
            })
            .collect();
        Self { readings }
    }

    /// 返回某个汉字的全部全拼音节（按词频从高到低）。
    pub fn exact_readings(&self, ch: char) -> &[Box<str>] {
        self.readings
            .get(&ch)
            .map_or(&[], |entry| entry.all.as_slice())
    }

    /// 返回某个汉字的常见主读音（排除极低频多音字次读音，如 `的=di`）。
    pub fn primary_readings(&self, ch: char) -> &[Box<str>] {
        self.readings
            .get(&ch)
            .map_or(&[], |entry| &entry.all[..entry.primary_len])
    }

    /// 返回某个汉字各读音对应的最高词频（与 [`Self::exact_readings`] 一一对应）。
    pub fn reading_frequencies(&self, ch: char) -> &[u32] {
        self.readings
            .get(&ch)
            .map_or(&[], |entry| entry.frequencies.as_slice())
    }

    /// 语音模糊音归一化：归并 ASR 常见的平翘舌（`zh/ch/sh ↔ z/c/s`）、鼻边音（`n ↔ l`）、
    /// 唇齿舌根（`f ↔ h`）与前后鼻音（`ang/eng/ing ↔ an/en/in`）。
    pub fn fuzzy_syllable(syllable: &str) -> String {
        let s = if let Some(rest) = syllable.strip_prefix("zh") {
            format!("z{rest}")
        } else if let Some(rest) = syllable.strip_prefix("ch") {
            format!("c{rest}")
        } else if let Some(rest) = syllable.strip_prefix("sh") {
            format!("s{rest}")
        } else if let Some(rest) = syllable.strip_prefix('l') {
            format!("n{rest}")
        } else if let Some(rest) = syllable.strip_prefix('h') {
            format!("f{rest}")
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

    /// 严格主读音精确同音：仅比对常见主读音，不使用模糊音也不使用罕见多音字读音（供自动词表使用）。
    pub fn is_primary_homophone(&self, a: &[char], b: &[char]) -> bool {
        if a.len() != b.len() || a.is_empty() {
            return false;
        }
        a.iter().zip(b.iter()).all(|(&ca, &cb)| {
            if ca == cb {
                return true;
            }
            let ra = self.primary_readings(ca);
            let rb = self.primary_readings(cb);
            !ra.is_empty() && !rb.is_empty() && ra.iter().any(|sa| rb.iter().any(|sb| sa == sb))
        })
    }

    /// 两个等长汉字序列是否同音（`fuzzy == true` 时允许常见模糊音）。
    pub fn is_homophone(&self, a: &[char], b: &[char], fuzzy: bool) -> bool {
        if a.len() != b.len() || a.is_empty() {
            return false;
        }
        a.iter()
            .zip(b.iter())
            .all(|(&ca, &cb)| self.char_matches(ca, cb, fuzzy))
    }

    /// 两个不同汉字是否共享同一声母（仅用于中英混排等明确限定位置，不再单独充当近音判据）。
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

    /// 收紧后的近音匹配：除精确/模糊同音外，允许 `>=2` 字词至多 1 个字不满足模糊同音，
    /// 且该字必须声母（模糊）相同且韵母属于声学近音对（如 `某 mou`/`猛 meng`、`的 de`/`底 di`）；
    /// 禁止仅凭同声母把韵母相差甚远的字配对（如 `发 fa` 绝不配 `风 feng`）。
    pub fn is_near_homophone(&self, a: &[char], b: &[char]) -> bool {
        if self.is_homophone(a, b, true) {
            return true;
        }
        if a.len() != b.len() || a.len() < 2 {
            return false;
        }
        let mut non_homophone_idx = None;
        for i in 0..a.len() {
            if !self.char_matches(a[i], b[i], true) {
                if non_homophone_idx.is_some() {
                    return false;
                }
                non_homophone_idx = Some(i);
            }
        }
        let Some(idx) = non_homophone_idx else {
            return true;
        };
        if a.len() == 2 {
            let other = 1 - idx;
            if a[other] != b[other] {
                return false;
            }
        }
        self.is_near_char(a[idx], b[idx])
    }

    /// 两个汉字是否属于收紧后的单字声学近音（模糊声母相同且韵母处于声学混淆对）。
    pub fn is_near_char(&self, a: char, b: char) -> bool {
        if a == b {
            return true;
        }
        let ra = self.exact_readings(a);
        let rb = self.exact_readings(b);
        if ra.is_empty() || rb.is_empty() {
            return false;
        }
        ra.iter().any(|sa| {
            let fa = Self::fuzzy_syllable(sa);
            let (ia, fina) = split_fuzzy_parts(&fa);
            rb.iter().any(|sb| {
                let fb = Self::fuzzy_syllable(sb);
                let (ib, finb) = split_fuzzy_parts(&fb);
                ia == ib && finals_near(fina, finb)
            })
        })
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

fn split_fuzzy_parts(fuzzy_syllable: &str) -> (&str, &str) {
    let init = initial_of(fuzzy_syllable);
    let fin = fuzzy_syllable.strip_prefix(init).unwrap_or(fuzzy_syllable);
    (init, fin)
}

fn finals_near(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let pair = if a <= b { (a, b) } else { (b, a) };
    matches!(
        pair,
        ("a", "an")
            | ("ai", "an")
            | ("an", "ao")
            | ("e", "en")
            | ("e", "i")
            | ("e", "o")
            | ("ei", "en")
            | ("en", "ong")
            | ("en", "ou")
            | ("i", "in")
            | ("ia", "ian")
            | ("ie", "in")
            | ("in", "iu")
            | ("o", "ou")
            | ("o", "uo")
            | ("ong", "ou")
            | ("ou", "u")
            | ("ou", "uo")
            | ("u", "v")
            | ("ui", "un")
    )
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
