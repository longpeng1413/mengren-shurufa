//! 分段器与跨段标点衔接单元测试。

use super::join::{join, join_with_cut_kind, strip_leading_orphan_punct};
use super::{
    AUTOREGRESSIVE_MAX_SEGMENT, CutKind, Segmenter, has_any_sound, has_tail_speech,
    normalize_low_gain, quietest, trim_edge_silence,
};

#[test]
fn joins_complete_sentences_and_english_spacing() {
    assert_eq!(
        join("今天天气真不错。", "明天我们去爬山。"),
        "今天天气真不错。明天我们去爬山。"
    );
    assert_eq!(join("hello", "world"), "hello world");
    assert_eq!(join("", " 好 "), "好");
    assert_eq!(join("好", ""), "好");
}

#[test]
fn pause_cut_preserves_normal_chinese_endings_and_questions() {
    let preserved = [
        ("已经结束了。", "明天继续。", "已经结束了。明天继续。"),
        ("我知道了。", "谢谢。", "我知道了。谢谢。"),
        ("完全没问题的。", "你放心。", "完全没问题的。你放心。"),
        ("这样安排可以。", "我同意。", "这样安排可以。我同意。"),
        ("顺利落地。", "下一步开始。", "顺利落地。下一步开始。"),
        ("问题依然存在。", "需要排查。", "问题依然存在。需要排查。"),
        ("明白了。", "我马上改。", "明白了。我马上改。"),
        ("好的。", "没问题。", "好的。没问题。"),
        ("收到。", "这就去办。", "收到。这就去办。"),
        ("你是怎么想的？", "说说看。", "你是怎么想的？说说看。"),
        ("怎么了？", "没事吧。", "怎么了？没事吧。"),
        ("值不值得？", "再想想。", "值不值得？再想想。"),
        ("太好了！", "恭喜。", "太好了！恭喜。"),
        ("欢迎参与！", "请报名。", "欢迎参与！请报名。"),
        (
            "之前讨论过。",
            "但是我们改了方案。",
            "之前讨论过。但是我们改了方案。",
        ),
        ("这毫无根据。", "不要相信。", "这毫无根据。不要相信。"),
        ("Hello world.", "How are you?", "Hello world. How are you?"),
    ];
    for (head, tail, expected) in preserved {
        assert_eq!(
            join_with_cut_kind(head, tail, CutKind::Pause),
            expected,
            "Pause cut must preserve normal punctuation for ({head}, {tail})"
        );
    }
}

#[test]
fn pause_cut_only_downgrades_narrow_leading_prepositions_and_conjunctions() {
    assert_eq!(
        join_with_cut_kind("关于？", "自定义短语", CutKind::Pause),
        "关于，自定义短语"
    );
    assert_eq!(
        join_with_cut_kind("关于。", "自定义短语", CutKind::Pause),
        "关于，自定义短语"
    );
    assert_eq!(
        join_with_cut_kind("如果。", "明天不下雨", CutKind::Pause),
        "如果，明天不下雨"
    );
    assert_eq!(
        join_with_cut_kind("按照。", "最新规范执行", CutKind::Pause),
        "按照，最新规范执行"
    );
    assert_eq!(
        join_with_cut_kind("根据.", "现场实测数据", CutKind::Pause),
        "根据，现场实测数据"
    );
}

#[test]
fn forced_cut_downgrades_period_and_preserves_question_and_exclamation() {
    assert_eq!(
        join_with_cut_kind(
            "爱喝自制的刘奶奶榴莲牛奶的。",
            "骨质疏松症患者",
            CutKind::Forced
        ),
        "爱喝自制的刘奶奶榴莲牛奶的骨质疏松症患者"
    );
    assert_eq!(
        join_with_cut_kind(
            "打败四十四只石狮子。",
            "之后碰到年年练牛羊的牛郎。",
            CutKind::Forced
        ),
        "打败四十四只石狮子，之后碰到年年练牛羊的牛郎。"
    );
    assert_eq!(
        join_with_cut_kind("已经完成测试.", "下一步继续", CutKind::Forced),
        "已经完成测试，下一步继续"
    );
    assert_eq!(
        join_with_cut_kind("We check the server.", "tomorrow morning", CutKind::Forced),
        "We check the server, tomorrow morning"
    );
    assert_eq!(
        join_with_cut_kind("你是怎么想的？", "说说看。", CutKind::Forced),
        "你是怎么想的？说说看。"
    );
    assert_eq!(
        join_with_cut_kind("太好了！", "继续加油。", CutKind::Forced),
        "太好了！继续加油。"
    );
}

#[test]
fn cleans_duplicate_boundary_and_leading_orphan_punctuation() {
    assert_eq!(strip_leading_orphan_punct("。，、你好"), "你好");
    assert_eq!(strip_leading_orphan_punct("“你好”"), "“你好”");
    assert_eq!(
        join_with_cut_kind("今天天气真好。。", "。我们出去走走", CutKind::Pause),
        "今天天气真好。我们出去走走"
    );
    assert_eq!(
        join_with_cut_kind("已经准备好，。", "。可以开始了。", CutKind::Pause),
        "已经准备好，可以开始了。"
    );
    assert_eq!(
        join_with_cut_kind("", "。开始测试", CutKind::Pause),
        "开始测试"
    );
}

#[test]
fn pure_orphan_punct_segment_does_not_overwrite_pending_cut_kind() {
    let mut segmenter = Segmenter::new(1000);
    segmenter.append_done_with_cut("爱喝自制的刘奶奶榴莲牛奶的。", CutKind::Forced);
    // 纯孤立标点被剥离后为空，不得把 Forced 覆写成 Pause
    segmenter.append_done_with_cut("。，", CutKind::Pause);
    assert_eq!(
        segmenter.text_with("骨质疏松症患者。"),
        "爱喝自制的刘奶奶榴莲牛奶的骨质疏松症患者。"
    );
}

#[test]
fn finds_quiet_frame() {
    let mut samples = vec![0.5f32; 100];
    samples[60..70].fill(0.0);
    assert_eq!(quietest(&samples, 0, 100, 10), 65);
}

#[test]
fn splits_long_segment_at_quiet_point() {
    let rate = 100;
    let mut segmenter = Segmenter::new(rate);
    let mut loud = vec![10_000i16; 21 * rate as usize];
    loud[1500..1510].fill(0);
    segmenter.push(&loud[..19 * rate as usize]);
    assert!(segmenter.split_off().is_none());
    segmenter.push(&loud[19 * rate as usize..]);
    let cut = segmenter.split_off().expect("over 20 s");
    assert_eq!(cut.kind, CutKind::Forced);
    assert_eq!(cut.samples.len(), 1505);
    assert_eq!(segmenter.current().len(), 21 * rate as usize - 1505);
    segmenter.append_done_with_cut("第一段已经说完。", cut.kind);
    assert_eq!(
        segmenter.text_with("第二段继续"),
        "第一段已经说完，第二段继续"
    );
}

#[test]
fn ignores_short_350ms_and_650ms_breath_pauses() {
    let rate = 1000;
    let mut seg_350 = Segmenter::new(rate);
    let mut samples_350 = vec![8_000i16; 7_000];
    samples_350.extend(vec![0i16; 350]);
    seg_350.push(&samples_350);
    assert!(seg_350.split_on_pause().is_none());

    let mut seg_650 = Segmenter::new(rate);
    let mut samples_650 = vec![8_000i16; 7_000];
    samples_650.extend(vec![0i16; 650]);
    seg_650.push(&samples_650);
    assert!(seg_650.split_on_pause().is_none());

    let mut seg_short = Segmenter::new(rate);
    let mut samples_short = vec![8_000i16; 5_500];
    samples_short.extend(vec![0i16; 1_000]);
    seg_short.push(&samples_short);
    assert!(seg_short.split_on_pause().is_none());
}

#[test]
fn splits_on_950ms_pause_after_7s_with_200ms_tail_guard() {
    let rate = 1000;
    let mut segmenter = Segmenter::new(rate);
    let mut samples = vec![8_000i16; 6_500];
    samples.extend(vec![0i16; 960]);
    segmenter.push(&samples);
    let cut = segmenter
        .split_on_pause()
        .expect("should split on 960ms pause");
    assert_eq!(cut.kind, CutKind::Pause);
    assert_eq!(cut.samples.len(), 6_700);
    assert_eq!(segmenter.current().len(), 760);
}

#[test]
fn forces_cut_when_autoregressive_exceeds_max_segment() {
    let rate = 100usize;
    let mut segmenter = Segmenter::new(rate as u32);
    let total = AUTOREGRESSIVE_MAX_SEGMENT * rate + 50;
    let quiet_at = (AUTOREGRESSIVE_MAX_SEGMENT - 2) * rate;
    let mut samples = vec![8_000i16; total];
    samples[quiet_at..quiet_at + 10].fill(0);
    segmenter.push(&samples);
    let cut = segmenter
        .split_on_pause()
        .expect("should force split over max segment");
    assert_eq!(cut.kind, CutKind::Forced);
    assert!((quiet_at..=quiet_at + 10).contains(&cut.samples.len()));
    assert_eq!(cut.samples.len() + segmenter.current().len(), total);
}

#[test]
fn does_not_split_quiet_segment() {
    let rate = 1000;
    let mut quiet = Segmenter::new(rate);
    quiet.push(&vec![50i16; 8_000]);
    assert!(quiet.split_on_pause().is_none());
}

#[test]
fn trims_edge_silence_while_preserving_weak_edges_and_guard() {
    let rate = 1000;
    let mut samples = vec![0.0f32; 3_080];
    samples[1_000..1_040].fill(0.015);
    samples[1_040..2_040].fill(0.30);
    samples[2_040..2_080].fill(0.015);

    let trimmed = trim_edge_silence(&samples, rate);
    assert_eq!(trimmed.len(), 1_360);
    assert!((trimmed[140] - 0.015).abs() < 1e-6);
    assert!((trimmed[1_219] - 0.015).abs() < 1e-6);

    let tight = vec![0.2f32; 500];
    assert_eq!(trim_edge_silence(&tight, rate).len(), 500);

    let silence = vec![0.0f32; 1_000];
    assert_eq!(trim_edge_silence(&silence, rate).len(), 1_000);
}

#[test]
fn trim_edge_silence_does_not_drop_soft_speech_after_loud_key_click() {
    let rate = 1000;
    // 0.05s 按键脉冲 0.40 + 0.45s 静音 + 3.0s 轻声人声 0.007 + 0.50s 尾静音（总 4.0s）
    let mut samples = vec![0.0f32; 4_000];
    samples[0..50].fill(0.40);
    samples[500..3_500].fill(0.007);

    let trimmed = trim_edge_silence(&samples, rate);
    // 应完整保留到 3500ms + 140ms 护边 = 3640ms，绝不把 0.5~3.5s 的轻声人声切掉
    assert_eq!(trimmed.len(), 3_640);
    assert!((trimmed[500] - 0.007).abs() < 1e-6);
    assert!((trimmed[3_499] - 0.007).abs() < 1e-6);
}

#[test]
fn has_speech_rejects_silence_and_single_click_pulse() {
    let rate = 1000;
    assert!(!has_any_sound(&vec![0.0f32; 2000], rate));
    assert!(!has_any_sound(&vec![0.001f32; 2000], rate));
    let mut click = vec![0.0f32; 2000];
    click[100..120].fill(0.2);
    assert!(!has_any_sound(&click, rate));

    let mut low_gain = vec![0.0f32; 1000];
    low_gain[200..450].fill(0.006);
    assert!(has_any_sound(&low_gain, rate));
    let boosted = normalize_low_gain(&low_gain).expect("low gain should normalize");
    assert!(boosted[250] > 0.05 && boosted[250] <= 0.98);

    let mut quiet_tail = vec![0.0f32; 1000];
    quiet_tail[100..500].fill(0.01);
    assert!(!has_tail_speech(&quiet_tail, rate, 0.25));

    let mut single_pulse = vec![0.0f32; 120];
    single_pulse[20..40].fill(0.12);
    assert!(!has_tail_speech(&single_pulse, rate, 0.25));

    let mut short_syllable = vec![0.008f32; 110];
    short_syllable[60..100].fill(0.08);
    short_syllable[100..110].fill(0.004);
    assert!(has_tail_speech(&short_syllable, rate, 0.25));
}
