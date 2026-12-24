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

    // count_voice_phrases 与引擎实际生效口径 100% 对齐：
    // 无编码短语计入热词+规则，带编码仅计入显式 `=>` 规则，普通带码打字短语不虚增热词数
    let phrases = vec![
        qingjian_core::CustomPhrase::new("", "币安"),
        qingjian_core::CustomPhrase::new("qj", "普通带码短语"),
        qingjian_core::CustomPhrase::new("uu", "悠悠远程 => UU远程"),
        qingjian_core::CustomPhrase {
            enabled: false,
            ..qingjian_core::CustomPhrase::new("", "禁用热词")
        },
    ];
    assert_eq!(count_voice_phrases(&phrases, Some(&dir)), (3, 2));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn correction_store_threshold_is_two_and_round_trips() {
    assert_eq!(VOICE_LEARNED_THRESHOLD, 2);
    let dir = temp_dir("store");
    {
        let mut store = VoiceCorrectionStore::open(&dir);
        // 第 1 次记为待观察（未激活）
        assert_eq!(store.record_correction("梦人", "猛人"), 1);
        assert!(store.active_rules().is_empty());
        assert_eq!(store.entries().len(), 1);
        assert!(!store.entries()[0].active);

        // 第 2 次达到阈值 2 自动激活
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
fn restart_keeps_count_one_tail_correction_and_activates_on_second_time() {
    let dir = temp_dir("keep-count-one");
    {
        let mut store = VoiceCorrectionStore::open(&dir);
        assert_eq!(store.record_correction("走的", "走底"), 1);
        assert_eq!(store.record_correction("本级", "本机"), 1);
        assert!(store.active_rules().is_empty());
    }

    // 重启重新打开：合法尾字单字改错的 count == 1 必须完好保留，绝不能被误删
    let mut reopened = VoiceCorrectionStore::open(&dir);
    assert_eq!(reopened.entries().len(), 2);
    assert!(reopened.active_rules().is_empty());
    assert!(
        reopened
            .entries()
            .iter()
            .any(|e| e.wrong == "走的" && e.right == "走底" && e.count == 1 && !e.active)
    );
    assert!(
        reopened
            .entries()
            .iter()
            .any(|e| e.wrong == "本级" && e.right == "本机" && e.count == 1 && !e.active)
    );

    // 第 2 次改错凑齐阈值 2，自然激活
    assert_eq!(reopened.record_correction("走的", "走底"), 2);
    assert_eq!(
        reopened.active_rules(),
        vec![("走的".to_owned(), "走底".to_owned())]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sanitize_and_record_filter_garbage_and_conflicting_rules() {
    let dir = temp_dir("sanitize");
    let path = voice_learned_path(&dir);
    std::fs::write(
        &path,
        format!(
            "{VOICE_LEARNED_HEADER}\n\
             的时候\t的时后\t2\t20000\n\
             的级别\t底级别\t2\t20000\n\
             级别了\t级别乐\t2\t20000\n\
             个功能\t个功你\t2\t20000\n\
             走底\t走的\t2\t20000\n\
             猛人的\t梦人的\t2\t20000\n\
             的是\t的时\t3\t20000\n\
             某\t猛\t2\t20000\n\
             第方\t地方\t2\t20000\n\
             地指\t地址\t2\t20000\n\
             国旅\t过滤\t2\t20000\n\
             哥人\t个人\t2\t20000\n\
             客老得\t克劳德\t2\t20000\n\
             快了\t快乐\t2\t20000\n\
             在现\t在线\t2\t20000\n\
             对充\t对冲\t2\t20000\n\
             把官\t把关\t2\t20000\n\
             机地\t基地\t2\t20000\n\
             保和\t饱和\t2\t20000\n\
             残与\t参与\t2\t20000\n\
             社及\t涉及\t2\t20000\n\
             走的\t走底\t1\t20000\n\
             本级\t本机\t1\t20000\n\
             交易时\t交易是\t3\t20000\n\
             交易是\t交易时\t1\t20000\n"
        ),
    )
    .unwrap();

    let mut store = VoiceCorrectionStore::open(&dir);
    let active = store.active_rules();
    // 合法实词规则与「交易时 => 交易是」全部保留激活；单字、虚词碎片与低频冲突规则全部清掉
    for expected in [
        ("交易时", "交易是"),
        ("第方", "地方"),
        ("地指", "地址"),
        ("国旅", "过滤"),
        ("哥人", "个人"),
        ("客老得", "克劳德"),
        ("快了", "快乐"),
        ("在现", "在线"),
        ("对充", "对冲"),
        ("把官", "把关"),
        ("机地", "基地"),
        ("保和", "饱和"),
        ("残与", "参与"),
        ("社及", "涉及"),
    ] {
        assert!(
            active
                .iter()
                .any(|(w, r)| w == expected.0 && r == expected.1),
            "expected active rule {expected:?}, got {active:?}"
        );
    }
    assert_eq!(active.len(), 14);
    // 合法的 count == 1 尾字改错保留待观察（14 条激活 + 2 条待观察 = 16 条）
    assert_eq!(store.entries().len(), 16);
    assert!(
        store
            .entries()
            .iter()
            .any(|e| e.wrong == "走的" && e.right == "走底" && e.count == 1)
    );
    assert!(
        store
            .entries()
            .iter()
            .any(|e| e.wrong == "本级" && e.right == "本机" && e.count == 1)
    );

    // 新增写入也应用同一质量过滤：垃圾规则返回 0 且不入表
    assert_eq!(store.record_correction("的时候", "的时后"), 0);
    assert_eq!(store.record_correction("的级别", "底级别"), 0);
    assert_eq!(store.record_correction("级别了", "级别乐"), 0);
    assert_eq!(store.record_correction("个功能", "个功你"), 0);
    assert_eq!(store.record_correction("走底", "走的"), 0);
    assert_eq!(store.record_correction("猛人的", "梦人的"), 0);
    assert_eq!(store.record_correction("的是", "的时"), 0);
    assert_eq!(store.record_correction("某", "猛"), 0);
    assert_eq!(store.record_correction("好，的", "好，底"), 0);
    assert_eq!(store.entries().len(), 16);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn open_without_flush_reads_disk_without_blocking_on_paused_worker() {
    let dir = temp_dir("open-without-flush");
    {
        let mut store = VoiceCorrectionStore::open(&dir);
        assert_eq!(store.record_correction("梦人", "猛人"), 1);
        assert_eq!(store.record_correction("梦人", "猛人"), 2);
        store.flush_blocking();
    }

    let pause = crate::persist::pause_worker_for_test();
    crate::persist::write_atomic_async(dir.join("unrelated.txt"), "queued".to_owned());

    let loaded = VoiceCorrectionStore::open_without_flush(&dir);
    assert_eq!(loaded.active_count(), 1);
    assert_eq!(
        loaded.active_rules(),
        vec![("梦人".to_owned(), "猛人".to_owned())]
    );

    drop(pause);
    crate::persist::flush_blocking();
    let _ = std::fs::remove_dir_all(&dir);
}
