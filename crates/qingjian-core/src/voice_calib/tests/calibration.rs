//! 词库解析、基础同音/模糊音/近音校准、ASCII 热词与短语联动测试。

use super::{MockLm, test_dict};
use crate::voice_calib::{CharPinyinMap, VoiceCalibrationConfig, VoiceLexicon, calibrate_text};
use crate::{CustomPhrase, Engine};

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
fn pinyin_distinguishes_primary_vs_rare_readings_and_tightens_near_homophone() {
    let dict = test_dict();
    let pinyin = CharPinyinMap::from_dictionary(&dict);

    // `的` 主读音是 de（900），罕见次读音 di（20，2.2%）不入主读音，自动词表绝不允许 `底` 配 `的`
    assert_eq!(pinyin.primary_readings('的').len(), 1);
    assert_eq!(pinyin.primary_readings('的')[0].as_ref(), "de");
    assert!(!pinyin.is_primary_homophone(&['底'], &['的']));
    // `长` 两个读音 chang(700) / zhang(500) 占比高，均为常见主读音
    assert_eq!(pinyin.primary_readings('长').len(), 2);

    // 1/16 (6.25%) 阈值精确校验：5.0% 合成罕见音被拒，7.4%~19.8% 常见合法第二读音完整保留
    let ratio_dict = qingjian_dictionary::Dictionary::parse(
        "罕\than\t1000\n\
         罕\tkan\t50\n\
         行\txing\t1000\n\
         行\thang\t74\n\
         差\tcha\t1000\n\
         差\tchai\t108\n\
         血\txue\t1000\n\
         血\txie\t198\n",
    )
    .unwrap();
    let ratio_pinyin = CharPinyinMap::from_dictionary(&ratio_dict);
    assert_eq!(ratio_pinyin.primary_readings('罕').len(), 1);
    assert!(
        ratio_pinyin
            .primary_readings('行')
            .iter()
            .any(|r| r.as_ref() == "hang")
    );
    assert!(
        ratio_pinyin
            .primary_readings('差')
            .iter()
            .any(|r| r.as_ref() == "chai")
    );
    assert!(
        ratio_pinyin
            .primary_readings('血')
            .iter()
            .any(|r| r.as_ref() == "xie")
    );

    // 禁止仅凭同声母把 `发(fa)` 配成 `风(feng)`
    assert!(!pinyin.is_near_char('发', '风'));
    assert!(!pinyin.is_near_homophone(&['发', '人'], &['风', '人']));
    // 允许合理近音 `某(mou)` vs `猛(meng)`
    assert!(pinyin.is_near_homophone(&['某', '人'], &['猛', '人']));

    // 补齐 n/l 与 f/h 常见模糊音
    assert!(pinyin.is_homophone(&['南'], &['兰'], true));
    assert!(pinyin.is_homophone(&['福'], &['湖'], true));
    assert!(!pinyin.is_primary_homophone(&['南'], &['兰']));
    assert!(!pinyin.is_primary_homophone(&['福'], &['湖']));
}
