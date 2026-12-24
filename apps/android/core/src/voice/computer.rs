use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use qingjian_clipboard_sync::{
    VoiceAsrClient, VoiceAsrError, VoiceAsrHeader, VoiceAsrMeasured, VoiceAsrOp, VoiceBenchRecord,
    VoiceRouteKind,
};
use qingjian_core::{Transcriber, TranscriptEvent};
use qingjian_voice::audio::{MAX_RECORDING_SECS, TARGET_SAMPLE_RATE};
use qingjian_voice::encode_audio_16k_lossless;

const MAX_HOTWORDS: usize = 32;

static TRACE_SEQ: AtomicU64 = AtomicU64::new(0);

type ClientProvider = Arc<dyn Fn() -> Option<VoiceAsrClient> + Send + Sync>;

enum Session {
    Recording {
        sample_rate: u32,
        samples: Vec<i16>,
        max_samples: usize,
    },
    Running {
        events: Receiver<TranscriptEvent>,
        cancelled: Arc<AtomicBool>,
    },
    ImmediateError(String),
}

pub struct ComputerTranscriber {
    client_provider: ClientProvider,
    hotwords: Vec<String>,
    current: Option<Session>,
}

impl ComputerTranscriber {
    pub fn new() -> Self {
        Self::with_provider(Arc::new(crate::jni::clipboard::voice_asr_client))
    }

    pub(crate) fn with_provider(client_provider: ClientProvider) -> Self {
        Self {
            client_provider,
            hotwords: Vec::new(),
            current: None,
        }
    }
}

impl Default for ComputerTranscriber {
    fn default() -> Self {
        Self::new()
    }
}

impl Transcriber for ComputerTranscriber {
    fn available(&self) -> bool {
        (self.client_provider)().is_some_and(|client| client.has_paired_peer())
    }

    fn set_hotwords(&mut self, hotwords: &[String]) {
        self.hotwords = sanitize_hotwords(hotwords);
    }

    fn start(&mut self, sample_rate: u32) {
        self.cancel();
        if !(8_000..=192_000).contains(&sample_rate) {
            self.current = Some(Session::ImmediateError(
                "不支持的录音采样率，请重试".to_owned(),
            ));
            return;
        }
        let max_samples = (sample_rate as usize).saturating_mul(MAX_RECORDING_SECS);
        self.current = Some(Session::Recording {
            sample_rate,
            samples: Vec::new(),
            max_samples,
        });
    }

    fn feed(&mut self, samples: &[i16]) {
        if let Some(Session::Recording {
            samples: buffer,
            max_samples,
            ..
        }) = &mut self.current
        {
            let remaining = max_samples.saturating_sub(buffer.len());
            if remaining == 0 {
                return;
            }
            let take = remaining.min(samples.len());
            buffer.extend_from_slice(&samples[..take]);
        }
    }

    fn finish(&mut self) {
        let Some(Session::Recording {
            sample_rate,
            samples,
            ..
        }) = self.current.take()
        else {
            return;
        };

        let (event_sender, events) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let provider = Arc::clone(&self.client_provider);
        let hotwords = self.hotwords.clone();

        let spawned = thread::Builder::new()
            .name("mengren-voice-computer".to_owned())
            .spawn(move || {
                let event = run_transcribe(&*provider, &samples, sample_rate, hotwords, &flag);
                if flag.load(Ordering::Acquire) {
                    return;
                }
                if let Some(event) = event {
                    let _ = event_sender.send(event);
                }
            });

        match spawned {
            Ok(_) => {
                self.current = Some(Session::Running { events, cancelled });
            }
            Err(error) => {
                tracing::error!(%error, "cannot spawn computer voice thread");
                self.current = Some(Session::ImmediateError(
                    "无法启动电脑语音识别线程".to_owned(),
                ));
            }
        }
    }

    fn cancel(&mut self) {
        if let Some(Session::Running { cancelled, .. }) = self.current.take() {
            cancelled.store(true, Ordering::Release);
        }
    }

    fn poll(&mut self) -> Option<TranscriptEvent> {
        let session = self.current.as_ref()?;
        match session {
            Session::Recording { .. } => None,
            Session::ImmediateError(_) => {
                if let Some(Session::ImmediateError(message)) = self.current.take() {
                    Some(TranscriptEvent::Error(message))
                } else {
                    None
                }
            }
            Session::Running { events, .. } => match events.try_recv() {
                Ok(event) => {
                    if !matches!(event, TranscriptEvent::Partial(_)) {
                        self.current = None;
                    }
                    Some(event)
                }
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    self.current = None;
                    Some(TranscriptEvent::Error(
                        VoiceAsrError::NoOnlinePeer.describe(),
                    ))
                }
            },
        }
    }
}

impl Drop for ComputerTranscriber {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct BenchOutcome<'a> {
    trace_id: &'a str,
    ok: bool,
    encoding: &'a str,
    audio_ms: u32,
    raw_bytes: usize,
    wire_bytes: usize,
    encode_ms: Option<u32>,
    total_ms: u32,
    measured: Option<&'a VoiceAsrMeasured>,
    chars: usize,
    error: Option<String>,
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn next_trace_id() -> String {
    let ts = now_unix_ms() & 0xFFFF_FFFF;
    let seq = TRACE_SEQ.fetch_add(1, Ordering::Relaxed) & 0xFFFF;
    format!("{ts:08x}{seq:04x}")
}

fn duration_ms(elapsed: Duration) -> u32 {
    u32::try_from(elapsed.as_millis()).unwrap_or(u32::MAX)
}

fn audio_duration_ms(sample_count: usize, sample_rate: u32) -> u32 {
    if sample_rate == 0 {
        return 0;
    }
    let ms = (sample_count as u64)
        .saturating_mul(1000)
        .saturating_div(u64::from(sample_rate));
    u32::try_from(ms).unwrap_or(u32::MAX)
}

fn route_label(route: VoiceRouteKind) -> &'static str {
    match route {
        VoiceRouteKind::Lan => "lan",
        VoiceRouteKind::Relay => "relay",
        VoiceRouteKind::Unknown => "unknown",
    }
}

fn calc_net_ms(exchange_ms: Option<u32>, pipe_ms: Option<u32>) -> Option<u32> {
    exchange_ms.map(|ex| ex.saturating_sub(pipe_ms.unwrap_or(0)))
}

fn build_bench_record(outcome: &BenchOutcome<'_>) -> VoiceBenchRecord {
    let timing = outcome.measured.and_then(|m| m.response.timing);
    VoiceBenchRecord {
        ts_ms: now_unix_ms(),
        side: "android".to_owned(),
        trace_id: outcome.trace_id.to_owned(),
        ok: outcome.ok,
        route: outcome
            .measured
            .map_or(VoiceRouteKind::Unknown, |m| m.route),
        encoding: outcome.encoding.to_owned(),
        audio_ms: outcome.audio_ms,
        raw_bytes: outcome.raw_bytes,
        wire_bytes: outcome.wire_bytes,
        reused_conn: outcome.measured.map(|m| m.reused_conn),
        retried: outcome.measured.map(|m| m.retried),
        encode_ms: outcome.encode_ms,
        dial_ms: outcome.measured.map(|m| m.dial_ms),
        exchange_ms: outcome.measured.map(|m| m.exchange_ms),
        pipe_ms: timing.and_then(|t| t.pipe_ms),
        queue_ms: timing.and_then(|t| t.queue_ms),
        decode_ms: timing.and_then(|t| t.decode_ms),
        infer_ms: timing.and_then(|t| t.infer_ms),
        total_ms: outcome.total_ms,
        model_loaded_before: timing.and_then(|t| t.model_loaded_before),
        error: outcome.error.clone(),
    }
}

fn record_and_log_bench(bench_path: Option<&Path>, outcome: &BenchOutcome<'_>) -> VoiceBenchRecord {
    let record = build_bench_record(outcome);
    let net_ms = calc_net_ms(record.exchange_ms, record.pipe_ms);
    tracing::info!(
        trace_id = %record.trace_id,
        route = route_label(record.route),
        reused_conn = ?record.reused_conn,
        retried = ?record.retried,
        codec = %record.encoding,
        raw_bytes = record.raw_bytes,
        wire_bytes = record.wire_bytes,
        encode_ms = ?record.encode_ms,
        dial_ms = ?record.dial_ms,
        net_ms = ?net_ms,
        pipe_ms = ?record.pipe_ms,
        queue_ms = ?record.queue_ms,
        decode_ms = ?record.decode_ms,
        infer_ms = ?record.infer_ms,
        total_ms = record.total_ms,
        chars = outcome.chars,
        ok = record.ok,
        "remote voice transcribe"
    );
    if let Some(path) = bench_path
        && let Err(error) =
            qingjian_clipboard_sync::service::voice_bench::append_record(path, &record)
    {
        tracing::warn!(%error, path = %path.display(), "append voice bench record failed");
    }
    record
}

fn run_transcribe(
    provider: &(dyn Fn() -> Option<VoiceAsrClient> + Send + Sync),
    samples: &[i16],
    sample_rate: u32,
    hotwords: Vec<String>,
    cancelled: &AtomicBool,
) -> Option<TranscriptEvent> {
    if cancelled.load(Ordering::Acquire) {
        return None;
    }
    let Some(client) = provider() else {
        return Some(TranscriptEvent::Error(
            "请先开启跨设备剪贴板同步并配对电脑".to_owned(),
        ));
    };

    let bench_file = crate::jni::logging::voice_bench_file();
    let bench_path = bench_file.as_deref();
    let total_started = Instant::now();
    let trace_id = next_trace_id();
    let audio_ms = audio_duration_ms(samples.len(), sample_rate);
    let prefer_compressed = client.supports_dpcm_deflate();
    let encode_started = Instant::now();
    let (encoding, wire_bytes, raw_wav_bytes) =
        match encode_audio_16k_lossless(samples, sample_rate, prefer_compressed) {
            Ok(encoded) => encoded,
            Err(error) => {
                let message = error.describe();
                record_and_log_bench(
                    bench_path,
                    &BenchOutcome {
                        trace_id: &trace_id,
                        ok: false,
                        encoding: if prefer_compressed {
                            "pcm16_dpcm_deflate"
                        } else {
                            "wav"
                        },
                        audio_ms,
                        raw_bytes: 0,
                        wire_bytes: 0,
                        encode_ms: Some(duration_ms(encode_started.elapsed())),
                        total_ms: duration_ms(total_started.elapsed()),
                        measured: None,
                        chars: 0,
                        error: Some(message.clone()),
                    },
                );
                return Some(TranscriptEvent::Error(message));
            }
        };
    let encode_ms = duration_ms(encode_started.elapsed());
    let wire_len = wire_bytes.len();

    if cancelled.load(Ordering::Acquire) {
        return None;
    }

    let header = VoiceAsrHeader {
        op: VoiceAsrOp::Transcribe,
        encoding: encoding.to_owned(),
        sample_rate: TARGET_SAMPLE_RATE,
        hotwords,
        trace_id: Some(trace_id.clone()),
        raw_bytes: u32::try_from(raw_wav_bytes).ok(),
        audio_ms: Some(audio_ms),
    };

    match client.transcribe_measured(header, wire_bytes, cancelled) {
        Ok(measured) => {
            if measured.response.ok {
                if cancelled.load(Ordering::Acquire) {
                    record_and_log_bench(
                        bench_path,
                        &BenchOutcome {
                            trace_id: &trace_id,
                            ok: false,
                            encoding,
                            audio_ms,
                            raw_bytes: raw_wav_bytes,
                            wire_bytes: wire_len,
                            encode_ms: Some(encode_ms),
                            total_ms: duration_ms(total_started.elapsed()),
                            measured: Some(&measured),
                            chars: 0,
                            error: Some(VoiceAsrError::Cancelled.describe()),
                        },
                    );
                    return None;
                }
                let chars = measured.response.text.chars().count();
                record_and_log_bench(
                    bench_path,
                    &BenchOutcome {
                        trace_id: &trace_id,
                        ok: true,
                        encoding,
                        audio_ms,
                        raw_bytes: raw_wav_bytes,
                        wire_bytes: wire_len,
                        encode_ms: Some(encode_ms),
                        total_ms: duration_ms(total_started.elapsed()),
                        measured: Some(&measured),
                        chars,
                        error: None,
                    },
                );
                Some(TranscriptEvent::Final(measured.response.text))
            } else {
                let detail = measured
                    .response
                    .error
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "远端设备未返回识别文本".to_owned());
                let message = VoiceAsrError::Remote(detail).describe();
                record_and_log_bench(
                    bench_path,
                    &BenchOutcome {
                        trace_id: &trace_id,
                        ok: false,
                        encoding,
                        audio_ms,
                        raw_bytes: raw_wav_bytes,
                        wire_bytes: wire_len,
                        encode_ms: Some(encode_ms),
                        total_ms: duration_ms(total_started.elapsed()),
                        measured: Some(&measured),
                        chars: 0,
                        error: Some(message.clone()),
                    },
                );
                if cancelled.load(Ordering::Acquire) {
                    None
                } else {
                    Some(TranscriptEvent::Error(message))
                }
            }
        }
        Err(error) => {
            let message = error.describe();
            record_and_log_bench(
                bench_path,
                &BenchOutcome {
                    trace_id: &trace_id,
                    ok: false,
                    encoding,
                    audio_ms,
                    raw_bytes: raw_wav_bytes,
                    wire_bytes: wire_len,
                    encode_ms: Some(encode_ms),
                    total_ms: duration_ms(total_started.elapsed()),
                    measured: None,
                    chars: 0,
                    error: Some(message.clone()),
                },
            );
            if matches!(error, VoiceAsrError::Cancelled) {
                None
            } else {
                Some(TranscriptEvent::Error(message))
            }
        }
    }
}

fn sanitize_hotwords(hotwords: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in hotwords {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !seen.insert(trimmed.to_owned()) {
            continue;
        }
        out.push(trimmed.to_owned());
        if out.len() >= MAX_HOTWORDS {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use qingjian_clipboard_sync::{
        VOICE_BENCH_FILE_NAME, VoiceAsrError, VoiceAsrMeasured, VoiceAsrResponse,
        VoiceAsrServerTiming, VoiceBenchRecord, VoiceRouteKind,
    };
    use qingjian_core::{Transcriber, TranscriptEvent};
    use qingjian_voice::audio::TARGET_SAMPLE_RATE;
    use qingjian_voice::encode_audio_16k_lossless;

    use super::{
        BenchOutcome, ComputerTranscriber, MAX_HOTWORDS, Session, audio_duration_ms, calc_net_ms,
        next_trace_id, record_and_log_bench, sanitize_hotwords,
    };

    #[test]
    fn computer_transcriber_enforces_sample_rate_buffer_limit_and_hotword_cap() {
        let mut t = ComputerTranscriber::with_provider(Arc::new(|| None));
        assert!(!t.available());

        let many: Vec<String> = (0..50)
            .map(|i| format!("  热词{}  ", i % 40))
            .chain(std::iter::once("   ".to_owned()))
            .collect();
        t.set_hotwords(&many);
        assert_eq!(t.hotwords.len(), MAX_HOTWORDS);
        assert_eq!(
            sanitize_hotwords(&[" a ".into(), "a".into(), "".into()]),
            vec!["a"]
        );

        t.start(4_000);
        assert!(matches!(t.poll(), Some(TranscriptEvent::Error(_))));
        assert!(t.poll().is_none());

        t.start(16_000);
        let chunk = vec![42i16; 16_000 * 35];
        t.feed(&chunk);
        t.feed(&chunk);
        match &t.current {
            Some(Session::Recording { samples, .. }) => assert_eq!(samples.len(), 16_000 * 60),
            _ => panic!("expected recording session"),
        }

        t.cancel();
        assert!(t.current.is_none());
    }

    #[test]
    fn computer_transcriber_reports_error_when_sync_service_not_running() {
        let mut t = ComputerTranscriber::with_provider(Arc::new(|| None));
        t.start(16_000);
        t.feed(&[0i16; 160]);
        t.finish();

        let deadline = Instant::now() + Duration::from_secs(2);
        let event = loop {
            if let Some(ev) = t.poll() {
                break ev;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for error event"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        match event {
            TranscriptEvent::Error(msg) => assert!(msg.contains("跨设备剪贴板同步")),
            other => panic!("expected error, got {other:?}"),
        }
    }

    #[test]
    fn trace_id_is_12_lowercase_hex_chars_and_unique() {
        let mut seen = HashSet::new();
        for _ in 0..64 {
            let id = next_trace_id();
            assert_eq!(id.len(), 12);
            assert!(
                id.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "unexpected trace_id format: {id}"
            );
            assert!(seen.insert(id), "duplicate trace_id generated");
        }
    }

    #[test]
    fn encode_audio_16k_lossless_paths_and_audio_duration() {
        assert_eq!(audio_duration_ms(16_000, 16_000), 1_000);
        assert_eq!(audio_duration_ms(48_000, 48_000), 1_000);
        assert_eq!(audio_duration_ms(0, 16_000), 0);
        assert_eq!(audio_duration_ms(16_000, 0), 0);

        let speech: Vec<i16> = (0..16_000)
            .map(|i| ((i as f32 * 0.08).sin() * 6_000.0) as i16)
            .collect();
        let (codec_cmp, wire_cmp, raw_cmp) =
            encode_audio_16k_lossless(&speech, TARGET_SAMPLE_RATE, true).unwrap();
        assert_eq!(codec_cmp, "pcm16_dpcm_deflate");
        assert_eq!(raw_cmp, speech.len() * 2 + 44);
        assert!(wire_cmp.len() < raw_cmp);

        let (codec_wav, wire_wav, raw_wav) =
            encode_audio_16k_lossless(&speech, TARGET_SAMPLE_RATE, false).unwrap();
        assert_eq!(codec_wav, "wav");
        assert_eq!(wire_wav.len(), raw_wav);
    }

    #[test]
    fn bench_record_fields_and_jsonl_persistence_cover_success_and_failures() {
        let dir = std::env::temp_dir().join(format!(
            "mengren-voice-bench-test-{}-{}",
            std::process::id(),
            next_trace_id()
        ));
        let path = dir.join(VOICE_BENCH_FILE_NAME);

        let secret_text = "绝密语音正文不得落盘";
        let ok_measured = VoiceAsrMeasured {
            response: VoiceAsrResponse {
                ok: true,
                ready: true,
                loaded: true,
                model: "qwen3-asr".to_owned(),
                text: secret_text.to_owned(),
                error: None,
                timing: Some(VoiceAsrServerTiming {
                    pipe_ms: Some(140),
                    queue_ms: Some(3),
                    decode_ms: Some(8),
                    infer_ms: Some(125),
                    model_loaded_before: Some(true),
                }),
            },
            route: VoiceRouteKind::Lan,
            reused_conn: true,
            retried: false,
            dial_ms: 0,
            exchange_ms: 260,
        };
        let ok_rec = record_and_log_bench(
            Some(&path),
            &BenchOutcome {
                trace_id: "000000010001",
                ok: true,
                encoding: "pcm16_dpcm_deflate",
                audio_ms: 2_000,
                raw_bytes: 64_044,
                wire_bytes: 28_000,
                encode_ms: Some(6),
                total_ms: 270,
                measured: Some(&ok_measured),
                chars: secret_text.chars().count(),
                error: None,
            },
        );
        assert_eq!(ok_rec.side, "android");
        assert!(ok_rec.ok);
        assert_eq!(ok_rec.route, VoiceRouteKind::Lan);
        assert_eq!(calc_net_ms(ok_rec.exchange_ms, ok_rec.pipe_ms), Some(120));
        assert_eq!(ok_rec.model_loaded_before, Some(true));

        let remote_err_measured = VoiceAsrMeasured {
            response: VoiceAsrResponse {
                ok: false,
                ready: false,
                loaded: false,
                model: String::new(),
                text: String::new(),
                error: Some("model not ready".to_owned()),
                timing: Some(VoiceAsrServerTiming {
                    pipe_ms: Some(25),
                    queue_ms: Some(1),
                    decode_ms: Some(4),
                    infer_ms: None,
                    model_loaded_before: Some(false),
                }),
            },
            route: VoiceRouteKind::Relay,
            reused_conn: false,
            retried: true,
            dial_ms: 88,
            exchange_ms: 190,
        };
        let remote_err_rec = record_and_log_bench(
            Some(&path),
            &BenchOutcome {
                trace_id: "000000010002",
                ok: false,
                encoding: "wav",
                audio_ms: 1_500,
                raw_bytes: 48_044,
                wire_bytes: 48_044,
                encode_ms: Some(2),
                total_ms: 285,
                measured: Some(&remote_err_measured),
                chars: 0,
                error: Some(VoiceAsrError::Remote("model not ready".to_owned()).describe()),
            },
        );
        assert!(!remote_err_rec.ok);
        assert_eq!(remote_err_rec.route, VoiceRouteKind::Relay);
        assert_eq!(remote_err_rec.retried, Some(true));
        assert_eq!(
            calc_net_ms(remote_err_rec.exchange_ms, remote_err_rec.pipe_ms),
            Some(165)
        );

        let transport_err_rec = record_and_log_bench(
            Some(&path),
            &BenchOutcome {
                trace_id: "000000010003",
                ok: false,
                encoding: "pcm16_dpcm_deflate",
                audio_ms: 1_000,
                raw_bytes: 32_044,
                wire_bytes: 15_000,
                encode_ms: Some(4),
                total_ms: 35_005,
                measured: None,
                chars: 0,
                error: Some(VoiceAsrError::Timeout.describe()),
            },
        );
        assert!(!transport_err_rec.ok);
        assert_eq!(transport_err_rec.route, VoiceRouteKind::Unknown);
        assert_eq!(
            calc_net_ms(transport_err_rec.exchange_ms, transport_err_rec.pipe_ms),
            None
        );

        let content = fs::read_to_string(&path).unwrap();
        assert!(!content.contains(secret_text));
        let parsed: Vec<VoiceBenchRecord> = content
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0], ok_rec);
        assert_eq!(parsed[1], remote_err_rec);
        assert_eq!(parsed[2], transport_err_rec);

        let _ = fs::remove_dir_all(&dir);
    }
}
