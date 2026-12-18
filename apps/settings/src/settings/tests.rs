//! 设置程序启动：配置文件写坏了也要打得开，下线的取值改写成现在的。

use qingjian_platform::{Config, LocalModel};

use super::Settings;

fn temp_config(name: &str, text: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("qingjian-settings-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, text).unwrap();
    path
}

/// 语法错、类型错都按缺省值打开并记下错误，文件原样不动；每页都建得出来（顶上多一条提示）。
#[test]
fn a_broken_config_still_opens_with_defaults() {
    for (name, text) in [
        ("syntax", "[general\npage_size = 5\n"),
        ("type", "[general]\npage_size = \"五\"\n"),
    ] {
        let path = temp_config(name, text);
        let settings = Settings::load(path.clone());
        assert!(settings.config_error.is_some(), "{name}");
        assert_eq!(settings.config, Config::default(), "{name}");
        let _ = crate::view::index(&settings);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text, "{name}");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}

#[test]
fn retired_zhiwei_is_rewritten_on_start() {
    let path = temp_config("zhiwei", "[model]\nenabled = true\nname = \"zhiwei\"\n");
    let settings = Settings::load(path.clone());
    assert!(settings.config_error.is_none());
    assert_eq!(settings.config.model.name, LocalModel::Tongbian);
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("name = \"tongbian\"")
    );
    std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
}

#[test]
fn desktop_phrase_saves_keep_synced_group_and_timestamp() {
    use qingjian_core::CustomPhrase;
    use qingjian_learning::{Phrase, SyncedPhrase, SyncedPhrases};

    let path = temp_config("phrase-groups", "[general]\npage_size = 5\n");
    let dir = path.parent().unwrap().to_path_buf();
    let sync = SyncedPhrases::new(&dir);
    let calibrated = Phrase {
        text: "语音校准词".into(),
        group: "语音校准".into(),
        code: String::new(),
        weight: 10,
        enabled: true,
    };
    let original_at = 1_000;
    sync.receive_v2(&[SyncedPhrase::live(&calibrated, original_at)])
        .unwrap();
    let mut settings = Settings::load(path.clone());
    assert_eq!(settings.config.custom_phrases.len(), 1);

    let mut list = settings.config.custom_phrases.clone();
    list.push(CustomPhrase::new("ui", "桌面短语"));
    settings.write_phrases(&list).unwrap();

    let mut list = settings.config.custom_phrases.clone();
    list.iter_mut()
        .find(|phrase| phrase.code == "ui")
        .unwrap()
        .text = "桌面短语改".into();
    settings.write_phrases(&list).unwrap();

    let list: Vec<_> = settings
        .config
        .custom_phrases
        .iter()
        .filter(|phrase| phrase.code != "ui")
        .cloned()
        .collect();
    settings.write_phrases(&list).unwrap();

    assert_eq!(settings.config.custom_phrases.len(), 1);
    let entries: Vec<SyncedPhrase> =
        serde_json::from_slice(&std::fs::read(dir.join("phrase-sync-v2.json")).unwrap()).unwrap();
    let entry = entries
        .iter()
        .find(|entry| entry.id == SyncedPhrases::id(&calibrated))
        .unwrap();
    assert_eq!(entry.group, "语音校准");
    assert_eq!(entry.updated_at, original_at);
    assert!(!entry.deleted);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn recording_transitions_emit_suspend_and_resume_signals_cleanly() {
    use super::recording_suspend_signal;

    // 首次进入录制与切换录制项均发送暂停（刷新后台 15s 自动恢复超时）
    assert_eq!(recording_suspend_signal(false, true), Some(true));
    assert_eq!(recording_suspend_signal(true, true), Some(true));
    // 退出/保存/失焦取消发送恢复
    assert_eq!(recording_suspend_signal(true, false), Some(false));
    // 非录制态切页/退出不发送多余通知
    assert_eq!(recording_suspend_signal(false, false), None);
}
