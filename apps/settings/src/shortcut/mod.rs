//! 录快捷键：哪几项能录、按下的键能不能用（缺修饰键、跟别的撞了），以及各平台给人看的写法。

use bamboo_slip::{KeyCode, KeyPress};
use qingjian_platform::{CommitKey, Config, HotkeyKey, KeyCombo, Modifiers};

use crate::i18n::{tr, tr_args};
use crate::support::Feature;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Shortcut {
    Translation,
    TranslationSecond,
    TranslateSelection,
    Predict,
    /// 没在打字时打开符号面板的翻译组。
    TranslatePanel,
    /// 呼出剪贴板面板（全局快捷键）。
    Clipboard,
    Voice,
    Translator,
    PrivateInput,
    PrivateSend,
    /// 辅码触发键（单个符号，不带修饰键）。
    AuxCodeKey,
    /// 组句时上屏高亮候选的键（空格、回车或一个符号键，可加 Shift）。
    CommitCandidate,
    /// 组句时原样上屏敲的字母的键。
    CommitRaw,
}

impl Shortcut {
    #[cfg(test)]
    pub const ALL: [Self; 13] = [
        Self::Translation,
        Self::TranslationSecond,
        Self::TranslateSelection,
        Self::Predict,
        Self::TranslatePanel,
        Self::Voice,
        Self::Translator,
        Self::Clipboard,
        Self::PrivateInput,
        Self::PrivateSend,
        Self::AuxCodeKey,
        Self::CommitCandidate,
        Self::CommitRaw,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Translation => tr("shortcut.translation"),
            Self::TranslationSecond => tr("shortcut.translation_second"),
            Self::TranslateSelection => tr("shortcut.translate_selection"),
            Self::Predict => tr("shortcut.predict"),
            Self::TranslatePanel => tr("shortcut.translate_panel"),
            Self::Voice => tr("voice.combo"),
            Self::Translator => tr("shortcut.translator"),
            Self::Clipboard => tr("shortcut.clipboard"),
            Self::PrivateInput => tr("private.shortcut"),
            Self::PrivateSend => tr("private.send_shortcut"),
            Self::AuxCodeKey => tr("shortcut.aux_code_key"),
            Self::CommitCandidate => tr("shortcut.commit_candidate"),
            Self::CommitRaw => tr("shortcut.commit_raw"),
        }
    }

    /// 配置文件里的分节与键。
    pub fn config_key(self) -> (&'static str, &'static str) {
        match self {
            Self::Translation => ("shortcut", "translation"),
            Self::TranslationSecond => ("shortcut", "translation_second"),
            Self::TranslateSelection => ("shortcut", "translate_selection"),
            Self::Predict => ("shortcut", "predict"),
            Self::TranslatePanel => ("shortcut", "translate_panel"),
            Self::Voice => ("voice", "shortcut"),
            Self::Translator => ("shortcut", "translator"),
            Self::Clipboard => ("shortcut", "clipboard"),
            Self::PrivateInput => ("shortcut", "private_input"),
            Self::PrivateSend => ("shortcut", "private_send"),
            Self::AuxCodeKey => ("general", "aux_code_key"),
            Self::CommitCandidate => ("shortcut", "commit_candidate"),
            Self::CommitRaw => ("shortcut", "commit_raw"),
        }
    }

    /// 录制时的提示。
    pub fn prompt(self) -> &'static str {
        match self {
            Self::Translation | Self::TranslationSecond => tr("shortcut.prompt_digit"),
            Self::TranslateSelection | Self::Predict | Self::TranslatePanel => {
                tr("shortcut.prompt_combo")
            }
            Self::Voice
            | Self::Translator
            | Self::Clipboard
            | Self::PrivateInput
            | Self::PrivateSend => tr("shortcut.prompt_global"),
            Self::AuxCodeKey => tr("shortcut.prompt_symbol"),
            Self::CommitCandidate | Self::CommitRaw => tr("shortcut.prompt_commit"),
        }
    }

    /// 现在的值，给人看的写法。
    pub fn current(self, config: &Config) -> String {
        let shortcut = &config.shortcut;
        let (first, second) = shortcut.translation_keys();
        match self {
            Self::Translation => digits(first),
            Self::TranslationSecond => digits(second),
            Self::TranslateSelection => combo_label(shortcut.translate_selection),
            Self::Predict => combo_label(shortcut.predict),
            Self::TranslatePanel => combo_label(shortcut.translate_panel),
            Self::Voice => config.voice.shortcut.map(combo_label).unwrap_or_default(),
            Self::Translator => shortcut.translator.map(combo_label).unwrap_or_default(),
            Self::Clipboard => combo_label(shortcut.clipboard),
            Self::PrivateInput => combo_label(shortcut.private_input),
            Self::PrivateSend => combo_label(shortcut.private_send),
            Self::AuxCodeKey => config.general.aux_code_key().to_string(),
            Self::CommitCandidate => shortcut.commit_candidate.label(),
            Self::CommitRaw => shortcut.commit_raw.label(),
        }
    }

    /// 录下的全局快捷键被别的程序占着。与现在的相同时不算：多半是剪贴板自己占着。
    pub fn taken(self, value: &str, config: &Config) -> bool {
        #[cfg(windows)]
        if matches!(
            self,
            Self::Voice
                | Self::Translator
                | Self::Clipboard
                | Self::PrivateInput
                | Self::PrivateSend
        ) && let Ok(combo) = value.parse::<KeyCombo>()
            && !same_combo(combo, config.shortcut.clipboard)
            && !same_combo(combo, config.shortcut.private_input)
            && !same_combo(combo, config.shortcut.private_send)
        {
            return !crate::system::hotkey::combo_available(combo);
        }
        #[cfg(not(windows))]
        let _ = (value, config);
        false
    }

    /// 组合键那几项现在的值；别的项取不到，给剪贴板比较用的只有前两个。
    fn combo(self, config: &Config) -> KeyCombo {
        match self {
            Self::Predict => config.shortcut.predict,
            Self::TranslatePanel => config.shortcut.translate_panel,
            Self::Clipboard => config.shortcut.clipboard,
            Self::PrivateInput => config.shortcut.private_input,
            Self::PrivateSend => config.shortcut.private_send,
            _ => config.shortcut.translate_selection,
        }
    }

    /// 两个上屏键现在的值；别的项是 `None`。
    fn commit_key(self, config: &Config) -> Option<CommitKey> {
        match self {
            Self::CommitCandidate => Some(config.shortcut.commit_candidate),
            Self::CommitRaw => Some(config.shortcut.commit_raw),
            _ => None,
        }
    }

    /// 按下的键能用就给出要写进配置的值，不能用给出原因（录制接着等）。
    pub fn accept(self, press: &KeyPress, config: &Config) -> Result<String, String> {
        let modifiers = modifiers(press);
        match self {
            Self::AuxCodeKey => {
                let key = match &press.key {
                    KeyCode::Character(text) if modifiers.is_empty() => single(text),
                    _ => None,
                }
                .ok_or(tr("shortcut.need_symbol"))?;
                if !qingjian_core::is_valid_aux_code_key(key, config.general.page_keys()) {
                    return Err(tr_args("shortcut.bad_trigger", &[("key", &key)]));
                }
                if let Some(other) = [Self::CommitCandidate, Self::CommitRaw]
                    .into_iter()
                    .find(|other| other.commit_key(config) == Some(CommitKey::Symbol(key)))
                {
                    return Err(tr_args("shortcut.clash", &[("other", &other.title())]));
                }
                Ok(key.to_string())
            }
            Self::CommitCandidate | Self::CommitRaw => {
                if modifiers.control || modifiers.option || modifiers.command {
                    return Err(tr("shortcut.shift_only").to_owned());
                }
                let key = match &press.key {
                    KeyCode::Space => CommitKey::Space {
                        shift: modifiers.shift,
                    },
                    KeyCode::Enter => CommitKey::Enter {
                        shift: modifiers.shift,
                    },
                    KeyCode::Character(text) => single(text)
                        .and_then(|symbol| symbol.to_string().parse().ok())
                        .ok_or(tr("shortcut.letters_reserved"))?,
                    _ => return Err(tr("shortcut.need_commit_key").to_owned()),
                };
                if let CommitKey::Symbol(symbol) = key {
                    let (previous, next) = config.general.page_keys();
                    if symbol == previous
                        || symbol == next
                        || config.shortcut.extra_page_keys.step(symbol).is_some()
                    {
                        return Err(tr_args("shortcut.is_page_key", &[("key", &symbol)]));
                    }
                    if symbol == config.general.aux_code_key() {
                        return Err(tr_args("shortcut.is_aux_key", &[("key", &symbol)]));
                    }
                }
                let other = if self == Self::CommitCandidate {
                    Self::CommitRaw
                } else {
                    Self::CommitCandidate
                };
                if other.commit_key(config) == Some(key) {
                    return Err(tr_args("shortcut.clash", &[("other", &other.title())]));
                }
                Ok(key.key_string())
            }
            Self::Voice
            | Self::Translator
            | Self::Clipboard
            | Self::PrivateInput
            | Self::PrivateSend => {
                const MAX_FUNCTION_KEY: u8 = if cfg!(target_os = "macos") { 20 } else { 24 };
                let key = match &press.key {
                    KeyCode::Function(number) if (1..=MAX_FUNCTION_KEY).contains(number) => {
                        HotkeyKey::Function(*number)
                    }
                    KeyCode::Character(text) => {
                        let ch = single(text)
                            .map(|key| {
                                if ('！'..='～').contains(&key) {
                                    char::from_u32(u32::from(key) - 0xFEE0).unwrap_or(key)
                                } else {
                                    key
                                }
                            })
                            .filter(char::is_ascii_graphic)
                            .ok_or_else(|| tr("shortcut.need_global").to_owned())?;
                        // 字符键至少需要一个修饰键，防止误锁普通打字键
                        if modifiers.is_empty() {
                            return Err(tr("shortcut.need_modifier").to_owned());
                        }
                        let normalized = HotkeyKey::Char(ch);
                        #[cfg(windows)]
                        let normalized = qingjian_platform::global_hotkey::recorded_key(
                            normalized,
                            modifiers.shift,
                        );
                        match normalized {
                            HotkeyKey::Char(key) => HotkeyKey::char(key),
                            HotkeyKey::Function(number) => HotkeyKey::Function(number),
                        }
                    }
                    _ => return Err(tr("shortcut.need_global").to_owned()),
                };
                let combo = KeyCombo { modifiers, key };
                for other in [
                    Self::TranslateSelection,
                    Self::Predict,
                    Self::TranslatePanel,
                ] {
                    if same_combo(other.combo(config), combo) {
                        return Err(tr_args("shortcut.clash", &[("other", &other.title())]));
                    }
                }
                for other in [Self::Clipboard, Self::PrivateInput, Self::PrivateSend] {
                    if other != self
                        && !matches!(
                            (self, other),
                            (Self::Clipboard, Self::PrivateInput)
                                | (Self::PrivateInput, Self::Clipboard)
                        )
                        && same_combo(other.combo(config), combo)
                    {
                        return Err(tr_args("shortcut.clash", &[("other", &other.title())]));
                    }
                }
                if Feature::Voice.here() {
                    for (other, configured) in [
                        (
                            Self::Voice,
                            config.voice.shortcut.filter(|_| {
                                config.voice.trigger() == qingjian_platform::VoiceHotkey::Shortcut
                            }),
                        ),
                        (Self::Translator, config.shortcut.translator),
                    ] {
                        if self != other && configured.is_some_and(|c| same_combo(c, combo)) {
                            return Err(tr_args("shortcut.clash", &[("other", &other.title())]));
                        }
                    }
                }
                Ok(combo.key_string())
            }
            Self::TranslateSelection | Self::Predict | Self::TranslatePanel => {
                let key = match &press.key {
                    KeyCode::Character(text) => single(text).filter(|key| {
                        key.is_ascii_alphanumeric() || (self == Self::Predict && *key == '.')
                    }),
                    _ => None,
                }
                .ok_or(tr("shortcut.need_combo"))?;
                if modifiers.is_empty() {
                    return Err(tr("shortcut.need_modifier").to_owned());
                }
                let combo = KeyCombo::from_char(modifiers, key);
                if Feature::Clipboard.here() {
                    for other in [Self::Clipboard, Self::PrivateInput, Self::PrivateSend] {
                        if same_combo(other.combo(config), combo) {
                            return Err(tr_args("shortcut.clash", &[("other", &other.title())]));
                        }
                    }
                }
                if Feature::Voice.here() {
                    for (other, configured) in [
                        (
                            Self::Voice,
                            config.voice.shortcut.filter(|_| {
                                config.voice.trigger() == qingjian_platform::VoiceHotkey::Shortcut
                            }),
                        ),
                        (Self::Translator, config.shortcut.translator),
                    ] {
                        if self != other && configured.is_some_and(|c| same_combo(c, combo)) {
                            return Err(tr_args("shortcut.clash", &[("other", &other.title())]));
                        }
                    }
                }
                Ok(combo.key_string())
            }
            Self::Translation | Self::TranslationSecond => {
                if modifiers.is_empty() {
                    return Err(tr("shortcut.hold_modifier").to_owned());
                }
                let (first, second) = config.shortcut.translation_keys();
                let others = [
                    (Self::Translation, first),
                    (Self::TranslationSecond, second),
                ];
                if let Some((other, _)) = others
                    .iter()
                    .find(|(other, keys)| *other != self && *keys == modifiers)
                {
                    return Err(tr_args("shortcut.clash", &[("other", &other.title())]));
                }
                Ok(modifiers.key())
            }
        }
    }
}

fn same_combo(first: KeyCombo, second: KeyCombo) -> bool {
    #[cfg(windows)]
    {
        let binding = |combo: KeyCombo| {
            qingjian_platform::global_hotkey::binding(
                combo.key,
                combo.modifiers.control,
                combo.modifiers.shift,
                combo.modifiers.option,
                combo.modifiers.command,
            )
        };
        binding(first).is_some_and(|first| Some(first) == binding(second))
    }
    #[cfg(not(windows))]
    {
        first == second
    }
}

fn single(text: &str) -> Option<char> {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

/// 按键上按住的修饰键，换成配置的写法（Windows 上 command 记的是 Win 键）。
fn modifiers(press: &KeyPress) -> Modifiers {
    Modifiers {
        option: press.modifiers.alt,
        shift: press.modifiers.shift,
        control: press.modifiers.control,
        command: press.modifiers.logo,
    }
}

/// 修饰键的写法：macOS 用符号 ⌃⇧⌥⌘，其他平台写键名。
fn modifiers_label(modifiers: Modifiers) -> String {
    if cfg!(target_os = "macos") {
        return modifiers.label();
    }
    let mut names = Vec::new();
    if modifiers.control {
        names.push("Ctrl");
    }
    if modifiers.shift {
        names.push("Shift");
    }
    if modifiers.option {
        names.push("Alt");
    }
    if modifiers.command {
        names.push("Win");
    }
    names.join(" + ")
}

/// 修饰键配候选序号。
fn digits(modifiers: Modifiers) -> String {
    tr_args(
        "shortcut.digits",
        &[("modifiers", &modifiers_label(modifiers))],
    )
}

fn combo_label(combo: KeyCombo) -> String {
    let key = combo.key.label();
    if combo.modifiers.is_empty() {
        return key;
    }
    if cfg!(target_os = "macos") {
        format!("{}{key}", modifiers_label(combo.modifiers))
    } else {
        format!("{} + {key}", modifiers_label(combo.modifiers))
    }
}

#[cfg(test)]
mod tests;
