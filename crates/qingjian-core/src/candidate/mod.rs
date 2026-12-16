//! 候选词数据模型与排版布局。
//!
//! 纯数据结构由 [`qingjian_ipc::candidate`] 提供，本模块在此基础上补齐网格布局与学习语言列表。

mod language;
mod layout;

pub use language::learning_languages;
pub use layout::{CandidateLayout, Cell, GRID_ROWS, Grid, MAX_CELL_EMS, arrows};
pub use qingjian_ipc::candidate::{
    Candidate, CandidateKind, CandidateList, FuriganaSegment, LEARNING_LANGUAGE_OFF, Language,
    PartOfSpeech, Sense, Translation, UnknownLanguage, UnknownPartOfSpeech, furigana,
};
