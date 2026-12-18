//! 翻译、AI 联想与 Ctrl + Alt + Space 切换中英登记成 TSF **保留键**（preserved key）。
//! 带 Alt 的组合是系统键，不经击键 sink（真机：Ctrl+Alt+T 在 `OnTestKeyDown` 里从没出现过）；
//! 保留键由 TSF 在应用之前匹配、回调 `OnPreservedKey`，UWP 里也一样。翻译组合来自
//! `[shortcut] translate_selection`，激活时读一次配置（AppContainer 读不到用户目录时用缺省 Ctrl+Alt+T）；
//! 切换键来自 `[shortcut] switch_mode`，那个值由 Server 经协议下发（DLL 不读配置文件），变了就地重登记。

use windows::Win32::UI::Input::KeyboardAndMouse::{VK_OEM_PERIOD, VK_SPACE};
use windows::Win32::UI::TextServices::{
    ITfKeystrokeMgr, TF_MOD_ALT, TF_MOD_CONTROL, TF_MOD_SHIFT, TF_PRESERVEDKEY,
};
use windows::core::{GUID, Result};

use qingjian_ipc::protocol::{KeyEvent, KeyModifiers};
use qingjian_ipc::{HotkeyKey, KeyCombo};

use crate::com::log::log;

/// 本保留键的标识，`OnPreservedKey` 按它认。
pub(crate) const GUID_TRANSLATE: GUID = GUID::from_u128(0x5c0a7b12_3d4e_4f60_8a91_2b3c4d5e6f70);

/// 没在组句时打开符号面板翻译组的保留键标识。
pub(crate) const GUID_TRANSLATE_PANEL: GUID =
    GUID::from_u128(0x8d3f2a64_71c5_4b9e_a0d2_6e4b1c9f3a85);

pub(crate) const GUID_PREDICT: GUID = GUID::from_u128(0xe7c13625_b92a_48f0_9e64_673c0a581bd2);

/// Ctrl + Alt + Space 中英切换键的保留键标识。
pub(crate) const GUID_SWITCH_MODE: GUID = GUID::from_u128(0x2f6b8c51_9a34_4e7d_b2c8_5d1e0f3a7b64);

/// 可配置的全 / 半角标点切换键。
pub(crate) const GUID_PUNCTUATION: GUID = GUID::from_u128(0xa8e6eafb_d2c5_4db3_96d4_5bfd6432a0d7);

/// 简繁切换保留键标识。
pub(crate) const GUID_TRADITIONAL: GUID = GUID::from_u128(0x9bd77850_55e8_45cd_aa35_1c02ea349001);

pub(crate) fn register_traditional(
    keystroke: &ITfKeystrokeMgr,
    tid: u32,
    combo: KeyCombo,
) -> Result<()> {
    let description: Vec<u16> = "切换简繁输出（青简）".encode_utf16().collect();
    unsafe { keystroke.PreserveKey(tid, &GUID_TRADITIONAL, &preserved_key(combo), &description) }
}

pub(crate) fn unregister_traditional(keystroke: &ITfKeystrokeMgr, combo: KeyCombo) {
    let _ = unsafe { keystroke.UnpreserveKey(&GUID_TRADITIONAL, &preserved_key(combo)) };
}

/// msctf.h 的 `TF_MOD_LWIN`（windows crate 没导出）。
const TF_MOD_LWIN: u32 = 0x08;

/// 轻量读取 `%APPDATA%\Qingjian\config.toml` 里 `[shortcut]` 的 `translate_selection` 与 `translate_panel`；
/// 不走完整 `Config::load`，避免把词库与配置解析依赖树带入宿主进程的 TSF DLL。
pub(crate) fn load_combos() -> (KeyCombo, KeyCombo) {
    let defaults = (
        KeyCombo::TRANSLATE_DEFAULT,
        KeyCombo::TRANSLATE_PANEL_DEFAULT,
    );
    let Some(path) = qingjian_ipc::dirs::config_path() else {
        return defaults;
    };
    match std::fs::read_to_string(&path) {
        Ok(source) => parse_shortcut_combos(&source),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => defaults,
        Err(error) => {
            log(format_args!(
                "failed to read shortcut config, using defaults: {error}"
            ));
            defaults
        }
    }
}

fn parse_shortcut_combos(source: &str) -> (KeyCombo, KeyCombo) {
    let source = source.strip_prefix('\u{FEFF}').unwrap_or(source);
    let mut selection = KeyCombo::TRANSLATE_DEFAULT;
    let mut panel = KeyCombo::TRANSLATE_PANEL_DEFAULT;
    let mut in_shortcut = false;
    let mut multiline: Option<u8> = None;
    for raw_line in source.lines() {
        let Some(line) = scan_toml_line(raw_line, &mut multiline) else {
            continue;
        };
        if line.is_empty() {
            continue;
        }
        if multiline.is_none() && line.starts_with('[') && line.ends_with(']') {
            in_shortcut = !line.starts_with("[[") && line[1..line.len() - 1].trim() == "shortcut";
            continue;
        }
        if !in_shortcut {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if !matches!(key, "translate_selection" | "translate_panel") {
            continue;
        }
        let Some(unquoted) = unquote_toml_string(value.trim()) else {
            log(format_args!(
                "invalid shortcut string for {key}, using default"
            ));
            continue;
        };
        match unquoted.parse::<KeyCombo>() {
            Ok(combo) if key == "translate_selection" => selection = combo,
            Ok(combo) => panel = combo,
            Err(error) => log(format_args!(
                "failed to parse shortcut {key}, using default: {error}"
            )),
        }
    }
    (selection, panel)
}

fn scan_toml_line<'a>(raw_line: &'a str, multiline: &mut Option<u8>) -> Option<&'a str> {
    let started_in_multiline = multiline.is_some();
    let bytes = raw_line.as_bytes();
    let mut i = 0;
    let mut inline_quote: Option<u8> = None;
    let mut escaped = false;
    let mut comment_start = bytes.len();

    while i < bytes.len() {
        let byte = bytes[i];
        if let Some(q) = *multiline {
            if escaped {
                escaped = false;
                i += 1;
                continue;
            }
            if q == b'"' && byte == b'\\' {
                escaped = true;
                i += 1;
                continue;
            }
            if bytes[i..].starts_with(&[q, q, q]) {
                i += 3;
                let mut extra = 0;
                while extra < 2 && i < bytes.len() && bytes[i] == q {
                    i += 1;
                    extra += 1;
                }
                *multiline = None;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(q) = inline_quote {
            if escaped {
                escaped = false;
                i += 1;
                continue;
            }
            if q == b'"' && byte == b'\\' {
                escaped = true;
                i += 1;
                continue;
            }
            if byte == q {
                inline_quote = None;
            }
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"\"\"\"") {
            *multiline = Some(b'"');
            i += 3;
            continue;
        }
        if bytes[i..].starts_with(b"'''") {
            *multiline = Some(b'\'');
            i += 3;
            continue;
        }
        if byte == b'"' || byte == b'\'' {
            inline_quote = Some(byte);
            i += 1;
            continue;
        }
        if byte == b'#' {
            comment_start = i;
            break;
        }
        i += 1;
    }

    if started_in_multiline {
        None
    } else {
        Some(raw_line[..comment_start].trim())
    }
}

fn unquote_toml_string(value: &str) -> Option<String> {
    if !value.starts_with("'''")
        && let Some(inner) = value.strip_prefix('\'').and_then(|s| s.strip_suffix('\''))
    {
        return (!inner.contains('\'')).then(|| inner.to_owned());
    }
    if !value.starts_with("\"\"\"")
        && let Some(inner) = value.strip_prefix('"').and_then(|s| s.strip_suffix('"'))
    {
        return unescape_basic_string(inner);
    }
    None
}

fn unescape_basic_string(inner: &str) -> Option<String> {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return None,
            '\\' => match chars.next()? {
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                'b' => out.push('\u{0008}'),
                't' => out.push('\t'),
                'n' => out.push('\n'),
                'f' => out.push('\u{000C}'),
                'r' => out.push('\r'),
                'u' => out.push(parse_unicode_escape(&mut chars, 4)?),
                'U' => out.push(parse_unicode_escape(&mut chars, 8)?),
                _ => return None,
            },
            other => out.push(other),
        }
    }
    Some(out)
}

fn parse_unicode_escape(chars: &mut std::str::Chars<'_>, digits: usize) -> Option<char> {
    let mut hex = String::with_capacity(digits);
    for _ in 0..digits {
        hex.push(chars.next()?);
    }
    u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32)
}

/// Ctrl + Alt + Space 的 `TF_PRESERVEDKEY`。不用 Ctrl + Space：中文 Windows 把它绑成系统的
/// 「输入法/非输入法切换」，系统先截走，保留键收不到。
fn switch_mode_key() -> TF_PRESERVEDKEY {
    TF_PRESERVEDKEY {
        uVKey: VK_SPACE.0 as u32,
        uModifiers: TF_MOD_CONTROL | TF_MOD_ALT,
    }
}

/// 登记 Ctrl + Alt + Space 为中英切换保留键（`switch_mode` 勾了它时）。
pub(crate) fn register_switch_mode(keystroke: &ITfKeystrokeMgr, tid: u32) -> Result<()> {
    let description: Vec<u16> = "切换中英文（青简）".encode_utf16().collect();
    unsafe { keystroke.PreserveKey(tid, &GUID_SWITCH_MODE, &switch_mode_key(), &description) }
}

pub(crate) fn unregister_switch_mode(keystroke: &ITfKeystrokeMgr) {
    let _ = unsafe { keystroke.UnpreserveKey(&GUID_SWITCH_MODE, &switch_mode_key()) };
}

fn preserved_key(combo: KeyCombo) -> TF_PRESERVEDKEY {
    let m = combo.modifiers;
    let mut modifiers = 0;
    if m.control {
        modifiers |= TF_MOD_CONTROL;
    }
    if m.option {
        modifiers |= TF_MOD_ALT;
    }
    if m.shift {
        modifiers |= TF_MOD_SHIFT;
    }
    if m.command {
        modifiers |= TF_MOD_LWIN;
    }
    TF_PRESERVEDKEY {
        uVKey: virtual_key(combo),
        uModifiers: modifiers,
    }
}

pub(crate) fn register(
    keystroke: &ITfKeystrokeMgr,
    tid: u32,
    guid: &GUID,
    combo: KeyCombo,
    description: &str,
) -> Result<()> {
    let key = preserved_key(combo);
    let description: Vec<u16> = description.encode_utf16().collect();
    unsafe { keystroke.PreserveKey(tid, guid, &key, &description) }
}

pub(crate) fn unregister(keystroke: &ITfKeystrokeMgr, guid: &GUID, combo: KeyCombo) {
    let key = preserved_key(combo);
    let _ = unsafe { keystroke.UnpreserveKey(guid, &key) };
}

/// 保留键命中时喂给 Server 的按键：Router 按主键 + 物理修饰键与配置比对。
pub(crate) fn key_event(combo: KeyCombo, english_mode: bool) -> KeyEvent {
    let m = combo.modifiers;
    KeyEvent::new(
        virtual_key(combo),
        combo.char_key(),
        KeyModifiers {
            ctrl: m.control,
            shift: m.shift,
            alt: m.option,
            win: m.command,
            caps: false,
            english_mode,
            vietnamese_mode: false,
        },
    )
}

pub(crate) fn register_punctuation(
    keystroke: &ITfKeystrokeMgr,
    tid: u32,
    combo: KeyCombo,
) -> Result<()> {
    let description: Vec<u16> = "切换全半角标点（青简）".encode_utf16().collect();
    unsafe { keystroke.PreserveKey(tid, &GUID_PUNCTUATION, &preserved_key(combo), &description) }
}

pub(crate) fn unregister_punctuation(keystroke: &ITfKeystrokeMgr, combo: KeyCombo) {
    let _ = unsafe { keystroke.UnpreserveKey(&GUID_PUNCTUATION, &preserved_key(combo)) };
}

fn virtual_key(combo: KeyCombo) -> u32 {
    match combo.key {
        HotkeyKey::Char('.') => u32::from(VK_OEM_PERIOD.0),
        HotkeyKey::Char(key) => key.to_ascii_uppercase() as u32,
        HotkeyKey::Function(number) => 0x6F + u32::from(number),
    }
}

#[cfg(test)]
mod tests {
    use super::preserved_key;
    use windows::Win32::UI::Input::KeyboardAndMouse::VK_OEM_PERIOD;
    use windows::Win32::UI::TextServices::{TF_MOD_CONTROL, TF_MOD_SHIFT};

    #[test]
    fn punctuation_combo_uses_period_virtual_key_instead_of_delete() {
        // '.' 的 ASCII 码是 0x2E（VK_DELETE），不能拿来登记句号保留键。
        let key = preserved_key("ctrl+shift+.".parse().unwrap());
        assert_eq!(key.uVKey, u32::from(VK_OEM_PERIOD.0));
        assert_eq!(key.uModifiers, TF_MOD_CONTROL | TF_MOD_SHIFT);
        assert_eq!(preserved_key("ctrl+t".parse().unwrap()).uVKey, b'T' as u32);
        let f11 = preserved_key("ctrl+f11".parse().unwrap());
        assert_eq!(f11.uVKey, 0x7A);
        assert_eq!(f11.uModifiers, TF_MOD_CONTROL);
        let f12 = preserved_key("f12".parse().unwrap());
        assert_eq!(f12.uVKey, 0x7B);
        assert_eq!(f12.uModifiers, 0);
    }

    #[test]
    fn lightweight_shortcut_parser_reads_only_shortcut_section() {
        use super::{KeyCombo, parse_shortcut_combos};
        let toml = r#"
[general]
translate_selection = "ctrl+a"
[shortcut]
# 注释里的 translate_selection = "ctrl+b"
translate_selection = "ctrl+shift+t" # 行尾注释
translate_panel = 'ctrl+alt+p'
[predict]
translate_panel = "ctrl+z"
"#;
        let (sel, panel) = parse_shortcut_combos(toml);
        assert_eq!(sel, "ctrl+shift+t".parse::<KeyCombo>().unwrap());
        assert_eq!(panel, "ctrl+alt+p".parse::<KeyCombo>().unwrap());
        assert_eq!(
            parse_shortcut_combos("[shortcut]\ntranslate_selection = \"invalid\"\n"),
            (
                KeyCombo::TRANSLATE_DEFAULT,
                KeyCombo::TRANSLATE_PANEL_DEFAULT
            )
        );
    }

    #[test]
    fn lightweight_shortcut_parser_handles_bom_multiline_and_escapes() {
        use super::{KeyCombo, parse_shortcut_combos};
        let bom_toml = "\u{FEFF}[shortcut]\ntranslate_selection = \"ctrl+alt+\\\\\" # backslash\ntranslate_panel = \"ctrl+alt+\\\"\"\n";
        let (sel, panel) = parse_shortcut_combos(bom_toml);
        assert_eq!(sel, "ctrl+alt+\\".parse::<KeyCombo>().unwrap());
        assert_eq!(panel, "ctrl+alt+\"".parse::<KeyCombo>().unwrap());

        let multiline_toml = concat!(
            "[[custom_phrases]]\n",
            "code = \"m1\"\n",
            "text = \"\"\"\n",
            "[shortcut]\n",
            "translate_selection = \"ctrl+a\"\n",
            "\"\"\"\n",
            "[[custom_phrases]]\n",
            "code = \"m2\"\n",
            "text = '''\n",
            "[shortcut]\n",
            "translate_panel = 'ctrl+b'\n",
            "'''\n",
            "translate_selection = \"ctrl+c\"\n",
            "[shortcut]\n",
            "translate_selection = 'ctrl+alt+\\'\n",
            "translate_panel = 'ctrl+alt+\\\\'\n",
        );
        let (sel, panel) = parse_shortcut_combos(multiline_toml);
        assert_eq!(sel, "ctrl+alt+\\".parse::<KeyCombo>().unwrap());
        assert_eq!(panel, KeyCombo::TRANSLATE_PANEL_DEFAULT);
    }
}
