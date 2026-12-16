//! 攒录音并切段：SenseVoice 一次识别整段，太长的一段既慢又容易掉字，所以当前段超过 [`MAX_SEGMENT`] 秒时，
//! 在它后半截最安静的地方切下前面那块，先识别成文字存着，后面的接着攒。

/// 已经识别好的前几段文字 + 还在攒的当前段录音。
#[derive(Debug)]
pub struct Segmenter {
    sample_rate: u32,

    /// 当前段，-1..1 浮点。
    current: Vec<f32>,

    /// 前面已切走那几段的文字。
    done: String,

    /// 本次录音出现过的最大振幅，用于切句后自适应判断尾巴是不是纯静音。
    speech_peak: f32,
}

impl Segmenter {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate: sample_rate.max(1),
            current: Vec::new(),
            done: String::new(),
            speech_peak: 0.0,
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn speech_peak(&self) -> f32 {
        self.speech_peak
    }

    pub fn push(&mut self, samples: &[i16]) {
        for &sample in samples {
            let v = f32::from(sample) / 32_768.0;
            self.speech_peak = self.speech_peak.max(v.abs());
            self.current.push(v);
        }
    }

    /// 当前段的录音。
    pub fn current(&self) -> &[f32] {
        &self.current
    }

    /// 当前段的时长（秒）。
    pub fn seconds(&self) -> f32 {
        self.current.len() as f32 / self.sample_rate as f32
    }

    /// 当前段超长时切下前面一块交出去识别；不超长回 `None`。
    pub fn split_off(&mut self) -> Option<Vec<f32>> {
        let rate = self.sample_rate as usize;
        if self.current.len() <= MAX_SEGMENT * rate {
            return None;
        }
        let cut = quietest(&self.current, MIN_CUT * rate, MAX_SEGMENT * rate, rate / 10);
        let tail = self.current.split_off(cut);
        Some(std::mem::replace(&mut self.current, tail))
    }

    /// 切走那块识别出的文字接到前面。
    pub fn append_done(&mut self, text: &str) {
        self.done = join(&self.done, text);
    }

    /// 前面几段的文字接上当前段的 `tail`。
    pub fn text_with(&self, tail: &str) -> String {
        join(&self.done, tail)
    }

    /// 已经有几段切好的文字了。
    pub fn has_done(&self) -> bool {
        !self.done.trim().is_empty()
    }

    /// 自回归模型（Qwen3-ASR）智能停顿切句：
    /// 说话满 2.4 秒且末尾出现至少 320ms 自然换气停顿时切出前段锁定；
    /// 超过 8 秒没换气则在 `[4s, 8s]` 最安静处强制切前段。
    pub fn split_on_pause(&mut self) -> Option<Vec<f32>> {
        let rate = self.sample_rate as usize;
        if self.current.len() > AUTOREGRESSIVE_MAX_SEGMENT * rate {
            let cut = quietest(
                &self.current,
                AUTOREGRESSIVE_MIN_CUT * rate,
                AUTOREGRESSIVE_MAX_SEGMENT * rate,
                rate / 10,
            );
            let tail = self.current.split_off(cut);
            return Some(std::mem::replace(&mut self.current, tail));
        }
        let min_len = (PAUSE_MIN_SEGMENT_SECS * rate as f32) as usize;
        if self.current.len() < min_len {
            return None;
        }
        let seg_peak = self.current.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        if seg_peak < 0.003 {
            return None;
        }
        let threshold = (seg_peak * 0.08).clamp(0.002, 0.015);
        let frame = (rate / 50).max(1);
        let mut quiet_frames = 0usize;
        let mut end = self.current.len();
        while end >= frame {
            let start = end - frame;
            let frame_peak = self.current[start..end]
                .iter()
                .fold(0.0f32, |acc, &s| acc.max(s.abs()));
            if frame_peak >= threshold {
                break;
            }
            quiet_frames += 1;
            end = start;
        }
        if quiet_frames * 20 < PAUSE_MIN_MS {
            return None;
        }
        let voiced_len = self.current.len().saturating_sub(quiet_frames * frame);
        if voiced_len < rate {
            return None;
        }
        let pad = (rate * 180) / 1000;
        let cut = (voiced_len + pad).min(self.current.len());
        let tail = self.current.split_off(cut);
        Some(std::mem::replace(&mut self.current, tail))
    }
}

/// `[from, to)` 里按 `frame` 一帧算能量，回最安静那帧的中点。
fn quietest(samples: &[f32], from: usize, to: usize, frame: usize) -> usize {
    let frame = frame.max(1);
    let to = to.min(samples.len());
    let mut best = (f32::INFINITY, to);
    let mut start = from;
    while start + frame <= to {
        let energy: f32 = samples[start..start + frame].iter().map(|s| s * s).sum();
        if energy < best.0 {
            best = (energy, start + frame / 2);
        }
        start += frame;
    }
    best.1
}

/// 两段文字接起来：中文直接接，英文单词之间补空格。
fn join(head: &str, tail: &str) -> String {
    let (head, tail) = (head.trim(), tail.trim());
    if head.is_empty() {
        return tail.to_owned();
    }
    if tail.is_empty() {
        return head.to_owned();
    }
    let ascii = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric());
    if ascii(head.chars().last()) && ascii(tail.chars().next()) {
        format!("{head} {tail}")
    } else {
        format!("{head}{tail}")
    }
}

/// 当前段超过这么多秒就切。
pub const MAX_SEGMENT: usize = 20;

/// 切点不早于第几秒（太早切出的段太短，上下文不够）。
const MIN_CUT: usize = 10;

/// 用于首句/整段：只拦截纯数字静音或极微底噪，绝不误杀手机低增益人声。
pub fn has_any_sound(samples: &[f32], sample_rate: u32) -> bool {
    let rate = sample_rate.max(1) as usize;
    let frame = (rate / 50).max(1);
    let mut max_peak = 0.0f32;
    let mut voiced_frames = 0usize;
    let mut idx = 0;
    while idx + frame <= samples.len() {
        let peak = samples[idx..idx + frame]
            .iter()
            .fold(0.0f32, |acc, &s| acc.max(s.abs()));
        max_peak = max_peak.max(peak);
        if peak >= 0.002 {
            voiced_frames += 1;
        }
        idx += frame;
    }
    max_peak >= 0.0025 && voiced_frames * 20 >= 60
}

/// 用于停顿切句后的尾巴：按整段语音峰值比例自适应判断是否为纯静音尾巴。
/// 最短高能帧门槛为 2 帧（40ms）并结合元音核峰值判定，避免误吞句末 100~150ms 清辅音+短元音短词。
pub fn has_tail_speech(samples: &[f32], sample_rate: u32, ref_peak: f32) -> bool {
    if samples.is_empty() {
        return false;
    }
    let threshold = (ref_peak * 0.12).clamp(0.0025, 0.015);
    let peak_threshold = (ref_peak * 0.18).clamp(0.004, 0.025);
    let rate = sample_rate.max(1) as usize;
    let frame = (rate / 50).max(1);
    let mut max_peak = 0.0f32;
    let mut voiced_frames = 0usize;
    let mut idx = 0;
    while idx + frame <= samples.len() {
        let peak = samples[idx..idx + frame]
            .iter()
            .fold(0.0f32, |acc, &s| acc.max(s.abs()));
        max_peak = max_peak.max(peak);
        if peak >= threshold {
            voiced_frames += 1;
        }
        idx += frame;
    }
    if idx < samples.len() {
        let rem = &samples[idx..];
        let peak = rem.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        max_peak = max_peak.max(peak);
        if rem.len() * 2 >= frame && peak >= threshold {
            voiced_frames += 1;
        }
    }
    max_peak >= peak_threshold && voiced_frames >= 2
}

/// 对低增益人声（如手机无自动增益录音）温和归一化放大，提升识别清晰度；正常音量返回 None 零拷贝复用。
pub fn normalize_low_gain(samples: &[f32]) -> Option<Vec<f32>> {
    let peak = samples.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
    if !(0.0025..0.12).contains(&peak) {
        return None;
    }
    let gain = (0.30 / peak).min(12.0);
    Some(
        samples
            .iter()
            .map(|&s| (s * gain).clamp(-0.98, 0.98))
            .collect(),
    )
}

/// 自回归模型停顿切句阈值：攒够这么久且末尾有足够安静才切。
const PAUSE_MIN_SEGMENT_SECS: f32 = 2.4;
const PAUSE_MIN_MS: usize = 320;
const AUTOREGRESSIVE_MAX_SEGMENT: usize = 8;
const AUTOREGRESSIVE_MIN_CUT: usize = 4;

#[cfg(test)]
mod tests {
    use super::{Segmenter, has_any_sound, has_tail_speech, join, normalize_low_gain, quietest};

    #[test]
    fn joins_chinese_directly_and_english_with_space() {
        assert_eq!(join("你好。", "今天"), "你好。今天");
        assert_eq!(join("hello", "world"), "hello world");
        assert_eq!(join("", " 好 "), "好");
        assert_eq!(join("好", ""), "好");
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
        // 第 15 秒处有 0.1 秒安静
        loud[1500..1510].fill(0);
        segmenter.push(&loud[..19 * rate as usize]);
        assert!(segmenter.split_off().is_none());
        segmenter.push(&loud[19 * rate as usize..]);
        let head = segmenter.split_off().expect("over 20 s");
        assert_eq!(head.len(), 1505);
        assert_eq!(segmenter.current().len(), 21 * rate as usize - 1505);
        segmenter.append_done("第一段。");
        assert_eq!(segmenter.text_with("第二段"), "第一段。第二段");
    }

    #[test]
    fn splits_on_natural_pause_for_autoregressive() {
        let rate = 1000;
        let mut segmenter = Segmenter::new(rate);
        // 2.1 秒说话 + 0.34 秒安静（总长 2.44s >= 2.4s，停顿 340ms >= 320ms）
        let mut samples = vec![8_000i16; 2100];
        samples.extend(vec![0i16; 340]);
        segmenter.push(&samples);
        let head = segmenter
            .split_on_pause()
            .expect("should split on 340ms pause");
        assert_eq!(head.len(), 2280);
        assert_eq!(segmenter.current().len(), 160);
    }

    #[test]
    fn forces_cut_when_autoregressive_exceeds_max_segment() {
        let rate = 100;
        let mut segmenter = Segmenter::new(rate);
        let mut samples = vec![8_000i16; 850];
        samples[500..510].fill(0);
        segmenter.push(&samples);
        let head = segmenter
            .split_on_pause()
            .expect("should force split over 8s");
        assert_eq!(head.len(), 505);
        assert_eq!(segmenter.current().len(), 345);
    }

    #[test]
    fn does_not_split_quiet_or_short_segment() {
        let rate = 1000;
        let mut segmenter = Segmenter::new(rate);
        segmenter.push(&vec![5_000i16; 2000]);
        assert!(segmenter.split_on_pause().is_none());

        let mut quiet = Segmenter::new(rate);
        quiet.push(&vec![100i16; 4000]);
        assert!(quiet.split_on_pause().is_none());
    }

    #[test]
    fn has_speech_rejects_silence_and_single_click_pulse() {
        let rate = 1000;
        assert!(!has_any_sound(&vec![0.0f32; 2000], rate));
        assert!(!has_any_sound(&vec![0.001f32; 2000], rate));
        let mut click = vec![0.0f32; 2000];
        click[100..120].fill(0.2);
        assert!(!has_any_sound(&click, rate));

        // 手机低增益说话（振幅 0.006）必须放行
        let mut low_gain = vec![0.0f32; 1000];
        low_gain[200..450].fill(0.006);
        assert!(has_any_sound(&low_gain, rate));
        let boosted = normalize_low_gain(&low_gain).expect("low gain should normalize");
        assert!(boosted[250] > 0.05 && boosted[250] <= 0.98);

        // 前一句峰值 0.25 时，仅 0.01 的尾巴被判定为静音尾巴
        let mut quiet_tail = vec![0.0f32; 1000];
        quiet_tail[100..500].fill(0.01);
        assert!(!has_tail_speech(&quiet_tail, rate, 0.25));

        // 单帧（20ms）松键机械脉冲不得误判为语音尾巴
        let mut single_pulse = vec![0.0f32; 120];
        single_pulse[20..40].fill(0.12);
        assert!(!has_tail_speech(&single_pulse, rate, 0.25));

        // 110ms 句末短词（60ms 清辅音 0.008 + 40ms 两帧短元音核 0.08 + 10ms 衰减）必须识别为有尾音
        let mut short_syllable = vec![0.008f32; 110];
        short_syllable[60..100].fill(0.08);
        short_syllable[100..110].fill(0.004);
        assert!(has_tail_speech(&short_syllable, rate, 0.25));
    }
}
