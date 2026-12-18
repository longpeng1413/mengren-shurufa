//! 语音识别后处理校准与无感自学习。
//!
//! 职责：
//! 1. 解析用户语音专属词库（热词 + 显式纠错对）与统一热词/自学习质量门禁；
//! 2. 从主词库构建单字拼音索引，区分主读音与罕见多音字读音，支持精确同音与常见语音模糊音比对；
//! 3. 结合显式词库、清洗后的用户词/短语、自学习纠错表与整子句语言模型，执行防误杀校准；
//! 4. 提供跨平台共享的有效识别文字判定 [`is_meaningful_voice_text`] 与语音自学习接口。

mod calibrate;
mod itn;
mod lexicon;
mod normalize;
mod pinyin;
mod trace;

#[cfg(test)]
mod tests;

pub use calibrate::calibrate_text;
pub use lexicon::{VoiceLexicon, is_valid_learned_rule};
pub(crate) use lexicon::{is_noisy_user_word, push_prompt_hotword};
pub use pinyin::CharPinyinMap;
pub(crate) use trace::VoiceCommitTrace;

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

/// 识别结果里有没有真正的文字：汉字、假名、完整的韩文音节、字母或数字。
/// 模型自动判断语言时，底噪常被认成「ㄱ.」这类孤立韩文字母或单独标点，Windows 与 Android 共用此门禁防止污染输入框。
pub fn is_meaningful_voice_text(text: &str) -> bool {
    text.chars().any(|c| {
        c.is_ascii_alphanumeric()
            || matches!(
                c as u32,
                0x3040..=0x30FF
                    | 0x3400..=0x4DBF
                    | 0x4E00..=0x9FFF
                    | 0xAC00..=0xD7A3
                    | 0xF900..=0xFAFF
                    | 0xFF10..=0xFF19
                    | 0xFF21..=0xFF3A
                    | 0xFF41..=0xFF5A
                    | 0x20000..=0x323AF
            )
            || (c.is_alphabetic() && !matches!(c as u32, 0x1100..=0x11FF | 0x3130..=0x318F))
    })
}
