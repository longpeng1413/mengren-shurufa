//! 设置页快捷键录制与显示格式单元测试。

use super::*;
use bamboo_slip::Modifiers as Held;

fn press(key: &str, held: Held) -> KeyPress {
    KeyPress::new(KeyCode::Character(key.to_owned()), held)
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
fn clipboard_hotkey_needs_two_modifiers_and_must_not_clash() {
    bamboo_slip_i18n::pin_locale("zh-Hans");
    let config = Config::default();
    let ctrl_alt = Held {
        control: true,
        alt: true,
        ..Held::default()
    };
    assert_eq!(
        Shortcut::Clipboard.accept(&press("K", ctrl_alt), &config),
        Ok("control+option+k".to_owned())
    );
    for held in [
        Held::default(),
        Held {
            control: true,
            ..Held::default()
        },
        Held {
            shift: true,
            ..Held::default()
        },
    ] {
        assert!(
            Shortcut::Clipboard
                .accept(&press("v", held), &config)
                .is_err()
        );
    }
    assert_eq!(
        Shortcut::Clipboard.accept(&press("j", ctrl_alt), &config),
        Err(format!("跟「{}」重复了", Shortcut::Predict.title()))
    );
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
    assert_eq!(combo.key, '?');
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
