//! 跨进程 IPC 协议、候选纯数据模型与系统边界公共工具。
//!
//! 供 TSF DLL、剪贴板进程、平台配置层与内核引擎共享边界数据结构，不引入词库、分词、云服务或异步运行时。

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::wildcard_imports)
)]

pub mod candidate;
mod config;
pub mod dirs;
pub mod ffi;
pub mod foreground;
mod i18n;
pub mod logs;
mod marked;
pub mod protocol;
mod surrounding_text;

pub use candidate::{
    Candidate, CandidateKind, CandidateList, FuriganaSegment, LEARNING_LANGUAGE_OFF, Language,
    PartOfSpeech, Sense, Translation, UnknownLanguage, UnknownPartOfSpeech, furigana,
};
pub use config::{
    Appearance, HotkeyKey, KeyCombo, LayoutMode, Modifiers, PreeditMode, SwitchKey, SwitchKeys,
    ThirdInputMethod,
};
pub use marked::{MarkedKind, MarkedSegment};
pub use surrounding_text::SurroundingText;
