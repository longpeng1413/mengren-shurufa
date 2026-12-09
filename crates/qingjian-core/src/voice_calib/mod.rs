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

        let matched_pos = if self.erased_chars > 0 {
            self.match_tail(&typed_chars, pinyin)
                .or_else(|| self.match_unique_in_sentence(&typed_chars, pinyin))?
        } else {
            self.match_unique_in_sentence(&typed_chars, pinyin)?
        };

        let (wrong, right) = build_contextual_rule(&self.chars, matched_pos, len, &typed_chars)?;
        self.chars
            .splice(matched_pos..matched_pos + len, typed_chars);
        self.erased_chars = 0;
        Some((wrong, right))
    }

    fn match_tail(&self, typed_chars: &[char], pinyin: &CharPinyinMap) -> Option<usize> {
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
            Some(start)
        } else {
            None
        }
    }

    fn match_unique_in_sentence(
        &self,
        typed_chars: &[char],
        pinyin: &CharPinyinMap,
    ) -> Option<usize> {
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
                found = Some(pos);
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
                    initial_found = Some(pos);
                }
            }
            return initial_found;
        }
        None
    }
}

fn build_contextual_rule(
    chars: &[char],
    pos: usize,
    len: usize,
    typed_chars: &[char],
) -> Option<(String, String)> {
    if len >= 2 {
        let wrong: String = chars[pos..pos + len].iter().collect();
        let right: String = typed_chars.iter().collect();
        return Some((wrong, right));
    }
    // 单字纠错：优先取左侧最多 2 个连续汉字作为上下文（如 交易时 => 交易是）；
    // 句首单字取右侧 1 个汉字作为上下文（如 某人 => 猛人）。
    let mut left = pos;
    while left > 0 && pos - left < 2 && crate::sentence::is_han(chars[left - 1]) {
        left -= 1;
    }
    let mut right_end = pos + len;
    if left == pos {
        while right_end < chars.len()
            && right_end - (pos + len) < 1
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
    for ch in &chars[pos + len..right_end] {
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
