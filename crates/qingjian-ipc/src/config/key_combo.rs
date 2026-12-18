//! 快捷键组合：修饰键 + 字符/功能键，或无修饰单功能键 `F1`–`F24`。

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::hotkey_key::HotkeyKey;
use super::modifiers::Modifiers;

/// 快捷键组合，配置里写成 `control+option+t`、`control+f11` 或裸功能键 `f12`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct KeyCombo {
    /// 修饰键；字符键至少一个，功能键 `F1`–`F24` 允许为空。
    pub modifiers: Modifiers,

    /// 主键：可打印 ASCII 字符（字母小写）或功能键 `F1`–`F24`。
    pub key: HotkeyKey,
}

impl KeyCombo {
    pub const TRADITIONAL_DEFAULT: Self = Self {
        modifiers: Modifiers::SHIFT_CONTROL,
        key: HotkeyKey::Char('f'),
    };

    #[cfg(not(target_os = "macos"))]
    pub const CLIPBOARD_DEFAULT: Self = Self {
        key: HotkeyKey::Char('v'),
        ..Self::TRANSLATE_DEFAULT
    };

    #[cfg(target_os = "macos")]
    pub const CLIPBOARD_DEFAULT: Self = Self {
        modifiers: Modifiers {
            option: false,
            shift: true,
            control: false,
            command: true,
        },
        key: HotkeyKey::Char('v'),
    };

    pub const TRANSLATOR_DEFAULT: Self = Self {
        key: HotkeyKey::Char('f'),
        ..Self::TRANSLATE_DEFAULT
    };

    pub const PREDICT_DEFAULT: Self = Self {
        key: HotkeyKey::Char('j'),
        ..Self::TRANSLATE_DEFAULT
    };

    pub const TRANSLATE_PANEL_DEFAULT: Self = Self {
        key: HotkeyKey::Char('y'),
        ..Self::TRANSLATE_DEFAULT
    };

    pub const TRANSLATE_DEFAULT: Self = Self {
        modifiers: Modifiers {
            option: true,
            shift: false,
            control: true,
            command: false,
        },
        key: HotkeyKey::Char('t'),
    };

    /// 构造字符组合键。
    pub const fn from_char(modifiers: Modifiers, key: char) -> Self {
        Self {
            modifiers,
            key: HotkeyKey::char(key),
        }
    }

    /// 构造功能键组合（`number` 须在 `1..=24`）。
    pub const fn from_function(modifiers: Modifiers, number: u8) -> Option<Self> {
        match HotkeyKey::function(number) {
            Some(key) => Some(Self { modifiers, key }),
            None => None,
        }
    }

    pub const fn char_key(self) -> Option<char> {
        self.key.as_char()
    }

    pub const fn function_key(self) -> Option<u8> {
        self.key.as_function()
    }

    /// 配置文件里的写法：有修饰键时为 `{mods}+{key}`，无修饰单功能键直接输出 `"f11"`。
    pub fn key_string(&self) -> String {
        if self.modifiers.is_empty() {
            self.key.key_string()
        } else {
            format!("{}+{}", self.modifiers.key(), self.key.key_string())
        }
    }

    /// 给人看的写法：`⌃⌥T`、`⌃F11` 或 `F12`。
    pub fn label(&self) -> String {
        format!("{}{}", self.modifiers.label(), self.key.label())
    }
}

impl Default for KeyCombo {
    fn default() -> Self {
        Self::TRANSLATE_DEFAULT
    }
}

impl FromStr for KeyCombo {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let trimmed = text.trim();
        if !trimmed.contains('+') {
            if let Some(number) = HotkeyKey::parse_function(trimmed) {
                return Ok(Self {
                    modifiers: Modifiers::empty(),
                    key: HotkeyKey::Function(number),
                });
            }
            return Err(format!("expected modifiers+key or F1-F24, got {text:?}"));
        }
        let (modifiers, key_text) = if let Some(prefix) = trimmed.strip_suffix("++") {
            Some((prefix, "+"))
        } else {
            trimmed.rsplit_once('+')
        }
        .ok_or_else(|| format!("expected modifiers+key, got {text:?}"))?;
        let key: HotkeyKey = key_text.trim().parse()?;
        Ok(Self {
            modifiers: modifiers.parse()?,
            key,
        })
    }
}

impl TryFrom<String> for KeyCombo {
    type Error = String;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.parse()
    }
}

impl From<KeyCombo> for String {
    fn from(combo: KeyCombo) -> Self {
        combo.key_string()
    }
}

impl fmt::Display for KeyCombo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.key_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_labels() {
        let combo: KeyCombo = "control+option+t".parse().unwrap();
        assert_eq!(combo, KeyCombo::TRANSLATE_DEFAULT);
        assert_eq!(combo.label(), "⌃⌥T");
        assert_eq!(combo.key_string(), "control+option+t");
        assert!("t".parse::<KeyCombo>().is_err());
        assert!("a".parse::<KeyCombo>().is_err());
        assert!("option+tt".parse::<KeyCombo>().is_err());
        assert!("control+shift+?".parse::<KeyCombo>().is_ok());
        assert_eq!(
            "alt+p".parse::<KeyCombo>().unwrap(),
            KeyCombo::from_char(Modifiers::OPTION, 'p')
        );
        assert_eq!(
            "alt+p".parse::<KeyCombo>().unwrap().key_string(),
            "option+p"
        );
    }

    #[test]
    fn parses_and_formats_function_keys() {
        for (raw, expected_mods, number, key_str, label) in [
            ("f1", Modifiers::empty(), 1, "f1", "F1"),
            ("f11", Modifiers::empty(), 11, "f11", "F11"),
            ("f12", Modifiers::empty(), 12, "f12", "F12"),
            ("F12", Modifiers::empty(), 12, "f12", "F12"),
            ("F24", Modifiers::empty(), 24, "f24", "F24"),
            ("control+f11", Modifiers::CONTROL, 11, "control+f11", "⌃F11"),
            (
                "ctrl+shift+F12",
                Modifiers::SHIFT_CONTROL,
                12,
                "control+shift+f12",
                "⌃⇧F12",
            ),
        ] {
            let combo: KeyCombo = raw.parse().unwrap();
            assert_eq!(combo.modifiers, expected_mods, "{raw}");
            assert_eq!(combo.key, HotkeyKey::Function(number), "{raw}");
            assert_eq!(combo.key_string(), key_str, "{raw}");
            assert_eq!(combo.to_string(), key_str, "{raw}");
            assert_eq!(combo.label(), label, "{raw}");
            assert_eq!(key_str.parse::<KeyCombo>().unwrap(), combo, "{raw}");
        }
        for bad in [
            "", "a", "f0", "f01", "f25", "F99", "+f11", "ctrl+f0", "ctrl+f25", "+", "++",
        ] {
            assert!(bad.parse::<KeyCombo>().is_err(), "{bad:?}");
        }
    }
}
