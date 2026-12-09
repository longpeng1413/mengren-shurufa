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

/// 语音校准开关配置（各平台共享默认值：全开）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceCalibrationConfig {
    /// 总开关：是否对语音识别结果做词库与同音校准。
    pub enabled: bool,
    /// 是否自动联动输入法的用户造词与纯汉字自定义短语。
    pub use_user_words: bool,
    /// 是否开启改错无感自学习（语音上屏后删改重打同音词自动记录）。
    pub auto_learn: bool,
}

impl Default for VoiceCalibrationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            use_user_words: true,
            auto_learn: true,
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

    /// 取出被删掉的句尾片段，剥离尾部常见标点后返回纯汉字字符串（至少 2 个字且全是汉字才返回）。
    pub(crate) fn erased_wrong_han(&self) -> Option<String> {
        if self.erased_chars < 2 || self.chars.is_empty() {
            return None;
        }
        let start = self.chars.len().saturating_sub(self.erased_chars);
        let mut slice = &self.chars[start..];
        while let Some(&last) = slice.last() {
            if is_trailing_punct(last) {
                slice = &slice[..slice.len() - 1];
            } else {
                break;
            }
        }
        if slice.len() < 2 || slice.len() > 6 || !slice.iter().all(|c| crate::sentence::is_han(*c))
        {
            return None;
        }
        Some(slice.iter().collect())
    }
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
