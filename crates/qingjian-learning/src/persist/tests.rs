//! 后台持久化队列单元测试：非阻塞返回、合并去重落盘、格式 100% 兼容、Drop 零丢失、私密态 0 写入。

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use jiff::civil::DateTime;
use qingjian_core::{
    Candidate, CandidateKind, Encounter, Language, Learner, Sense, Translation, Usage, UsageMeter,
    VocabularyTracker,
};

use crate::{
    ENCOUNTER_LOG_FILE, FrequencyLearner, PANEL_USAGE_FILE, PanelUsage, USAGE_FILE, UsageStats,
    VocabularyBook, flush_blocking,
};

fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) struct TempDir(pub(super) PathBuf);

impl TempDir {
    pub(super) fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "qingjian-persist-{tag}-{}-{}",
            std::process::id(),
            jiff::Timestamp::now().as_nanosecond()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        flush_blocking();
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn han_candidate(text: &str, syllables: &[&str]) -> Candidate {
    Candidate {
        text: text.to_owned(),
        kind: CandidateKind::Chinese,
        syllables: syllables.iter().map(|s| (*s).to_owned()).collect(),
        reading: None,
        translation: Some(Translation::new(
            Language::English,
            vec![Sense {
                part_of_speech: None,
                text: "develop".to_owned(),
                reading: None,
                fresh: true,
            }],
        )),
        aux_code: None,
    }
}

#[test]
fn hot_path_returns_immediately_when_worker_is_stalled_and_coalesces_writes() {
    let _serial = serial();
    flush_blocking();
    let dir = TempDir::new("nonblocking");
    let freq_path = dir.0.join("user.tsv");
    let vocab_path = dir.0.join("user-vocab.tsv");

    let mut learner = FrequencyLearner::from_path(&freq_path).unwrap();
    let mut stats = UsageStats::open(&dir.0);
    let mut panel = PanelUsage::open(&dir.0);
    let mut vocab = VocabularyBook::open(&vocab_path);

    let pause = super::pause_worker_for_test();
    let started = Instant::now();
    for i in 0..50u64 {
        stats.record_at(
            "2026-10-01T12:00".parse::<DateTime>().unwrap(),
            Usage {
                hanzi: 2,
                words: 1,
                commits: 1,
                choices: 1,
                first_choices: 1,
                typed_hanzi: 2,
                keys: 5,
                typing_ms: 300 + i,
                ..Usage::default()
            },
        );
        panel.record_at("★", 1000 + i as i64).unwrap();
        VocabularyTracker::record_encounter(
            &mut vocab,
            &Encounter {
                language: Language::English,
                text: "开发".to_owned(),
                translation: "develop".to_owned(),
                reading: None,
            },
        );
        learner.record(&han_candidate("开发", &["kai", "fa"]));
        learner.learn_english("Rust");
        learner.flush();
    }
    VocabularyTracker::flush(&mut vocab);
    let hot_elapsed = started.elapsed();
    assert!(
        hot_elapsed < Duration::from_millis(80),
        "hot path enqueue took too long: {hot_elapsed:?}"
    );
    // 后台线程仍被暂停，磁盘上尚未产生目标文件（证明热路径零同步写盘）。
    assert!(!freq_path.exists());
    assert!(!dir.0.join(PANEL_USAGE_FILE).exists());
    assert!(!dir.0.join(USAGE_FILE).exists());

    drop(pause);
    flush_blocking();

    let saved_freq = std::fs::read_to_string(&freq_path).unwrap();
    assert!(saved_freq.starts_with("# 青简用户词频：词\\t选择次数\n"));
    assert!(saved_freq.contains("开发\t50\n"));

    let saved_en = std::fs::read_to_string(dir.0.join("user-english.tsv")).unwrap();
    assert!(saved_en.starts_with("# 青简个人英文词：词\\t次数\n"));
    assert!(saved_en.contains("Rust\t50\n"));

    let saved_panel = std::fs::read_to_string(dir.0.join(PANEL_USAGE_FILE)).unwrap();
    assert_eq!(saved_panel, "★\t50\t1049\n");

    let saved_usage = std::fs::read_to_string(dir.0.join(USAGE_FILE)).unwrap();
    assert!(saved_usage.starts_with(
        "# 日期\t时\t汉字\t中文词\t英文词\t上屏\t选词\t首选\t删过\t打出汉字\t键数\t打字毫秒\n"
    ));
    assert_eq!(UsageStats::open(&dir.0).summary().total.hanzi, 100);
    assert_eq!(
        crate::encounter_log::read(&dir.0.join(ENCOUNTER_LOG_FILE)).len(),
        50
    );
}

mod readback;
