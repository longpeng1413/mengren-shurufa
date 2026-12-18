//! [`Hotkey`]：呼出面板或私密操作的快捷键及其配置写法。

use std::fmt;

use super::hotkey_key::HotkeyKey;

/// 全局快捷键（修饰键 + 字符/功能键，或无修饰单功能键 `F1`–`F24`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hotkey {
    pub control: bool,

    pub shift: bool,

    pub alt: bool,

    /// Windows 键（macOS 下为 Command 键）。
    pub win: bool,

    /// 主键：可打印 ASCII 字符（字母小写）或功能键 `F1`–`F24`。
    pub key: HotkeyKey,
}

impl Hotkey {
    /// 与输入法配置的缺省一致：Windows 是 Ctrl + Alt + V，macOS 是 ⌘⇧V。
    #[cfg(not(target_os = "macos"))]
    pub const DEFAULT: Self = Self {
        control: true,
        shift: false,
        alt: true,
        win: false,
        key: HotkeyKey::Char('v'),
    };

    #[cfg(target_os = "macos")]
    pub const DEFAULT: Self = Self {
        control: false,
        shift: true,
        alt: false,
        win: true,
        key: HotkeyKey::Char('v'),
    };

    pub const fn has_modifiers(&self) -> bool {
        self.control || self.shift || self.alt || self.win
    }

    /// 配置规范写法，与 `qingjian_ipc::KeyCombo::key_string` 字节级一致。
    pub fn key_string(&self) -> String {
        let mut parts = Vec::new();
        if self.control {
            parts.push("control");
        }
        if self.shift {
            parts.push("shift");
        }
        if self.alt {
            parts.push("option");
        }
        if self.win {
            parts.push("command");
        }
        if parts.is_empty() {
            self.key.key_string()
        } else {
            format!("{}+{}", parts.join("+"), self.key.key_string())
        }
    }

    /// 配置写法：`ctrl+alt+v`、`control+f11` 或裸功能键 `f12`；修饰键顺序随意，字符键至少一个修饰键。
    pub fn parse(text: &str) -> Option<Self> {
        let trimmed = text.trim();
        if !trimmed.contains('+') {
            let number = HotkeyKey::parse_function(trimmed)?;
            return Some(Self {
                control: false,
                shift: false,
                alt: false,
                win: false,
                key: HotkeyKey::Function(number),
            });
        }
        let (modifiers, key_text) = if let Some(prefix) = trimmed.strip_suffix("++") {
            (prefix, "+")
        } else {
            trimmed.rsplit_once('+')?
        };
        let key = HotkeyKey::parse(key_text)?;
        let mut hotkey = Self {
            control: false,
            shift: false,
            alt: false,
            win: false,
            key,
        };
        for token in modifiers
            .split(['+', ' '])
            .filter(|token| !token.is_empty())
        {
            match token.to_ascii_lowercase().as_str() {
                "option" | "alt" | "⌥" => hotkey.alt = true,
                "shift" | "⇧" => hotkey.shift = true,
                "control" | "ctrl" | "⌃" => hotkey.control = true,
                "command" | "cmd" | "super" | "win" | "⌘" => hotkey.win = true,
                _ => return None,
            }
        }
        hotkey.has_modifiers().then_some(hotkey)
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.key_string())
    }
}
