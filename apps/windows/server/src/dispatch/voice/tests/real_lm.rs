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

    // 真实 dict.qj + lm.qj 下的中文数字 ITN 端到端回归（含显式热词锁定、正例必转、反例零误杀与幂等性）
    engine.set_voice_lexicon(VoiceLexicon::parse(
        "走的级别 => 走底级别\n二反转\n归零轴\n",
    ));
    let itn_positive = [
        ("二零二六年十二月十七日", "2026年12月17日"),
        ("百分之三点五", "3.5%"),
        ("百分之五十", "50%"),
        ("负百分之二点五", "-2.5%"),
        ("三点一四", "3.14"),
        ("零点五", "0.5"),
        ("负五度", "-5度"),
        ("下午三点半", "下午3点半"),
        ("三点十五分", "3点15分"),
        ("十五分钟级别", "15分钟级别"),
        ("三十分钟", "30分钟"),
        ("中证一千", "中证1000"),
        ("两百日均线", "200日均线"),
        ("两千五百元", "2500元"),
        ("三万五千二百", "35200"),
        ("三万五", "3.5万"),
        ("一点五亿", "1.5亿"),
        ("一二三四五", "12345"),
        ("零零零三零零", "000300"),
        ("五倍", "5倍"),
        ("三百毫秒", "300毫秒"),
        ("壹佰贰拾元", "120元"),
        ("第十二集", "第12集"),
        ("零点六点一零", "0.6.10"),
        (
            "看十五分钟级别的二反转和归零轴",
            "看15分钟级别的二反转和归零轴",
        ),
        ("背负十万元", "背负10万元"),
        ("欺负三岁小孩", "欺负3岁小孩"),
        ("辜负五年青春", "辜负5年青春"),
        ("担负二十人", "担负20人"),
        ("正负五度", "正负5度"),
        ("正负百分之五", "正负5%"),
        ("误差正负零点五", "误差正负0.5"),
        ("十五千克", "15千克"),
        ("二十五千米", "25千米"),
        ("三十二千克", "32千克"),
        ("一百零五千瓦", "105千瓦"),
        ("五十千克", "50千克"),
        ("一点五千米", "1.5千米"),
        ("零点五千克", "0.5千克"),
        ("三点二千瓦", "3.2千瓦"),
        ("十二点零五", "12点05"),
        ("下午三点零五", "下午3点05"),
        ("早上八点零五", "早上8点05"),
        ("下午两点十分", "下午2点10分"),
        ("上午十点十分", "上午10点10分"),
        ("一点五十元", "1.50元"),
        ("两点三十块", "2.30块"),
        ("一点十五倍", "1.15倍"),
        ("涨了三点五点位", "涨了3.5点位"),
        ("跌了零点五点位", "跌了0.5点位"),
        ("百分之三点五点位", "3.5%点位"),
        ("下午三点十五楼见", "下午3点15楼见"),
        ("上午十点十二楼开会", "上午10点12楼开会"),
        ("中午十二点三十度", "中午12点30度"),
        ("下午三点二十五度", "下午3点25度"),
        ("早上八点十五度", "早上8点15度"),
        ("晚上八点三十岁生日", "晚上8点30岁生日"),
        ("这两点二十页写不完", "这两点20页写不完"),
        ("负十度", "-10度"),
        ("负十元", "-10元"),
        ("负十倍", "-10倍"),
        ("零下五度", "零下5度"),
        ("五日线", "5日线"),
        ("十日线", "10日线"),
        ("从一月到三月", "从1月到3月"),
        ("一月和二月", "1月和2月"),
        ("放肆十分钟", "放肆10分钟"),
        ("与虎为伍十年", "与虎为伍10年"),
        ("水陆十公里", "水陆10公里"),
        ("零点六点二一直很稳", "0.6.2一直很稳"),
        ("零点六点二一下就好了", "0.6.2一下就好了"),
        ("零点六点二一般不卡", "0.6.2一般不卡"),
        ("一点零点零一直很好用", "1.0.0一直很好用"),
        ("升级到零点六点一零一天了", "升级到0.6.10一天了"),
        ("零点六点九陆陆续续更新", "0.6.9陆陆续续更新"),
        ("关键一点一分钟讲完", "关键一点1分钟讲完"),
    ];
    for (input, expected) in itn_positive {
        assert_eq!(
            engine.preview_voice(input),
            expected,
            "real lm ITN input={input}"
        );
    }

    let itn_negative = [
        "一心一意",
        "三心二意",
        "七上八下",
        "不三不四",
        "一模一样",
        "十全十美",
        "万无一失",
        "千方百计",
        "一五一十",
        "测试一下",
        "给我发一个文件",
        "一起去",
        "一般情况",
        "万一失败",
        "十分满意",
        "我一点都不急",
        "好一点",
        "归零轴",
        "清零",
        "零件",
        "第一版",
        "第一点。第二点？",
        "找张三",
        "星期三",
        "周五",
        "七八个",
        "两三个",
        "三五个",
        "十几个",
        "五四运动",
        "二反转",
        "两三千",
        "五六百",
        "十五六岁",
        "二十几岁",
        "登陆元宇宙",
        "这两点十分重要",
        "有两点十分关键",
        "一点二点三点",
        "零点一点二点",
        "上午九点十点十一点都有空",
        "下午三点四点五点都行",
        "二十零",
        "一百零",
        "十万零",
        "两亿零",
        "读书拾零",
        "零十",
        "零万",
        "零亿",
        "零五百",
        "重拾一贯作风",
        "重拾一点信心",
        "捡拾一片落叶",
        "百分之零点几",
        "百分之三点几",
        "百分之一点多",
        "负百分之三点几",
        "十五六万",
        "二十七八万",
        "十二三亿",
        "一百五六十",
        "一千两三百",
        "一万两三千",
        "两百七八十",
        "三四五百块",
        "百八十",
        "千八百",
        "数十万",
        "数十年",
        "数十亿",
        "数十倍",
        "数十分钟",
        "大三周一有课",
        "初二周五放假",
        "海陆分界线",
        "零元购",
        "两点一线",
        "三点一线",
        "一点一滴",
        "这两点一天说不完",
        "有三点一页写不下",
        "最后一点一年后验证",
        "英语四六级",
        "四六级",
        "三天两头",
        "五十步笑百步",
        "三步并作两步",
        "一目十行",
        "五月天",
        "十一国庆节",
    ];
    for keep in itn_negative {
        assert_eq!(engine.preview_voice(keep), keep, "real lm ITN keep={keep}");
    }

    // 无词库（未锁定态）下的真实 lm.qj 回归：验证「归零轴」及高危反例不依赖显式锁定同样 100% 安全
    engine.set_voice_lexicon(VoiceLexicon::default());
    for (input, expected) in [
        ("归零轴", "归零轴"),
        ("这两点十分重要", "这两点十分重要"),
        ("背负十万元", "背负10万元"),
        ("海陆分界线", "海陆分界线"),
        ("大三周一有课", "大三周一有课"),
        ("数十万", "数十万"),
        ("十五六万", "十五六万"),
        ("零元购", "零元购"),
    ] {
        assert_eq!(
            engine.preview_voice(input),
            expected,
            "real lm unlocked ITN input={input}"
        );
    }

    // 真实 lm.qj 下「下午三点二十万达广场见」绝不可产出 3.20
    let wanda = engine.preview_voice("下午三点二十万达广场见");
    assert!(
        wanda == "下午3点20万达广场见" || wanda == "下午3点二十万达广场见",
        "unexpected real lm ITN output: {wanda}"
    );

    let idempotent = "2026年12月17日 3.5% 中证1000 0.6.10";
    assert_eq!(engine.preview_voice(idempotent), idempotent);
}
