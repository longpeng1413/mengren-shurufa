//! ASR Prompt 热词治理测试：上限 16、优先级、倒序最新优先、日常高频词与带码/用户造词隔离。

use qingjian_dictionary::Dictionary;

use super::{MemoryVoiceLearner, MockLm, WeightedUserWordLearner, test_dict};
use crate::voice_calib::{VoiceLearner, VoiceLexicon};
use crate::{CustomPhrase, Engine};

#[test]
fn default_voice_hotwords_limit_is_16() {
    assert_eq!(Engine::DEFAULT_VOICE_HOTWORDS, 16);
}

#[test]
fn voice_hotwords_priority_reverse_custom_phrases_and_filters_common_words() {
    let user_words =
        Dictionary::parse("用户造词\tyong hu zao ci\t50\n高频造词\tgao pin zao ci\t99\n").unwrap();
    let mut learner = MemoryVoiceLearner::default();
    // 常见日常词（全部在 MockLm 中高概率）：绝不允许占 ASR Prompt 槽位
    for common in ["打开", "地方", "提升", "原版", "问题", "意思"] {
        learner.record_correction("错词", common);
        learner.record_correction("错词", common);
    }
    // 首尾含虚词的碎片：绝不入 Prompt
    learner.record_correction("交易时", "交易是");
    learner.record_correction("交易时", "交易是");
    learner.record_correction("走的", "的级别");
    learner.record_correction("走的", "的级别");
    // 真正的专有自学习正词（不在 MockLm 高频词里，且 2..=10 字符无首尾虚词）
    learner.record_correction("猛仁", "猛人交易");
    learner.record_correction("猛仁", "猛人交易");

    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_learner(Box::new(WeightedUserWordLearner {
            words: user_words,
            weights: vec![("高频造词".to_owned(), 20), ("用户造词".to_owned(), 10)],
        }))
        .with_voice_learner(Box::new(learner));

    engine.set_voice_lexicon(VoiceLexicon::parse("显式词 => GitHub\n币安\n"));
    engine
        .set_custom_phrases(vec![
            CustomPhrase::new("", "旧语音词"),
            CustomPhrase::new("mr", "编码短语"),
            CustomPhrase::new("kd", "扣得 => Claude"),
            CustomPhrase::new("", "github\n中段语音词\n"),
            CustomPhrase {
                enabled: false,
                ..CustomPhrase::new("", "禁用短语")
            },
            CustomPhrase::new("", "新加专词"),
            CustomPhrase::new("", "超长超过十个字的热词不应该进槽位"),
        ])
        .unwrap();

    // 优先级：
    // 1. voice_lexicon (GitHub, 币安)
    // 2. custom_phrases 显式 `=>` 规则正词（含带码短语 `kd -> 扣得 => Claude`），优先于普通无码常用语
    // 3. custom_phrases 无编码倒序 (新加专词 -> 中段语音词 -> 旧语音词；github 已去重；超长和禁用过滤)
    // 4. 高置信自学习正词经高频日常词+虚词过滤 (猛人交易)
    // 普通无 `=>` 带码短语（编码短语）与 user-words（高频造词、用户造词）彻底移出 ASR Prompt！
    assert_eq!(
        engine.voice_hotwords(Engine::DEFAULT_VOICE_HOTWORDS),
        vec![
            "GitHub".to_owned(),
            "币安".to_owned(),
            "Claude".to_owned(),
            "新加专词".to_owned(),
            "中段语音词".to_owned(),
            "旧语音词".to_owned(),
            "猛人交易".to_owned(),
        ]
    );
    // 带码的 `扣得 => Claude` 在阶段 A 显式替换中同样生效
    assert_eq!(engine.preview_voice("用扣得写代码"), "用Claude写代码");
    assert_eq!(
        engine.voice_hotwords_csv(3).as_deref(),
        Some("GitHub,币安,Claude")
    );

    // 私密模式绝不泄露任何热词
    engine.set_private(true);
    assert!(
        engine
            .voice_hotwords(Engine::DEFAULT_VOICE_HOTWORDS)
            .is_empty()
    );
}

#[test]
fn voice_hotwords_caps_at_default_16_with_newest_custom_phrases_first() {
    let mut engine = Engine::new(test_dict()).with_language_model(Box::new(MockLm));
    let phrases: Vec<CustomPhrase> = (1..=25)
        .map(|i| CustomPhrase::new("", &format!("专词{i:02}")))
        .collect();
    engine.set_custom_phrases(phrases).unwrap();

    let hotwords = engine.voice_hotwords(Engine::DEFAULT_VOICE_HOTWORDS);
    assert_eq!(hotwords.len(), 16);
    // Windows 末尾新增：最新添加的「专词25」稳居第一位，早期的「专词01」被淘汰
    assert_eq!(hotwords[0], "专词25");
    assert_eq!(hotwords[15], "专词10");
    assert!(!hotwords.iter().any(|w| w == "专词01"));

    // Android 头部新增（PhraseBook::insert(0, ...)）：开启 newest_first 后头部最新条稳居前 16 槽
    engine.set_voice_phrases_newest_first(true);
    let android_phrases: Vec<CustomPhrase> = (1..=25)
        .rev()
        .map(|i| CustomPhrase::new("", &format!("安卓词{i:02}")))
        .collect();
    engine.set_custom_phrases(android_phrases).unwrap();
    let android_hotwords = engine.voice_hotwords(Engine::DEFAULT_VOICE_HOTWORDS);
    assert_eq!(android_hotwords.len(), 16);
    assert_eq!(android_hotwords[0], "安卓词25");
    assert_eq!(android_hotwords[15], "安卓词10");
    assert!(!android_hotwords.iter().any(|w| w == "安卓词01"));
}

#[test]
fn explicit_arrow_rules_outrank_plain_codeless_phrases_in_prompt() {
    let mut engine = Engine::new(test_dict()).with_language_model(Box::new(MockLm));
    let mut phrases: Vec<CustomPhrase> = (1..=20)
        .map(|i| CustomPhrase::new("", &format!("常用词{i:02}")))
        .collect();
    // 较早添加的显式 `=>` 规则（无码与带码）即使在 20 条普通无码常用语之外，也必须稳居前 16 槽最前排
    phrases.insert(0, CustomPhrase::new("", "悠悠远程 => UU远程"));
    phrases.insert(0, CustomPhrase::new("kd", "扣得 => Claude"));
    engine.set_custom_phrases(phrases).unwrap();

    let hotwords = engine.voice_hotwords(Engine::DEFAULT_VOICE_HOTWORDS);
    assert_eq!(hotwords.len(), 16);
    assert_eq!(hotwords[0], "UU远程");
    assert_eq!(hotwords[1], "Claude");
    assert_eq!(hotwords[2], "常用词20");
}

#[test]
fn prompt_hotword_gate_filters_length_and_edge_particles() {
    let lex = VoiceLexicon::parse(
        "悠悠远程。 => UU远程\n\
         A\n\
         币安\n\
         K线\n\
         UU远程\n\
         的级别\n\
         走底了\n\
         就在这里\n\
         这个词长度超过十个字符了\n",
    );
    assert_eq!(
        lex.prompt_hotwords(16),
        vec!["UU远程".to_owned(), "币安".to_owned(), "K线".to_owned()]
    );
}
