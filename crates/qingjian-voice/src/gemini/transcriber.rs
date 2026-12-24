use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;

use qingjian_core::{Transcriber, TranscriptEvent};

use super::GeminiConfig;
use super::api::{REQUEST_TIMEOUT, sanitize_hotwords, transcribe_wav};
use crate::VoiceError;
use crate::audio::{MAX_RECORDING_SECS, encode_wav_16k};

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

pub struct GeminiTranscriber {
    config: GeminiConfig,
    hotwords: Vec<String>,
    current: Option<Session>,
}

impl GeminiTranscriber {
    pub fn new(config: GeminiConfig) -> Self {
        Self {
            config,
            hotwords: Vec::new(),
            current: None,
        }
    }
}

impl Transcriber for GeminiTranscriber {
    fn available(&self) -> bool {
        self.config.ready()
    }

    fn set_hotwords(&mut self, hotwords: &[String]) {
        self.hotwords = sanitize_hotwords(hotwords);
    }

    fn start(&mut self, sample_rate: u32) {
        self.cancel();
        if !(8_000..=192_000).contains(&sample_rate) {
            self.current = Some(Session::ImmediateError(
                VoiceError::Protocol("sample rate out of range").describe(),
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
        let config = self.config.clone();
        let hotwords = self.hotwords.clone();

        let spawned = thread::Builder::new()
            .name("qingjian-gemini-voice".to_owned())
            .spawn(move || {
                let result = run_request(&config, &hotwords, sample_rate, &samples, &flag);
                if flag.load(Ordering::Relaxed) {
                    return;
                }
                let event = match result {
                    Ok(Some(text)) => TranscriptEvent::Final(text),
                    Ok(None) => return,
                    Err(error) => TranscriptEvent::Error(error.describe()),
                };
                let _ = event_sender.send(event);
            });

        match spawned {
            Ok(_) => {
                self.current = Some(Session::Running { events, cancelled });
            }
            Err(error) => {
                tracing::error!(%error, "cannot spawn gemini voice recognition thread");
                self.current = Some(Session::ImmediateError(
                    VoiceError::Connect("cannot start worker thread".to_owned()).describe(),
                ));
            }
        }
    }

    fn cancel(&mut self) {
        if let Some(Session::Running { cancelled, .. }) = self.current.take() {
            cancelled.store(true, Ordering::Relaxed);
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
                    Some(TranscriptEvent::Error(VoiceError::Closed.describe()))
                }
            },
        }
    }
}

impl Drop for GeminiTranscriber {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn run_request(
    config: &GeminiConfig,
    hotwords: &[String],
    sample_rate: u32,
    samples: &[i16],
    cancelled: &AtomicBool,
) -> Result<Option<String>, VoiceError> {
    if cancelled.load(Ordering::Relaxed) {
        return Ok(None);
    }
    if !config.ready() {
        return Err(VoiceError::MissingApiKey);
    }
    let wav = encode_wav_16k(samples, sample_rate)?;
    if cancelled.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| VoiceError::Connect("cannot start request runtime".to_owned()))?;
    runtime.block_on(transcribe_wav(
        config,
        &wav,
        hotwords,
        cancelled,
        REQUEST_TIMEOUT,
    ))
}

#[cfg(test)]
mod tests {
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn gemini_cancellation_aborts_before_and_during_request() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let (in_flight_tx, in_flight_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                in_flight_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            }
        });

        let cfg = GeminiConfig::new("test-key").with_base_url(format!("http://{addr}"));
        let mut t1 = GeminiTranscriber::new(cfg.clone());
        t1.start(16_000);
        t1.feed(&[100i16; 1_600]);
        t1.cancel();
        t1.finish();
        thread::sleep(Duration::from_millis(50));
        assert!(t1.poll().is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let mut t2 = GeminiTranscriber::new(cfg.clone());
        t2.start(16_000);
        t2.feed(&[100i16; 1_600]);
        t2.finish();
        in_flight_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        t2.cancel();
        assert!(t2.poll().is_none());
        let _ = release_tx.send(());

        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_worker = Arc::clone(&cancelled);
        let worker = thread::spawn(move || {
            run_request(&cfg, &[], 16_000, &[100i16; 1_600], &cancelled_worker)
        });
        in_flight_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let started = Instant::now();
        cancelled.store(true, Ordering::Relaxed);
        let res = worker.join().unwrap().unwrap();
        assert!(res.is_none());
        assert!(started.elapsed() < Duration::from_millis(150));

        let _ = release_tx.send(());
        server.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn gemini_feed_caps_buffer_at_max_recording_secs() {
        let mut t = GeminiTranscriber::new(GeminiConfig::new("k"));
        t.start(8_000);
        let chunk = vec![7i16; 8_000 * 40];
        t.feed(&chunk);
        t.feed(&chunk);
        if let Some(Session::Recording { samples, .. }) = &t.current {
            assert_eq!(samples.len(), 8_000 * MAX_RECORDING_SECS);
        } else {
            panic!("expected recording session");
        }
    }
}
