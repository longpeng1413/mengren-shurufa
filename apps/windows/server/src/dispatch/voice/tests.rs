//! 模拟识别完成，走真实 Router 请求和回包。
use super::{Capture, Router};
use qingjian_core::{Engine, Transcriber, TranscriptEvent};
use qingjian_dictionary::Dictionary;
use qingjian_platform::foreground::InputFocus;
use qingjian_platform::protocol::{ClientMessage, PROTOCOL_VERSION, ServerMessage, SessionId};
use std::sync::{Arc, mpsc};
#[derive(Default)]
struct Final {
    event: Option<TranscriptEvent>,

    samples: Vec<i16>,
}
impl Transcriber for Final {
    fn available(&self) -> bool {
        true
    }
    fn start(&mut self, _: u32) {}
    fn feed(&mut self, samples: &[i16]) {
        self.samples.extend_from_slice(samples);
    }
    fn finish(&mut self) {
        let text = if self.samples.is_empty() {
            "语音文字".into()
        } else {
            format!("{:?}", self.samples)
        };
        self.event = Some(TranscriptEvent::Final(text));
    }
    fn cancel(&mut self) {
        self.event = None;
        self.samples.clear();
    }
    fn poll(&mut self) -> Option<TranscriptEvent> {
        self.event.take()
    }
}
fn router() -> Router {
    let mut r = Router::new(Engine::new(Dictionary::default()), Default::default());
    r.voice.transcriber = Box::<Final>::default();
    r.set_voice_capture(Some(Arc::new(|| {
        Ok(Capture {
            pcm: mpsc::channel().1,
            level: None,
            stop: Arc::default(),
            failure: None,
        })
    })));
    r
}

#[test]
fn final_is_delivered_once_with_legacy_poll_fallback() {
    let mut r = router();
    let session = SessionId(1);
    r.handle(ClientMessage::OpenSession {
        session,
        app: None,
        protocol: PROTOCOL_VERSION,
    });
    let sync = |r: &mut Router, accepts_commit| match r.handle(ClientMessage::SyncMode {
        session,
        accepts_commit,
        reads_selection: false,
        in_place_review: false,
    }) {
        Some(ServerMessage::ModeSync { commit, .. }) => commit,
        _ => panic!("mode sync"),
    };
    for modern in [true, false] {
        assert_eq!(sync(&mut r, modern), None);
        r.toggle_status_voice();
        assert!(r.recording());
        r.toggle_status_voice();
        r.advance_voice();
        let text = Some("语音文字".to_string());
        if modern {
            assert_eq!(sync(&mut r, true), text);
        } else {
            assert_eq!(sync(&mut r, false), None);
            assert!(
                matches!(r.handle(ClientMessage::Poll{session}),Some(ServerMessage::Update{commit,..}) if commit==text)
            );
        }
        assert_eq!(sync(&mut r, true), None);
    }
    r.handle_hotkey_voice(true);
    r.cancel_hotkey_voice();
    r.handle_hotkey_voice(false);
    r.advance_voice();
    assert_eq!(sync(&mut r, true), None);
}

#[test]
fn voice_uses_native_focus_and_drops_result_on_window_change() {
    use std::sync::atomic::{AtomicIsize, Ordering};
    static WINDOW: AtomicIsize = AtomicIsize::new(10);
    let mut r = router();
    let foreground = SessionId(1);
    let stale = SessionId(2);
    for session in [foreground, stale] {
        r.handle(ClientMessage::OpenSession {
            session,
            app: None,
            protocol: PROTOCOL_VERSION,
        });
    }
    r.set_voice_foreground(|| {
        Some(InputFocus {
            session: SessionId(1),
            window: WINDOW.load(Ordering::Relaxed),
        })
    });
    let sync = |r: &mut Router, session| match r.handle(ClientMessage::SyncMode {
        session,
        accepts_commit: true,
        reads_selection: false,
        in_place_review: false,
    }) {
        Some(ServerMessage::ModeSync { commit, .. }) => commit,
        _ => panic!("mode sync"),
    };
    sync(&mut r, stale);
    r.handle_hotkey_voice(true);
    r.handle_hotkey_voice(false);
    r.advance_voice();
    assert_eq!(sync(&mut r, stale), None);
    assert_eq!(sync(&mut r, foreground).as_deref(), Some("语音文字"));

    r.handle_hotkey_voice(true);
    r.handle_hotkey_voice(false);
    r.advance_voice();
    WINDOW.store(11, Ordering::Relaxed);
    assert_eq!(sync(&mut r, foreground), None);
    WINDOW.store(10, Ordering::Relaxed);
    assert_eq!(sync(&mut r, foreground), None);
}

#[test]
fn unclaimed_final_retries_modifiers_once_and_never_follows_focus() {
    use super::{PendingCommit, VoiceInsertResult};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let mut router = router();
    let focus = InputFocus {
        session: SessionId(9),
        window: 70,
    };
    router.set_voice_foreground(|| {
        Some(InputFocus {
            session: SessionId(9),
            window: 70,
        })
    });
    router.set_voice_insertion(|target, text| {
        assert_eq!(target.window, 70);
        assert_eq!(text, "测试");
        if CALLS.fetch_add(1, Ordering::SeqCst) == 0 {
            VoiceInsertResult::Busy
        } else {
            VoiceInsertResult::Sent
        }
    });
    let now = Instant::now();
    let due = now + Duration::from_millis(520);
    let pending = || PendingCommit {
        session: focus.session,
        focus: Some(focus),
        fallback_at: due,
        expires: due + Duration::from_secs(4),
        text: "测试".into(),
    };
    router.voice.pending = Some(pending());
    router.deliver_voice_fallback(now);
    assert_eq!(CALLS.load(Ordering::SeqCst), 0);
    router.deliver_voice_fallback(due);
    router.deliver_voice_fallback(due);
    router.deliver_voice_fallback(due);
    assert!(router.take_async_commit(focus.session).is_none());
    router.voice.pending = Some(pending());
    assert_eq!(
        router.take_async_commit(focus.session).as_deref(),
        Some("测试")
    );
    router.deliver_voice_fallback(due);
    router.voice.pending = Some(pending());
    router.set_voice_foreground(|| {
        Some(InputFocus {
            session: SessionId(9),
            window: 71,
        })
    });
    router.deliver_voice_fallback(due);
    assert!(router.voice.pending.is_none());
    assert_eq!(CALLS.load(Ordering::SeqCst), 2);
}

#[test]
fn releasing_the_key_waits_for_the_last_capture_packet() {
    use std::sync::Mutex;

    let mut router = router();
    let session = SessionId(1);
    router.handle(ClientMessage::OpenSession {
        session,
        app: None,
        protocol: PROTOCOL_VERSION,
    });
    router.handle(ClientMessage::SyncMode {
        session,
        accepts_commit: true,
        reads_selection: false,
        in_place_review: false,
    });
    let (sender, receiver) = mpsc::channel();
    let receiver = Mutex::new(Some(receiver));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let capture_stop = Arc::clone(&stop);
    router.set_voice_capture(Some(Arc::new(move || {
        Ok(Capture {
            pcm: receiver.lock().unwrap().take().unwrap(),
            level: None,
            stop: Arc::clone(&capture_stop),
            failure: None,
        })
    })));

    router.toggle_status_voice();
    sender.send(vec![11]).unwrap();
    router.advance_voice();
    router.toggle_status_voice();
    assert!(stop.load(std::sync::atomic::Ordering::Relaxed));
    router.advance_voice();
    assert!(router.take_async_commit(session).is_none());

    sender.send(vec![-23]).unwrap();
    drop(sender);
    router.advance_voice();
    assert_eq!(
        router.take_async_commit(session).as_deref(),
        Some("[11, -23]")
    );
    router.advance_voice();
    assert!(router.take_async_commit(session).is_none());
}

/// 记下面板收到的提示与收起。
#[derive(Clone, Default)]
struct Notes(Arc<std::sync::Mutex<Vec<String>>>);
impl super::VoiceSink for Notes {
    fn listening(&self, _: &str, _: f32, _: &str) {}
    fn recognizing(&self, _: &str, _: &str) {}
    fn error(&self, message: &str) {
        self.0.lock().unwrap().push(message.to_owned());
    }
    fn hide(&self) {}
}
impl Notes {
    fn last(&self) -> Option<String> {
        self.0.lock().unwrap().last().cloned()
    }
}

fn open(router: &mut Router) -> Notes {
    router.handle(ClientMessage::OpenSession {
        session: SessionId(1),
        app: None,
        protocol: PROTOCOL_VERSION,
    });
    router.handle(ClientMessage::SyncMode {
        session: SessionId(1),
        accepts_commit: true,
        reads_selection: false,
        in_place_review: false,
    });
    let notes = Notes::default();
    router.set_voice_sink(Box::new(notes.clone()));
    notes
}

#[test]
fn capture_problems_reach_the_panel_and_end_the_segment() {
    use qingjian_platform::windows_text::tr;
    use std::sync::Mutex;

    // 打不开：工厂给的原因原样显示，不进入录音
    let mut router = router();
    let notes = open(&mut router);
    router.set_voice_capture(Some(Arc::new(|| Err("麦克风被系统拒绝".to_owned()))));
    router.toggle_status_voice();
    assert!(!router.recording());
    assert_eq!(notes.last().as_deref(), Some("麦克风被系统拒绝"));

    // 录到一半报错：结束这一段并显示原因
    let (fail_tx, fail_rx) = mpsc::channel();
    let slot = Mutex::new(Some(fail_rx));
    let (_pcm_tx, pcm_rx) = mpsc::channel();
    let pcm = Mutex::new(Some(pcm_rx));
    router.set_voice_capture(Some(Arc::new(move || {
        Ok(Capture {
            pcm: pcm.lock().unwrap().take().unwrap(),
            level: None,
            stop: Arc::default(),
            failure: slot.lock().unwrap().take(),
        })
    })));
    router.toggle_status_voice();
    assert!(router.recording());
    fail_tx.send(Err("录音中断".to_owned())).unwrap();
    router.advance_voice();
    assert!(router.voice.active.is_none());
    assert_eq!(notes.last().as_deref(), Some("录音中断"));

    // 线程没留原因就退了（通道断开）：按中断处理
    let (fail_tx, fail_rx) = mpsc::channel::<Result<(), String>>();
    let slot = Mutex::new(Some(fail_rx));
    router.set_voice_capture(Some(Arc::new(move || {
        Ok(Capture {
            pcm: mpsc::channel().1,
            level: None,
            stop: Arc::default(),
            failure: slot.lock().unwrap().take(),
        })
    })));
    router.voice.notice_until = None;
    router.toggle_status_voice();
    drop(fail_tx);
    router.advance_voice();
    assert!(router.voice.active.is_none());
    assert_eq!(notes.last().as_deref(), Some(tr("mic_lost")));
}

#[test]
fn empty_results_explain_silence_or_ask_to_repeat() {
    use qingjian_platform::windows_text::tr;
    use std::sync::Mutex;

    struct Empty(Option<TranscriptEvent>);
    impl Transcriber for Empty {
        fn available(&self) -> bool {
            true
        }
        fn start(&mut self, _: u32) {}
        fn feed(&mut self, _: &[i16]) {}
        fn finish(&mut self) {
            self.0 = Some(TranscriptEvent::Final("  ".into()));
        }
        fn cancel(&mut self) {}
        fn poll(&mut self) -> Option<TranscriptEvent> {
            self.0.take()
        }
    }
    for (level, expected) in [(0.0, "mic_silent"), (0.2, "voice_empty")] {
        let mut router = router();
        router.voice.transcriber = Box::new(Empty(None));
        let notes = open(&mut router);
        let (level_tx, level_rx) = mpsc::channel();
        let slot = Mutex::new(Some(level_rx));
        router.set_voice_capture(Some(Arc::new(move || {
            Ok(Capture {
                pcm: mpsc::channel().1,
                level: slot.lock().unwrap().take(),
                stop: Arc::default(),
                failure: None,
            })
        })));
        router.toggle_status_voice();
        level_tx.send(level).unwrap();
        router.advance_voice();
        router.toggle_status_voice();
        router.advance_voice();
        router.advance_voice();
        assert!(router.voice.active.is_none());
        assert_eq!(notes.last().as_deref(), Some(tr(expected)));
        assert!(router.take_async_commit(SessionId(1)).is_none());
    }
}

#[test]
fn noise_like_results_are_not_typed() {
    use super::meaningful;
    for noise in ["ㄱ.", "ㄱ.ㄱ.", "。", "…", " ? ", "ᄀ"] {
        assert!(!meaningful(noise), "{noise}");
    }
    for text in ["你好", "ok", "3", "こんにちは", "안녕", "Ünïcode", "１"] {
        assert!(meaningful(text), "{text}");
    }
}

#[test]
fn silent_or_click_only_finals_are_not_typed() {
    use qingjian_platform::windows_text::tr;
    use std::sync::Mutex;

    /// 不论听到什么都回一句完整英文：模拟 SenseVoice 对底噪猜出「Okay.」/「Yeah.」。
    struct Says(Option<TranscriptEvent>);
    impl Transcriber for Says {
        fn available(&self) -> bool {
            true
        }
        fn start(&mut self, _: u32) {}
        fn feed(&mut self, _: &[i16]) {}
        fn finish(&mut self) {
            self.0 = Some(TranscriptEvent::Final("Okay.".into()));
        }
        fn cancel(&mut self) {}
        fn poll(&mut self) -> Option<TranscriptEvent> {
            self.0.take()
        }
    }

    // 25 / 65 块电平约合 0.5 / 1.3 秒，与用户日志里被误上屏的那几段一致。
    let click = {
        let mut levels = vec![0.0; 25];
        levels[3] = 0.3;
        levels
    };
    for (levels, typed, hint) in [
        (vec![0.3; 25], true, ""),
        (vec![0.0007; 25], false, "mic_silent"),
        // 0.26 秒的极短片段也不能放过：测试包曾把它猜成「う。」写进 ChatGPT
        (vec![0.0007; 13], false, "mic_silent"),
        (vec![0.009; 65], false, "voice_empty"),
        (click, false, "voice_empty"),
    ] {
        let mut router = router();
        router.voice.transcriber = Box::new(Says(None));
        let notes = open(&mut router);
        let (level_tx, level_rx) = mpsc::channel();
        let slot = Mutex::new(Some(level_rx));
        router.set_voice_capture(Some(Arc::new(move || {
            Ok(Capture {
                pcm: mpsc::channel().1,
                level: slot.lock().unwrap().take(),
                stop: Arc::default(),
                failure: None,
            })
        })));
        router.toggle_status_voice();
        for level in &levels {
            level_tx.send(*level).unwrap();
        }
        router.toggle_status_voice();
        router.advance_voice();
        router.advance_voice();
        let delivered = router.take_async_commit(SessionId(1));
        assert_eq!(
            delivered.is_some(),
            typed,
            "peak {:?} blocks {}",
            levels.iter().copied().fold(0.0, f32::max),
            levels.len()
        );
        if !typed {
            assert_eq!(notes.last().as_deref(), Some(tr(hint)));
        }
    }
}

#[test]
fn a_field_becoming_private_drops_active_and_pending_voice() {
    use super::PendingCommit;
    use std::time::{Duration, Instant};

    let mut router = router();
    open(&mut router);
    let now = Instant::now();
    router.voice.pending = Some(PendingCommit {
        session: SessionId(1),
        focus: Some(InputFocus {
            session: SessionId(1),
            window: 10,
        }),
        fallback_at: now + Duration::from_millis(520),
        expires: now + Duration::from_secs(5),
        text: "Okay.".into(),
    });
    router.toggle_status_voice();
    assert!(router.voice.active.is_some());

    router.set_privacy(SessionId(1), true);
    assert!(router.voice.active.is_none(), "录音要停");
    assert!(router.voice.pending.is_none(), "待上屏的结果要丢");
}

#[test]
fn text_from_dead_silence_is_discarded_with_a_mic_hint() {
    use qingjian_platform::windows_text::tr;
    use std::sync::Mutex;

    for (level, typed) in [(0.00003, false), (0.2, true)] {
        let mut router = router();
        let notes = open(&mut router);
        let (level_tx, level_rx) = mpsc::channel();
        let slot = Mutex::new(Some(level_rx));
        router.set_voice_capture(Some(Arc::new(move || {
            Ok(Capture {
                pcm: mpsc::channel().1,
                level: slot.lock().unwrap().take(),
                stop: Arc::default(),
                failure: None,
            })
        })));
        router.toggle_status_voice();
        level_tx.send(level).unwrap();
        router.advance_voice();
        router.toggle_status_voice();
        router.advance_voice();
        router.advance_voice();
        let delivered = router.take_async_commit(SessionId(1));
        assert_eq!(delivered.is_some(), typed, "level {level}");
        if !typed {
            assert_eq!(notes.last().as_deref(), Some(tr("mic_silent")));
        }
    }
}

#[test]
fn remote_cast_survives_ticks_with_native_foreground_and_delivers_final() {
    use qingjian_platform::windows_text::tr;
    use std::sync::Mutex;

    let mut router = router();
    let notes = Notes::default();
    router.set_voice_sink(Box::new(notes.clone()));
    // 模拟 Windows 真机注入了 foreground 回调，且当前焦点在一个非猛人 TSF 会话窗口（SessionId(99) 未注册）
    router.set_voice_foreground(|| {
        Some(InputFocus {
            session: SessionId(99),
            window: 0x1234,
        })
    });
    let cast_delivered = Arc::new(Mutex::new(Vec::<String>::new()));
    let delivered_sink = Arc::clone(&cast_delivered);
    router.voice.cast_sender = Some(Arc::new(move |text| {
        delivered_sink.lock().unwrap().push(text.to_owned());
        true
    }));

    router.handle_hotkey_voice(true);
    assert!(router.recording());
    assert!(
        router
            .voice
            .active
            .as_ref()
            .is_some_and(|active| active.remote_cast && active.focus.is_none())
    );

    // 连续多拍 tick：绝不能因为 focus == None 而被 focus_matches 误杀取消
    for _ in 0..5 {
        router.advance_voice();
        assert!(router.recording(), "remote_cast session must survive ticks");
    }

    router.handle_hotkey_voice(false);
    router.advance_voice();
    assert!(router.voice.active.is_none());
    assert_eq!(
        cast_delivered.lock().unwrap().as_slice(),
        &["语音文字".to_owned()]
    );
    assert!(notes.last().is_none());

    // 若投递失败，必须通过面板向用户提示 voice_insert_failed
    router.voice.cast_sender = Some(Arc::new(|_| false));
    router.handle_hotkey_voice(true);
    router.advance_voice();
    router.handle_hotkey_voice(false);
    router.advance_voice();
    assert_eq!(notes.last().as_deref(), Some(tr("voice_insert_failed")));
}

#[test]
fn remote_desktop_foreground_prefers_remote_cast_over_local_tsf_session() {
    use super::cast::is_remote_desktop_process;
    use std::sync::Mutex;

    for remote in [
        "uuremote.exe",
        "UURemote",
        "C:\\Program Files\\NetEase\\UU_Remote.exe",
        "mstsc.exe",
        "ToDesk.exe",
        "SunloginClient.exe",
        "rustdesk.exe",
        "parsec.exe",
        "Moonlight.exe",
        "AnyDesk.exe",
        "TeamViewer.exe",
    ] {
        assert!(
            is_remote_desktop_process(remote),
            "expected remote client: {remote}"
        );
    }
    for normal in ["Code.exe", "notepad.exe", "chrome.exe", "WeChat.exe", ""] {
        assert!(
            !is_remote_desktop_process(normal),
            "unexpected remote match: {normal}"
        );
    }

    let mut router = router();
    let remote_session = SessionId(7);
    let local_session = SessionId(8);
    router.handle(ClientMessage::OpenSession {
        session: remote_session,
        app: Some("UURemote.exe".into()),
        protocol: PROTOCOL_VERSION,
    });
    router.handle(ClientMessage::OpenSession {
        session: local_session,
        app: Some("notepad.exe".into()),
        protocol: PROTOCOL_VERSION,
    });

    let cast_texts = Arc::new(Mutex::new(Vec::<String>::new()));
    let cast_sink = Arc::clone(&cast_texts);
    router.voice.cast_sender = Some(Arc::new(move |text| {
        cast_sink.lock().unwrap().push(text.to_owned());
        true
    }));

    // 远控窗口在前台，即便它创建了本地 TSF 会话，也必须优先走 remote_cast 直输远端
    router.set_voice_foreground(|| {
        Some(InputFocus {
            session: SessionId(7),
            window: 500,
        })
    });
    router.handle_hotkey_voice(true);
    assert!(
        router
            .voice
            .active
            .as_ref()
            .is_some_and(|active| active.remote_cast),
        "remote desktop session must enter remote_cast"
    );
    router.advance_voice();
    router.handle_hotkey_voice(false);
    router.advance_voice();
    assert_eq!(cast_texts.lock().unwrap().len(), 1);
    assert!(router.take_async_commit(remote_session).is_none());

    // 切回本地普通编辑器窗口，则照常走本机 TSF 会话上屏
    router.set_voice_foreground(|| {
        Some(InputFocus {
            session: SessionId(8),
            window: 600,
        })
    });
    router.handle_hotkey_voice(true);
    assert!(
        router
            .voice
            .active
            .as_ref()
            .is_some_and(|active| !active.remote_cast && active.session == local_session)
    );
    router.handle_hotkey_voice(false);
    router.advance_voice();
    assert_eq!(
        router.take_async_commit(local_session).as_deref(),
        Some("语音文字")
    );
    assert_eq!(cast_texts.lock().unwrap().len(), 1);
}
