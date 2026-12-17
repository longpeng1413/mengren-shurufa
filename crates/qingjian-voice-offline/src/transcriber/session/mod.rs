//! 一段识别的后台线程：先拿到（必要时加载）识别器；
//! 非自回归模型（SenseVoice）每隔 [`PARTIAL_EVERY`] 重识别出中间结果，
//! 自回归模型（Qwen3-ASR）取消短句抢跑预览，整句直出或满 7s 大停顿/超长切段后增量发 `Partial`。

use std::ffi::CString;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use qingjian_core::TranscriptEvent;

use super::command::Command;
use super::segmenter::{
    Segmenter, has_any_sound, has_tail_speech, normalize_low_gain, trim_edge_silence,
};
use crate::recognizer::Recognizer;
use crate::{OfflineConfig, shared};

pub fn run(
    config: OfflineConfig,
    hotwords_csv: Option<CString>,
    sample_rate: u32,
    commands: Receiver<Command>,
    events: Sender<TranscriptEvent>,
    cancelled: Arc<AtomicBool>,
) {
    let autoregressive = config.model.kind().is_autoregressive();
    let recognizer = match shared::acquire(&config) {
        Ok(recognizer) => recognizer,
        Err(error) => {
            tracing::warn!(%error, "offline recognizer unavailable");
            if !cancelled.load(Ordering::Relaxed)
                && events
                    .send(TranscriptEvent::Error(error.describe()))
                    .is_err()
            {
                tracing::debug!("offline transcript receiver dropped before error delivery");
            }
            return;
        }
    };
    let hotwords: Vec<String> = hotwords_csv
        .as_deref()
        .and_then(|c| c.to_str().ok())
        .map(|csv| {
            csv.split(',')
                .map(str::trim)
                .filter(|w| !w.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut session = Session {
        recognizer: &*recognizer,
        hotwords_csv,
        hotwords,
        autoregressive,
        audio: Segmenter::new(sample_rate),
        events,
        last_partial: String::new(),
        decoded_samples: 0,
        decoded_at: Instant::now(),
    };
    session.run(&commands, &cancelled);
    // 先续命再释放识别器引用，避免长录音结束瞬间 strong_count == 1 被 reaper 误卸载。
    shared::touch();
    drop(recognizer);
}

trait Decoder {
    fn decode_with_hotwords(
        &self,
        sample_rate: u32,
        samples: &[f32],
        hotwords_csv: Option<&std::ffi::CStr>,
    ) -> Result<String, crate::OfflineError>;
}

impl Decoder for Recognizer {
    fn decode_with_hotwords(
        &self,
        sample_rate: u32,
        samples: &[f32],
        hotwords_csv: Option<&std::ffi::CStr>,
    ) -> Result<String, crate::OfflineError> {
        Recognizer::decode_with_hotwords(self, sample_rate, samples, hotwords_csv)
    }
}

struct Session<'a, D: Decoder> {
    recognizer: &'a D,

    hotwords_csv: Option<CString>,

    hotwords: Vec<String>,

    autoregressive: bool,

    audio: Segmenter,

    events: Sender<TranscriptEvent>,

    /// 上次交回的中间结果，没变就不重复交。
    last_partial: String,

    /// 上次识别时当前段有多少采样；没新录音就不重识别。
    decoded_samples: usize,

    decoded_at: Instant,
}

impl<D: Decoder> Session<'_, D> {
    fn run(&mut self, commands: &Receiver<Command>, cancelled: &AtomicBool) {
        let poll_every = if self.autoregressive {
            AUTOREGRESSIVE_POLL_EVERY
        } else {
            PARTIAL_EVERY
        };
        loop {
            let mut finished = false;
            match commands.recv_timeout(poll_every) {
                Ok(command) => finished |= self.apply(command),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            // 加载模型或识别期间攒下的录音一次收完
            while let Ok(command) = commands.try_recv() {
                finished |= self.apply(command);
            }
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            if self.autoregressive {
                while let Some(cut) = self.audio.split_on_pause() {
                    if cancelled.load(Ordering::Relaxed) {
                        return;
                    }
                    match self.decode(&cut.samples, cancelled) {
                        Some(text) => self.audio.append_done_with_cut(&text, cut.kind),
                        None => return,
                    }
                    self.decoded_samples = 0;
                    if cancelled.load(Ordering::Relaxed) {
                        return;
                    }
                    let text = self.audio.text_with("");
                    if !text.is_empty() && text != self.last_partial {
                        self.last_partial.clone_from(&text);
                        if !self.emit(TranscriptEvent::Partial(text)) {
                            return;
                        }
                    }
                }
            } else {
                while let Some(cut) = self.audio.split_off() {
                    if cancelled.load(Ordering::Relaxed) {
                        return;
                    }
                    match self.decode(&cut.samples, cancelled) {
                        Some(text) => self.audio.append_done_with_cut(&text, cut.kind),
                        None => return,
                    }
                    self.decoded_samples = 0;
                }
            }
            if finished {
                let current = self.audio.current().to_vec();
                let rate = self.audio.sample_rate();
                match reuse_partial_on_finish(
                    self.autoregressive,
                    self.audio.has_done(),
                    &current,
                    rate,
                    self.audio.speech_peak(),
                    self.decoded_samples,
                    &self.last_partial,
                ) {
                    Some(ReuseKind::LastPartial) => {
                        if !cancelled.load(Ordering::Relaxed) {
                            self.emit(TranscriptEvent::Final(self.last_partial.clone()));
                        }
                        return;
                    }
                    Some(ReuseKind::DoneOnly) => {
                        let text = self.audio.text_with("");
                        if !cancelled.load(Ordering::Relaxed) {
                            self.emit(TranscriptEvent::Final(text));
                        }
                        return;
                    }
                    None => {}
                }
                if let Some(tail) = self.decode(&current, cancelled) {
                    let text = self.audio.text_with(&tail);
                    if !cancelled.load(Ordering::Relaxed) {
                        self.emit(TranscriptEvent::Final(text));
                    }
                }
                return;
            }
            if !self.partial(cancelled) {
                return;
            }
        }
    }

    fn emit(&self, event: TranscriptEvent) -> bool {
        if self.events.send(event).is_err() {
            tracing::debug!("offline transcript receiver dropped");
            return false;
        }
        true
    }

    /// 收一条指令，回是不是说完了。
    fn apply(&mut self, command: Command) -> bool {
        match command {
            Command::Audio(samples) => {
                self.audio.push(&samples);
                false
            }
            Command::Finish => true,
        }
    }

    /// 仅非自回归模型出定时预览，返回 `false` 表示事件接收端已断开可立即退出。
    fn partial(&mut self, cancelled: &AtomicBool) -> bool {
        if self.autoregressive {
            return true;
        }
        let samples = self.audio.current().len();
        if samples == self.decoded_samples
            || self.audio.seconds() < MIN_PARTIAL_SECONDS
            || self.decoded_at.elapsed() < PARTIAL_EVERY
        {
            return true;
        }
        let current = self.audio.current().to_vec();
        let Ok(tail) = self.decode_prepared(&current, false, cancelled) else {
            // 中间结果出错不打断，说完时最后一遍再报
            return true;
        };
        self.decoded_samples = samples;
        self.decoded_at = Instant::now();
        let text = self.audio.text_with(&tail);
        if text != self.last_partial && !cancelled.load(Ordering::Relaxed) {
            self.last_partial.clone_from(&text);
            return self.emit(TranscriptEvent::Partial(text));
        }
        true
    }

    /// 识别一块；取消或出错时回 `None`（这段到此为止）。
    fn decode(&self, samples: &[f32], cancelled: &AtomicBool) -> Option<String> {
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let rate = self.audio.sample_rate();
        if self.autoregressive && !has_any_sound(samples, rate) {
            return Some(String::new());
        }
        match self.decode_prepared(samples, true, cancelled) {
            Ok(text) => Some(text),
            Err(error) => {
                tracing::warn!(%error, "offline decode failed");
                if !cancelled.load(Ordering::Relaxed) {
                    self.emit(TranscriptEvent::Error(error.describe()));
                }
                None
            }
        }
    }

    /// 自回归模型先裁剪首尾静音，再按需低增益归一化；
    /// 仅在 `allow_retry` 为真且未取消时，检测到热词回声幻觉后立即无热词重试挽回原话。
    fn decode_prepared(
        &self,
        samples: &[f32],
        allow_retry: bool,
        cancelled: &AtomicBool,
    ) -> Result<String, crate::OfflineError> {
        let rate = self.audio.sample_rate();
        let prepared = if self.autoregressive {
            trim_edge_silence(samples, rate)
        } else {
            samples
        };
        let boosted = normalize_low_gain(prepared);
        let input = boosted.as_deref().unwrap_or(prepared);
        let audio_secs = prepared.len() as f32 / rate.max(1) as f32;
        let text =
            self.recognizer
                .decode_with_hotwords(rate, input, self.hotwords_csv.as_deref())?;
        tracing::debug!(
            audio_secs,
            raw_secs = samples.len() as f32 / rate.max(1) as f32,
            chars = text.chars().count(),
            normalized = boosted.is_some(),
            "offline voice segment decoded"
        );
        if self.autoregressive && is_hotword_echo(&text, audio_secs, &self.hotwords) {
            if allow_retry && self.hotwords_csv.is_some() {
                if cancelled.load(Ordering::Relaxed) {
                    tracing::debug!("skipping hotword-free retry after cancellation");
                    return Ok(String::new());
                }
                tracing::warn!(
                    audio_secs,
                    chars = text.chars().count(),
                    "detected Qwen3-ASR hotword echo hallucination, retrying without hotwords"
                );
                let recovered = self.recognizer.decode_with_hotwords(rate, input, None)?;
                tracing::info!(
                    audio_secs,
                    recovered_chars = recovered.chars().count(),
                    "recovered Qwen3-ASR segment after hotword-free retry"
                );
                return Ok(recovered);
            }
            tracing::warn!(
                audio_secs,
                chars = text.chars().count(),
                "discarded Qwen3-ASR hotword echo hallucination without retry"
            );
            return Ok(String::new());
        }
        Ok(text)
    }
}

/// 拦截大模型把注入热词名单背诵吐出的幻觉：
/// 统计去重热词数，且必须同时满足语速超限、短音频或前缀顺序背诵异常，绝不误杀正常念出的专词清单。
fn is_hotword_echo(text: &str, audio_secs: f32, hotwords: &[String]) -> bool {
    if hotwords.len() < 3 || text.is_empty() {
        return false;
    }
    let mut unique_lower: Vec<String> = Vec::with_capacity(hotwords.len());
    for word in hotwords {
        let low = word.to_ascii_lowercase();
        if !low.is_empty() && !unique_lower.contains(&low) {
            unique_lower.push(low);
        }
    }
    if unique_lower.len() < 3 {
        return false;
    }

    let chars = text.chars().count();
    let max_reasonable = ((audio_secs.max(0.5) * 12.0) as usize).max(24);
    let lower = text.to_ascii_lowercase();

    let mut distinct_hits = 0usize;
    let mut leading_prefix_streak = 0usize;
    let mut prefix_broken = false;
    let mut last_prefix_pos: Option<usize> = None;

    for word in &unique_lower {
        if let Some(pos) = lower.find(word.as_str()) {
            distinct_hits += 1;
            if !prefix_broken {
                if last_prefix_pos.is_none_or(|prev| pos >= prev) {
                    leading_prefix_streak += 1;
                    last_prefix_pos = Some(pos);
                } else {
                    prefix_broken = true;
                }
            }
        } else {
            prefix_broken = true;
        }
    }

    if distinct_hits >= 4 && chars > max_reasonable {
        return true;
    }

    let mut token_matched = vec![false; unique_lower.len()];
    for tok in text.split_whitespace() {
        let clean = tok
            .trim_matches(|c: char| !c.is_alphanumeric() && c.is_ascii())
            .to_ascii_lowercase();
        if clean.is_empty() {
            continue;
        }
        if let Some(idx) = unique_lower.iter().position(|w| w == &clean) {
            token_matched[idx] = true;
        }
    }
    let distinct_token_hits = token_matched.iter().filter(|&&m| m).count();
    if distinct_token_hits >= 6
        && (chars > max_reasonable || audio_secs <= 3.5 || leading_prefix_streak >= 4)
    {
        return true;
    }

    let mut total_segments = 0usize;
    let mut matched_segments = 0usize;
    let mut first_seg_is_hotword = false;
    let mut seg_matched = vec![false; unique_lower.len()];
    for seg in text.split(|c: char| {
        c.is_whitespace() || matches!(c, ',' | '，' | '、' | '。' | ';' | '；' | '.' | '!' | '！')
    }) {
        let clean = seg.trim().to_ascii_lowercase();
        if clean.is_empty() {
            continue;
        }
        total_segments += 1;
        if let Some(idx) = unique_lower.iter().position(|w| w == &clean) {
            if total_segments == 1 {
                first_seg_is_hotword = true;
            }
            matched_segments += 1;
            seg_matched[idx] = true;
        }
    }
    let distinct_seg_hits = seg_matched.iter().filter(|&&m| m).count();
    let prefix_echo = first_seg_is_hotword && leading_prefix_streak >= 4;
    distinct_seg_hits >= 4
        && matched_segments * 4 >= total_segments * 3
        && (chars > max_reasonable || audio_secs <= 2.5 || prefix_echo)
}

/// 非自回归模型（SenseVoice）说话途中重识别间隔。
const PARTIAL_EVERY: Duration = Duration::from_millis(450);

/// 自回归模型（Qwen3-ASR）轮询间隔：及时捕捉 900ms 停顿切句，利用换气间隙提前算出前段。
const AUTOREGRESSIVE_POLL_EVERY: Duration = Duration::from_millis(120);

/// 当前段不到这么长不出中间结果（太短的识别不准，白耗电）。
const MIN_PARTIAL_SECONDS: f32 = 0.35;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReuseKind {
    LastPartial,
    DoneOnly,
}

fn reuse_partial_on_finish(
    autoregressive: bool,
    has_done: bool,
    current: &[f32],
    sample_rate: u32,
    speech_peak: f32,
    decoded_samples: usize,
    last_partial: &str,
) -> Option<ReuseKind> {
    let rate = sample_rate.max(1) as usize;
    let min_tail = (rate * 120) / 1000;
    if !autoregressive
        && decoded_samples > 0
        && decoded_samples <= current.len()
        && !last_partial.is_empty()
    {
        let added = &current[decoded_samples..];
        if added.is_empty() || !has_tail_speech(added, sample_rate, speech_peak) {
            return Some(ReuseKind::LastPartial);
        }
        return None;
    }
    if has_done && (current.len() < min_tail || !has_tail_speech(current, sample_rate, speech_peak))
    {
        return Some(ReuseKind::DoneOnly);
    }
    if autoregressive && !has_done && !has_any_sound(current, sample_rate) {
        return Some(ReuseKind::DoneOnly);
    }
    None
}

#[cfg(test)]
mod tests;
