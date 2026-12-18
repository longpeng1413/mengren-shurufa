//! 快捷键主键：单个可打印 ASCII 字符或功能键 F1–F24。

use std::fmt;
use std::str::FromStr;

/// 快捷键的主键。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyKey {
    /// 字母、数字或可打印 ASCII 符号（字母统一存小写）。
    Char(char),

    /// 功能键 `F1`–`F24`，编号范围为 `1..=24`。
    Function(u8),
}

impl HotkeyKey {
    /// 构造字符主键（ASCII 字母转小写）。
    pub const fn char(key: char) -> Self {
        Self::Char(key.to_ascii_lowercase())
    }

    /// 构造功能键主键，仅接受 `1..=24`。
    pub const fn function(number: u8) -> Option<Self> {
        if number >= 1 && number <= 24 {
            Some(Self::Function(number))
        } else {
            None
        }
    }

    pub const fn as_char(self) -> Option<char> {
        match self {
            Self::Char(key) => Some(key),
            Self::Function(_) => None,
        }
    }

    pub const fn as_function(self) -> Option<u8> {
        match self {
            Self::Function(number) => Some(number),
            Self::Char(_) => None,
        }
    }

    pub const fn is_function(self) -> bool {
        matches!(self, Self::Function(_))
    }

    /// 解析 `f1`–`f24`（不区分大小写，拒绝前导零与越界编号）。
    pub fn parse_function(text: &str) -> Option<u8> {
        let rest = text.strip_prefix('f').or_else(|| text.strip_prefix('F'))?;
        if rest.is_empty() || rest.starts_with('0') || !rest.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let number = rest.parse::<u8>().ok()?;
        (1..=24).contains(&number).then_some(number)
    }

    /// 配置文件里的规范写法（功能键小写，如 `"f11"`）。
    pub fn key_string(self) -> String {
        match self {
            Self::Char(key) => key.to_string(),
            Self::Function(number) => format!("f{number}"),
        }
    }

    /// 给人看的写法（大写字母或 `"F11"`）。
    pub fn label(self) -> String {
        match self {
            Self::Char(key) => key.to_ascii_uppercase().to_string(),
            Self::Function(number) => format!("F{number}"),
        }
    }
}

impl FromStr for HotkeyKey {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let trimmed = text.trim();
        if let Some(number) = Self::parse_function(trimmed) {
            return Ok(Self::Function(number));
        }
        let mut chars = trimmed.chars();
        let (Some(key), None) = (chars.next(), chars.next()) else {
            return Err(format!(
                "key must be a single character or F1-F24: {text:?}"
            ));
        };
        if !key.is_ascii_graphic() {
            return Err(format!("key must be a printable ASCII character: {key:?}"));
        }
        Ok(Self::Char(key.to_ascii_lowercase()))
    }
}

impl fmt::Display for HotkeyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.key_string())
    }
}
