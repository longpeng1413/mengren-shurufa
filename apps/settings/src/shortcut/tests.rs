//! 设置页快捷键录制与显示格式单元测试。

use super::*;
use bamboo_slip::Modifiers as Held;

fn press(key: &str, held: Held) -> KeyPress {
    KeyPress::new(KeyCode::Character(key.to_owned()), held)
}

fn press_fn(number: u8, held: Held) -> KeyPress {
    KeyPress::new(KeyCode::Function(number), held)
}

fn alt() -> Held {
    Held {
        alt: true,
        ..Held::default()
    }
}

#[test]
fn modifier_sets_must_be_held_and_distinct() {
    let config = Config::default();
    let (first, _) = config.shortcut.translation_keys();
    assert!(
        Shortcut::Translation
            .accept(&press("1", Held::default()), &config)
            .is_err()
    );
    // 第二组译词键不能跟第一组一样
    let same = Held {
        alt: first.option,
        shift: first.shift,
        control: first.control,
        logo: first.command,
        ..Held::default()
    };
    bamboo_slip_i18n::pin_locale("zh-Hans");
    let clash = Shortcut::TranslationSecond.accept(&press("1", same), &config);
    assert_eq!(clash, Err("跟「上屏第一个译词」重复了".to_owned()));
    // 自己跟自己不算撞
    assert_eq!(
        Shortcut::Translation.accept(&press("1", same), &config),
        Ok(first.key())
    );
}

#[test]
fn translate_selection_needs_a_letter_and_aux_key_a_symbol() {
    let config = Config::default();
    assert_eq!(
        Shortcut::TranslateSelection.accept(&press("T", alt()), &config),
        Ok("option+t".to_owned())
    );
    assert!(
        Shortcut::TranslateSelection
            .accept(&press("t", Held::default()), &config)
            .is_err()
    );
    assert_eq!(
        Shortcut::AuxCodeKey.accept(&press("/", Held::default()), &config),
        Ok("/".to_owned())
    );
    assert!(
        Shortcut::AuxCodeKey
            .accept(&press("a", Held::default()), &config)
            .is_err()
    );
    assert!(
        Shortcut::AuxCodeKey
            .accept(&press("[", Held::default()), &config)
            .is_err()
    );
    assert!(
        Shortcut::AuxCodeKey
            .accept(&press(";", alt()), &config)
            .is_err()
    );
}

#[test]
fn commit_keys_take_space_enter_or_symbols_and_must_not_clash() {
    bamboo_slip_i18n::pin_locale("zh-Hans");
    let config = Config::default();
    let shift = Held {
        shift: true,
        ..Held::default()
    };
    let enter = |held| KeyPress::new(KeyCode::Enter, held);
    assert_eq!(
        Shortcut::CommitRaw.accept(&enter(shift), &config),
        Ok("shift+enter".to_owned())
    );
    // 回车已经是「上屏敲的字母」，先得把它挪走
    assert_eq!(
        Shortcut::CommitCandidate.accept(&enter(Held::default()), &config),
        Err("跟「上屏敲的字母」重复了".to_owned())
    );
    assert_eq!(
        Shortcut::CommitCandidate.accept(&press(";", Held::default()), &config),
        Err("「;」已经是辅码触发键".to_owned())
    );
    assert_eq!(
        Shortcut::CommitCandidate.accept(&press("/", Held::default()), &config),
        Ok("/".to_owned())
    );
    for bad in [
        press("a", Held::default()),
        press("1", Held::default()),
        press("[", Held::default()),
        KeyPress::new(KeyCode::Tab, Held::default()),
        KeyPress::new(KeyCode::Space, alt()),
    ] {
        assert!(
            Shortcut::CommitCandidate.accept(&bad, &config).is_err(),
            "{bad:?}"
        );
    }
    let mut moved = Config::default();
    moved.shortcut.commit_candidate = CommitKey::Symbol('/');
    assert!(
        Shortcut::AuxCodeKey
            .accept(&press("/", Held::default()), &moved)
            .is_err()
    );
}

#[test]
fn global_hotkeys_accept_bare_function_keys_and_single_modifier_combos() {
    bamboo_slip_i18n::pin_locale("zh-Hans");
    let config = Config::default();
    let ctrl = Held {
        control: true,
        ..Held::default()
    };
    let ctrl_alt = Held {
        control: true,
        alt: true,
        ..Held::default()
    };
    // 裸功能键 F11 / F12 全部全局快捷键直接放行
    for shortcut in [
        Shortcut::Clipboard,
        Shortcut::PrivateInput,
        Shortcut::PrivateSend,
        Shortcut::Voice,
        Shortcut::Translator,
    ] {
        assert_eq!(
            shortcut.accept(&press_fn(11, Held::default()), &config),
            Ok("f11".to_owned()),
            "{shortcut:?}"
        );
        assert_eq!(
            shortcut.accept(&press_fn(12, Held::default()), &config),
            Ok("f12".to_owned()),
            "{shortcut:?}"
        );
        assert_eq!(
            shortcut.accept(&press_fn(11, ctrl), &config),
            Ok("control+f11".to_owned()),
            "{shortcut:?}"
        );
    }
    // 单修饰键 + 字母/数字/符号放行；裸字母仍拒绝防锁死打字
    assert_eq!(
        Shortcut::PrivateSend.accept(&press("p", alt()), &config),
        Ok("option+p".to_owned())
    );
    assert_eq!(
        Shortcut::Clipboard.accept(&press("v", ctrl), &config),
        Ok("control+v".to_owned())
    );
    assert_eq!(
        Shortcut::Clipboard.accept(&press("K", ctrl_alt), &config),
        Ok("control+option+k".to_owned())
    );
    assert!(
        Shortcut::Clipboard
            .accept(&press("a", Held::default()), &config)
            .is_err()
    );
    assert!(
        Shortcut::PrivateSend
            .accept(&press("v", Held::default()), &config)
            .is_err()
    );
    assert_eq!(
        Shortcut::Clipboard.accept(&press("j", ctrl_alt), &config),
        Err(format!("跟「{}」重复了", Shortcut::Predict.title()))
    );
    // 裸 F12 在 Windows 上通过低级钩子捕获，不误报系统占用
    assert!(!Shortcut::PrivateSend.taken("f12", &config));
}

#[test]
fn combo_labels_omit_separator_for_bare_function_keys() {
    let f11: KeyCombo = "f11".parse().unwrap();
    let f12: KeyCombo = "f12".parse().unwrap();
    let ctrl_f11: KeyCombo = "control+f11".parse().unwrap();
    let alt_p: KeyCombo = "alt+p".parse().unwrap();
    assert_eq!(combo_label(f11), "F11");
    assert_eq!(combo_label(f12), "F12");
    if cfg!(target_os = "macos") {
        assert_eq!(combo_label(ctrl_f11), "⌃F11");
        assert_eq!(combo_label(alt_p), "⌥P");
    } else {
        assert_eq!(combo_label(ctrl_f11), "Ctrl + F11");
        assert_eq!(combo_label(alt_p), "Alt + P");
    }
}

#[test]
fn function_key_and_reverse_private_shortcut_conflicts_report_exact_title() {
    bamboo_slip_i18n::pin_locale("zh-Hans");
    let mut config = Config::default();
    config.shortcut.private_input = "f11".parse().unwrap();
    config.shortcut.private_send = "option+p".parse().unwrap();

    // 私密发送不能与私密输入撞 F11
    assert_eq!(
        Shortcut::PrivateSend.accept(&press_fn(11, Held::default()), &config),
        Err(format!("跟「{}」重复了", Shortcut::PrivateInput.title()))
    );
    // 剪贴板与私密输入允许共用 F11
    assert_eq!(
        Shortcut::Clipboard.accept(&press_fn(11, Held::default()), &config),
        Ok("f11".to_owned())
    );
    // 反向查重：按需 AI 联想撞到私密发送（Alt+P）时，必须报「私密发送快捷键」而不是「呼出剪贴板」
    if Feature::Clipboard.here() {
        assert_eq!(
            Shortcut::Predict.accept(&press("p", alt()), &config),
            Err(format!("跟「{}」重复了", Shortcut::PrivateSend.title()))
        );
    }
}

#[test]
fn prompts_match_each_shortcut_validation_rules() {
    bamboo_slip_i18n::pin_locale("zh-Hans");
    for combo_only in [
        Shortcut::TranslateSelection,
        Shortcut::Predict,
        Shortcut::TranslatePanel,
    ] {
        assert_eq!(combo_only.prompt(), tr("shortcut.prompt_combo"));
    }
    for global in [
        Shortcut::Clipboard,
        Shortcut::PrivateInput,
        Shortcut::PrivateSend,
        Shortcut::Voice,
        Shortcut::Translator,
    ] {
        assert_eq!(global.prompt(), tr("shortcut.prompt_global"));
    }
}

#[test]
fn prediction_recorder_accepts_modified_letters_and_period() {
    let config = Config::default();
    assert_eq!(Shortcut::Predict.config_key(), ("shortcut", "predict"));
    assert_eq!(
        Shortcut::Predict.accept(&press("J", alt()), &config),
        Ok("option+j".to_owned())
    );
    assert_eq!(
        Shortcut::Predict.accept(&press(".", alt()), &config),
        Ok("option+.".to_owned())
    );
    assert!(
        Shortcut::Predict
            .accept(&press("j", Held::default()), &config)
            .is_err()
    );
}

#[test]
fn private_shortcuts_record_symbols_and_detect_physical_key_conflicts() {
    let mut config = Config::default();
    let held = Held {
        control: true,
        shift: true,
        ..Held::default()
    };
    let value = Shortcut::PrivateInput
        .accept(&press("?", held), &config)
        .unwrap();
    let combo = value.parse::<KeyCombo>().unwrap();
    assert_eq!(combo.key, HotkeyKey::Char('?'));
    config.shortcut.private_input = combo;
    assert!(
        Shortcut::PrivateSend
            .accept(&press("?", held), &config)
            .is_err()
    );
    #[cfg(windows)]
    {
        assert!(
            Shortcut::PrivateSend
                .accept(&press("/", held), &config)
                .is_err()
        );
        assert_eq!(
            Shortcut::PrivateInput
                .accept(&press("/", held), &config)
                .unwrap(),
            value
        );
    }
    for symbol in [";", "[", "+", "-", "="] {
        let value = Shortcut::PrivateSend
            .accept(&press(symbol, held), &config)
            .unwrap();
        assert!(value.parse::<KeyCombo>().is_ok());
    }
    assert_eq!(
        Shortcut::PrivateSend.config_key(),
        ("shortcut", "private_send")
    );
}
