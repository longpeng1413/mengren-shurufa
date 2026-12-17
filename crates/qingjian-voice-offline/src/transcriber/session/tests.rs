//! 离线语音识别流式分段会话单元测试。

use std::ffi::{CStr, CString};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use qingjian_core::TranscriptEvent;

use super::{Decoder, Session, is_hotword_echo};
use crate::OfflineError;
use crate::transcriber::command::Command;
use crate::transcriber::segmenter::{AUTOREGRESSIVE_MAX_SEGMENT, Segmenter};

struct FakeDecoder {
    calls: AtomicUsize,
    last_max_abs: std::sync::Mutex<f32>,
    last_len: AtomicUsize,
    reply: std::sync::Mutex<String>,
    no_hotwords_reply: std::sync::Mutex<Option<String>>,
    hotword_flags: std::sync::Mutex<Vec<bool>>,
    cancel_on_first_call: Option<Arc<AtomicBool>>,
}

impl FakeDecoder {
    fn new(reply: &str) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            last_max_abs: std::sync::Mutex::new(0.0),
            last_len: AtomicUsize::new(0),
            reply: std::sync::Mutex::new(reply.to_owned()),
            no_hotwords_reply: std::sync::Mutex::new(None),
            hotword_flags: std::sync::Mutex::new(Vec::new()),
            cancel_on_first_call: None,
        }
    }

    fn with_hotword_fallback(echo_reply: &str, recovered_reply: &str) -> Self {
        let decoder = Self::new(echo_reply);
        *decoder.no_hotwords_reply.lock().unwrap() = Some(recovered_reply.to_owned());
        decoder
    }
}

impl Decoder for FakeDecoder {
    fn decode_with_hotwords(
        &self,
        _sample_rate: u32,
        samples: &[f32],
        hotwords_csv: Option<&CStr>,
    ) -> Result<String, OfflineError> {
        let call_index = self.calls.fetch_add(1, Ordering::SeqCst);
        self.last_len.store(samples.len(), Ordering::SeqCst);
        self.hotword_flags
            .lock()
            .unwrap()
            .push(hotwords_csv.is_some());
        if call_index == 0
            && let Some(flag) = &self.cancel_on_first_call
        {
            flag.store(true, Ordering::Relaxed);
        }
        let peak = samples.iter().fold(0.0f32, |acc, &s| acc.max(s.abs()));
        *self.last_max_abs.lock().unwrap() = peak;
        if hotwords_csv.is_none()
            && let Some(fallback) = self.no_hotwords_reply.lock().unwrap().as_ref()
        {
            return Ok(fallback.clone());
        }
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
    let echo =
        "中证1000股指期货 币安和OKX UU远程 猛人交易 金荣中国 GitHub ChatGPT Claude FinalShell。";
    assert!(is_hotword_echo(echo, 1.0, &hotwords));

    let short_comma_echo = "币安，OKX，UU远程，猛人交易。";
    assert!(is_hotword_echo(short_comma_echo, 1.2, &hotwords));

    let prefix_order_echo = "中证1000股指期货，币安，OKX，UU远程，猛人交易。";
    assert!(is_hotword_echo(prefix_order_echo, 4.0, &hotwords));

    // 6 秒清晰念出 5 个专业名词清单绝不能误判成回声
    let normal_list = "打开币安、OKX、UU远程、猛人交易、金荣中国";
    assert!(!is_hotword_echo(normal_list, 6.0, &hotwords));

    let bare_normal_list = "币安、OKX、UU远程、猛人交易、金荣中国";
    assert!(!is_hotword_echo(bare_normal_list, 6.0, &hotwords));

    // 同一热词重复不计入去重热词数
    let repeated_single = "币安，币安，币安，币安，币安";
    assert!(!is_hotword_echo(repeated_single, 1.0, &hotwords));

    let normal = "我在用UU远程测试币安和OKX的行情软件。";
    assert!(!is_hotword_echo(normal, 4.0, &hotwords));

    let multi_normal = "我平时用GitHub、ChatGPT、Claude和OKX做复盘分析。";
    assert!(!is_hotword_echo(multi_normal, 5.0, &hotwords));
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

    cmd_tx.send(Command::Audio(vec![8_000i16; 16_000])).unwrap();
    let cancelled_ref = &cancelled;
    let calls = std::thread::scope(|scope| {
        let runner = scope.spawn(move || {
            session.run(&cmd_rx, cancelled_ref);
            session.recognizer.calls.load(Ordering::SeqCst)
        });

        let ev = ev_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(ev, TranscriptEvent::Partial(ref t) if t == "猛人输入法"));

        cmd_tx.send(Command::Audio(vec![0i16; 2_400])).unwrap();
        cmd_tx.send(Command::Finish).unwrap();

        let ev = ev_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(ev, TranscriptEvent::Final(ref t) if t == "猛人输入法"));
        runner.join().unwrap()
    });
    assert_eq!(calls, 1);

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
fn autoregressive_partial_is_noop_and_decode_normalizes_low_gain() {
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
    // 自回归不再在 2.3s 抢跑 partial 堵车
    session.audio.push(&vec![200i16; 2300]);
    assert!(session.partial(&cancelled));
    assert_eq!(decoder.calls.load(Ordering::SeqCst), 0);
    assert!(ev_rx.try_recv().is_err());

    // 正式 decode 仍会归一化低增益并拦截无热词可重试时的回声
    let samples = session.audio.current().to_vec();
    let out = session.decode(&samples, &cancelled).expect("decode ok");
    assert_eq!(decoder.calls.load(Ordering::SeqCst), 1);
    assert!(*decoder.last_max_abs.lock().unwrap() > 0.05);
    assert!(out.is_empty());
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

#[test]
fn hotword_echo_retries_without_hotwords_and_recovers_speech() {
    let rate = 1_000;
    let decoder = FakeDecoder::with_hotword_fallback(
        "币安，OKX，UU远程，猛人交易，Claude。",
        "帮我打开自定义短语设置。",
    );
    let (ev_tx, ev_rx) = mpsc::channel();
    let cancelled = AtomicBool::new(false);
    let hotwords = vec![
        "币安".to_owned(),
        "OKX".to_owned(),
        "UU远程".to_owned(),
        "猛人交易".to_owned(),
        "Claude".to_owned(),
    ];
    let session = Session {
        recognizer: &decoder,
        hotwords_csv: Some(CString::new(hotwords.join(",")).unwrap()),
        hotwords,
        autoregressive: true,
        audio: Segmenter::new(rate),
        events: ev_tx,
        last_partial: String::new(),
        decoded_samples: 0,
        decoded_at: Instant::now() - Duration::from_secs(1),
    };

    let speech = vec![0.25f32; 1_500];
    let text = session
        .decode(&speech, &cancelled)
        .expect("should recover speech");
    assert_eq!(text, "帮我打开自定义短语设置。");
    assert_eq!(decoder.calls.load(Ordering::SeqCst), 2);
    assert_eq!(*decoder.hotword_flags.lock().unwrap(), vec![true, false]);
    assert!(ev_rx.try_recv().is_err());

    // allow_retry = false 时绝不执行二次耗时重试
    let no_retry = session
        .decode_prepared(&speech, false, &cancelled)
        .expect("no retry path ok");
    assert!(no_retry.is_empty());
    assert_eq!(decoder.calls.load(Ordering::SeqCst), 3);
}

#[test]
fn cancellation_skips_hotword_retry_and_receiver_drop_exits_partial() {
    let rate = 1_000;
    let cancelled = Arc::new(AtomicBool::new(false));
    let mut decoder =
        FakeDecoder::with_hotword_fallback("币安，OKX，UU远程，猛人交易，Claude。", "不应执行重试");
    decoder.cancel_on_first_call = Some(Arc::clone(&cancelled));
    let (ev_tx, _ev_rx) = mpsc::channel();
    let hotwords = vec![
        "币安".to_owned(),
        "OKX".to_owned(),
        "UU远程".to_owned(),
        "猛人交易".to_owned(),
        "Claude".to_owned(),
    ];
    let session = Session {
        recognizer: &decoder,
        hotwords_csv: Some(CString::new(hotwords.join(",")).unwrap()),
        hotwords,
        autoregressive: true,
        audio: Segmenter::new(rate),
        events: ev_tx,
        last_partial: String::new(),
        decoded_samples: 0,
        decoded_at: Instant::now() - Duration::from_secs(1),
    };

    let speech = vec![0.25f32; 1_500];
    let text = session
        .decode(&speech, &cancelled)
        .expect("cancelled during first decode returns empty without retry");
    assert!(text.is_empty());
    assert_eq!(decoder.calls.load(Ordering::SeqCst), 1);

    // 接收端已断开时 SenseVoice partial 立即返回 false 早退
    let decoder2 = FakeDecoder::new("测试");
    let (ev_tx2, ev_rx2) = mpsc::channel();
    drop(ev_rx2);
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
    session2.audio.push(&vec![8_000i16; 1_000]);
    let not_cancelled = AtomicBool::new(false);
    assert!(!session2.partial(&not_cancelled));
}

#[test]
fn autoregressive_trims_edge_silence_before_decoding() {
    let rate = 1_000;
    let decoder = FakeDecoder::new("今天天气不错");
    let (ev_tx, _ev_rx) = mpsc::channel();
    let cancelled = AtomicBool::new(false);
    let session = Session {
        recognizer: &decoder,
        hotwords_csv: None,
        hotwords: Vec::new(),
        autoregressive: true,
        audio: Segmenter::new(rate),
        events: ev_tx,
        last_partial: String::new(),
        decoded_samples: 0,
        decoded_at: Instant::now() - Duration::from_secs(1),
    };

    let mut samples = vec![0.0f32; 2_800];
    samples[1_000..1_800].fill(0.25);
    let text = session.decode(&samples, &cancelled).expect("decode ok");
    assert_eq!(text, "今天天气不错");
    assert_eq!(decoder.last_len.load(Ordering::SeqCst), 1_080);
}

#[test]
fn autoregressive_short_speech_decodes_once_without_preemptive_partial() {
    let rate = 1_000;
    let decoder = FakeDecoder::new("五点八秒完整的一句话。");
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel();
    let cancelled = AtomicBool::new(false);

    let mut session = Session {
        recognizer: &decoder,
        hotwords_csv: None,
        hotwords: Vec::new(),
        autoregressive: true,
        audio: Segmenter::new(rate),
        events: ev_tx,
        last_partial: String::new(),
        decoded_samples: 0,
        decoded_at: Instant::now() - Duration::from_secs(1),
    };

    let cancelled_ref = &cancelled;
    let calls = std::thread::scope(|scope| {
        let runner = scope.spawn(move || {
            session.run(&cmd_rx, cancelled_ref);
            session.recognizer.calls.load(Ordering::SeqCst)
        });

        cmd_tx.send(Command::Audio(vec![8_000i16; 2_300])).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(ev_rx.try_recv().is_err(), "no preemptive partial at 2.3s");

        cmd_tx.send(Command::Audio(vec![300i16; 3_500])).unwrap();
        cmd_tx.send(Command::Finish).unwrap();

        let ev = ev_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(ev, TranscriptEvent::Final(ref t) if t == "五点八秒完整的一句话。"));
        runner.join().unwrap()
    });
    assert_eq!(calls, 1, "short utterance must decode exactly once");
}

#[test]
fn forced_cut_session_downgrades_pseudo_period_across_segments() {
    let rate = 100usize;
    let decoder = FakeDecoder::new("爱喝自制的刘奶奶榴莲牛奶的。");
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (ev_tx, ev_rx) = mpsc::channel();
    let cancelled = AtomicBool::new(false);

    let mut session = Session {
        recognizer: &decoder,
        hotwords_csv: None,
        hotwords: Vec::new(),
        autoregressive: true,
        audio: Segmenter::new(rate as u32),
        events: ev_tx,
        last_partial: String::new(),
        decoded_samples: 0,
        decoded_at: Instant::now() - Duration::from_secs(1),
    };

    let total = AUTOREGRESSIVE_MAX_SEGMENT * rate + 50;
    let quiet_at = (AUTOREGRESSIVE_MAX_SEGMENT - 2) * rate;
    let mut speech = vec![8_000i16; total];
    speech[quiet_at..quiet_at + 10].fill(0);
    cmd_tx.send(Command::Audio(speech)).unwrap();

    let cancelled_ref = &cancelled;
    std::thread::scope(|scope| {
        let runner = scope.spawn(move || {
            session.run(&cmd_rx, cancelled_ref);
        });

        let ev = ev_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            matches!(ev, TranscriptEvent::Partial(ref t) if t == "爱喝自制的刘奶奶榴莲牛奶的。")
        );

        *decoder.reply.lock().unwrap() = "骨质疏松症患者。".to_owned();
        cmd_tx.send(Command::Finish).unwrap();

        let ev = ev_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            matches!(ev, TranscriptEvent::Final(ref t) if t == "爱喝自制的刘奶奶榴莲牛奶的骨质疏松症患者。")
        );
        runner.join().unwrap();
    });
}
