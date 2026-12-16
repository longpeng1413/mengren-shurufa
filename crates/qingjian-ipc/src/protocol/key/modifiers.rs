//! 按键按下时的修饰键与输入模式位。

use serde::{Deserialize, Serialize};

use crate::config::Modifiers;

/// 一次按键按下时的修饰键状态（Windows 语义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct KeyModifiers {
    pub ctrl: bool,

    pub shift: bool,

    pub alt: bool,

    pub win: bool,

    #[serde(default)]
    pub caps: bool,

    #[serde(default)]
    pub english_mode: bool,

    #[serde(default)]
    pub vietnamese_mode: bool,
}

impl KeyModifiers {
    /// 按着的物理修饰键组合（去掉输入法状态位）。
    pub fn chord(self) -> Self {
        Self {
            caps: false,
            english_mode: false,
            vietnamese_mode: false,
            ..self
        }
    }

    /// 有没有按着 Ctrl / Alt / Win。
    pub fn has_command_key(self) -> bool {
        self.ctrl || self.alt || self.win
    }
}

impl From<Modifiers> for KeyModifiers {
    fn from(modifiers: Modifiers) -> Self {
        Self {
            ctrl: modifiers.control,
            shift: modifiers.shift,
            alt: modifiers.option,
            win: modifiers.command,
            caps: false,
            english_mode: false,
            vietnamese_mode: false,
        }
    }
}
