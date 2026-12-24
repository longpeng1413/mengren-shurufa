use std::ffi::CString;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use qingjian_core::TranscriptEvent;

use super::command::Command;
use super::segmenter::{
    Segmenter, has_any_sound, has_tail_speech, normalize_low_gain, trim_edge_silence,
};
use crate::recognizer::Recognizer;
use crate::{OfflineConfig, OfflineError, shared};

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
    if cancelled.load(Ordering::Relaxed) {
        drop(recognizer);
        return;
    }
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

pub(crate) fn transcribe_blocking(
    config: &OfflineConfig,
    sample_rate: u32,
    samples: &[i16],
    hotwords: &[String],
) -> Result<String, OfflineError> {
    crate::recognizer::validate_sample_rate(sample_rate)?;
    if samples.is_empty() {
        return Ok(String::new());
    }
    let recognizer = shared::acquire(config)?;
    let kind = config.model.kind();
    let result = transcribe_with_decoder(
        &*recognizer,
        kind.is_autoregressive(),
        kind.supports_hotwords(),
        sample_rate,
        samples,
        hotwords,
    );
    shared::touch();
    drop(recognizer);
    result
}

fn prepare_hotwords(
    supports_hotwords: bool,
    hotwords: &[String],
) -> (Option<CString>, Vec<String>) {
    if !supports_hotwords {
        return (None, Vec::new());
    }
    let cleaned: Vec<String> = hotwords
        .iter()
        .map(|w| w.replace([',', '\0', '\r', '\n'], "").trim().to_owned())
        .filter(|w| !w.is_empty())
        .collect();
    if cleaned.is_empty() {
        return (None, Vec::new());
    }
    match CString::new(cleaned.join(",")) {
        Ok(csv) => (Some(csv), cleaned),
        Err(_) => (None, Vec::new()),
    }
}

fn transcribe_with_decoder<D: Decoder>(
    recognizer: &D,
    autoregressive: bool,
    supports_hotwords: bool,
    sample_rate: u32,
    samples: &[i16],
    hotwords: &[String],
) -> Result<String, OfflineError> {
    let (hotwords_csv, cleaned_hotwords) = prepare_hotwords(supports_hotwords, hotwords);
    let (events, _rx) = mpsc::channel();
    let mut session = Session {
        recognizer,
        hotwords_csv,
        hotwords: cleaned_hotwords,
        autoregressive,
        audio: Segmenter::new(sample_rate),
        events,
        last_partial: String::new(),
        decoded_samples: 0,
        decoded_at: Instant::now(),
    };
    session.transcribe_all(samples)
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

    last_partial: String,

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

    fn apply(&mut self, command: Command) -> bool {
        match command {
            Command::Audio(samples) => {
                self.audio.push(&samples);
                false
            }
            Command::Finish => true,
        }
    }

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

    fn decode(&self, samples: &[f32], cancelled: &AtomicBool) -> Option<String> {
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        match self.decode_checked(samples, cancelled) {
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

    fn decode_checked(
        &self,
        samples: &[f32],
        cancelled: &AtomicBool,
    ) -> Result<String, OfflineError> {
        let rate = self.audio.sample_rate();
        if self.autoregressive && !has_any_sound(samples, rate) {
            return Ok(String::new());
        }
        self.decode_prepared(samples, true, cancelled)
    }

    fn transcribe_all(&mut self, samples: &[i16]) -> Result<String, OfflineError> {
        let cancelled = AtomicBool::new(false);
        let chunk_len = (self.audio.sample_rate() as usize / 10).max(1);
        for chunk in samples.chunks(chunk_len) {
            self.audio.push(chunk);
            loop {
                let cut = if self.autoregressive {
                    self.audio.split_on_pause()
                } else {
                    self.audio.split_off()
                };
                let Some(cut) = cut else {
                    break;
                };
                let text = self.decode_checked(&cut.samples, &cancelled)?;
                self.audio.append_done_with_cut(&text, cut.kind);
            }
        }
        let current = self.audio.current().to_vec();
        let rate = self.audio.sample_rate();
        if matches!(
            reuse_partial_on_finish(
                self.autoregressive,
                self.audio.has_done(),
                &current,
                rate,
                self.audio.speech_peak(),
                0,
                "",
            ),
            Some(ReuseKind::DoneOnly)
        ) {
            return Ok(self.audio.text_with(""));
        }
        let tail = self.decode_checked(&current, &cancelled)?;
        Ok(self.audio.text_with(&tail))
    }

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

#[cfg(test)]
mod blocking_tests {
    use std::ffi::CStr;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{Decoder, transcribe_with_decoder};
    use crate::OfflineError;
    use crate::transcriber::segmenter::AUTOREGRESSIVE_MAX_SEGMENT;

    struct ScriptedDecoder {
        calls: AtomicUsize,
        hotwords_seen: Mutex<Vec<Option<String>>>,
        replies: Mutex<Vec<String>>,
    }

    impl ScriptedDecoder {
        fn new(replies: &[&str]) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                hotwords_seen: Mutex::new(Vec::new()),
                replies: Mutex::new(replies.iter().map(|s| (*s).to_owned()).collect()),
            }
        }
    }

    impl Decoder for ScriptedDecoder {
        fn decode_with_hotwords(
            &self,
            _sample_rate: u32,
            _samples: &[f32],
            hotwords_csv: Option<&CStr>,
        ) -> Result<String, OfflineError> {
            let idx = self.calls.fetch_add(1, Ordering::SeqCst);
            self.hotwords_seen.lock().unwrap().push(
                hotwords_csv
                    .and_then(|c| c.to_str().ok())
                    .map(str::to_owned),
            );
            let replies = self.replies.lock().unwrap();
            Ok(replies
                .get(idx)
                .cloned()
                .unwrap_or_else(|| replies.last().cloned().unwrap_or_default()))
        }
    }

    #[test]
    fn blocking_transcribe_recovers_hotword_echo_and_joins_forced_segments() {
        let hotwords = vec![
            "币安".to_owned(),
            "OKX".to_owned(),
            "UU远程".to_owned(),
            "猛人交易".to_owned(),
            "Claude".to_owned(),
        ];

        let silent_decoder = ScriptedDecoder::new(&["不应该解码"]);
        let silent = transcribe_with_decoder(
            &silent_decoder,
            true,
            true,
            1_000,
            &vec![0i16; 1_500],
            &hotwords,
        )
        .unwrap();
        assert!(silent.is_empty());
        assert_eq!(silent_decoder.calls.load(Ordering::SeqCst), 0);

        let echo_decoder = ScriptedDecoder::new(&[
            "币安，OKX，UU远程，猛人交易，Claude。",
            "帮我打开自定义短语设置。",
        ]);
        let recovered = transcribe_with_decoder(
            &echo_decoder,
            true,
            true,
            1_000,
            &vec![8_000i16; 1_500],
            &hotwords,
        )
        .unwrap();
        assert_eq!(recovered, "帮我打开自定义短语设置。");
        assert_eq!(echo_decoder.calls.load(Ordering::SeqCst), 2);
        let seen = echo_decoder.hotwords_seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![Some("币安,OKX,UU远程,猛人交易,Claude".to_owned()), None]
        );

        let rate = 100usize;
        let total = AUTOREGRESSIVE_MAX_SEGMENT * rate + 50;
        let quiet_at = (AUTOREGRESSIVE_MAX_SEGMENT - 2) * rate;
        let mut speech = vec![8_000i16; total];
        speech[quiet_at..quiet_at + 10].fill(0);
        let join_decoder =
            ScriptedDecoder::new(&["爱喝自制的刘奶奶榴莲牛奶的。", "骨质疏松症患者。"]);
        let joined =
            transcribe_with_decoder(&join_decoder, true, false, rate as u32, &speech, &hotwords)
                .unwrap();
        assert_eq!(joined, "爱喝自制的刘奶奶榴莲牛奶的骨质疏松症患者。");
    }
}
