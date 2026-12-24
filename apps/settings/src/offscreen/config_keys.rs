//! 测试：设置程序能写的每个键，输入法的 `Config` 都读得到、值对得上。
//!
//! 离屏建每一页（窗口开得够高，不用滚），逐个点控件、点开每个下拉菜单逐项点，只放行改配置的消息交给 `update`
//! （打开文件、导出日志、清空输入日志、移除词库、联网、短语这些碰真数据的一律不放）；每点一下比对配置文件前后，
//! 变了的键用 `Config` 读回来再序列化，键名不认或值被改写就算错。配置是临时目录里的一份，不碰真配置。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use bamboo_slip::{
    App, Edit, Event, FontLibrary, Interaction, KeyCode, KeyPress, Modifiers, TextInput,
    TextPainter, Ui,
};
use qingjian_platform::{Config, KeyCombo};

use crate::message::{FieldId, Message, Popup};
use crate::page_id::PageId;
use crate::settings::Settings;
use crate::shortcut::Shortcut;
use crate::view;

const SIZE: (u32, u32) = (1640, 8000);

struct Harness {
    settings: Settings,

    interaction: Interaction<Message>,

    text: TextPainter,

    path: PathBuf,

    /// 不对的键与原因。
    problems: BTreeMap<String, String>,

    /// 写过、核对过的键。
    checked: BTreeMap<String, ()>,
}

impl Harness {
    fn frame(&mut self) {
        let mut ui = Ui::new(&self.interaction);
        let root = view::view(&mut ui, &self.settings, 2.0, SIZE).unwrap();
        ui.attach_overlays(root).unwrap();
        let (mut scene, elements) = ui.finish();
        scene.layout(root, &mut self.text).unwrap();
        self.interaction.attach(&scene, root, elements).unwrap();
    }

    /// 点一下，返回产出的消息（不处理）。
    fn click(&mut self, key: bamboo_slip::Key) -> Vec<Message> {
        let Some((x, y, width, height)) = self.interaction.rect(key) else {
            return Vec::new();
        };
        self.interaction.handle(&Event::PointerMoved {
            x: x + width / 2.0,
            y: y + height / 2.0,
        });
        self.interaction.handle(&Event::PointerDown);
        self.interaction.handle(&Event::PointerUp).messages
    }

    /// 只放行改配置的消息；每条都比对配置前后、核对变了的键。
    fn apply(&mut self, messages: Vec<Message>) {
        for message in messages {
            let writes = matches!(
                message,
                Message::Set(..)
                    | Message::SetList(..)
                    | Message::Size(..)
                    | Message::ResetSizes
                    | Message::ModeKey(..)
                    | Message::Recorded(..)
                    | Message::ResetShortcuts
                    | Message::Edit(..)
                    | Message::Commit(..)
                    | Message::OpenMenu(..)
                    | Message::CloseMenu
            );
            if !writes {
                continue;
            }
            let before = read(&self.path);
            self.settings.update(message);
            let after = read(&self.path);
            self.verify(&before, &after);
        }
    }

    fn verify(&mut self, before: &toml::Table, after: &toml::Table) {
        let loaded = Config::load(&self.path).map(|config| toml::Table::try_from(&config));
        let loaded = match loaded {
            Ok(Ok(table)) => table,
            Ok(Err(error)) => panic!("Config 序列化失败：{error}"),
            Err(error) => {
                self.problems
                    .insert("（整份）".to_owned(), format!("输入法读不了：{error}"));
                return;
            }
        };
        for (section, keys) in after {
            let Some(keys) = keys.as_table() else {
                continue;
            };
            for (key, value) in keys {
                let old = before.get(section).and_then(|table| table.get(key));
                if old == Some(value) {
                    continue;
                }
                let name = format!("[{section}] {key}");
                let read_back = loaded.get(section).and_then(|table| table.get(key));
                match read_back {
                    None => {
                        self.problems
                            .insert(name, "写进了配置，输入法的 Config 里没有这个键".to_owned());
                    }
                    Some(read_back) if !same(read_back, value) => {
                        self.problems
                            .insert(name, format!("写的是 {value}，输入法读成 {read_back}"));
                    }
                    Some(_) => {
                        self.checked.insert(name, ());
                    }
                }
            }
        }
    }

    fn sweep_page(&mut self, page: PageId) {
        self.settings.page = page;
        self.settings.menu = None;
        self.frame();
        let keys: Vec<_> = self.interaction.keys().collect();
        for key in &keys {
            self.frame();
            let messages = self.click(*key);
            self.apply(messages);
            if let Some(popup) = self.settings.menu {
                self.sweep_menu(popup, &keys);
            }
        }
    }

    /// 菜单开着时多出来的元素就是菜单项：每项重新打开菜单再点。
    fn sweep_menu(&mut self, popup: Popup, page_keys: &[bamboo_slip::Key]) {
        self.frame();
        let items: Vec<_> = self
            .interaction
            .keys()
            .filter(|key| !page_keys.contains(key))
            .collect();
        for item in items {
            self.settings.menu = Some(popup);
            self.frame();
            let messages = self.click(item);
            self.apply(messages);
        }
        self.settings.menu = None;
    }
}

fn read(path: &Path) -> toml::Table {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or_default()
}

/// 整数与同值的浮点数算一样（`Config` 里是 f32 的键，文件里可能写成整数）；修饰键与组合键按解析结果比，
/// Windows 的写法（ctrl / alt / win）读回来是等价的 control / option / command。
fn same(a: &toml::Value, b: &toml::Value) -> bool {
    match (a, b) {
        (toml::Value::String(x), toml::Value::String(y)) if x != y => {
            matches!((x.parse::<qingjian_platform::Modifiers>(), y.parse::<qingjian_platform::Modifiers>()), (Ok(p), Ok(q)) if p == q)
                || matches!((x.parse::<KeyCombo>(), y.parse::<KeyCombo>()), (Ok(p), Ok(q)) if p == q)
        }
        (toml::Value::Integer(i), toml::Value::Float(f))
        | (toml::Value::Float(f), toml::Value::Integer(i)) => (*i as f64 - f).abs() < 1e-6,
        (toml::Value::Float(x), toml::Value::Float(y)) => (x - y).abs() < 1e-4,
        _ => a == b,
    }
}

#[test]
fn every_key_the_settings_app_writes_is_read_by_the_ime() {
    let dir = std::env::temp_dir().join(format!("qingjian-settings-keys-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    let _ = std::fs::remove_file(&path);
    let mut settings = Settings::load(path.clone());
    let mut text = TextPainter::new(FontLibrary::system("zh-CN").unwrap());
    settings.setup(&mut text);
    let mut harness = Harness {
        settings,
        interaction: Interaction::new(),
        text,
        path,
        problems: BTreeMap::new(),
        checked: BTreeMap::new(),
    };
    // 点两轮：第一轮打开的开关会让依赖它的控件可用，第二轮把它们也点到
    for _ in 0..2 {
        for page in PageId::ALL {
            harness.sweep_page(page);
        }
    }
    // 输入框与录键不是点出来的：直接发编辑与按键
    for (id, text) in [
        (FieldId::BaseUrl, "https://example.com/v1"),
        (FieldId::Model, "test-model"),
        (FieldId::ApiKey, "sk-test"),
        (FieldId::VoiceGeminiModel, "gemini-3.8-flash"),
        (
            FieldId::VoiceGeminiBaseUrl,
            "https://proxy.example.com/gemini",
        ),
    ] {
        harness.apply(vec![
            Message::Edit(id, Edit::Text(TextInput::Insert(text.to_owned()))),
            Message::Commit(id),
        ]);
    }
    let presses = [
        KeyPress::new(
            KeyCode::Character("j".to_owned()),
            Modifiers {
                command: true,
                shift: true,
                ..Modifiers::default()
            },
        ),
        KeyPress::new(KeyCode::Character(";".to_owned()), Modifiers::default()),
    ];
    for shortcut in Shortcut::ALL {
        for press in &presses {
            harness.apply(vec![Message::Recorded(shortcut, press.clone())]);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        harness.problems.is_empty(),
        "这些键输入法读不到或读错：{:#?}",
        harness.problems
    );
    // 至少要真点到过各页的主要控件，免得点不中时测试空过
    assert!(
        harness.checked.len() >= 40,
        "只核对到 {} 个键：{:#?}",
        harness.checked.len(),
        harness.checked.keys()
    );
}

/// 剪贴板进程不依赖 `Config`，自己读这几个键：缺省值与写法两边要一致。
#[cfg(windows)]
#[test]
fn clipboard_process_reads_the_same_keys() {
    use qingjian_clipboard::{ClipSettings, Edge, Hotkey, HotkeyKey as ClipHotkeyKey};

    let mut config = Config::default();
    let text = toml::to_string(&config).unwrap();
    assert_eq!(ClipSettings::parse(&text), Some(ClipSettings::default()));
    config.clipboard.enabled = true;
    config.clipboard.paused = true;
    config.clipboard.sync_enabled = true;
    config.clipboard.file_enabled = true;
    config.clipboard.sync_neon = false;
    config.clipboard.device_name = "坚强的高松灯".to_owned();
    config.clipboard.history_limit = 500;
    config.clipboard.edge = qingjian_platform::ClipboardEdge::Right;
    config.clipboard.excluded_apps = vec!["Secret".to_owned()];
    config.shortcut.clipboard = "control+shift+k".parse().unwrap();
    let settings = ClipSettings::parse(&toml::to_string(&config).unwrap()).unwrap();
    assert_eq!(
        settings,
        ClipSettings {
            enabled: true,
            edge: Edge::Right,
            hotkey: Hotkey {
                control: true,
                shift: true,
                alt: false,
                win: false,
                key: ClipHotkeyKey::Char('k'),
            },
            history_limit: 500,
            paused: true,
            sync_enabled: true,
            relay_enabled: false,
            relay_url: String::new(),
            relay_revision: String::new(),
            private_hotkey: Hotkey::DEFAULT,
            file_enabled: true,
            private_receive: true,
            private_auto_fill: false,
            private_compat_paste: false,
            private_send_mode: "auto".into(),
            private_send_hotkey: Hotkey {
                shift: true,
                ..Hotkey::DEFAULT
            },
            sync_neon: false,
            device_name: "坚强的高松灯".to_owned(),
            excluded_apps: vec!["Secret".to_owned()],
            language: config.general.ui_language.clone(),
        }
    );

    // 裸功能键与单修饰键组合在 Config 与 ClipSettings 之间字节级往返一致
    config.shortcut.clipboard = "f11".parse().unwrap();
    config.shortcut.private_input = "f12".parse().unwrap();
    config.shortcut.private_send = "alt+p".parse().unwrap();
    let serialized = toml::to_string(&config).unwrap();
    let roundtrip = ClipSettings::parse(&serialized).unwrap();
    assert_eq!(
        roundtrip.hotkey.key_string(),
        config.shortcut.clipboard.key_string()
    );
    assert_eq!(
        roundtrip.private_hotkey.key_string(),
        config.shortcut.private_input.key_string()
    );
    assert_eq!(
        roundtrip.private_send_hotkey.key_string(),
        config.shortcut.private_send.key_string()
    );
    assert_eq!(roundtrip.hotkey.key, ClipHotkeyKey::Function(11));
    assert!(!roundtrip.hotkey.has_modifiers());
    assert_eq!(roundtrip.private_hotkey.key, ClipHotkeyKey::Function(12));
    assert!(!roundtrip.private_hotkey.has_modifiers());
    assert_eq!(roundtrip.private_send_hotkey.key, ClipHotkeyKey::Char('p'));
    assert!(roundtrip.private_send_hotkey.alt && !roundtrip.private_send_hotkey.control);
}

#[test]
fn all_pages_render_without_duplicate_keys() {
    use crate::library::Entry;
    use crate::phrase_editor::PhraseKind;
    use qingjian_core::CustomPhrase;
    use qingjian_platform::{
        PROVIDER_GOOGLE, PROVIDER_NONE, PROVIDER_OFFLINE, PROVIDER_VOLCENGINE,
    };

    let dir =
        std::env::temp_dir().join(format!("qingjian-settings-dup-keys-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    let _ = std::fs::remove_file(&path);
    let mut settings = Settings::load(path.clone());
    let mut text = TextPainter::new(FontLibrary::system("zh-CN").unwrap());
    settings.setup(&mut text);
    let mut harness = Harness {
        settings,
        interaction: Interaction::new(),
        text,
        path,
        problems: BTreeMap::new(),
        checked: BTreeMap::new(),
    };

    let mut failures = Vec::new();
    let mut check = |label: &str, harness: &mut Harness| {
        harness.frame();
        let count = harness.interaction.duplicate_key_count();
        assert_eq!(count, Ui::new(&harness.interaction).duplicate_key_count());
        if count > 0 {
            failures.push(format!("{label}: duplicate_key_count = {count}"));
        }
    };

    for page in PageId::ALL {
        harness.settings.page = page;
        check(&format!("default/{page:?}"), &mut harness);
    }

    harness.settings.page = PageId::Voice;
    for (provider, hotkey) in [
        (PROVIDER_NONE, "right_alt"),
        (PROVIDER_OFFLINE, "right_alt"),
        (PROVIDER_OFFLINE, "shortcut"),
        (PROVIDER_VOLCENGINE, "shortcut"),
        (PROVIDER_GOOGLE, "shortcut"),
    ] {
        harness.settings.config.voice.provider = provider.to_owned();
        harness.settings.config.voice.hotkey = hotkey.to_owned();
        harness.settings.config.voice.api_key =
            (provider == PROVIDER_VOLCENGINE).then(|| "sk-test-key".to_owned());
        harness.settings.config.voice.gemini_api_key =
            (provider == PROVIDER_GOOGLE).then(|| "AIza-test-key".to_owned());
        check(&format!("voice/{provider}/{hotkey}"), &mut harness);
    }

    harness.settings.page = PageId::Shortcuts;
    harness.settings.config.shortcut.translator = Some("ctrl+alt+f".parse().unwrap());
    check("shortcuts/translator-on", &mut harness);
    harness.settings.config.shortcut.translator = None;
    check("shortcuts/translator-off", &mut harness);

    harness.settings.page = PageId::Phrases;
    harness.settings.config.custom_phrases = vec![
        CustomPhrase::new("", "语音热词一"),
        CustomPhrase::new("", "语音热词二"),
        CustomPhrase::new("", "错词一 => 正词一"),
        CustomPhrase::new("", "错词二 => 正词二"),
        CustomPhrase::new("mr", "猛人输入法"),
        CustomPhrase::new("mr", "猛人"),
    ];
    check("phrases/list", &mut harness);
    harness.settings.update(Message::OpenPhrase(None));
    check("phrases/dialog-normal", &mut harness);
    harness
        .settings
        .update(Message::SetPhraseKind(PhraseKind::VoiceReplace));
    check("phrases/dialog-replace", &mut harness);
    harness.settings.update(Message::ClosePhrase);

    harness.settings.library.dictionaries.push(Entry {
        stem: "dup-dict-a".to_owned(),
        name: "同名词库".to_owned(),
        entries: 100,
        license: "MIT".to_owned(),
        broken: false,
    });
    harness.settings.library.code_words.push(Entry {
        stem: "dup-dict-a".to_owned(),
        name: "同名词库".to_owned(),
        entries: 200,
        license: "MIT".to_owned(),
        broken: false,
    });
    harness.settings.page = PageId::Dictionaries;
    check("dictionaries/same-name", &mut harness);

    harness.settings.library.bundled_codes.push(Entry {
        stem: "stroke".to_owned(),
        name: "笔画".to_owned(),
        entries: 100,
        license: String::new(),
        broken: false,
    });
    harness.settings.library.codes.push(Entry {
        stem: "custom-stroke".to_owned(),
        name: "笔画".to_owned(),
        entries: 100,
        license: String::new(),
        broken: false,
    });
    harness.settings.page = PageId::Input;
    harness.settings.config.aux_code.enabled = true;
    check("input/same-code-name", &mut harness);

    harness.settings.page = PageId::Experimental;
    harness.settings.config.clipboard.enabled = true;
    harness.settings.config.clipboard.sync_enabled = true;
    harness.settings.config.clipboard.relay_enabled = true;
    harness.settings.config.clipboard.private_receive = true;
    harness.settings.config.clipboard.excluded_apps =
        vec!["Keepass.exe".to_owned(), "1Password.exe".to_owned()];
    check("experimental/all-enabled", &mut harness);

    harness.settings.page = PageId::Cloud;
    harness.settings.config.predict.enabled = true;
    check("cloud/enabled", &mut harness);

    harness.settings.page = PageId::Stats;
    harness.settings.stats_cloud = true;
    check("stats/cloud", &mut harness);

    harness.settings.page = PageId::About;
    harness.settings.sources_open = true;
    check("about/sources-open", &mut harness);

    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        failures.is_empty(),
        "发现重复 key：\n{}",
        failures.join("\n")
    );
}
