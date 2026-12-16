//! 候选来源种类枚举。

use serde::{Deserialize, Serialize};

/// 候选的来源类型，平台层可据此区别显示。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CandidateKind {
    /// 中文词库里的词。
    Chinese,

    /// 形码码表里的字词（五笔）。
    Code,

    /// 英文词表里的词（中英混输），上屏时吃掉整段输入。
    English,

    /// 云联想给出的词：带全拼音节，上屏后记成用户词。
    Cloud,

    /// 快捷候选（日期 / 时间 / 星期 / 算式结果 / 中文数字）。
    Shortcut,

    /// 自定义短语，带它在列表里的固定位置（从 1 开始）。
    Custom(usize),

    /// 按候选词配的 emoji。
    Emoji,

    /// 按候选词配的颜文字。
    Kaomoji,

    /// 按候选词配的符号。
    Symbol,

    /// 离线整句转换的结果。
    Sentence,

    /// 模型直接按按键生成的整句。
    Generated,
}

impl CandidateKind {
    /// 跟在某个词后面配出来的（emoji、颜文字、符号）。
    pub fn follows_word(self) -> bool {
        matches!(self, Self::Emoji | Self::Kaomoji | Self::Symbol)
    }

    /// 删得掉的候选种类。
    pub fn forgettable(self) -> bool {
        match self {
            Self::Chinese | Self::Code | Self::Cloud | Self::English => true,
            Self::Shortcut
            | Self::Custom(_)
            | Self::Emoji
            | Self::Kaomoji
            | Self::Symbol
            | Self::Sentence
            | Self::Generated => false,
        }
    }
}
