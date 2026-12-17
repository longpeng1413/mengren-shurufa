//! 攒录音并切段：控制离线模型单次推理窗口、自回归模型长停顿切句、首尾静音裁剪与跨段标点衔接。

mod join;
#[cfg(test)]
mod tests;

pub use join::join_with_cut_kind;

/// 切分触发原因：自然大停顿切分或超过最大窗口强制切分。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutKind {
    /// 检测到句末长停顿（>= 900ms）主动切分。
    Pause,

    /// 连续说话超过最大窗口（桌面 18s / 安卓 12s / SenseVoice 20s）被迫切分。
    Forced,
}

/// 一次切分产出的前段音频样本与切分原因。
#[derive(Debug)]
pub struct CutSegment {
    pub samples: Vec<f32>,

    pub kind: CutKind,
}

/// 已经识别好的前几段文字 + 还在攒的当前段录音。
#[derive(Debug)]
pub struct Segmenter {
    sample_rate: u32,

    /// 当前段，-1..1 浮点。
    current: Vec<f32>,

    /// 前面已切走那几段的文字。
    done: String,

    /// 上一段切出并写入 `done` 时的切分原因，用于决定 `done` 末尾伪句号是否降级。
    pending_cut: Option<CutKind>,

    /// 本次录音出现过的最大振幅，用于切句后自适应判断尾巴是不是纯静音。
    speech_peak: f32,
}

impl Segmenter {
    pub fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate: sample_rate.max(1),
            current: Vec::new(),
            done: String::new(),
            pending_cut: None,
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

    /// 非自回归模型超长强切：当前段超过 [`MAX_SEGMENT`] 秒时在后半截最安静处切下前段。
    pub fn split_off(&mut self) -> Option<CutSegment> {
        let rate = self.sample_rate as usize;
        if self.current.len() <= MAX_SEGMENT * rate {
            return None;
        }
        let cut = quietest(&self.current, MIN_CUT * rate, MAX_SEGMENT * rate, rate / 10);
        let tail = self.current.split_off(cut);
        Some(CutSegment {
            samples: std::mem::replace(&mut self.current, tail),
            kind: CutKind::Forced,
        })
    }

    /// 切走那块识别出的文字接到前面，并记录本次切分原因供下段拼接时做标点衔接。
    /// 若剥离孤立标点后为空则跳过，不覆写上一段有效的 `pending_cut`。
    pub fn append_done_with_cut(&mut self, text: &str, cut_kind: CutKind) {
        let cleaned = join::strip_leading_orphan_punct(text.trim());
        if cleaned.is_empty() {
            return;
        }
        let join_kind = self.pending_cut.unwrap_or(CutKind::Pause);
        self.done = join_with_cut_kind(&self.done, cleaned, join_kind);
        if !self.done.is_empty() {
            self.pending_cut = Some(cut_kind);
        }
    }

    /// 前面几段的文字按最近一次切分原因接上当前段的 `tail`。
    pub fn text_with(&self, tail: &str) -> String {
        let join_kind = self.pending_cut.unwrap_or(CutKind::Pause);
        join_with_cut_kind(&self.done, tail, join_kind)
    }

    /// 已经有几段切好的文字了。
    pub fn has_done(&self) -> bool {
        !self.done.trim().is_empty()
    }

    /// 自回归模型长窗与长停顿切句：
    /// 7 秒内不切段，仅末尾出现 >= 900ms 句间停顿时切出前段（保留 200ms 尾音保护）；
    /// 连续超过最大窗口（桌面 18s / 安卓 12s）则在后段最安静处强制切出前段。
    pub fn split_on_pause(&mut self) -> Option<CutSegment> {
        let rate = self.sample_rate as usize;
        if self.current.len() > AUTOREGRESSIVE_MAX_SEGMENT * rate {
            let frame = (rate / 20).max(1);
            let cut = quietest(
                &self.current,
                AUTOREGRESSIVE_MIN_CUT * rate,
                AUTOREGRESSIVE_MAX_SEGMENT * rate,
                frame,
            );
            let tail = self.current.split_off(cut);
            return Some(CutSegment {
                samples: std::mem::replace(&mut self.current, tail),
                kind: CutKind::Forced,
            });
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
        let pad = (rate * PAUSE_TAIL_GUARD_MS) / 1000;
        let cut = (voiced_len + pad).min(self.current.len());
        let tail = self.current.split_off(cut);
        Some(CutSegment {
            samples: std::mem::replace(&mut self.current, tail),
            kind: CutKind::Pause,
        })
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

/// 裁剪音频首尾纯静音并保留前后 140ms 护边：
/// 采用有声帧峰值的 90 百分位与 0.004 门限上限，避免单个按键咔哒脉冲拉高阈值误切轻声人声。
pub fn trim_edge_silence(samples: &[f32], sample_rate: u32) -> &[f32] {
    if samples.is_empty() {
        return samples;
    }
    let rate = sample_rate.max(1) as usize;
    let frame = (rate / 50).max(1);
    let mut frame_peaks = Vec::with_capacity(samples.len().div_ceil(frame));
    let mut max_peak = 0.0f32;
    let mut idx = 0usize;
    while idx < samples.len() {
        let end = (idx + frame).min(samples.len());
        let peak = samples[idx..end]
            .iter()
            .fold(0.0f32, |acc, &s| acc.max(s.abs()));
        max_peak = max_peak.max(peak);
        frame_peaks.push((idx, end, peak));
        idx = end;
    }
    if max_peak < 0.0025 {
        return samples;
    }

    let mut active_peaks: Vec<f32> = frame_peaks
        .iter()
        .map(|&(_, _, p)| p)
        .filter(|&p| p >= 0.0018)
        .collect();
    if active_peaks.is_empty() {
        return samples;
    }
    active_peaks.sort_by(f32::total_cmp);
    let ref_peak = active_peaks[(active_peaks.len() - 1) * 9 / 10];
    let threshold = (ref_peak * 0.04).clamp(0.0018, 0.004);

    let mut first_voiced: Option<usize> = None;
    let mut last_voiced: usize = 0;
    for (start, end, peak) in frame_peaks {
        if peak >= threshold {
            if first_voiced.is_none() {
                first_voiced = Some(start);
            }
            last_voiced = end;
        }
    }

    let Some(first) = first_voiced else {
        return samples;
    };
    let pad = (rate * EDGE_SILENCE_GUARD_MS) / 1000;
    let start = first.saturating_sub(pad);
    let end = (last_voiced + pad).min(samples.len());
    if start >= end {
        return samples;
    }
    &samples[start..end]
}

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

/// 非自回归模型当前段超过这么多秒就切。
pub const MAX_SEGMENT: usize = 20;

/// 非自回归模型切点不早于第几秒。
const MIN_CUT: usize = 10;

/// 自回归模型长窗与长停顿切句阈值（桌面 18s/12s，安卓 12s/8s 控内存）。
const PAUSE_MIN_SEGMENT_SECS: f32 = 7.0;
const PAUSE_MIN_MS: usize = 900;
const PAUSE_TAIL_GUARD_MS: usize = 200;

#[cfg(target_os = "android")]
pub(super) const AUTOREGRESSIVE_MAX_SEGMENT: usize = 12;
#[cfg(not(target_os = "android"))]
pub(super) const AUTOREGRESSIVE_MAX_SEGMENT: usize = 18;

#[cfg(target_os = "android")]
const AUTOREGRESSIVE_MIN_CUT: usize = 8;
#[cfg(not(target_os = "android"))]
const AUTOREGRESSIVE_MIN_CUT: usize = 12;

/// 送入自回归解码前首尾静音裁剪的护边时长（毫秒）。
const EDGE_SILENCE_GUARD_MS: usize = 140;
