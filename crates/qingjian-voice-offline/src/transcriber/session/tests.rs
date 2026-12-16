//! 离线语音识别流式分段会话单元测试。

use std::ffi::CStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use qingjian_core::TranscriptEvent;

use super::{Decoder, Session, is_hotword_echo};
use crate::OfflineError;
use crate::transcriber::command::Command;
use crate::transcriber::segmenter::Segmenter;

struct FakeDecoder {
    calls: AtomicUsize,
    last_max_abs: std::sync::Mutex<f32>,
    reply: std::sync::Mutex<String>,
}

impl FakeDecoder {
    fn new(reply: &str) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            last_max_abs: std::sync::Mutex::new(0.0),
            reply: std::sync::Mutex::new(reply.to_owned()),
        }
    }
}

impl Decoder for FakeDecoder {
    fn decode_with_hotwords(
        &self,
        _sample_rate: u32,
        samples: &[f32],
        _hotwords_csv: Option<&CStr>,
    ) -> Result<String, OfflineError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let peak = samples.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        *self.last_max_abs.lock().unwrap() = peak;
        Ok(self.reply.lock().unwrap().clone())
    }
}

#[test]
fn detects_hotword_echo_hallucination_without_false_positives() {
    let hotwords: Vec<String> = [
        "中证1000股指期货",
        "币安",
        "OKX",
        "UU远程",
        "猛人交易",
        "金荣中国",
        "GitHub",
        "ChatGPT",
        "Claude",
        "FinalShell",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let echo = "中证1000股指期货 币安和OKX UU远程 猛人交易 金荣中国 GitHub ChatGPT Claude FinalShell。";
    assert!(is_hotword_echo(echo, 1.0, &hotwords));

    let normal = "我在用UU远程测试币安和OKX的行情软件。";
    assert!(!is_hotword_echo(normal, 4.0, &hotwords));
}

#[test]
fn finish_reuses_partial_when_tail_is_silent_and_recomputes_on_new_speech() {
    let rate = 16_000;
    let decoder = FakeDecoder::new("猛人输入法");
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel();
    let cancelled = AtomicBool::new(false);

    let mut session = Session {
        recognizer: &decoder,
        hotwords_csv: None,
        hotwords: Vec::new(),
        autoregressive: false,
        audio: Segmenter::new(rate),
        events: ev_tx,
        last_partial: String::new(),
        decoded_samples: 0,
        decoded_at: Instant::now() - Duration::from_secs(1),
    };

    // 1 秒有效人声 -> 触发 1 次 partial
    cmd_tx.send(Command::Audio(vec![8_000i16; 16_000])).unwrap();
    let cancelled_ref = &cancelled;
    let calls = std::thread::scope(|scope| {
        let runner = scope.spawn(move || {
            session.run(&cmd_rx, cancelled_ref);
            session.recognizer.calls.load(Ordering::SeqCst)
        });

        let ev = ev_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(ev, TranscriptEvent::Partial(ref t) if t == "猛人输入法"));

        // 追加 150ms 纯静音并结束：直接 0ms 复用 partial，不再二次全量解码。
        cmd_tx.send(Command::Audio(vec![0i16; 2_400])).unwrap();
        cmd_tx.send(Command::Finish).unwrap();

        let ev = ev_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(ev, TranscriptEvent::Final(ref t) if t == "猛人输入法"));
        runner.join().unwrap()
    });
    assert_eq!(calls, 1);

    // 对照：若松手前追加 300ms 有效人声尾音，必须重新解码不吞字。
    let decoder2 = FakeDecoder::new("猛人输入法好");
    let (cmd_tx2, cmd_rx2) = mpsc::channel();
    let (ev_tx2, ev_rx2) = mpsc::channel();
    let cancelled2 = AtomicBool::new(false);
    let mut session2 = Session {
        recognizer: &decoder2,
        hotwords_csv: None,
        hotwords: Vec::new(),
        autoregressive: false,
        audio: Segmenter::new(rate),
        events: ev_tx2,
        last_partial: String::new(),
        decoded_samples: 0,
        decoded_at: Instant::now() - Duration::from_secs(1),
    };
    cmd_tx2
        .send(Command::Audio(vec![8_000i16; 16_000]))
        .unwrap();
    let cancelled2_ref = &cancelled2;
    let calls2 = std::thread::scope(|scope| {
        let runner2 = scope.spawn(move || {
            session2.run(&cmd_rx2, cancelled2_ref);
            session2.recognizer.calls.load(Ordering::SeqCst)
        });
        let _ = ev_rx2.recv_timeout(Duration::from_secs(2)).unwrap();
        cmd_tx2.send(Command::Audio(vec![9_000i16; 4_800])).unwrap();
        cmd_tx2.send(Command::Finish).unwrap();
        let ev2 = ev_rx2.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(ev2, TranscriptEvent::Final(ref t) if t == "猛人输入法好"));
        runner2.join().unwrap()
    });
    assert_eq!(calls2, 2);
}

#[test]
fn autoregressive_partial_normalizes_low_gain_and_filters_hotword_echo() {
    let rate = 1000;
    let decoder =
        FakeDecoder::new("币安 OKX UU远程 猛人交易 Claude 币安 OKX UU远程 猛人交易 Claude");
    let (ev_tx, ev_rx) = mpsc::channel();
    let cancelled = AtomicBool::new(false);
    let mut session = Session {
        recognizer: &decoder,
        hotwords_csv: None,
        hotwords: vec![
            "币安".to_owned(),
            "OKX".to_owned(),
            "UU远程".to_owned(),
            "猛人交易".to_owned(),
            "Claude".to_owned(),
        ],
        autoregressive: true,
        audio: Segmenter::new(rate),
        events: ev_tx,
        last_partial: String::new(),
        decoded_samples: 0,
        decoded_at: Instant::now() - Duration::from_secs(1),
    };
    // 2.3 秒低增益语音（振幅约 0.006）
    session.audio.push(&vec![200i16; 2300]);
    session.partial(&cancelled);
    assert_eq!(decoder.calls.load(Ordering::SeqCst), 1);
    // 确认 partial 经过了低增益归一化放大
    assert!(*decoder.last_max_abs.lock().unwrap() > 0.05);
    // 确认热词背诵幻觉在 partial 被拦截
    assert!(ev_rx.try_recv().is_err());
    assert!(session.last_partial.is_empty());
}

#[test]
fn finish_recomputes_short_110ms_unvoiced_onset_plus_vowel_nucleus_word() {
    let rate = 16_000;
    let decoder = FakeDecoder::new("今天天气真");
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel();
    let cancelled = AtomicBool::new(false);

    let mut session = Session {
        recognizer: &decoder,
        hotwords_csv: None,
        hotwords: Vec::new(),
        autoregressive: false,
        audio: Segmenter::new(rate),
        events: ev_tx,
        last_partial: String::new(),
        decoded_samples: 0,
        decoded_at: Instant::now() - Duration::from_secs(1),
    };

    cmd_tx.send(Command::Audio(vec![8_000i16; 16_000])).unwrap();
    let cancelled_ref = &cancelled;
    let calls = std::thread::scope(|scope| {
        let runner = scope.spawn(move || {
            session.run(&cmd_rx, cancelled_ref);
            session.recognizer.calls.load(Ordering::SeqCst)
        });

        let ev = ev_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(ev, TranscriptEvent::Partial(ref t) if t == "今天天气真"));

        *decoder.reply.lock().unwrap() = "今天天气真好".to_owned();
        // 构造 110ms (< 120ms) 句末短字波形：55ms 清擦音前导 (300) + 45ms 短元音核 (2600) + 10ms 尾衰减 (200)
        let mut short_word = Vec::with_capacity(1_760);
        short_word.extend(std::iter::repeat_n(300i16, 880));
        short_word.extend(std::iter::repeat_n(2_600i16, 720));
        short_word.extend(std::iter::repeat_n(200i16, 160));
        assert_eq!(short_word.len(), 1_760);

        cmd_tx.send(Command::Audio(short_word)).unwrap();
        cmd_tx.send(Command::Finish).unwrap();

        let ev = ev_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(ev, TranscriptEvent::Final(ref t) if t == "今天天气真好"));
        runner.join().unwrap()
    });
    assert_eq!(
        calls, 2,
        "110ms trailing syllable must trigger final re-decode"
    );
}
