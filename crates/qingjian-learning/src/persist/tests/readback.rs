//! 持久化读回与故障补偿。

use super::{TempDir, han_candidate, serial};
use crate::persist::enqueued_total;
use crate::{
    FrequencyLearner, InputLog, PanelUsage, USAGE_FILE, UsageStats, VocabularyBook, flush_blocking,
};
use jiff::civil::DateTime;
use qingjian_core::{
    Engine, Language, Learner, PanelHistory, Usage, UsageMeter, VocabularyTracker,
};
use qingjian_dictionary::Dictionary;

#[test]
fn drop_flushes_all_dirty_data_without_loss() {
    let _serial = serial();
    flush_blocking();
    let dir = TempDir::new("drop-safety");
    let freq_path = dir.0.join("user.tsv");
    let vocab_path = dir.0.join("user-vocab.tsv");
    {
        let mut learner = FrequencyLearner::from_path(&freq_path).unwrap();
        learner.record(&han_candidate("猛人", &["meng", "ren"]));
        learner.learn_word("猛人", &["meng".to_owned(), "ren".to_owned()]);
        learner.learn_english("MengRen");

        let mut stats = UsageStats::open(&dir.0);
        stats.record_at(
            "2026-10-02T09:30".parse::<DateTime>().unwrap(),
            Usage {
                hanzi: 4,
                words: 2,
                commits: 1,
                ..Usage::default()
            },
        );

        let mut panel = PanelUsage::open(&dir.0);
        PanelHistory::record(&mut panel, "🚀");

        let mut vocab = VocabularyBook::open(&vocab_path);
        vocab.record_exposure_on(Language::English, "velocity", "2026-10-02".parse().unwrap());
        // 不手动调用 flush / save，直接触发 Drop。
    }

    let learner = FrequencyLearner::from_path(&freq_path).unwrap();
    assert_eq!(learner.weight("猛人"), 1);
    assert_eq!(learner.word_count(), 1);
    assert_eq!(
        learner.user_english().unwrap().get("mengren"),
        Some("MengRen")
    );

    let stats = UsageStats::open(&dir.0);
    assert_eq!(stats.summary().total.hanzi, 4);

    let panel = PanelUsage::open(&dir.0);
    assert_eq!(panel.uses().len(), 1);
    assert_eq!(panel.uses()[0].item, "🚀");

    let vocab = VocabularyBook::open(&vocab_path);
    assert_eq!(vocab.exposures(Language::English, "velocity"), 1);
}

#[test]
fn private_mode_enqueues_zero_tasks_and_writes_zero_files() {
    let _serial = serial();
    flush_blocking();
    let dir = TempDir::new("private-zero");
    let dict = Dictionary::parse("开发\tkai fa\t100\n").unwrap();
    let learner = FrequencyLearner::from_path(dir.0.join("user.tsv")).unwrap();
    let stats = UsageStats::open(&dir.0);
    let panel = PanelUsage::open(&dir.0);
    let vocab = VocabularyBook::open(dir.0.join("user-vocab.tsv"));
    let log = InputLog::open(dir.0.join("input-log.jsonl"));
    // 清掉 InputLog::open 探测建出的空文件，以便精确检验私密态期间 0 写入。
    let _ = std::fs::remove_file(dir.0.join("input-log.jsonl"));

    let mut engine = Engine::new(dict)
        .with_learner(Box::new(learner))
        .with_usage_meter(Box::new(stats))
        .with_panel_history(Box::new(panel))
        .with_vocabulary_tracker(Box::new(vocab))
        .with_input_logger(Box::new(log));

    flush_blocking();
    let before = enqueued_total();

    engine.set_private(true);
    engine.set_input("kaifa");
    let query = engine.query().unwrap();
    engine.note_displayed(&query.candidates.items);
    let committed = engine.commit(&query.candidates.items[0]);
    assert_eq!(committed, "开发");
    engine.flush_learning();

    let after = enqueued_total();
    assert_eq!(
        after, before,
        "private mode must enqueue 0 persistence tasks"
    );

    drop(engine);
    let files: Vec<_> = std::fs::read_dir(&dir.0)
        .unwrap()
        .filter_map(Result::ok)
        .collect();
    assert!(
        files.is_empty(),
        "private mode must write 0 files, found: {files:?}"
    );
}

#[test]
fn stats_rewrite_restores_failed_async_append() {
    let _serial = serial();
    let dir = TempDir::new("usage-recover");
    let path = dir.0.join(USAGE_FILE);
    let mut stats = UsageStats::open(&dir.0);
    std::fs::create_dir(&path).expect("block the append");
    stats.record_at(
        "2026-10-01T12:00".parse().expect("hour"),
        Usage {
            hanzi: 2,
            ..Usage::default()
        },
    );
    flush_blocking();
    std::fs::remove_dir(&path).expect("restore write access");
    stats.flush_blocking();
    let reopened = UsageStats::open(&dir.0);
    assert_eq!(
        reopened.hours_on("2026-10-01".parse().expect("date"))[12].hanzi,
        2
    );
}
