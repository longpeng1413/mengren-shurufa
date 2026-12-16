use std::sync::{Arc, Mutex};

use qingjian_dictionary::Dictionary;

use super::*;
use crate::sentence::LanguageModel;
use crate::{CustomPhrase, Engine, EngineSession};

struct MockLm;

impl LanguageModel for MockLm {
    fn log_prob(&self, previous: Option<&str>, word: &str) -> Option<f64> {
        let base = match word {
            "打开" => -4.5,
            "输入法" => -5.0,
            "别" => -5.2,
            "蒙人" => -8.0,
            "了" => -3.5,
            "猛" | "梦" | "仁" | "人" | "蒙" => -9.0,
            _ => return None,
        };
        let bonus = match (previous, word) {
            (Some("别"), "蒙人") => 2.5,
            (Some("蒙人"), "了") => 1.5,
            _ => 0.0,
        };
        Some(base + bonus)
    }

    fn is_empty(&self) -> bool {
        false
    }
}

#[derive(Default)]
struct MemoryVoiceLearner {
    rules: Arc<Mutex<Vec<(String, String, u32)>>>,
}

impl VoiceLearner for MemoryVoiceLearner {
    fn record_correction(&mut self, wrong: &str, right: &str) -> u32 {
        let mut rules = self.rules.lock().unwrap();
        if let Some(entry) = rules.iter_mut().find(|(w, r, _)| w == wrong && r == right) {
            entry.2 += 1;
            entry.2
        } else {
            rules.push((wrong.to_owned(), right.to_owned(), 1));
            1
        }
    }

    fn active_rules(&self) -> Vec<(String, String)> {
        self.rules
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, _, c)| *c >= 2)
            .map(|(w, r, _)| (w.clone(), r.clone()))
            .collect()
    }
}

fn test_dict() -> Dictionary {
    Dictionary::parse(
        "猛\tmeng\t500\n\
         梦\tmeng\t500\n\
         蒙\tmeng\t400\n\
         某\tmou\t400\n\
         人\tren\t900\n\
         仁\tren\t300\n\
         输\tshu\t600\n\
         入\tru\t600\n\
         法\tfa\t600\n\
         青\tqing\t600\n\
         简\tjian\t600\n\
         清\tqing\t600\n\
         减\tjian\t400\n\
         张\tzhang\t700\n\
         脏\tzang\t300\n\
         三\tsan\t800\n\
         山\tshan\t800\n\
         长\tchang\t700\n\
         长\tzhang\t500\n\
         常\tchang\t700\n\
         安\tan\t600\n\
         币\tbi\t600\n\
         啊\ta\t500\n\
         暗\tan\t300\n\
         打\tda\t800\n\
         开\tkai\t800\n\
         别\tbie\t800\n\
         了\tle\t900\n\
         克\tke\t500\n\
         劳\tlao\t500\n\
         德\tde\t500\n\
         客\tke\t500\n\
         老\tlao\t600\n\
         得\tde\t800\n\
         交\tjiao\t700\n\
         易\tyi\t700\n\
         时\tshi\t800\n\
         是\tshi\t900\n\
         最\tzui\t800\n\
         牛\tniu\t600\n\
         逼\tbi\t400\n\
         的\tde\t900\n\
         软\truan\t700\n\
         件\tjian\t700\n\
         间\tjian\t700\n",
    )
    .unwrap()
}

#[test]
fn lexicon_parses_hotwords_and_replacements() {
    let lex = VoiceLexicon::parse(
        "# 注释\n\
         猛人输入法\n\
         青简\n\
         扣得 => Claude\n\
         鸡屁踢 -> GPT\n\
         ai\tAI\n\
         太长的一句话超过十二个字不应该作为热词\n\
         单\n",
    );
    assert_eq!(lex.hotwords, vec!["猛人输入法", "青简"]);
    assert_eq!(
        lex.replacements,
        vec![
            ("鸡屁踢".to_owned(), "GPT".to_owned()),
            ("ai".to_owned(), "AI".to_owned()),
            ("扣得".to_owned(), "Claude".to_owned()),
        ]
    );
}

#[test]
fn exact_and_fuzzy_homophone_and_anti_false_positive() {
    let dict = test_dict();
    let pinyin = CharPinyinMap::from_dictionary(&dict);
    let lex = VoiceLexicon::parse("猛人输入法\n猛人\n张三\n克劳德\n扣得 => Claude\n");

    // 精确同音长热词替换
    let out = calibrate_text(
        "今天打开梦人输入法测试一下",
        VoiceCalibrationConfig::default(),
        &lex,
        &[],
        &[],
        &pinyin,
        &dict,
        &MockLm,
    );
    assert_eq!(out, "今天打开猛人输入法测试一下");

    // 3字模糊音替换（脏山 -> 张三，z/zh 与 s/sh）
    let out = calibrate_text(
        "请问客老得在吗，找脏山",
        VoiceCalibrationConfig::default(),
        &lex,
        &[],
        &[],
        &pinyin,
        &dict,
        &MockLm,
    );
    assert_eq!(out, "请问克劳德在吗，找张三");

    // 2字常用词上下文防误杀：「别蒙人了」在 LM 下非常通顺，不应被「猛人」替换
    let out = calibrate_text(
        "别蒙人了",
        VoiceCalibrationConfig::default(),
        &lex,
        &[],
        &[],
        &pinyin,
        &dict,
        &MockLm,
    );
    assert_eq!(out, "别蒙人了");

    // 显式规则优先且不套娃
    let out = calibrate_text(
        "用扣得写代码",
        VoiceCalibrationConfig::default(),
        &lex,
        &[],
        &[],
        &pinyin,
        &dict,
        &MockLm,
    );
    assert_eq!(out, "用Claude写代码");
}

#[test]
fn user_words_and_custom_phrases_link_into_voice_calibration() {
    let mut engine = Engine::new(test_dict()).with_language_model(Box::new(MockLm));
    engine
        .set_custom_phrases(vec![CustomPhrase {
            code: "qj".to_owned(),
            text: "青简".to_owned(),
            weight: 10,
            enabled: true,
        }])
        .unwrap();
    // 「清减」不在 MockLm 整词里，开启联动后会被自动校准为短语「青简」
    assert_eq!(engine.preview_voice("打开清减"), "打开青简");

    // 关掉联动后，带码短语不再参与语音校准；但空码短语（专属语音词/固定规则）仍然生效，且不干扰打字
    engine.set_voice_calibration(VoiceCalibrationConfig {
        enabled: true,
        use_user_words: false,
        auto_learn: true,
        smooth_colloquial: false,
    });
    engine
        .set_custom_phrases(vec![
            CustomPhrase {
                code: "qj".to_owned(),
                text: "青简".to_owned(),
                weight: 10,
                enabled: true,
            },
            CustomPhrase {
                code: String::new(),
                text: "猛人输入法".to_owned(),
                weight: 10,
                enabled: true,
            },
            CustomPhrase {
                code: String::new(),
                text: "扣得 => Claude".to_owned(),
                weight: 10,
                enabled: true,
            },
        ])
        .unwrap();
    assert_eq!(engine.preview_voice("打开清减"), "打开清减");
    assert_eq!(
        engine.preview_voice("用扣得打开梦人输入法"),
        "用Claude打开猛人输入法"
    );

    // 空码短语不会出现在打字候选中
    engine.push('a');
    let q = engine.query().unwrap();
    assert!(
        !q.candidates
            .items
            .iter()
            .any(|c| c.text == "扣得 => Claude")
    );
}

#[test]
fn auto_learn_captures_backspace_and_homophone_retype() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    // 第 1 次：语音上屏「打开梦人」，退格删掉「梦人」两个字，再手打「猛人」
    assert_eq!(engine.commit_voice("打开梦人。"), "打开梦人。");
    engine.note_backspace(); // 删「。」
    engine.note_backspace(); // 删「人」
    engine.note_backspace(); // 删「梦」
    engine.push('m');
    engine.push('e');
    engine.push('n');
    engine.push('g');
    engine.push('r');
    engine.push('e');
    engine.push('n');
    let cand = crate::Candidate {
        text: "猛人".to_owned(),
        kind: crate::CandidateKind::Chinese,
        syllables: vec!["meng".to_owned(), "ren".to_owned()],
        reading: None,
        translation: None,
        aux_code: None,
    };
    engine.commit(&cand);
    assert_eq!(rules_ref.lock().unwrap().len(), 1);
    assert_eq!(rules_ref.lock().unwrap()[0].2, 1);

    // 第 2 次：达到阈值 2 后，再次语音上屏「打开梦人」会自动校准成「打开猛人」
    assert_eq!(engine.commit_voice("打开梦人"), "打开梦人");
    engine.note_backspace();
    engine.note_backspace();
    engine.push('m');
    engine.push('e');
    engine.push('n');
    engine.push('g');
    engine.push('r');
    engine.push('e');
    engine.push('n');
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
    let cand = crate::Candidate {
        text: "猛人".to_owned(),
        kind: crate::CandidateKind::Chinese,
        syllables: vec!["meng".to_owned(), "ren".to_owned()],
        reading: None,
        translation: None,
        aux_code: None,
    };
    engine.commit(&cand);
    assert!(rules_ref.lock().unwrap().is_empty());

    // swap_session 不跨会话泄漏 voice_trace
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

    let cand_shi = crate::Candidate {
        text: "是".to_owned(),
        kind: crate::CandidateKind::Chinese,
        syllables: vec!["shi".to_owned()],
        reading: None,
        translation: None,
        aux_code: None,
    };

    // 第 1 次：整句上屏「猛人交易时最牛逼的交易软件」，句中只退格删 1 个字「时」并重打「是」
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

    // 第 2 次：累计到 2 次生效，之后再说自动校准，且不影响「时间」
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
fn fullwidth_arrow_ascii_hotwords_and_colloquial_smoothing() {
    let lex = VoiceLexicon::parse("交易时 ＝＞ 交易是\nDocker\nAntigravity\ndocker\n");
    assert_eq!(
        lex.replacements,
        vec![("交易时".to_owned(), "交易是".to_owned())]
    );
    assert_eq!(
        lex.ascii_hotwords,
        vec!["Docker".to_owned(), "Antigravity".to_owned()]
    );

    let dict = test_dict();
    let pinyin = CharPinyinMap::from_dictionary(&dict);
    let cfg = VoiceCalibrationConfig {
        enabled: true,
        use_user_words: true,
        auto_learn: true,
        smooth_colloquial: true,
    };
    let out = calibrate_text(
        "嗯，那个，用docker和antigravity做交易时测试，那个时候很快",
        cfg,
        &lex,
        &[],
        &[],
        &pinyin,
        &dict,
        &MockLm,
    );
    assert_eq!(out, "用Docker和Antigravity做交易是测试，那个时候很快");
}

#[test]
fn break_chain_overwrite_and_near_homophone_correction_all_learn() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    // 1. 鼠标点进句中触发 break_chain 后，未按退格直接覆盖纯汉字不再误学（防正常续打污染词库）；按退格后才学到
    assert_eq!(
        engine.commit_voice("猛人交易时最牛逼的交易软件"),
        "猛人交易时最牛逼的交易软件"
    );
    engine.break_chain();
    let cand_shi = crate::Candidate {
        text: "是".to_owned(),
        kind: crate::CandidateKind::Chinese,
        syllables: vec!["shi".to_owned()],
        reading: None,
        translation: None,
        aux_code: None,
    };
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

    // 2. 句中把近音错词「某人」改为「猛人」也应准确记录
    assert_eq!(
        engine.commit_voice("某人交易时最牛逼的交易软件"),
        "某人交易时最牛逼的交易软件"
    );
    engine.break_chain();
    engine.note_backspace();
    engine.note_backspace();
    let cand_mengren = crate::Candidate {
        text: "猛人".to_owned(),
        kind: crate::CandidateKind::Chinese,
        syllables: vec!["meng".to_owned(), "ren".to_owned()],
        reading: None,
        translation: None,
        aux_code: None,
    };
    engine.commit(&cand_mengren);
    assert!(
        rules_ref
            .lock()
            .unwrap()
            .iter()
            .any(|(w, r, _)| w == "某人" && r == "猛人")
    );
}

#[test]
fn custom_phrase_single_char_and_initial_near_homophone_correction_learn() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    assert_eq!(
        engine.commit_voice("某人交易时最牛逼的交易软件。"),
        "某人交易时最牛逼的交易软件。"
    );

    // 1. 未按退格直接打单字「猛」或自定义短语「是」，不再靠单字同声母或纯汉字无退格猜词误学
    let cand_meng = crate::Candidate {
        text: "猛".to_owned(),
        kind: crate::CandidateKind::Chinese,
        syllables: vec!["meng".to_owned()],
        reading: None,
        translation: None,
        aux_code: None,
    };
    engine.commit(&cand_meng);
    assert!(rules_ref.lock().unwrap().is_empty());

    // 2. 退格删字后，通过自定义短语（CandidateKind::Custom）把「时」改打成「是」可正常学到
    engine.commit_voice("猛人交易时最牛逼的交易软件。");
    engine.note_backspace();
    let cand_shi_custom = crate::Candidate {
        text: "是".to_owned(),
        kind: crate::CandidateKind::Custom(1),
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
fn explicit_long_hotword_calibrates_single_char_near_homophone() {
    let dict = test_dict();
    let pinyin = CharPinyinMap::from_dictionary(&dict);
    let lm = crate::sentence::NoLanguageModel;
    let lex = VoiceLexicon::parse("猛人交易\n");
    let config = VoiceCalibrationConfig::default();

    assert_eq!(
        calibrate_text(
            "某人交易时最牛逼的交易软件。",
            config,
            &lex,
            &[],
            &[],
            &pinyin,
            &dict,
            &lm,
        ),
        "猛人交易时最牛逼的交易软件。"
    );
    assert_eq!(
        calibrate_text(
            "某人说话很好听。",
            config,
            &lex,
            &[],
            &[],
            &pinyin,
            &dict,
            &lm,
        ),
        "某人说话很好听。"
    );
}

#[test]
fn mixed_ascii_han_corrections_auto_learn_with_and_without_backspace() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    let cand_bian = crate::Candidate {
        text: "币安".to_owned(),
        kind: crate::CandidateKind::Chinese,
        syllables: vec!["bi".to_owned(), "an".to_owned()],
        reading: None,
        translation: None,
        aux_code: None,
    };

    // 1. 不按退格直接选中 B安 覆盖改打 币安；句中同时存在 BTC / OKX 不应误匹配
    engine.commit_voice("B安和OKX的BTC合约现货。");
    engine.commit(&cand_bian);

    // 2. 不按退格直接选中 be安 覆盖改打 币安
    engine.commit_voice("be安的BTC合约。");
    engine.commit(&cand_bian);

    // 3. 退格删掉句尾 BM 后改打 币安
    engine.commit_voice("看看BM");
    engine.note_backspace();
    engine.note_backspace();
    engine.commit(&cand_bian);

    let learned = rules_ref.lock().unwrap();
    assert!(
        learned.iter().any(|(w, r, _)| w == "B安" && r == "币安"),
        "expected B安 => 币安, got {learned:?}"
    );
    assert!(
        learned.iter().any(|(w, r, _)| w == "be安" && r == "币安"),
        "expected be安 => 币安, got {learned:?}"
    );
    assert!(
        learned.iter().any(|(w, r, _)| w == "BM" && r == "币安"),
        "expected BM => 币安, got {learned:?}"
    );
    assert!(
        !learned.iter().any(|(w, _, _)| w == "BTC" || w == "OKX"),
        "must not mislearn BTC/OKX: {learned:?}"
    );
}

#[test]
fn explicit_mixed_rules_match_case_and_optional_spaces() {
    let dict = test_dict();
    let pinyin = CharPinyinMap::from_dictionary(&dict);
    let lm = crate::sentence::NoLanguageModel;
    let lex = VoiceLexicon::parse("B安 => 币安\np安 => 币安\nBon和 Ox => 币安和OKX\n");
    let config = VoiceCalibrationConfig::default();

    assert_eq!(
        calibrate_text("b安的BTC", config, &lex, &[], &[], &pinyin, &dict, &lm),
        "币安的BTC"
    );
    assert_eq!(
        calibrate_text("B 安和P 安", config, &lex, &[], &[], &pinyin, &dict, &lm),
        "币安和币安"
    );
    assert_eq!(
        calibrate_text(
            "bon和Ox合约，about不变",
            config,
            &lex,
            &[],
            &[],
            &pinyin,
            &dict,
            &lm
        ),
        "币安和OKX合约，about不变"
    );
}

#[test]
fn two_letter_ascii_before_han_auto_learns_without_touching_btc_okx() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    let cand_bian = crate::Candidate {
        text: "币安".to_owned(),
        kind: crate::CandidateKind::Chinese,
        syllables: vec!["bi".to_owned(), "an".to_owned()],
        reading: None,
        translation: None,
        aux_code: None,
    };

    engine.commit_voice("BR和OKX的BTC合约。");
    engine.commit(&cand_bian);

    engine.commit_voice("BI和OKX的BTC合约。");
    engine.commit(&cand_bian);

    engine.commit_voice("BM和OKX的BTC合约。");
    engine.commit(&cand_bian);

    let learned = rules_ref.lock().unwrap();
    assert!(
        learned.iter().any(|(w, r, _)| w == "BR" && r == "币安"),
        "expected BR => 币安, got {learned:?}"
    );
    assert!(
        learned.iter().any(|(w, r, _)| w == "BI" && r == "币安"),
        "expected BI => 币安, got {learned:?}"
    );
    assert!(
        learned.iter().any(|(w, r, _)| w == "BM" && r == "币安"),
        "expected BM => 币安, got {learned:?}"
    );
    assert!(
        !learned.iter().any(|(w, _, _)| w == "BTC" || w == "OKX"),
        "must not mislearn BTC/OKX: {learned:?}"
    );
}

#[test]
fn no_backspace_does_not_mislearn_pure_han_and_trims_rule_punct() {
    let learner = MemoryVoiceLearner::default();
    let rules_ref = learner.rules.clone();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    // 1. 未按退格直接续打纯汉字（不允许 -> 不允想 / 的时候 -> 的时后），绝不误学
    engine.commit_voice("不允许这样做");
    let cand_xiang = crate::Candidate {
        text: "想".to_owned(),
        kind: crate::CandidateKind::Chinese,
        syllables: vec!["xiang".to_owned()],
        reading: None,
        translation: None,
        aux_code: None,
    };
    engine.commit(&cand_xiang);
    assert!(rules_ref.lock().unwrap().is_empty());

    // 2. 带句末标点的词库规则（悠悠远程。 => UU远程），在句中也能命中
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

    // 3. prompt_hotwords 去重并过滤单字
    let lex2 = VoiceLexicon::parse("悠悠远程。 => UU远程\nA\n币安\nUU远程\n");
    let hotwords = lex2.prompt_hotwords(10);
    assert_eq!(hotwords, vec!["UU远程".to_owned(), "币安".to_owned()]);
}

#[test]
fn voice_hotwords_merges_four_local_sources_with_priority_and_limit() {
    struct UserWordLearner {
        words: Dictionary,
    }

    impl crate::Learner for UserWordLearner {
        fn record(&mut self, _candidate: &crate::Candidate) {}
        fn weight(&self, text: &str) -> u32 {
            match text {
                "高频词" => 15,
                "低频词" => 2,
                _ => 0,
            }
        }
        fn user_words(&self) -> Option<&Dictionary> {
            Some(&self.words)
        }
    }

    let user_words =
        Dictionary::parse("低频词\tdi pin ci\t50\n高频词\tgao pin ci\t10\n币安\tbi an\t99\n")
            .unwrap();
    let mut learner = MemoryVoiceLearner::default();
    learner.record_correction("猛仁", "猛人交易");
    learner.record_correction("猛仁", "猛人交易");

    let mut engine = Engine::new(test_dict())
        .with_learner(Box::new(UserWordLearner { words: user_words }))
        .with_voice_learner(Box::new(learner));
    engine.set_voice_lexicon(VoiceLexicon::parse("显式词 => GitHub\n币安\n"));
    engine
        .set_custom_phrases(vec![
            CustomPhrase::new("", "github\n短语热词\n"),
            CustomPhrase::new("mr", "编码短语"),
            CustomPhrase {
                enabled: false,
                ..CustomPhrase::new("", "禁用短语")
            },
        ])
        .unwrap();

    // 顺序必须为：1. voice_lexicon -> 2. voice_learner -> 3. custom_phrases (已去重 github) -> 4. user_words (高频优先)
    assert_eq!(
        engine.voice_hotwords(6),
        vec![
            "GitHub".to_owned(),
            "币安".to_owned(),
            "猛人交易".to_owned(),
            "短语热词".to_owned(),
            "编码短语".to_owned(),
            "高频词".to_owned(),
        ]
    );
    // 截断生效且不含被低频或禁用挤占的词
    assert_eq!(
        engine.voice_hotwords_csv(3).as_deref(),
        Some("GitHub,币安,猛人交易")
    );
    // 私密模式绝不泄露任何热词
    engine.set_private(true);
    assert!(engine.voice_hotwords(32).is_empty());
}
