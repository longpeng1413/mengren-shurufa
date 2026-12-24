//! 本机真实踩坑语料全量回归测试：覆盖“自己人反向改毁正确词”“跨词界误杀”
//! “锁定区间乱序”“口语顺滑与标点归一化”“空词库短路”与“双端噪声卫生”。

use qingjian_dictionary::Dictionary;

use super::{MemoryVoiceLearner, MockLm, WeightedUserWordLearner, test_dict};
use crate::Engine;
use crate::voice_calib::{
    CharPinyinMap, VoiceCalibrationConfig, VoiceLearner, VoiceLexicon, calibrate_text,
    is_meaningful_voice_text,
};

/// 回归 1 & 2：
/// - `走底级别`（含 `走的级别 => 走底级别` + `user-words` 毒药 `的级别`/`底的`）必须保留 `走底级别`；
/// - `走的级别` / `周的级别` / `轴的级别` 必须修正为 `走底级别`。
#[test]
fn regression_zoudi_jibie_protected_and_homophones_corrected() {
    let user_words = Dictionary::parse(
        "的级别\tdi ji bie\t900\n\
         底的\tdi de\t900\n\
         走的级别\tzou de ji bie\t900\n",
    )
    .unwrap();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_learner(Box::new(WeightedUserWordLearner {
            words: user_words,
            weights: vec![
                ("的级别".to_owned(), 50),
                ("底的".to_owned(), 50),
                ("走的级别".to_owned(), 50),
            ],
        }));
    engine.set_voice_lexicon(VoiceLexicon::parse("走的级别 => 走底级别\n"));

    // 1. 原文已正确识别出「走底级别」，绝不被毒药「的级别」「底的」反向改毁
    assert_eq!(engine.preview_voice("走底级别"), "走底级别");
    assert_eq!(engine.preview_voice("看走底级别走势"), "看走底级别走势");

    // 2. 错词与平翘舌/近音变体全部修正为「走底级别」
    assert_eq!(engine.preview_voice("走的级别"), "走底级别");
    assert_eq!(engine.preview_voice("周的级别"), "走底级别");
    assert_eq!(engine.preview_voice("轴的级别"), "走底级别");

    // 直接调用 calibrate_text 传入毒药也必须 100% 防守
    let dict = test_dict();
    let pinyin = CharPinyinMap::from_dictionary(&dict);
    let lex = VoiceLexicon::parse("走的级别 => 走底级别\n");
    let poisons = vec!["的级别".to_owned(), "底的".to_owned()];
    assert_eq!(
        calibrate_text(
            "走底级别",
            VoiceCalibrationConfig::default(),
            &lex,
            &[],
            &poisons,
            &pinyin,
            &dict,
            &MockLm,
        ),
        "走底级别"
    );
}

/// 回归 3：`精准的识别`（含 `是别 => 识别` + `user-words` 毒药 `的是`）必须保留 `精准的识别`。
#[test]
fn regression_jingzhun_de_shibie_never_corrupted_by_deshi_poison() {
    let user_words = Dictionary::parse("的是\tde shi\t900\n").unwrap();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_learner(Box::new(WeightedUserWordLearner {
            words: user_words,
            weights: vec![("的是".to_owned(), 80)],
        }));
    engine.set_voice_lexicon(VoiceLexicon::parse("是别 => 识别\n"));

    assert_eq!(engine.preview_voice("精准的识别"), "精准的识别");
    assert_eq!(engine.preview_voice("精准的是别"), "精准的识别");

    let dict = test_dict();
    let pinyin = CharPinyinMap::from_dictionary(&dict);
    let lex = VoiceLexicon::parse("是别 => 识别\n");
    assert_eq!(
        calibrate_text(
            "精准的识别",
            VoiceCalibrationConfig::default(),
            &lex,
            &[],
            &["的是".to_owned()],
            &pinyin,
            &dict,
            &MockLm,
        ),
        "精准的识别"
    );
}

/// 回归 4：`怎么办`（含 `怎么版 => 怎么办` + `user-words` 毒药 `怎么版`）必须保留 `怎么办`。
#[test]
fn regression_zenmeban_never_reverted_to_zenmeban_wrong_char() {
    let user_words = Dictionary::parse("怎么版\tzen me ban\t900\n").unwrap();
    let mut engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_learner(Box::new(WeightedUserWordLearner {
            words: user_words,
            weights: vec![("怎么版".to_owned(), 99)],
        }));
    engine.set_voice_lexicon(VoiceLexicon::parse("怎么版 => 怎么办\n"));

    assert_eq!(engine.preview_voice("怎么办"), "怎么办");
    assert_eq!(engine.preview_voice("现在怎么办"), "现在怎么办");
    assert_eq!(engine.preview_voice("现在怎么版"), "现在怎么办");
}

/// 回归 5 & 6：
/// - `交易时间段`、`交易时段`（含自学习 `交易时 => 交易是`）必须保留原词；
/// - `第一版`（含自学习 `一版 => 原版`）必须保留 `第一版`。
#[test]
fn regression_learned_short_rules_never_split_segmented_words() {
    let mut learner = MemoryVoiceLearner::default();
    for _ in 0..2 {
        learner.record_correction("交易时", "交易是");
        learner.record_correction("一版", "原版");
    }
    let engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    // 跨词界切开「时间段」/「交易时间」/「时段」/「第一」/「第一版」：全部拦截不误杀
    assert_eq!(engine.preview_voice("交易时间段"), "交易时间段");
    assert_eq!(engine.preview_voice("交易时段"), "交易时段");
    assert_eq!(engine.preview_voice("第一版"), "第一版");

    // 合法整词边界仍然生效
    assert_eq!(
        engine.preview_voice("猛人交易时最牛逼的交易软件"),
        "猛人交易是最牛逼的交易软件"
    );
}

/// 回归 7：`locked_ranges` 乱序回归（ASCII 热词与中文显式替换交错不漏锁、不拆单字）。
#[test]
fn regression_interleaved_ascii_and_chinese_locked_ranges_stay_ordered() {
    let dict = test_dict();
    let pinyin = CharPinyinMap::from_dictionary(&dict);
    let lex = VoiceLexicon::parse(
        "Docker\n\
         扣得 => Claude\n\
         猛人输入法\n\
         走的级别 => 走底级别\n",
    );

    // ASCII 热词在中文显式替换之前：旧实现 push 后乱序会导致后续汉字被拆成单字或漏锁
    let out = calibrate_text(
        "用docker和扣得打开梦人输入法看走底级别和周的级别",
        VoiceCalibrationConfig::default(),
        &lex,
        &[],
        &["的级别".to_owned()],
        &pinyin,
        &dict,
        &MockLm,
    );
    assert_eq!(out, "用Docker和Claude打开猛人输入法看走底级别和走底级别");
}

/// 回归 8：口语顺滑边界 + 标点归一化 + 空词库不短路。
#[test]
fn regression_empty_lexicon_still_runs_smoothing_punctuation_and_version_itn() {
    let mut engine = Engine::new(test_dict()).with_language_model(Box::new(MockLm));
    engine.set_voice_calibration(VoiceCalibrationConfig {
        enabled: true,
        use_user_words: false,
        auto_learn: false,
        smooth_colloquial: true,
    });

    // 词库全空时依然运行：先标点归一化再口语顺滑（覆盖「嗯，，你好」）+ 版本号 ITN
    assert_eq!(
        engine.preview_voice("，嗯，升级到零点六点九版本。。"),
        "升级到0.6.9版本。"
    );
    assert_eq!(engine.preview_voice("嗯，，你好"), "你好");
    assert_eq!(engine.preview_voice(", hello"), "hello");
    assert_eq!(engine.preview_voice("那个 Docker"), "那个 Docker");
    assert_eq!(engine.preview_voice("那个 AI 很好用"), "那个 AI 很好用");
    assert_eq!(engine.preview_voice("我说，那个。"), "我说，那个。");
    assert_eq!(engine.preview_voice("好吧。嗯？你去哪"), "好吧。嗯？你去哪");
    assert_eq!(engine.preview_voice("嗯。"), "嗯。");
    assert_eq!(engine.preview_voice("啊？"), "啊？");
    assert_eq!(engine.preview_voice("嗯，我觉得可以"), "我觉得可以");

    // 标点归一化保留省略号及后随标点、双点范围/路径、缩写后逗号与版本号小数点
    assert_eq!(
        engine.preview_voice("。第一点。，第二点？？等等……0.6.9..."),
        "第一点。第二点？等等……0.6.9..."
    );
    assert_eq!(engine.preview_voice("really...?"), "really...?");
    assert_eq!(engine.preview_voice("wait...!"), "wait...!");
    assert_eq!(engine.preview_voice("真的...？"), "真的...？");
    assert_eq!(engine.preview_voice("well..., ok"), "well..., ok");
    assert_eq!(engine.preview_voice("../src 1..10"), "../src 1..10");
    assert_eq!(engine.preview_voice("a, etc., b"), "a, etc., b");
    assert_eq!(engine.preview_voice("、太好了！！，，"), "太好了！");
}

/// 词库残留旧热词 `X` 时，绝不能锁死同词库显式替换 `X => Y`。
#[test]
fn regression_stale_hotword_never_blocks_explicit_replacement_from_same_word() {
    let dict = test_dict();
    let pinyin = CharPinyinMap::from_dictionary(&dict);
    let lex = VoiceLexicon::parse("猛仁\n猛仁 => 猛人\n");
    let out = calibrate_text(
        "打开猛仁",
        VoiceCalibrationConfig::default(),
        &lex,
        &[],
        &[],
        &pinyin,
        &dict,
        &MockLm,
    );
    assert_eq!(out, "打开猛人");
}

/// 双端共享有效文字门禁测试：拦截孤立标点与韩文字母底噪，放行正常多语种文字。
#[test]
fn meaningful_voice_text_blocks_noise_and_orphan_punctuation() {
    for noise in ["", "   ", "ㄱ.", "ㄱ.ㄱ.", "。", "…", " ? ", "ᄀ", "，，"] {
        assert!(!is_meaningful_voice_text(noise), "should reject {noise:?}");
    }
    for valid in ["你好", "ok", "0.6.9", "こんにちは", "안녕", "Ünïcode", "１"] {
        assert!(is_meaningful_voice_text(valid), "should accept {valid:?}");
    }

    let mut engine = Engine::new(test_dict());
    assert_eq!(engine.preview_voice("ㄱ."), "");
    assert_eq!(engine.commit_voice("。"), "");
}

#[test]
fn regression_learned_ascii_rule_enforces_word_boundaries_case_insensitively() {
    let mut learner = MemoryVoiceLearner::default();
    for _ in 0..2 {
        learner.record_correction("Cloud", "Claude");
    }
    let engine = Engine::new(test_dict())
        .with_language_model(Box::new(MockLm))
        .with_voice_learner(Box::new(learner));

    assert_eq!(engine.preview_voice("打开iCloud同步"), "打开iCloud同步");
    assert_eq!(
        engine.preview_voice("配置Cloudflare节点"),
        "配置Cloudflare节点"
    );
    assert_eq!(
        engine.preview_voice("用cloud写代码，再开Cloud，不动iCloud和Cloudflare"),
        "用Claude写代码，再开Claude，不动iCloud和Cloudflare"
    );
}
