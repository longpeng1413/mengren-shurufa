use std::path::PathBuf;

use qingjian_core::VoiceLearner;

use super::*;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("qj-voice-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn lexicon_template_and_counts_round_trip() {
    let dir = temp_dir("lexicon");
    let path = ensure_voice_lexicon_file(&dir).unwrap();
    assert!(path.is_file());
    assert_eq!(voice_lexicon_counts(&dir), (0, 0));

    write_voice_lexicon_text(&dir, "猛人输入法\n青简\n扣得 => Claude\n").unwrap();
    assert_eq!(voice_lexicon_counts(&dir), (2, 1));
    let lex = load_voice_lexicon(&dir);
    assert_eq!(lex.hotwords, vec!["猛人输入法", "青简"]);
    assert_eq!(
        lex.replacements,
        vec![("扣得".to_owned(), "Claude".to_owned())]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn correction_store_threshold_promote_and_clear() {
    let dir = temp_dir("store");
    {
        let mut store = VoiceCorrectionStore::open(&dir);
        assert_eq!(store.record_correction("梦人", "猛人"), 1);
        assert_eq!(
            store.active_rules(),
            vec![("梦人".to_owned(), "猛人".to_owned())]
        );
        assert_eq!(store.record_correction("梦人", "猛人"), 2);
        assert_eq!(
            store.active_rules(),
            vec![("梦人".to_owned(), "猛人".to_owned())]
        );
    }

    // 重新打开持久化文件应保留且生效
    let mut reopened = VoiceCorrectionStore::open(&dir);
    assert_eq!(reopened.active_count(), 1);
    assert_eq!(
        reopened.active_rules(),
        vec![("梦人".to_owned(), "猛人".to_owned())]
    );

    // 转正到永久词库
    reopened.promote_to_lexicon(&dir, "梦人", "猛人").unwrap();
    assert!(reopened.entries().is_empty());
    assert_eq!(voice_lexicon_counts(&dir), (0, 1));

    // 清空
    reopened.record_correction("清减", "青简");
    reopened.clear().unwrap();
    assert!(reopened.entries().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sanitize_removes_polluted_tail_and_conflicting_rules() {
    let dir = temp_dir("sanitize");
    let path = voice_learned_path(&dir);
    std::fs::write(
        &path,
        format!(
            "{VOICE_LEARNED_HEADER}\n\
             不允许\t不允想\t1\t20000\n\
             个功能\t个功你\t1\t20000\n\
             某\t猛\t2\t20000\n\
             交易时\t交易是\t3\t20000\n\
             交易是\t交易时\t1\t20000\n"
        ),
    )
    .unwrap();

    let store = VoiceCorrectionStore::open(&dir);
    assert_eq!(
        store.active_rules(),
        vec![("交易时".to_owned(), "交易是".to_owned())]
    );
    let _ = std::fs::remove_dir_all(&dir);
}
