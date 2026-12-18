//! 剪贴板快捷键主键：单个可打印 ASCII 字符或功能键 F1–F24。

use std::fmt;

/// 剪贴板快捷键的主键，格式与 `qingjian_ipc::HotkeyKey` 字节级一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HotkeyKey {
    /// 字母、数字或可打印 ASCII 符号（字母统一存小写）。
    Char(char),

    /// 功能键 `F1`–`F24`，编号范围为 `1..=24`。
    Function(u8),
}

impl HotkeyKey {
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

    /// 解析 `f1`–`f24`（不区分大小写，拒绝前导零与越界编号）。
    pub fn parse_function(text: &str) -> Option<u8> {
        let rest = text.strip_prefix('f').or_else(|| text.strip_prefix('F'))?;
        if rest.is_empty() || rest.starts_with('0') || !rest.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let number = rest.parse::<u8>().ok()?;
        (1..=24).contains(&number).then_some(number)
    }

    /// 解析单字符或 `f1`–`f24`。
    pub fn parse(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        if let Some(number) = Self::parse_function(trimmed) {
            return Some(Self::Function(number));
        }
        let mut chars = trimmed.chars();
        let (Some(key), None) = (chars.next(), chars.next()) else {
            return None;
        };
        key.is_ascii_graphic()
            .then_some(Self::Char(key.to_ascii_lowercase()))
    }

    pub fn key_string(self) -> String {
        match self {
            Self::Char(key) => key.to_string(),
            Self::Function(number) => format!("f{number}"),
        }
    }
}

impl fmt::Display for HotkeyKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.key_string())
    }
}
