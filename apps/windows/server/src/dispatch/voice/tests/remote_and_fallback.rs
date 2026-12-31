use std::sync::{Arc, mpsc};

use qingjian_core::{Transcriber, TranscriptEvent};
use qingjian_platform::foreground::InputFocus;
use qingjian_platform::protocol::{ClientMessage, PROTOCOL_VERSION, SessionId};

use super::super::{
    Capture, CaptureStartup, CaptureStatus, PendingCommit, VOICE_FALLBACK_DELAY, VoiceInsertResult,
    cast,
};
use super::{Notes, open, router};

#[test]
fn remote_cast_survives_ticks_with_native_foreground_and_delivers_final() {
    use qingjian_platform::windows_text::tr;
    use std::sync::Mutex;

    let mut router = router();
    let notes = Notes::default();
    router.set_voice_sink(Box::new(notes.clone()));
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

    router.voice.cast_sender = Some(Arc::new(|_| false));
    router.handle_hotkey_voice(true);
    router.advance_voice();
    router.handle_hotkey_voice(false);
    router.advance_voice();
    assert_eq!(notes.last().as_deref(), Some(tr("voice_insert_failed")));
}

#[test]
fn remote_desktop_foreground_prefers_remote_cast_over_local_tsf_session() {
    use cast::is_remote_desktop_process;
    use std::sync::Mutex;

    for remote in [
        "uuremote.exe",
        "UURemote",
        "C:\\Program Files\\NetEase\\UU_Remote.exe",
        "GameViewer.exe",
        "C:\\Program Files\\NetEase\\GameViewer\\GameViewer.exe",
        "GameViewerApp.exe",
        "gameviewerclient.exe",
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

#[test]
fn has_paired_sync_peer_reads_windows_clipboard_sync_path_and_validates_json() {
    use cast::has_paired_sync_peer;

    assert!(!has_paired_sync_peer(None));

    let root = std::env::temp_dir().join(format!("qj-win-voice-peers-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let local_qingjian = root.join("Local").join("Qingjian");
    let roaming_qingjian = root.join("Roaming").join("Qingjian");

    let wrong_dir = roaming_qingjian.join("clipboard-sync");
    std::fs::create_dir_all(&wrong_dir).unwrap();
    std::fs::write(
        wrong_dir.join("peers.json"),
        r#"[{"device_id":"a1b2c3d4","name":"Phone"}]"#,
    )
    .unwrap();
    assert!(!has_paired_sync_peer(Some(&local_qingjian)));
    assert!(!has_paired_sync_peer(Some(&roaming_qingjian)));

    let peers_path = qingjian_platform::dirs::clipboard_sync_peers_path_in(&local_qingjian);
    assert_eq!(
        peers_path,
        local_qingjian
            .join("clipboard")
            .join("sync")
            .join("peers.json")
    );
    std::fs::create_dir_all(peers_path.parent().unwrap()).unwrap();

    for invalid in [
        b"[]".as_slice(),
        &[0_u8; 96],
        b"[{\"device_id\":\"a1b2c3\"",
        b"[{\"device_id\":\"   \",\"name\":\"bad\"}]",
        b"[{\"device_id\":\"00000000\",\"name\":\"zero\"}]",
    ] {
        std::fs::write(&peers_path, invalid).unwrap();
        assert!(
            !has_paired_sync_peer(Some(&local_qingjian)),
            "invalid peers payload must return false"
        );
    }

    let valid_payload = br#"[{"device_id":"7f8e9a0b1c2d3e4f","name":"Android"}]"#;
    std::fs::write(&peers_path, valid_payload).unwrap();
    assert!(has_paired_sync_peer(Some(&local_qingjian)));

    let mut bak_path = peers_path.clone().into_os_string();
    bak_path.push(".bak");
    std::fs::write(&bak_path, valid_payload).unwrap();
    std::fs::write(&peers_path, [0_u8; 64]).unwrap();
    assert!(has_paired_sync_peer(Some(&local_qingjian)));

    std::fs::write(&peers_path, b"[]").unwrap();
    assert!(!has_paired_sync_peer(Some(&local_qingjian)));

    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn async_capture_startup_transitions_and_times_out_cleanly() {
    use qingjian_platform::windows_text::tr;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    let mut router = router();
    let notes = open(&mut router);
    let (status_tx, status_rx) = mpsc::channel::<CaptureStatus>();
    let status_slot = Mutex::new(Some(status_rx));
    let (pcm_tx, pcm_rx) = mpsc::channel::<Vec<i16>>();
    let pcm_slot = Mutex::new(Some(pcm_rx));
    router.set_voice_capture(Some(Arc::new(move || {
        Ok(Capture {
            pcm: pcm_slot.lock().unwrap().take().unwrap(),
            level: None,
            stop: Arc::default(),
            status: status_slot.lock().unwrap().take(),
        })
    })));
    router.toggle_status_voice();
    assert!(matches!(
        router.voice.active.as_ref().map(|a| a.startup),
        Some(CaptureStartup::Starting { .. })
    ));
    status_tx.send(CaptureStatus::Started).unwrap();
    router.advance_voice();
    assert_eq!(
        router.voice.active.as_ref().map(|a| a.startup),
        Some(CaptureStartup::Ready)
    );
    pcm_tx.send(vec![7, 8]).unwrap();
    drop(pcm_tx);
    router.toggle_status_voice();
    router.advance_voice();
    assert_eq!(
        router.take_async_commit(SessionId(1)).as_deref(),
        Some("[7, 8]")
    );
    assert!(notes.last().is_none());

    let (status_tx, status_rx) = mpsc::channel::<CaptureStatus>();
    let status_slot = Mutex::new(Some(status_rx));
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop);
    router.set_voice_capture(Some(Arc::new(move || {
        Ok(Capture {
            pcm: mpsc::channel().1,
            level: None,
            stop: Arc::clone(&worker_stop),
            status: status_slot.lock().unwrap().take(),
        })
    })));
    router.toggle_status_voice();
    status_tx
        .send(CaptureStatus::Failed("设备忙".to_owned()))
        .unwrap();
    router.advance_voice();
    assert!(router.voice.active.is_none());
    assert!(stop.load(Ordering::Relaxed));
    assert_eq!(notes.last().as_deref(), Some("设备忙"));

    let (_status_tx, status_rx) = mpsc::channel::<CaptureStatus>();
    let status_slot = Mutex::new(Some(status_rx));
    let timeout_stop = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&timeout_stop);
    router.set_voice_capture(Some(Arc::new(move || {
        Ok(Capture {
            pcm: mpsc::channel().1,
            level: None,
            stop: Arc::clone(&worker_stop),
            status: status_slot.lock().unwrap().take(),
        })
    })));
    router.voice.notice_until = None;
    router.toggle_status_voice();
    router.voice.active.as_mut().unwrap().startup = CaptureStartup::Starting {
        deadline: Instant::now() - Duration::from_millis(1),
    };
    router.advance_voice();
    assert!(router.voice.active.is_none());
    assert!(timeout_stop.load(Ordering::Relaxed));
    assert_eq!(notes.last().as_deref(), Some(tr("mic_timeout")));
}

#[test]
fn voice_fallback_delay_is_420ms_to_prefer_tsf_delivery() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    assert_eq!(VOICE_FALLBACK_DELAY, Duration::from_millis(420));

    static FALLBACK_CALLS: AtomicUsize = AtomicUsize::new(0);
    let mut router = router();
    let focus = InputFocus {
        session: SessionId(3),
        window: 99,
    };
    router.set_voice_foreground(|| {
        Some(InputFocus {
            session: SessionId(3),
            window: 99,
        })
    });
    router.set_voice_insertion(|_, _| {
        FALLBACK_CALLS.fetch_add(1, Ordering::SeqCst);
        VoiceInsertResult::Sent
    });
    let now = Instant::now();
    router.voice.pending = Some(PendingCommit {
        session: focus.session,
        focus: Some(focus),
        fallback_at: now + VOICE_FALLBACK_DELAY,
        expires: now + Duration::from_secs(5),
        text: "长段".into(),
    });
    router.deliver_voice_fallback(now + Duration::from_millis(419));
    assert_eq!(FALLBACK_CALLS.load(Ordering::SeqCst), 0);
    router.deliver_voice_fallback(now + Duration::from_millis(420));
    assert_eq!(FALLBACK_CALLS.load(Ordering::SeqCst), 1);
}

#[test]
fn cloud_voice_start_injects_custom_hotwords_and_private_session_clears_them() {
    use qingjian_core::CustomPhrase;
    use std::sync::Mutex;

    struct HotwordSpy {
        history: Arc<Mutex<Vec<Vec<String>>>>,
    }

    impl Transcriber for HotwordSpy {
        fn available(&self) -> bool {
            true
        }
        fn start(&mut self, _: u32) {}
        fn feed(&mut self, _: &[i16]) {}
        fn finish(&mut self) {}
        fn cancel(&mut self) {}
        fn poll(&mut self) -> Option<TranscriptEvent> {
            None
        }
        fn set_hotwords(&mut self, hotwords: &[String]) {
            self.history.lock().unwrap().push(hotwords.to_vec());
        }
    }

    let history = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let mut router = router();
    router.voice.offline = false;
    router.set_voice_transcriber(Box::new(HotwordSpy {
        history: Arc::clone(&history),
    }));
    router
        .engine
        .set_custom_phrases(vec![
            CustomPhrase {
                code: String::new(),
                text: "猛人输入法".to_owned(),
                weight: 10,
                enabled: true,
            },
            CustomPhrase {
                code: String::new(),
                text: "Qwen3-ASR".to_owned(),
                weight: 10,
                enabled: true,
            },
        ])
        .unwrap();

    let session = SessionId(1);
    open(&mut router);
    router.handle_voice_start(session);
    assert!(router.recording());
    {
        let calls = history.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].iter().any(|word| word == "猛人输入法"));
        assert!(calls[0].iter().any(|word| word == "Qwen3-ASR"));
    }

    router.handle_voice_cancel(session);
    router.set_privacy(session, true);

    router.handle_voice_start(session);
    assert!(!router.recording());
    assert_eq!(history.lock().unwrap().len(), 1);

    router.voice.offline = true;
    router.handle_voice_start(session);
    assert!(router.recording());
    let calls = history.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].is_empty());
}

#[test]
fn multiple_final_events_in_single_tick_never_double_commit_or_double_cast() {
    struct DoubleFinalTranscriber(Vec<TranscriptEvent>);
    impl Transcriber for DoubleFinalTranscriber {
        fn available(&self) -> bool {
            true
        }
        fn start(&mut self, _sample_rate: u32) {}
        fn feed(&mut self, _samples: &[i16]) {}
        fn finish(&mut self) {}
        fn cancel(&mut self) {}
        fn poll(&mut self) -> Option<TranscriptEvent> {
            if self.0.is_empty() {
                None
            } else {
                Some(self.0.remove(0))
            }
        }
    }

    let mut router = router();
    let session = SessionId(1);
    open(&mut router);
    router.set_voice_transcriber(Box::new(DoubleFinalTranscriber(vec![
        TranscriptEvent::Final("识别结果一".to_owned()),
        TranscriptEvent::Final("识别结果二".to_owned()),
    ])));
    router.handle_voice_start(session);
    router.handle_voice_stop(session);
    router.advance_voice();
    assert_eq!(
        router.take_async_commit(session).as_deref(),
        Some("识别结果一")
    );
    assert!(router.take_async_commit(session).is_none());

    let cast_calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let cast_calls_ref = Arc::clone(&cast_calls);
    router.voice.cast_sender = Some(Arc::new(move |text| {
        cast_calls_ref.lock().unwrap().push(text.to_owned());
        true
    }));
    router.set_voice_transcriber(Box::new(DoubleFinalTranscriber(vec![
        TranscriptEvent::Final("远端结果一".to_owned()),
        TranscriptEvent::Final("远端结果二".to_owned()),
    ])));
    router.handle_remote_voice_start();
    router.advance_voice();
    assert_eq!(cast_calls.lock().unwrap().as_slice(), ["远端结果一"]);
}
