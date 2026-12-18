use qingjian_core::ModeKeys;
use serde::{Deserialize, Serialize};

use super::PageKeys;
use super::commit_key::{CommitKey, CommitKeys};
use super::highlight_keys::HighlightKeys;
use super::{HotkeyKey, KeyCombo, Modifiers, SwitchKeys};

/// 配置文件 `[shortcut]` 分节：前缀模式键（Core 的 [`ModeKeys`]）加壳层的修饰键组合。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShortcutConfig {
    /// 表达式 / 问字模式键，键名与以前一样直接在分节下（`expression` / `question`）。
    #[serde(flatten)]
    pub mode: ModeKeys,

    /// 中 / 英切换键（Windows、Linux 用），可多选：`["shift", "control", "ctrl+alt+space"]`。详见 [`SwitchKeys`]。
    pub switch_mode: SwitchKeys,

    /// 候选高亮由 `↑` / `↓` 还是 `←` / `→` 移动（Windows 用）。详见 [`HighlightKeys`]。
    pub highlight_keys: HighlightKeys,

    /// 候选中额外启用 Ctrl + F / B / N / P / A / E 导航（macOS）。
    pub extra_candidate_navigation: bool,

    /// 切换当前中英模式的全 / 半角标点（macOS 只切中文模式的），空串禁用，例如 `ctrl+.`。
    #[serde(with = "super::optional_key_combo")]
    pub toggle_punctuation: Option<KeyCombo>,

    /// 主翻页键以外同时启用的符号键对（macOS、Windows）。
    pub extra_page_keys: PageKeys,

    /// 数字键配这些修饰键：上屏候选的第一个译词。
    pub translation: Modifiers,

    /// 数字键配这些修饰键：上屏候选的第二个译词（候选右侧有两个译词时）。
    pub translation_second: Modifiers,

    /// 把应用里选中的文字译成学习语言（需要有道翻译或 AI 服务开着）。
    pub translate_selection: KeyCombo,

    /// 打开 / 收起翻译窗口（Windows，缺省 Ctrl+Alt+F，空串关闭）；选中了文字会带进窗口翻译。
    #[serde(with = "super::optional_key_combo")]
    pub translator: Option<KeyCombo>,

    /// 双击右 Ctrl 打开 / 收起翻译窗口（Windows），与 `translator` 组合键并存。
    pub translator_double_ctrl: bool,

    /// 双击右 Shift 把选中的文字原地翻译成候选，回车替换（Windows）。
    pub translate_double_shift: bool,

    /// 组句中按需调用 AI（缺省 Ctrl+Alt+J，macOS 是 ⌃⌥J）。
    pub predict: KeyCombo,

    /// 没在打字时打开符号面板的翻译组（缺省 Ctrl+Alt+Y，macOS 是 ⌃⌥Y；需要云服务开着）。
    pub translate_panel: KeyCombo,

    /// 呼出剪贴板面板（实验功能，Windows 用），见 [`super::ClipboardConfig`]。
    pub clipboard: KeyCombo,

    /// 私密内容单次输入；与剪贴板快捷键相同时，有待输入内容才优先消费。
    pub private_input: KeyCombo,

    pub private_send: KeyCombo,

    /// 在简体与上次用的繁体字形之间切换（Windows 用），空串禁用（缺省），例如 `ctrl+shift+f`。
    /// 缺省不开：只要青简是当前输入法，这个组合在所有应用里都会被拿走，编辑器的「在文件中查找」也用它。
    #[serde(with = "super::optional_key_combo")]
    pub toggle_traditional: Option<KeyCombo>,

    /// 组句时上屏高亮候选的键（Windows、Linux 用），缺省不带 Shift 的空格。详见 [`CommitKey`]。
    pub commit_candidate: CommitKey,

    /// 组句时原样上屏敲的字母的键（Windows、Linux 用），缺省不带 Shift 的回车。
    pub commit_raw: CommitKey,
}

impl Default for ShortcutConfig {
    fn default() -> Self {
        // Windows 上 Alt+数字被系统当菜单快捷键截走（TSF 收不到），译词键缺省用 Ctrl；macOS 用 Option。
        #[cfg(windows)]
        let (translation, translation_second) = (Modifiers::CONTROL, Modifiers::SHIFT_CONTROL);
        #[cfg(not(windows))]
        let (translation, translation_second) = (Modifiers::OPTION, Modifiers::SHIFT_OPTION);
        #[cfg(not(any(windows, target_os = "macos")))]
        let translate_selection = KeyCombo {
            modifiers: Modifiers {
                option: true,
                shift: true,
                ..Modifiers::default()
            },
            key: HotkeyKey::Char('t'),
        };
        #[cfg(any(windows, target_os = "macos"))]
        let translate_selection = KeyCombo::TRANSLATE_DEFAULT;
        Self {
            mode: ModeKeys::default(),
            switch_mode: SwitchKeys::default(),
            highlight_keys: HighlightKeys::UpDown,
            extra_candidate_navigation: false,
            toggle_punctuation: None,
            extra_page_keys: PageKeys::default(),
            translation,
            translation_second,
            translate_selection,
            translator: Some(KeyCombo::TRANSLATOR_DEFAULT),
            translator_double_ctrl: true,
            translate_double_shift: true,
            predict: KeyCombo::PREDICT_DEFAULT,
            translate_panel: KeyCombo::TRANSLATE_PANEL_DEFAULT,
            clipboard: KeyCombo::CLIPBOARD_DEFAULT,
            private_input: KeyCombo::CLIPBOARD_DEFAULT,
            private_send: KeyCombo {
                modifiers: Modifiers {
                    control: true,
                    option: true,
                    shift: true,
                    command: false,
                },
                key: HotkeyKey::Char('v'),
            },
            toggle_traditional: None,
            commit_candidate: CommitKey::SPACE,
            commit_raw: CommitKey::ENTER,
        }
    }
}

impl ShortcutConfig {
    /// 两个上屏键；配成同一个键时退回缺省，不做一半（读手改的配置用，设置程序录的时候就不让撞）。
    pub fn commit_keys(&self) -> CommitKeys {
        if self.commit_candidate == self.commit_raw {
            CommitKeys::default()
        } else {
            CommitKeys {
                candidate: self.commit_candidate,
                raw: self.commit_raw,
            }
        }
    }

    /// 两组译词修饰键；两组相同或有一组为空时整个退回缺省，不做一半。
    pub fn translation_keys(&self) -> (Modifiers, Modifiers) {
        if self.translation == self.translation_second
            || self.translation.is_empty()
            || self.translation_second.is_empty()
        {
            let default = Self::default();
            (default.translation, default.translation_second)
        } else {
            (self.translation, self.translation_second)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn optional_punctuation_and_extra_page_keys_round_trip() {
        let default: ShortcutConfig = toml::from_str("").unwrap();
        assert_eq!(default.toggle_punctuation, None);
        assert_eq!(default.extra_page_keys.step('.'), None);
        let config: ShortcutConfig =
            toml::from_str("toggle_punctuation = 'ctrl+.'\nextra_page_keys = ['[]', ',.', '-=']")
                .unwrap();
        assert_eq!(config.toggle_punctuation.unwrap().key, HotkeyKey::Char('.'));
        for key in ['[', ',', '-'] {
            assert_eq!(config.extra_page_keys.step(key), Some(-1));
        }
        for key in [']', '.', '='] {
            assert_eq!(config.extra_page_keys.step(key), Some(1));
        }
        let round_trip: ShortcutConfig =
            toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
        assert_eq!(round_trip, config);
        assert_eq!(
            toml::from_str::<ShortcutConfig>("toggle_punctuation = ''")
                .unwrap()
                .toggle_punctuation,
            None
        );
        assert!(toml::from_str::<ShortcutConfig>("extra_page_keys = ['ab']").is_err());
        assert!(toml::from_str::<ShortcutConfig>("toggle_punctuation = 'ctrl+unknown'").is_err());
    }

    #[test]
    fn traditional_shortcut_roundtrips_and_can_be_disabled() {
        let default: ShortcutConfig = toml::from_str("").unwrap();
        assert_eq!(default.toggle_traditional, None);
        for text in ["", "ctrl+shift+f", "ctrl+alt+g"] {
            let source = format!("toggle_traditional = {text:?}");
            let config: ShortcutConfig = toml::from_str(&source).unwrap();
            let restored: ShortcutConfig =
                toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
            assert_eq!(restored.toggle_traditional, config.toggle_traditional);
            assert_eq!(config.toggle_traditional.is_none(), text.is_empty());
        }
        assert!(toml::from_str::<ShortcutConfig>("toggle_traditional = \"f\"").is_err());
    }

    #[test]
    fn old_files_without_modifier_keys_still_parse_and_get_defaults() {
        // 缺省值分平台（Windows 用 Ctrl 系、其余用 Option 系），断言跟着平台的 Default 走
        let default = ShortcutConfig::default();
        let parsed: ShortcutConfig = toml::from_str("expression = \"i\"\n").unwrap();
        assert_eq!(parsed.mode.expression, 'i');
        assert_eq!(parsed.switch_mode, SwitchKeys::default());
        assert_eq!(
            parsed.translation_keys(),
            (default.translation, default.translation_second)
        );
        let same: ShortcutConfig =
            toml::from_str("translation = \"option\"\ntranslation_second = \"option\"\n").unwrap();
        assert_eq!(
            same.translation_keys(),
            (default.translation, default.translation_second)
        );
        let swapped: ShortcutConfig =
            toml::from_str("translation = \"control+option\"\ntranslation_second = \"option\"\n")
                .unwrap();
        assert_eq!(swapped.translation_keys().1, Modifiers::OPTION);
    }

    #[test]
    fn switch_mode_parses_and_falls_back_to_the_platform_default() {
        let parsed: ShortcutConfig = toml::from_str("switch_mode = [\"ctrl\"]\n").unwrap();
        assert!(parsed.switch_mode.control && !parsed.switch_mode.shift);
        let off: ShortcutConfig = toml::from_str("switch_mode = \"none\"\n").unwrap();
        assert_eq!(off.switch_mode, crate::SwitchKeys::NONE);
        let missing: ShortcutConfig = toml::from_str("").unwrap();
        assert_eq!(missing.switch_mode, SwitchKeys::default());
    }

    #[test]
    fn extra_candidate_navigation_defaults_and_round_trips() {
        let old: ShortcutConfig = toml::from_str("expression = 'i'").unwrap();
        assert!(!old.extra_candidate_navigation);
        for enabled in [false, true] {
            let config: ShortcutConfig =
                toml::from_str(&format!("extra_candidate_navigation = {enabled}")).unwrap();
            assert_eq!(config.extra_candidate_navigation, enabled);
            let restored: ShortcutConfig =
                toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
            assert_eq!(restored.extra_candidate_navigation, enabled);
        }
        assert!(toml::from_str::<ShortcutConfig>("extra_candidate_navigation = 'yes'").is_err());
    }

    #[test]
    fn highlight_keys_parses_and_defaults_to_updown() {
        let parsed: ShortcutConfig = toml::from_str("highlight_keys = \"leftright\"\n").unwrap();
        assert_eq!(parsed.highlight_keys, HighlightKeys::LeftRight);
        // 老配置没有这一项，行为保持以前：↑ / ↓ 移高亮
        let missing: ShortcutConfig = toml::from_str("").unwrap();
        assert_eq!(missing.highlight_keys, HighlightKeys::UpDown);
    }
}
