//! TSF 击键拦截与放行策略单元测试。

use qingjian_ipc::protocol::{EditSignalKind, KeyEvent, KeyModifiers};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_BACK, VK_DELETE, VK_PACKET};

use super::{
    digit_passthrough_native, eats_key, eats_without_server, edit_signal_kind, is_shift_vk,
    passthrough_digit_to_app,
};
use crate::com::key::event::to_key_event;
use crate::com::service::next::Next;

/// 中文模式（`caps` / `english_mode` 都灭）。
const CHINESE: (bool, bool) = (false, false);

fn key(vk: u32, caps: bool, english_mode: bool) -> qingjian_ipc::protocol::KeyEvent {
    let mut event = to_key_event(vk, english_mode);
    event.modifiers.caps = caps;
    event.modifiers.english_mode = english_mode;
    event
}

fn with_modifiers(vk: u32, character: char, modifiers: KeyModifiers) -> KeyEvent {
    let mut event = KeyEvent::new(vk, Some(character), modifiers);
    event.modifiers = modifiers;
    event
}

#[test]
fn shifted_letters_without_composition_go_to_the_app() {
    // 中文模式、没在组句：Shift 敲的大写缺省**归应用**（原样打出来）
    let shifted = KeyModifiers {
        shift: true,
        ..KeyModifiers::default()
    };
    assert!(!eats_key(
        &with_modifiers(0x41, 'A', shifted),
        false,
        false,
        false,
        true
    ));
    // `[general] shift_letter = "compose"`：没在组句也吃，送去起一段组句（⇧C 接 pan 出 C盘）
    assert!(eats_key(
        &with_modifiers(0x41, 'A', shifted),
        false,
        false,
        true,
        true
    ));
    // 组句一开始，后面的 Shift 字母就被 `composing` 兜住，一律吃
    assert!(eats_key(
        &with_modifiers(0x41, 'A', shifted),
        true,
        false,
        false,
        true
    ));
    // 双拼下 Shift + V / U / I 是表达式 / 问字入口：没在组句也吃
    assert!(eats_key(
        &with_modifiers(0x56, 'V', shifted),
        false,
        false,
        false,
        true
    ));
    // 不带 Shift 的字母本来就吃
    assert!(eats_key(
        &with_modifiers(0x41, 'a', KeyModifiers::default()),
        false,
        false,
        false,
        true
    ));
    // Caps 亮着（直通大写）没在组句：归应用，组句中照吃（先把敲的拼音原样上屏）
    let caps = KeyModifiers {
        caps: true,
        ..KeyModifiers::default()
    };
    assert!(!eats_key(
        &with_modifiers(0x41, 'A', caps),
        false,
        false,
        false,
        true
    ));
    assert!(eats_key(
        &with_modifiers(0x41, 'A', caps),
        true,
        false,
        false,
        true
    ));
    // 带 Ctrl 的组合键归应用，翻译评审中一律吃
    let ctrl_c = KeyModifiers {
        ctrl: true,
        ..KeyModifiers::default()
    };
    assert!(!eats_key(
        &with_modifiers(0x43, 'c', ctrl_c),
        false,
        false,
        false,
        true
    ));
    assert!(eats_key(
        &with_modifiers(0x43, 'c', ctrl_c),
        false,
        true,
        false,
        true
    ));
}

#[test]
fn english_letters_go_to_the_app_without_english_candidates() {
    let english = KeyModifiers {
        english_mode: true,
        ..KeyModifiers::default()
    };
    let h = with_modifiers(0x48, 'h', english);
    // 不给英文候选（Photoshop 画布上的 H 是抓手工具）：没在组句归应用
    assert!(!eats_key(&h, false, false, false, false));
    // 给英文候选：送去组英文词
    assert!(eats_key(&h, false, false, false, true));
    // 组句中照吃
    assert!(eats_key(&h, true, false, false, false));
}

#[test]
fn letters_are_eaten_only_in_chinese_mode_within_grace() {
    let (caps, english) = CHINESE;
    assert!(eats_without_server(&key(0x41, caps, english), true)); // A
    assert!(!eats_without_server(&key(0x41, true, english), true)); // Caps 亮着是直通英文
    assert!(!eats_without_server(&key(0x41, caps, true), true)); // 英文模式
}

/// 宽限一过（或起不出 Server），连拼音字母也放行：死键盘比漏字母难看。
#[test]
fn nothing_is_eaten_once_the_launch_grace_expires() {
    let (caps, english) = CHINESE;
    assert!(!eats_without_server(&key(0x41, caps, english), false));
    assert!(!eats_without_server(&key(0x41, false, true), false));
    assert!(!eats_without_server(&key(0xBD, caps, english), false));
}

#[test]
fn punctuation_digits_and_command_keys_go_to_the_app() {
    let (caps, english) = CHINESE;
    // `-`（0xBD）、数字 2、`@`：中文模式会话外都是原样交给应用的键
    assert!(!eats_without_server(&key(0xBD, caps, english), true));
    assert!(!eats_without_server(&key(0x32, caps, english), true));
    assert!(!eats_without_server(&key(0x32, true, english), true));
    // Ctrl+C 这类组合键一律归应用
    let mut combo = key(0x43, caps, english);
    combo.modifiers = KeyModifiers {
        ctrl: true,
        ..combo.modifiers
    };
    assert!(!eats_without_server(&combo, true));
}

#[test]
fn passthrough_digits_go_to_the_app_not_ime_insert() {
    // 无待上屏前缀的数字：真正放行（绿联 IS_NUMERIC_PASSWORD 等光标不跟 InsertText 的场景）
    assert!(passthrough_digit_to_app('3', None));
    assert!(passthrough_digit_to_app('0', Some("")));
    assert!(digit_passthrough_native(&Next::Document {
        consumed: false,
        commit: None,
        preedit: String::new(),
    }));
    assert!(digit_passthrough_native(&Next::Abort {
        was_composing: false,
    }));
    // `-` `=` 等非数字仍由壳插入；有前缀 / 已 Consumed 时不能 Test 放行
    assert!(!passthrough_digit_to_app('-', None));
    assert!(!passthrough_digit_to_app('3', Some("hello")));
    assert!(!digit_passthrough_native(&Next::Document {
        consumed: true,
        commit: None,
        preedit: String::new(),
    }));
    assert!(!digit_passthrough_native(&Next::Document {
        consumed: false,
        commit: Some("hi".into()),
        preedit: String::new(),
    }));
}

#[test]
fn a_key_only_inherits_confirmed_privacy() {
    assert!(!super::key_privacy(None));
    assert!(!super::key_privacy(Some(false)));
    assert!(super::key_privacy(Some(true)));
}

#[test]
fn vk_packet_is_not_treated_as_shift() {
    assert!(is_shift_vk(0x10));
    assert!(is_shift_vk(0xA0));
    assert!(is_shift_vk(0xA1));
    assert!(!is_shift_vk(u32::from(VK_PACKET.0)));
    assert!(!is_shift_vk(0x41));
}

#[test]
fn edit_signal_kind_maps_backspace_and_delete_only() {
    assert_eq!(
        edit_signal_kind(u32::from(VK_BACK.0)),
        Some(EditSignalKind::Backspace)
    );
    assert_eq!(
        edit_signal_kind(u32::from(VK_DELETE.0)),
        Some(EditSignalKind::Delete)
    );
    assert_eq!(edit_signal_kind(0x41), None);
}

#[test]
fn abort_fallback_inserts_punctuation_and_english_but_never_chinese_pinyin_or_digits() {
    let chinese_letter = key(0x59, false, false);
    assert_eq!(
        super::abort_fallback_char(&chinese_letter, Some('y'), true),
        None
    );

    let english_letter = key(0x59, false, true);
    assert_eq!(
        super::abort_fallback_char(&english_letter, Some('y'), true),
        Some('y')
    );

    let caps_letter = key(0x59, true, false);
    assert_eq!(
        super::abort_fallback_char(&caps_letter, Some('Y'), true),
        Some('Y')
    );

    let punct = key(0xBD, false, false);
    assert_eq!(
        super::abort_fallback_char(&punct, Some('-'), true),
        Some('-')
    );

    let digit = key(0x32, false, false);
    assert_eq!(super::abort_fallback_char(&digit, Some('2'), true), None);

    assert_eq!(super::abort_fallback_char(&punct, Some('-'), false), None);
}

#[test]
fn abort_action_consumes_when_composing_even_without_inline_composition() {
    use super::{AbortAction, abort_action};

    let enter = key(0x0D, false, false);
    assert_eq!(
        abort_action(true, true, &enter, None, true),
        AbortAction::ClearAndConsume { clear_inline: true },
        "inline composition abort must clear preedit and consume Enter instead of submitting chat"
    );

    let minus = key(0xBD, false, false);
    assert_eq!(
        abort_action(true, false, &minus, Some('-'), true),
        AbortAction::ClearAndConsume {
            clear_inline: false,
        }
    );

    assert_eq!(
        abort_action(false, false, &minus, Some('-'), true),
        AbortAction::InsertFallback('-')
    );
    let chinese_y = key(0x59, false, false);
    assert_eq!(
        abort_action(false, false, &chinese_y, Some('y'), true),
        AbortAction::PassThrough
    );
}

#[test]
fn test_key_down_passthrough_during_disconnected_backoff_prevents_chromium_dead_keyboard() {
    use super::{KeyDownTestState, test_key_down_eat};

    let chinese_a = key(0x41, false, false);
    let punct_minus = key(0xBD, false, false);
    let base = KeyDownTestState {
        wants_eat: true,
        connected: false,
        can_attempt_reconnect: false,
        composing: false,
        translating: false,
        grace_active: false,
    };

    assert!(!test_key_down_eat(base, &chinese_a));
    assert!(!test_key_down_eat(base, &punct_minus));

    let in_grace = KeyDownTestState {
        grace_active: true,
        ..base
    };
    assert!(test_key_down_eat(in_grace, &chinese_a));
    assert!(!test_key_down_eat(in_grace, &punct_minus));

    assert!(test_key_down_eat(
        KeyDownTestState {
            can_attempt_reconnect: true,
            ..base
        },
        &chinese_a
    ));
    assert!(test_key_down_eat(
        KeyDownTestState {
            connected: true,
            ..base
        },
        &chinese_a
    ));
    assert!(!test_key_down_eat(
        KeyDownTestState {
            wants_eat: false,
            connected: true,
            can_attempt_reconnect: true,
            ..base
        },
        &chinese_a
    ));
}
