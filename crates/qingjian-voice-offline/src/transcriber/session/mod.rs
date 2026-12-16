//! 一段识别的后台线程：先拿到（必要时加载）识别器，再一边收录音一边每隔 [`PARTIAL_EVERY`] 把当前段整段识别一遍
//! 交回中间结果（SenseVoice 不是流式模型，靠重识别模拟边说边出字），说完识别最后一遍交回最终结果。

use std::ffi::CString;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use qingjian_core::TranscriptEvent;

use super::command::Command;
use super::segmenter::Segmenter;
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
            if !cancelled.load(Ordering::Relaxed) {
                let _ = events.send(TranscriptEvent::Error(error.describe()));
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
                while let Some(head) = self.audio.split_on_pause() {
                    match self.decode(&head) {
                        Some(text) => self.audio.append_done(&text),
                        None => return,
                    }
                    self.decoded_samples = 0;
                    let text = self.audio.text_with("");
                    if !text.is_empty()
                        && text != self.last_partial
                        && !cancelled.load(Ordering::Relaxed)
                    {
                        self.last_partial.clone_from(&text);
                        let _ = self.events.send(TranscriptEvent::Partial(text));
                    }
                }
            } else {
                while let Some(head) = self.audio.split_off() {
                    match self.decode(&head) {
                        Some(text) => self.audio.append_done(&text),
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
                            let _ = self
                                .events
                                .send(TranscriptEvent::Final(self.last_partial.clone()));
                        }
                        return;
                    }
                    Some(ReuseKind::DoneOnly) => {
                        let text = self.audio.text_with("");
                        if !cancelled.load(Ordering::Relaxed) {
                            let _ = self.events.send(TranscriptEvent::Final(text));
                        }
                        return;
                    }
                    None => {}
                }
                if let Some(tail) = self.decode(&current) {
                    let text = self.audio.text_with(&tail);
                    if !cancelled.load(Ordering::Relaxed) {
                        let _ = self.events.send(TranscriptEvent::Final(text));
                    }
                }
                return;
            }
            self.partial(cancelled);
        }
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

    fn partial(&mut self, cancelled: &AtomicBool) {
        if self.autoregressive {
            // 自回归模型仅做最多一次首句轻预览；其余交由 split_on_pause 增量锁定出字，避免松手前排队堵塞。
            if !self.last_partial.is_empty()
                || self.audio.seconds() < 2.2
                || !super::segmenter::has_any_sound(self.audio.current(), self.audio.sample_rate())
            {
                return;
            }
        }
        let samples = self.audio.current().len();
        if samples == self.decoded_samples
            || self.audio.seconds() < MIN_PARTIAL_SECONDS
            || self.decoded_at.elapsed() < PARTIAL_EVERY
        {
            return;
        }
        let current = self.audio.current().to_vec();
        let rate = self.audio.sample_rate();
        let boosted = super::segmenter::normalize_low_gain(&current);
        let input = boosted.as_deref().unwrap_or(&current);
        let Ok(mut tail) =
            self.recognizer
                .decode_with_hotwords(rate, input, self.hotwords_csv.as_deref())
        else {
            // 中间结果出错不打断，说完时最后一遍再报
            return;
        };
        let audio_secs = current.len() as f32 / rate.max(1) as f32;
        if self.autoregressive && is_hotword_echo(&tail, audio_secs, &self.hotwords) {
            tracing::warn!(
                audio_secs,
                chars = tail.chars().count(),
                "discarded Qwen3-ASR partial hotword echo hallucination"
            );
            tail.clear();
        }
        self.decoded_samples = samples;
        self.decoded_at = Instant::now();
        if tail.is_empty() && self.autoregressive && !self.audio.has_done() {
            return;
        }
        let text = self.audio.text_with(&tail);
        if text != self.last_partial && !cancelled.load(Ordering::Relaxed) {
            self.last_partial.clone_from(&text);
            let _ = self.events.send(TranscriptEvent::Partial(text));
        }
    }

    /// 识别一块；出错时交回出错并回 `None`（这段到此为止）。
    fn decode(&self, samples: &[f32]) -> Option<String> {
        let rate = self.audio.sample_rate();
        if self.autoregressive && !super::segmenter::has_any_sound(samples, rate) {
            return Some(String::new());
        }
        let boosted = super::segmenter::normalize_low_gain(samples);
        let input = boosted.as_deref().unwrap_or(samples);
        match self
            .recognizer
            .decode_with_hotwords(rate, input, self.hotwords_csv.as_deref())
        {
            Ok(text) => {
                let audio_secs = samples.len() as f32 / rate.max(1) as f32;
                tracing::debug!(
                    audio_secs,
                    chars = text.chars().count(),
                    normalized = boosted.is_some(),
                    "offline voice segment decoded"
                );
                if self.autoregressive && is_hotword_echo(&text, audio_secs, &self.hotwords) {
                    tracing::warn!(
                        audio_secs,
                        chars = text.chars().count(),
                        "discarded Qwen3-ASR hotword echo hallucination"
                    );
                    return Some(String::new());
                }
                Some(text)
            }
            Err(error) => {
                tracing::warn!(%error, "offline decode failed");
                let _ = self.events.send(TranscriptEvent::Error(error.describe()));
                None
            }
        }
    }
}

/// 拦截大模型在极少声音时把注入热词名单从头背诵吐出的幻觉。
fn is_hotword_echo(text: &str, audio_secs: f32, hotwords: &[String]) -> bool {
    if hotwords.len() < 3 || text.is_empty() {
        return false;
    }
    let chars = text.chars().count();
    let max_reasonable = ((audio_secs.max(0.5) * 12.0) as usize).max(24);
    let lower = text.to_ascii_lowercase();
    let hits = hotwords
        .iter()
        .filter(|w| lower.contains(&w.to_ascii_lowercase()))
        .count();
    let token_hits = text
        .split_whitespace()
        .filter(|tok| {
            let clean = tok.trim_matches(|c: char| !c.is_alphanumeric() && c.is_ascii());
            !clean.is_empty() && hotwords.iter().any(|w| w.eq_ignore_ascii_case(clean))
        })
        .count();
    (hits >= 4 && chars > max_reasonable) || token_hits >= 6
}

/// 非自回归模型（SenseVoice）说话途中重识别间隔。
const PARTIAL_EVERY: Duration = Duration::from_millis(450);

/// 自回归模型（Qwen3-ASR）轮询间隔：更快触发停顿切句，利用换气间隙提前算出前段。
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
    let min_tail = (sample_rate as usize * 120) / 1000;
    if decoded_samples > 0 && decoded_samples <= current.len() && !last_partial.is_empty() {
        let added = &current[decoded_samples..];
        if added.is_empty() || !super::segmenter::has_tail_speech(added, sample_rate, speech_peak) {
            return Some(ReuseKind::LastPartial);
        }
        return None;
    }
    if has_done
        && (current.len() < min_tail
            || !super::segmenter::has_tail_speech(current, sample_rate, speech_peak))
    {
        return Some(ReuseKind::DoneOnly);
    }
    if autoregressive && !has_done && !super::segmenter::has_any_sound(current, sample_rate) {
        return Some(ReuseKind::DoneOnly);
    }
    None
}

#[cfg(test)]
mod tests;
