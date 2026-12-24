//! 语音无感自学习追踪测试：退格改打、句中单字上下文、中英混排、私密隔离与零退格防误学。

use std::sync::{Arc, Mutex};

use super::{MemoryVoiceLearner, MockLm, english_candidate, han_candidate, test_dict};
use crate::voice_calib::VoiceLexicon;
use crate::{Candidate, CandidateKind, Engine, EngineSession, Learner};

#[test]
fn auto_learn_captures_backspace_and_homophone_retype() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    assert_eq!(engine.commit_voice("打开梦人。"), "打开梦人。");
    engine.note_backspace();
    engine.note_backspace();
    engine.note_backspace();
    let cand = han_candidate("猛人", &["meng", "ren"]);
    engine.commit(&cand);
    assert_eq!(rules_ref.lock().unwrap().len(), 1);
    assert_eq!(rules_ref.lock().unwrap()[0].2, 1);

    assert_eq!(engine.commit_voice("打开梦人"), "打开梦人");
    engine.note_backspace();
    engine.note_backspace();
    engine.commit(&cand);
    assert_eq!(rules_ref.lock().unwrap()[0].2, 2);

    assert_eq!(engine.commit_voice("打开梦人"), "打开猛人");
}

#[test]
fn private_mode_never_learns_voice_corrections() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict()).with_voice_learner(Box::new(learner));
    engine.set_private(true);

    engine.commit_voice("打开梦人");
    engine.note_backspace();
    engine.note_backspace();
    let cand = han_candidate("猛人", &["meng", "ren"]);
    engine.commit(&cand);
    assert!(rules_ref.lock().unwrap().is_empty());

    engine.set_private(false);
    engine.commit_voice("打开梦人");
    let mut other = EngineSession::default();
    engine.swap_session(&mut other);
    engine.note_backspace();
    engine.note_backspace();
    engine.commit(&cand);
    assert!(rules_ref.lock().unwrap().is_empty());
}

#[test]
fn auto_learn_single_char_in_middle_builds_contextual_rule() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    let cand_shi = han_candidate("是", &["shi"]);

    assert_eq!(
        engine.commit_voice("猛人交易时最牛逼的交易软件"),
        "猛人交易时最牛逼的交易软件"
    );
    engine.note_backspace();
    engine.commit(&cand_shi);
    assert_eq!(rules_ref.lock().unwrap().len(), 1);
    assert_eq!(rules_ref.lock().unwrap()[0].0, "交易时");
    assert_eq!(rules_ref.lock().unwrap()[0].1, "交易是");
    assert_eq!(rules_ref.lock().unwrap()[0].2, 1);

    assert_eq!(
        engine.commit_voice("猛人交易时最牛逼的交易软件"),
        "猛人交易时最牛逼的交易软件"
    );
    engine.note_backspace();
    engine.commit(&cand_shi);
    assert_eq!(rules_ref.lock().unwrap()[0].2, 2);

    assert_eq!(
        engine.commit_voice("猛人交易时最牛逼的交易软件"),
        "猛人交易是最牛逼的交易软件"
    );
    assert_eq!(engine.commit_voice("现在时间还早"), "现在时间还早");
}

#[test]
fn break_chain_overwrite_and_near_homophone_correction_all_learn() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    assert_eq!(
        engine.commit_voice("猛人交易时最牛逼的交易软件"),
        "猛人交易时最牛逼的交易软件"
    );
    engine.break_chain();
    let cand_shi = han_candidate("是", &["shi"]);
    engine.commit(&cand_shi);
    assert!(rules_ref.lock().unwrap().is_empty());

    engine.note_backspace();
    engine.commit(&cand_shi);
    assert!(
        rules_ref
            .lock()
            .unwrap()
            .iter()
            .any(|(w, r, _)| w == "交易时" && r == "交易是")
    );

    assert_eq!(
        engine.commit_voice("某人交易时最牛逼的交易软件"),
        "某人交易时最牛逼的交易软件"
    );
    engine.break_chain();
    engine.note_backspace();
    engine.note_backspace();
    engine.commit(&han_candidate("猛人", &["meng", "ren"]));
    assert!(
        rules_ref
            .lock()
            .unwrap()
            .iter()
            .any(|(w, r, _)| w == "某人" && r == "猛人")
    );
}

#[test]
fn custom_phrase_single_char_correction_learns_only_after_backspace() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    assert_eq!(
        engine.commit_voice("某人交易时最牛逼的交易软件。"),
        "某人交易时最牛逼的交易软件。"
    );
    engine.commit(&han_candidate("猛", &["meng"]));
    assert!(rules_ref.lock().unwrap().is_empty());

    engine.commit_voice("猛人交易时最牛逼的交易软件。");
    engine.note_backspace();
    let cand_shi_custom = Candidate {
        text: "是".to_owned(),
        kind: CandidateKind::Custom(1),
        syllables: Vec::new(),
        reading: None,
        translation: None,
        aux_code: None,
    };
    engine.commit(&cand_shi_custom);

    let learned = rules_ref.lock().unwrap();
    assert!(
        learned
            .iter()
            .any(|(w, r, _)| w == "交易时" && r == "交易是"),
        "expected 交易时 => 交易是, got {learned:?}"
    );
}

#[test]
fn mixed_ascii_han_corrections_auto_learn_and_zero_backspace_blocks_two_letter_ascii() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    let cand_bian = han_candidate("币安", &["bi", "an"]);
    let cand_anzhuang = han_candidate("安装", &["an", "zhuang"]);

    // 1. 不按退格直接续打「安装」，绝不能把句中 2 字母词 `AI` 误学成 `AI => 安装`
    engine.commit_voice("用AI测试工具。");
    engine.commit(&cand_anzhuang);
    assert!(
        rules_ref.lock().unwrap().is_empty(),
        "erased_chars == 0 must never learn AI => 安装"
    );

    // 2. 不按退格时，2 字母独立英文词 `BR` 也不再误触发
    engine.commit_voice("BR和OKX的BTC合约。");
    engine.commit(&cand_bian);
    assert!(
        rules_ref.lock().unwrap().is_empty(),
        "erased_chars == 0 must not trigger match_unique_two_letter_prefix"
    );

    // 3. 不按退格时，真正的中英混排（如 B安 / be安）仍可唯一匹配学习
    engine.commit_voice("B安和OKX的BTC合约现货。");
    engine.commit(&cand_bian);
    engine.commit_voice("be安的BTC合约。");
    engine.commit(&cand_bian);

    // 4. 退格后，句尾或句中 2 字母非保护错词（BM / BR / BI）可正常学成 币安，且绝不碰 BTC / OKX / AI
    engine.commit_voice("看看BM");
    engine.note_backspace();
    engine.note_backspace();
    engine.commit(&cand_bian);

    engine.commit_voice("BR和OKX的BTC合约。");
    engine.note_backspace();
    engine.note_backspace();
    engine.commit(&cand_bian);

    let learned = rules_ref.lock().unwrap();
    assert!(learned.iter().any(|(w, r, _)| w == "B安" && r == "币安"));
    assert!(learned.iter().any(|(w, r, _)| w == "be安" && r == "币安"));
    assert!(learned.iter().any(|(w, r, _)| w == "BM" && r == "币安"));
    assert!(learned.iter().any(|(w, r, _)| w == "BR" && r == "币安"));
    assert!(
        !learned
            .iter()
            .any(|(w, _, _)| w == "BTC" || w == "OKX" || w == "AI"),
        "must not mislearn BTC/OKX/AI: {learned:?}"
    );
}

#[test]
fn no_backspace_does_not_mislearn_pure_han_and_trims_rule_punct() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    engine.commit_voice("不允许这样做");
    engine.commit(&han_candidate("想", &["xiang"]));
    assert!(rules_ref.lock().unwrap().is_empty());

    let lex = VoiceLexicon::parse("悠悠远程。 => UU远程\n");
    assert_eq!(
        lex.replacements,
        vec![("悠悠远程".to_owned(), "UU远程".to_owned())]
    );
    engine.set_voice_lexicon(lex);
    assert_eq!(
        engine.commit_voice("打开悠悠远程连接电脑"),
        "打开UU远程连接电脑"
    );
}

#[test]
fn learned_rule_quality_keeps_content_words_and_blocks_particle_fragments() {
    use crate::voice_calib::is_valid_learned_rule;

    for valid in [
        ("第方", "地方"),
        ("地指", "地址"),
        ("国旅", "过滤"),
        ("过城", "过程"),
        ("哥人", "个人"),
        ("老姐", "了解"),
        ("客老得", "克劳德"),
        ("道得", "道德"),
        ("直得", "值得"),
        ("决得", "觉得"),
        ("快了", "快乐"),
        ("可了", "可乐"),
        ("在现", "在线"),
        ("对充", "对冲"),
        ("把官", "把关"),
        ("机地", "基地"),
        ("保和", "饱和"),
        ("残与", "参与"),
        ("社及", "涉及"),
        ("走的", "走底"),
        ("本级", "本机"),
        ("交易时", "交易是"),
    ] {
        assert!(
            is_valid_learned_rule(valid.0, valid.1),
            "should allow {valid:?}"
        );
    }

    for invalid in [
        ("的级别", "底级别"),
        ("底级别", "的级别"),
        ("底的", "的底"),
        ("级别了", "级别乐"),
        ("的时候", "的时后"),
        ("个功能", "个功你"),
        ("走底", "走的"),
        ("猛人的", "梦人的"),
        ("的是", "的时"),
        ("某", "猛"),
    ] {
        assert!(
            !is_valid_learned_rule(invalid.0, invalid.1),
            "should reject {invalid:?}"
        );
    }
}

#[test]
fn single_char_middle_correction_shrinks_leading_particle_from_three_char_word() {
    struct ThreeCharLm;
    impl crate::sentence::LanguageModel for ThreeCharLm {
        fn log_prob(&self, _previous: Option<&str>, word: &str) -> Option<f64> {
            match word {
                "的是别" => Some(-6.0),
                "的" | "是" | "别" => Some(-9.0),
                _ => None,
            }
        }
    }

    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(ThreeCharLm))
        .with_voice_learner(Box::new(learner));

    // 3 字切词「的是别」首字为孤立虚词「的」，用户改第 2 字「是」为「识」时应收缩为「是别 => 识别」
    engine.commit_voice("的是别");
    engine.note_backspace();
    engine.commit(&han_candidate("识", &["shi"]));

    let learned = rules_ref.lock().unwrap();
    assert_eq!(learned.len(), 1);
    assert_eq!(learned[0].0, "是别");
    assert_eq!(learned[0].1, "识别");
}

#[test]
fn note_voice_delete_learns_without_polluting_recent_commits() {
    #[derive(Default)]
    struct RetractionSpy {
        unrecorded: Arc<Mutex<Vec<String>>>,
    }

    impl Learner for RetractionSpy {
        fn record(&mut self, _candidate: &Candidate) {}

        fn weight(&self, _text: &str) -> u32 {
            0
        }

        fn unrecord(&mut self, text: &str) {
            self.unrecorded.lock().unwrap().push(text.to_owned());
        }
    }

    let spy = RetractionSpy::default();
    let unrecorded_ref = spy.unrecorded.clone();
    let voice_learner = MemoryVoiceLearner::default();
    let rules_ref = voice_learner.rules.clone();

    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_learner(Box::new(spy))
        .with_voice_learner(Box::new(voice_learner));

    engine.set_input("mengren");
    engine.commit(&han_candidate("梦人", &["meng", "ren"]));

    engine.note_voice_delete();
    engine.note_voice_delete();
    engine.set_input("mengren");
    engine.commit(&han_candidate("猛人", &["meng", "ren"]));
    assert!(
        unrecorded_ref.lock().unwrap().is_empty(),
        "note_voice_delete must not touch recent_commits"
    );

    let cand = han_candidate("猛人", &["meng", "ren"]);
    for expected_count in 1..=2 {
        assert_eq!(engine.commit_voice("打开梦人"), "打开梦人");
        engine.note_voice_delete();
        engine.note_voice_delete();
        engine.commit(&cand);
        assert_eq!(rules_ref.lock().unwrap()[0].2, expected_count);
    }
    assert_eq!(engine.commit_voice("打开梦人"), "打开猛人");
}

#[test]
fn selection_replace_learns_han_single_char_and_english_after_two_hits() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    let cand_fangong = han_candidate("返工", &["fan", "gong"]);
    for _ in 0..2 {
        assert_eq!(engine.commit_voice("又要反攻了"), "又要反攻了");
        engine.note_selection_replace("反攻");
        engine.commit(&cand_fangong);
    }
    assert_eq!(engine.commit_voice("又要反攻了"), "又要返工了");

    let cand_yizhanshi = han_candidate("一站式", &["yi", "zhan", "shi"]);
    for _ in 0..2 {
        assert_eq!(engine.commit_voice("提供一站是服务"), "提供一站是服务");
        engine.note_selection_replace("一站是");
        engine.commit(&cand_yizhanshi);
    }
    assert_eq!(engine.commit_voice("提供一站是服务"), "提供一站式服务");

    for _ in 0..2 {
        assert_eq!(engine.commit_voice("用Cloud写代码"), "用Cloud写代码");
        engine.note_selection_replace("Cloud");
        engine.commit(&english_candidate("Claude"));
    }
    assert_eq!(engine.commit_voice("用Cloud写代码"), "用Claude写代码");

    for _ in 0..2 {
        assert_eq!(engine.commit_voice("打开Kettle仓库"), "打开Kettle仓库");
        engine.note_selection_replace("Kettle");
        engine.set_input("GitHub");
        assert_eq!(engine.take_raw(), "GitHub");
    }
    assert_eq!(engine.commit_voice("打开Kettle仓库"), "打开GitHub仓库");

    let cand_meng = han_candidate("猛", &["meng"]);
    for _ in 0..2 {
        assert_eq!(engine.commit_voice("某人交易时最牛逼"), "某人交易时最牛逼");
        engine.note_selection_replace("某");
        engine.commit(&cand_meng);
    }
    assert_eq!(engine.commit_voice("某人交易时最牛逼"), "猛人交易时最牛逼");

    let learned = rules_ref.lock().unwrap();
    assert!(
        learned
            .iter()
            .any(|(w, r, c)| w == "反攻" && r == "返工" && *c == 2)
    );
    assert!(
        learned
            .iter()
            .any(|(w, r, c)| w == "一站是" && r == "一站式" && *c == 2)
    );
    assert!(
        learned
            .iter()
            .any(|(w, r, c)| w == "Cloud" && r == "Claude" && *c == 2)
    );
    assert!(
        learned
            .iter()
            .any(|(w, r, c)| w == "Kettle" && r == "GitHub" && *c == 2)
    );
    assert!(
        learned
            .iter()
            .any(|(w, r, c)| w == "某人" && r == "猛人" && *c == 2)
    );
}

#[test]
fn zero_backspace_and_no_selection_never_mislearns_han_or_english() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    engine.commit_voice("用AI测试工具。");
    engine.commit(&han_candidate("安装", &["an", "zhuang"]));

    engine.commit_voice("又要反攻了");
    engine.commit(&han_candidate("返工", &["fan", "gong"]));

    engine.commit_voice("用Cloud写代码");
    engine.commit(&english_candidate("Claude"));
    engine.set_input("Claude");
    assert_eq!(engine.take_raw(), "Claude");

    assert!(
        rules_ref.lock().unwrap().is_empty(),
        "no backspace and no selection must never learn: {:?}",
        rules_ref.lock().unwrap()
    );
}

#[test]
fn protected_two_letter_ai_never_learns_even_with_selection_or_delete() {
    use crate::voice_calib::is_valid_learned_rule;

    assert!(!is_valid_learned_rule("AI", "安装"));
    assert!(!is_valid_learned_rule("ai", "Claude"));
    assert!(!is_valid_learned_rule("OK", "OKX"));

    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    engine.commit_voice("用AI测试工具");
    engine.note_selection_replace("AI");
    engine.commit(&han_candidate("安装", &["an", "zhuang"]));

    engine.commit_voice("用AI测试工具");
    engine.note_selection_replace("AI");
    engine.set_input("Claude");
    engine.take_raw();

    engine.commit_voice("测试AI");
    engine.note_backspace();
    engine.note_backspace();
    engine.commit(&han_candidate("安装", &["an", "zhuang"]));

    assert!(
        rules_ref.lock().unwrap().is_empty(),
        "AI must never be learned as wrong: {:?}",
        rules_ref.lock().unwrap()
    );
}

#[test]
fn english_mixed_single_char_near_and_symbol_trace_hygiene() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    engine.commit_voice("打开扣得。");
    engine.note_backspace();
    engine.note_backspace();
    engine.note_backspace();
    engine.set_input("Claude");
    engine.take_raw();

    engine.commit_voice("看黑线");
    engine.note_backspace();
    engine.note_backspace();
    engine.set_input("K线");
    engine.take_raw();

    engine.commit_voice("打开悠悠远程");
    for _ in 0..4 {
        engine.note_backspace();
    }
    engine.set_input("UU远程");
    engine.take_raw();

    engine.commit_voice("某人交易时最牛逼");
    engine.note_backspace();
    engine.commit(&han_candidate("猛", &["meng"]));

    engine.commit_voice("打开Cloud和梦人");
    engine.note_selection_replace("Cloud");
    let symbol = Candidate {
        text: "😀".to_owned(),
        kind: CandidateKind::Emoji,
        syllables: Vec::new(),
        reading: None,
        translation: None,
        aux_code: None,
    };
    engine.commit(&symbol);
    engine.commit(&english_candidate("Claude"));
    assert!(
        !rules_ref
            .lock()
            .unwrap()
            .iter()
            .any(|(w, _, _)| w == "Cloud"),
        "stale selection must be cleared after non-text commit"
    );
    engine.note_backspace();
    engine.note_backspace();
    engine.commit(&han_candidate("猛人", &["meng", "ren"]));

    let learned = rules_ref.lock().unwrap();
    assert!(learned.iter().any(|(w, r, _)| w == "扣得" && r == "Claude"));
    assert!(learned.iter().any(|(w, r, _)| w == "黑线" && r == "K线"));
    assert!(
        learned
            .iter()
            .any(|(w, r, _)| w == "悠悠远程" && r == "UU远程")
    );
    assert!(learned.iter().any(|(w, r, _)| w == "某人" && r == "猛人"));
    assert!(learned.iter().any(|(w, r, _)| w == "梦人" && r == "猛人"));
}
