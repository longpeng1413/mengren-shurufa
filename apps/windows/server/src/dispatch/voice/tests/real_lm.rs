//! 面向本机真实产品词库（`dict.qj`）与语言模型（`lm.qj`）的端到端语音校准回归验证。

use qingjian_core::{Engine, VoiceLearner, VoiceLexicon};
use qingjian_dictionary::Dictionary;

#[test]
fn real_product_lm_and_dict_pass_voice_regressions_when_present() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let dict_path = root.join("data/generated/dict.qj");
    let lm_path = root.join("data/generated/lm.qj");
    if !dict_path.is_file() || !lm_path.is_file() {
        return;
    }
    let dict = Dictionary::from_path(&dict_path).unwrap();
    let lm = qingjian_lm::BigramModel::from_path(&lm_path).unwrap();
    let pinyin = qingjian_core::voice_calib::CharPinyinMap::from_dictionary(&dict);
    // `的=di` (0.21%) 被彻底封死；8 个高频合法第二读音（7.4%~19.8%）全部保留在主读音内
    assert_eq!(pinyin.primary_readings('的').len(), 1);
    assert_eq!(pinyin.primary_readings('的')[0].as_ref(), "de");
    for (ch, second) in [
        ('血', "xie"),
        ('乐', "yue"),
        ('重', "chong"),
        ('觉', "jiao"),
        ('弹', "tan"),
        ('得', "dei"),
        ('差', "chai"),
        ('行', "hang"),
    ] {
        assert!(
            pinyin
                .primary_readings(ch)
                .iter()
                .any(|r| r.as_ref() == second),
            "expected primary reading {ch}={second}, got {:?}",
            pinyin.primary_readings(ch)
        );
    }

    let mut engine = Engine::new(dict).with_language_model(Box::new(lm));
    engine.set_voice_lexicon(VoiceLexicon::parse(
        "走的级别 => 走底级别\n是别 => 识别\n怎么版 => 怎么办\n大开\n圆板\n",
    ));
    let cases = [
        ("走底级别", "走底级别"),
        ("走的级别", "走底级别"),
        ("周的级别", "走底级别"),
        ("轴的级别", "走底级别"),
        ("精准的识别", "精准的识别"),
        ("怎么办", "怎么办"),
        ("今天打开原版软件", "今天打开原版软件"),
    ];
    for (input, expected) in cases {
        assert_eq!(engine.preview_voice(input), expected, "input={input}");
    }

    struct CommonLearned;
    impl VoiceLearner for CommonLearned {
        fn record_correction(&mut self, _: &str, _: &str) -> u32 {
            2
        }
        fn active_rules(&self) -> Vec<(String, String)> {
            let mut rules: Vec<(String, String)> = ["打开", "地方", "提升", "原版", "问题", "意思"]
                .into_iter()
                .map(|w| ("错".into(), w.into()))
                .collect();
            rules.extend([
                ("交易时".into(), "交易是".into()),
                ("一版".into(), "原版".into()),
                ("猛仁".into(), "猛人交易".into()),
            ]);
            rules
        }
    }
    engine.set_voice_learner(Box::new(CommonLearned));
    for keep in ["交易时间段", "交易时段", "第一版"] {
        assert_eq!(engine.preview_voice(keep), keep);
    }
    let prompt = engine.voice_hotwords(Engine::DEFAULT_VOICE_HOTWORDS);
    assert!(
        ["打开", "地方", "提升", "原版", "问题", "意思"]
            .iter()
            .all(|w| !prompt.iter().any(|p| p == w))
    );
    assert!(prompt.iter().any(|w| w == "猛人交易"));
}
