//! 语音识别后处理校准与无感自学习。
//!
//! 职责：
//! 1. 解析用户语音专属词库（热词 + 显式纠错对）；
//! 2. 从主词库构建单字拼音索引，支持精确同音与常见语音模糊音（平翘舌、前后鼻音）比对；
//! 3. 结合显式词库、输入法用户词库/短语、自学习纠错表与局部语言模型，对语音识别结果做防误杀校准；
//! 4. 定义 `VoiceLearner` trait 与语音上屏追踪结构，捕捉「语音上屏 → 退格删除 → 键盘改打同音词」的无感自学习信号。

mod calibrate;
mod lexicon;
mod pinyin;

#[cfg(test)]
mod tests;

pub use calibrate::calibrate_text;
pub use lexicon::VoiceLexicon;
pub use pinyin::CharPinyinMap;

use std::time::{Duration, Instant};

/// 语音校准开关配置（各平台共享默认值：全开；口语顺滑默认关）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceCalibrationConfig {
    /// 总开关：是否对语音识别结果做词库与同音校准。
    pub enabled: bool,
    /// 是否自动联动输入法的用户造词与纯汉字自定义短语。
    pub use_user_words: bool,
    /// 是否开启改错无感自学习（语音上屏后删改重打同音词自动记录）。
    pub auto_learn: bool,
    /// 是否开启口语顺滑（自动清理句首或停顿处的「嗯、啊、那个、就是说」等独立语气词）。
    pub smooth_colloquial: bool,
}

impl Default for VoiceCalibrationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            use_user_words: true,
            auto_learn: true,
            smooth_colloquial: false,
        }
    }
}

/// 一条已学习的语音纠错规则。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceLearnedRule {
    pub wrong: String,
    pub right: String,
    pub count: u32,
}

/// 语音自学习持久化接口（由 `qingjian-learning` 实现，Core 不直接碰文件 IO）。
pub trait VoiceLearner: Send {
    /// 记录一次语音改错（`wrong` 被删掉并改打为 `right`），返回累计次数。
    fn record_correction(&mut self, wrong: &str, right: &str) -> u32;

    /// 返回当前已达到生效阈值的纠错规则 `(wrong, right)`。
    fn active_rules(&self) -> Vec<(String, String)>;

    /// 把未落盘的数据写回磁盘。
    fn flush(&mut self) {}
}

/// 空实现：不记录、不返回规则。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoVoiceLearner;

impl VoiceLearner for NoVoiceLearner {
    fn record_correction(&mut self, _wrong: &str, _right: &str) -> u32 {
        0
    }

    fn active_rules(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

/// 最近一次语音上屏的追踪状态：用于捕捉用户紧接着退格删除句尾并改打同音词的行为。
#[derive(Debug, Clone)]
pub(crate) struct VoiceCommitTrace {
    pub(crate) chars: Vec<char>,
    pub(crate) erased_chars: usize,
    pub(crate) committed_at: Instant,
}

/// 语音上屏后多少秒内的退格改打才算对本次语音的纠错。
pub(crate) const VOICE_TRACE_WINDOW: Duration = Duration::from_secs(60);

impl VoiceCommitTrace {
    pub(crate) fn new(text: &str) -> Self {
        Self {
            chars: text.chars().collect(),
            erased_chars: 0,
            committed_at: Instant::now(),
        }
    }

    pub(crate) fn is_expired(&self) -> bool {
        self.committed_at.elapsed() > VOICE_TRACE_WINDOW
    }

    /// 记一次退格（最多退到这段语音上屏的字数）。
    pub(crate) fn note_backspace(&mut self) {
        if self.erased_chars < self.chars.len() {
            self.erased_chars += 1;
        }
    }

    /// 匹配用户刚改打的纠错词：支持句尾删改、句中单字/词改错，以及 25 秒内无退格的选中直接覆盖改打。
    pub(crate) fn match_correction(
        &mut self,
        typed_text: &str,
        pinyin: &CharPinyinMap,
    ) -> Option<(String, String)> {
        if self.chars.is_empty() || self.is_expired() {
            return None;
        }
        let typed_chars: Vec<char> = typed_text.chars().collect();
        let len = typed_chars.len();
        if !(1..=6).contains(&len) || !typed_chars.iter().all(|c| crate::sentence::is_han(*c)) {
            return None;
        }
        if self.erased_chars == 0
            && (len > 3 || self.committed_at.elapsed() > Duration::from_secs(25))
        {
            return None;
        }

        let (matched_pos, wrong_len) = if self.erased_chars > 0 {
            self.match_tail(&typed_chars, pinyin)
                .or_else(|| self.match_unique_in_sentence(&typed_chars, pinyin))?
        } else {
            self.match_unique_in_sentence(&typed_chars, pinyin)?
        };

        let (wrong, right) =
            build_contextual_rule(&self.chars, matched_pos, wrong_len, &typed_chars)?;
        self.chars
            .splice(matched_pos..matched_pos + wrong_len, typed_chars);
        self.erased_chars = 0;
        Some((wrong, right))
    }

    fn match_tail(&self, typed_chars: &[char], pinyin: &CharPinyinMap) -> Option<(usize, usize)> {
        let start = self.chars.len().saturating_sub(self.erased_chars);
        let mut slice = &self.chars[start..];
        while let Some(&last) = slice.last() {
            if is_trailing_punct(last) {
                slice = &slice[..slice.len() - 1];
            } else {
                break;
            }
        }
        let matches = if typed_chars.len() >= 2 {
            pinyin.is_near_homophone(slice, typed_chars)
        } else {
            pinyin.is_homophone(slice, typed_chars, true)
        };
        if slice.len() == typed_chars.len()
            && slice != typed_chars
            && slice.iter().all(|c| crate::sentence::is_han(*c))
            && matches
        {
            return Some((start, slice.len()));
        }
        // 中英混排/英文错词退格匹配（如删掉 B安 / be安 / BM / Bon 再打 币安）
        if (1..=8).contains(&slice.len())
            && slice != typed_chars
            && slice.iter().any(|c| c.is_ascii_alphabetic())
            && slice
                .iter()
                .all(|c| crate::sentence::is_han(*c) || c.is_ascii_alphanumeric() || *c == ' ')
        {
            let shares_han = slice.iter().any(|&sc| {
                crate::sentence::is_han(sc)
                    && typed_chars.iter().any(|&tc| {
                        let pair_a = [sc];
                        let pair_b = [tc];
                        sc == tc
                            || pinyin.is_homophone(&pair_a, &pair_b, true)
                            || pinyin.shares_initial(sc, tc)
                    })
            });
            let first_ascii_matches = slice
                .iter()
                .find(|c| c.is_ascii_alphabetic())
                .is_some_and(|&ch| pinyin.first_initial_matches_ascii(typed_chars[0], ch));
            if shares_han || first_ascii_matches {
                return Some((start, slice.len()));
            }
        }
        None
    }

    fn match_unique_in_sentence(
        &self,
        typed_chars: &[char],
        pinyin: &CharPinyinMap,
    ) -> Option<(usize, usize)> {
        let len = typed_chars.len();
        if self.chars.len() < len {
            return None;
        }
        let mut found = None;
        let mut count = 0usize;
        for pos in 0..=(self.chars.len() - len) {
            let window = &self.chars[pos..pos + len];
            let matches = if len >= 2 {
                pinyin.is_near_homophone(window, typed_chars)
            } else {
                pinyin.is_homophone(window, typed_chars, true)
            };
            if window != typed_chars
                && window.iter().all(|c| crate::sentence::is_han(*c))
                && matches
            {
                count += 1;
                if count > 1 {
                    // 全句多处同音，无法唯一确定用户删了哪一处
                    return None;
                }
                found = Some((pos, len));
            }
        }
        if count == 1 {
            return found;
        }
        // 单字纠错（如 某 -> 猛）：若全句无同音匹配，再放宽为全句唯一同声母汉字
        if len == 1 {
            let target = typed_chars[0];
            let mut initial_found = None;
            for (pos, &ch) in self.chars.iter().enumerate() {
                if ch != target && crate::sentence::is_han(ch) && pinyin.shares_initial(ch, target)
                {
                    if initial_found.is_some() {
                        return None;
                    }
                    initial_found = Some((pos, 1));
                }
            }
            return initial_found;
        }
        // 2 字以上纠错：补充中英混排唯一匹配（如 B安 / be安 / B 安 / p安 -> 币安），绝不碰纯英文词如 BTC/OKX
        match_unique_mixed_ascii_han(&self.chars, typed_chars, pinyin)
            .or_else(|| match_unique_two_letter_prefix(&self.chars, typed_chars, pinyin))
    }
}

/// 扫描全句唯一的中英混排错词（必须同时含 ASCII 字母与汉字，防止误伤 BTC/OKX 等纯英文缩写）。
fn match_unique_mixed_ascii_han(
    chars: &[char],
    typed_chars: &[char],
    pinyin: &CharPinyinMap,
) -> Option<(usize, usize)> {
    let n = chars.len();
    let tlen = typed_chars.len();
    if tlen < 2 || n < 2 {
        return None;
    }
    let mut found: Option<(usize, usize)> = None;
    for pos in 0..n {
        if pos > 0 && chars[pos].is_ascii_alphabetic() && chars[pos - 1].is_ascii_alphanumeric() {
            continue;
        }
        // 形式 A：1..=4 个 ASCII 字母（可选 1 个空格）+ 汉字尾（长度 = tlen - 1）
        if chars[pos].is_ascii_alphabetic() {
            let mut ascii_end = pos;
            while ascii_end < n && ascii_end - pos < 4 && chars[ascii_end].is_ascii_alphabetic() {
                ascii_end += 1;
            }
            if ascii_end < n && chars[ascii_end].is_ascii_alphanumeric() {
                continue;
            }
            let mut han_start = ascii_end;
            if han_start < n && chars[han_start] == ' ' {
                han_start += 1;
            }
            let han_need = tlen - 1;
            if han_start + han_need <= n {
                let han_slice = &chars[han_start..han_start + han_need];
                if han_slice.iter().all(|c| crate::sentence::is_han(*c))
                    && pinyin.first_initial_matches_ascii(typed_chars[0], chars[pos])
                    && han_slice
                        .iter()
                        .zip(typed_chars[1..].iter())
                        .all(|(&sc, &tc)| {
                            sc == tc
                                || pinyin.is_homophone(&[sc], &[tc], true)
                                || pinyin.shares_initial(sc, tc)
                        })
                {
                    if found.is_some() {
                        return None;
                    }
                    found = Some((pos, han_start + han_need - pos));
                    continue;
                }
            }
        }
        // 形式 B：汉字头（长度 = tlen - 1）+（可选 1 个空格）+ 1..=4 个 ASCII 字母
        let han_need = tlen - 1;
        if pos + han_need < n
            && chars[pos..pos + han_need]
                .iter()
                .all(|c| crate::sentence::is_han(*c))
        {
            let mut ascii_start = pos + han_need;
            if ascii_start < n && chars[ascii_start] == ' ' {
                ascii_start += 1;
            }
            if ascii_start < n && chars[ascii_start].is_ascii_alphabetic() {
                let mut ascii_end = ascii_start;
                while ascii_end < n
                    && ascii_end - ascii_start < 4
                    && chars[ascii_end].is_ascii_alphabetic()
                {
                    ascii_end += 1;
                }
                let boundary_ok = ascii_end == n || !chars[ascii_end].is_ascii_alphanumeric();
                if boundary_ok
                    && pinyin.first_initial_matches_ascii(typed_chars[tlen - 1], chars[ascii_start])
                    && chars[pos..pos + han_need]
                        .iter()
                        .zip(typed_chars[..han_need].iter())
                        .all(|(&sc, &tc)| {
                            sc == tc
                                || pinyin.is_homophone(&[sc], &[tc], true)
                                || pinyin.shares_initial(sc, tc)
                        })
                {
                    if found.is_some() {
                        return None;
                    }
                    found = Some((pos, ascii_end - pos));
                }
            }
        }
    }
    found
}

/// 扫描全句唯一的「2 字母独立英文词紧邻汉字」错词（如 `BR和...`、`BI的...`、`BM合约`），
/// 要求首字母匹配正词首字声母（如 B/p 匹配 币），且只匹配恰好 2 字母词以避开 BTC/OKX 等 3+ 字母缩写。
fn match_unique_two_letter_prefix(
    chars: &[char],
    typed_chars: &[char],
    pinyin: &CharPinyinMap,
) -> Option<(usize, usize)> {
    let n = chars.len();
    if typed_chars.len() < 2 || n < 3 {
        return None;
    }
    let mut found: Option<(usize, usize)> = None;
    for pos in 0..=n.saturating_sub(2) {
        if !(chars[pos].is_ascii_alphabetic() && chars[pos + 1].is_ascii_alphabetic()) {
            continue;
        }
        let left_ok = pos == 0 || !chars[pos - 1].is_ascii_alphanumeric();
        let right_ok = pos + 2 == n || !chars[pos + 2].is_ascii_alphanumeric();
        if !left_ok || !right_ok {
            continue;
        }
        let right_han = (pos + 2 < n && crate::sentence::is_han(chars[pos + 2]))
            || (pos + 3 < n && chars[pos + 2] == ' ' && crate::sentence::is_han(chars[pos + 3]));
        let left_han = (pos > 0 && crate::sentence::is_han(chars[pos - 1]))
            || (pos >= 2 && chars[pos - 1] == ' ' && crate::sentence::is_han(chars[pos - 2]));
        if !(right_han || left_han) {
            continue;
        }
        if !pinyin.first_initial_matches_ascii(typed_chars[0], chars[pos]) {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some((pos, 2));
    }
    found
}

fn build_contextual_rule(
    chars: &[char],
    pos: usize,
    wrong_len: usize,
    typed_chars: &[char],
) -> Option<(String, String)> {
    if typed_chars.len() >= 2 || wrong_len >= 2 {
        let wrong: String = chars[pos..pos + wrong_len].iter().collect();
        let wrong = wrong.trim().to_owned();
        let right: String = typed_chars.iter().collect();
        return (!wrong.is_empty() && wrong != right).then_some((wrong, right));
    }
    // 单字纠错：优先取左侧最多 2 个连续汉字作为上下文（如 交易时 => 交易是）；
    // 句首单字取右侧 1 个汉字作为上下文（如 某人 => 猛人）。
    let mut left = pos;
    while left > 0 && pos - left < 2 && crate::sentence::is_han(chars[left - 1]) {
        left -= 1;
    }
    let mut right_end = pos + wrong_len;
    if left == pos {
        while right_end < chars.len()
            && right_end - (pos + wrong_len) < 1
            && crate::sentence::is_han(chars[right_end])
        {
            right_end += 1;
        }
    }
    if right_end - left < 2 {
        return None;
    }
    let wrong: String = chars[left..right_end].iter().collect();
    let mut right = String::new();
    for ch in &chars[left..pos] {
        right.push(*ch);
    }
    for ch in typed_chars {
        right.push(*ch);
    }
    for ch in &chars[pos + wrong_len..right_end] {
        right.push(*ch);
    }
    (wrong != right).then_some((wrong, right))
}

fn is_trailing_punct(c: char) -> bool {
    matches!(
        c,
        '，' | '。'
            | '！'
            | '？'
            | '、'
            | '；'
            | '：'
            | ','
            | '.'
            | '!'
            | '?'
            | ';'
            | ':'
            | ' '
            | '\t'
    )
}
