//! 豆包流式语音识别的 [`Transcriber`] 实现：每段识别开一个后台线程（[`super::stream`]），这边只往通道里放录音、取事件。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::thread;

use qingjian_core::{Transcriber, TranscriptEvent};

use super::VolcengineConfig;
use super::command::Command;
use super::hotwords::HotwordCorpus;
use super::running::Running;
use super::stream;
use crate::VoiceError;

pub struct VolcengineTranscriber {
    config: VolcengineConfig,

    corpus: Option<HotwordCorpus>,

    current: Option<Running>,
}

impl VolcengineTranscriber {
    pub fn new(config: VolcengineConfig) -> Self {
        Self {
            config,
            corpus: None,
            current: None,
        }
    }
}

/// 音频帧队列上限（约 4~5 秒 20ms 帧），防止弱网阻塞时内存无限增长。
const COMMAND_CAPACITY: usize = 256;

impl Transcriber for VolcengineTranscriber {
    fn available(&self) -> bool {
        self.config.ready()
    }

    fn start(&mut self, sample_rate: u32) {
        self.cancel();
        let (commands, command_receiver) = mpsc::sync_channel(COMMAND_CAPACITY);
        let (event_sender, events) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let config = self.config.clone();
        let corpus = self.corpus.clone();
        let flag = Arc::clone(&cancelled);
        let done = Arc::clone(&finished);
        let spawned = thread::Builder::new()
            .name("qingjian-voice".to_owned())
            .spawn(move || {
                if config.resource_id == VolcengineConfig::FILE_2 {
                    super::file::run(
                        config,
                        sample_rate,
                        corpus,
                        command_receiver,
                        event_sender,
                        flag,
                        done,
                    );
                } else {
                    stream::run(
                        config,
                        sample_rate,
                        corpus,
                        command_receiver,
                        event_sender,
                        flag,
                        done,
                    );
                }
            });
        match spawned {
            Ok(_) => {
                self.current = Some(Running {
                    commands,
                    events,
                    cancelled,
                    finished,
                });
            }
            Err(error) => tracing::error!(%error, "cannot spawn voice recognition thread"),
        }
    }

    fn feed(&mut self, samples: &[i16]) {
        if let Some(running) = &self.current
            && let Err(mpsc::TrySendError::Full(_)) =
                running.commands.try_send(Command::Audio(samples.to_vec()))
        {
            tracing::debug!("voice audio queue full, dropping frame");
        }
    }

    fn finish(&mut self) {
        if let Some(running) = &self.current {
            running.finished.store(true, Ordering::Release);
            let _ = running.commands.try_send(Command::Finish);
        }
    }

    fn cancel(&mut self) {
        if let Some(running) = self.current.take() {
            running.cancelled.store(true, Ordering::Relaxed);
        }
    }

    fn poll(&mut self) -> Option<TranscriptEvent> {
        let running = self.current.as_ref()?;
        match running.events.try_recv() {
            Ok(event) => {
                if !matches!(event, TranscriptEvent::Partial(_)) {
                    self.current = None;
                }
                Some(event)
            }
            Err(TryRecvError::Empty) => None,
            // 线程没交结果就走了（不该发生）：当出错收尾，壳好关面板
            Err(TryRecvError::Disconnected) => {
                self.current = None;
                Some(TranscriptEvent::Error(VoiceError::Closed.describe()))
            }
        }
    }

    fn set_hotwords(&mut self, hotwords: &[String]) {
        self.corpus = HotwordCorpus::from_raw(hotwords);
    }
}

impl Drop for VolcengineTranscriber {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn feed_is_bounded_and_nonblocking_when_queue_fills() {
        let (tx, rx) = mpsc::sync_channel(COMMAND_CAPACITY);
        let running = Running {
            commands: tx,
            events: mpsc::channel().1,
            cancelled: Arc::new(AtomicBool::new(false)),
            finished: Arc::new(AtomicBool::new(false)),
        };
        let mut transcriber = VolcengineTranscriber::new(VolcengineConfig::new("k", "r"));
        transcriber.current = Some(running);

        for _ in 0..1000 {
            transcriber.feed(&[1i16; 320]);
        }
        let mut count = 0;
        while rx.try_recv().is_ok() {
            count += 1;
        }
        assert_eq!(count, COMMAND_CAPACITY);
    }

    #[test]
    fn zero_sample_rate_fails_fast_without_network_or_hang() {
        let mut transcriber = VolcengineTranscriber::new(VolcengineConfig::new("k", "r"));
        transcriber.start(0);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if let Some(ev) = transcriber.poll() {
                assert!(matches!(ev, TranscriptEvent::Error(_)));
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("expected fast error for zero sample rate");
    }

    #[test]
    fn set_hotwords_updates_and_clears_corpus() {
        let mut transcriber = VolcengineTranscriber::new(VolcengineConfig::new("k", "r"));
        assert!(transcriber.corpus.is_none());

        transcriber.set_hotwords(&["猛人输入法".to_owned(), "Qwen3-ASR".to_owned()]);
        let corpus = transcriber.corpus.as_ref().unwrap();
        assert!(corpus.as_context_json().contains("猛人输入法"));
        assert!(corpus.as_context_json().contains("Qwen3-ASR"));

        transcriber.set_hotwords(&[]);
        assert!(transcriber.corpus.is_none());
    }
}
