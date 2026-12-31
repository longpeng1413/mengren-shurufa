use std::sync::{Arc, Mutex};

use qingjian_core::{Engine, Transcriber, TranscriptEvent, VoiceLearner};
use qingjian_dictionary::Dictionary;
use qingjian_platform::protocol::{
    ClientMessage, EditSignalKind, KeyEvent, KeyModifiers, KeyOutcome, PROTOCOL_VERSION,
    ServerMessage, SessionId,
};

use crate::dispatch::{Capture, ConnId, Router, RouterConfig};

type RecordedRules = Arc<Mutex<Vec<(String, String, u32)>>>;

#[derive(Default)]
struct RecordedLearner {
    rules: RecordedRules,
}

impl VoiceLearner for RecordedLearner {
    fn record_correction(&mut self, wrong: &str, right: &str) -> u32 {
        let mut rules = self.rules.lock().unwrap();
        if let Some(entry) = rules.iter_mut().find(|(w, r, _)| w == wrong && r == right) {
            entry.2 += 1;
            return entry.2;
        }
        rules.push((wrong.to_owned(), right.to_owned(), 1));
        1
    }

    fn active_rules(&self) -> Vec<(String, String)> {
        self.rules
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, _, count)| *count >= 2)
            .map(|(w, r, _)| (w.clone(), r.clone()))
            .collect()
    }
}

#[derive(Default)]
struct FixedVoice(Option<TranscriptEvent>);
impl Transcriber for FixedVoice {
    fn available(&self) -> bool {
        true
    }
    fn start(&mut self, _: u32) {}
    fn feed(&mut self, _: &[i16]) {}
    fn finish(&mut self) {
        self.0 = Some(TranscriptEvent::Final("保留语音".to_owned()));
    }
    fn cancel(&mut self) {}
    fn poll(&mut self) -> Option<TranscriptEvent> {
        self.0.take()
    }
}

fn test_router() -> (Router, RecordedRules) {
    let dict = Dictionary::parse(
        "反\tfan\t100\n攻\tgong\t100\n返\tfan\t100\n工\tgong\t100\n返工\tfan gong\t300\n反攻\tfan gong\t200\n",
    )
    .unwrap();
    let learner = RecordedLearner::default();
    let rules = Arc::clone(&learner.rules);
    let engine = Engine::new(dict).with_voice_learner(Box::new(learner));
    let mut router = Router::new(engine, RouterConfig::default());
    router.set_voice_transcriber(Box::<FixedVoice>::default());
    router.set_voice_capture(Some(Arc::new(|| {
        Ok(Capture {
            pcm: std::sync::mpsc::channel().1,
            level: None,
            stop: Arc::default(),
            status: None,
        })
    })));
    (router, rules)
}

fn type_word_and_commit_first(router: &mut Router, session: SessionId, pinyin: &str) {
    for ch in pinyin.chars() {
        router.handle(ClientMessage::Key {
            session,
            event: KeyEvent::new(ch as u32, Some(ch), KeyModifiers::default()),
        });
    }
    router.handle(ClientMessage::Key {
        session,
        event: KeyEvent::new(0x20, Some(' '), KeyModifiers::default()),
    });
}

#[test]
fn open_session_and_sync_mode_report_server_protocol_v10() {
    let (mut router, _) = test_router();
    let session = SessionId(1);
    let opened = router.handle(ClientMessage::OpenSession {
        session,
        app: None,
        protocol: PROTOCOL_VERSION,
    });
    assert!(matches!(
        opened,
        Some(ServerMessage::SessionOpened { input, .. })
            if input.server_protocol == PROTOCOL_VERSION
    ));
    let synced = router.handle(ClientMessage::SyncMode {
        session,
        accepts_commit: true,
        reads_selection: false,
        in_place_review: false,
    });
    assert!(matches!(
        synced,
        Some(ServerMessage::ModeSync { input, .. })
            if input.server_protocol == PROTOCOL_VERSION
    ));
}

#[test]
fn edit_signal_and_passthrough_keys_never_steal_pending_voice_commit() {
    let (mut router, _) = test_router();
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

    router.handle_hotkey_voice(true);
    router.handle_hotkey_voice(false);
    router.advance_voice();

    assert_eq!(
        router.handle(ClientMessage::EditSignal {
            session,
            kind: EditSignalKind::Backspace,
        }),
        None
    );
    assert_eq!(
        router.handle(ClientMessage::EditSignal {
            session,
            kind: EditSignalKind::Delete,
        }),
        None
    );

    let reply = router
        .handle(ClientMessage::Key {
            session,
            event: KeyEvent::new(0x08, None, KeyModifiers::default()),
        })
        .expect("key reply");
    assert!(matches!(
        reply,
        ServerMessage::KeyResult {
            outcome: KeyOutcome::Passthrough,
            commit: None,
            ..
        }
    ));

    let synced = router.handle(ClientMessage::SyncMode {
        session,
        accepts_commit: true,
        reads_selection: false,
        in_place_review: false,
    });
    assert!(matches!(
        synced,
        Some(ServerMessage::ModeSync { commit: Some(text), .. }) if text == "保留语音"
    ));
}

#[test]
fn edit_signal_delete_and_surrounding_selected_drive_voice_correction_learning() {
    let (mut router, rules) = test_router();
    let session = SessionId(1);
    router.handle(ClientMessage::OpenSession {
        session,
        app: None,
        protocol: PROTOCOL_VERSION,
    });

    router.engine.commit_voice("反攻");
    assert_eq!(
        router.handle(ClientMessage::Surrounding {
            session,
            text: String::new(),
            selected: Some("反攻".to_owned()),
        }),
        None
    );
    type_word_and_commit_first(&mut router, session, "fangong");

    router.engine.commit_voice("反攻");
    assert_eq!(
        router.handle(ClientMessage::EditSignal {
            session,
            kind: EditSignalKind::Delete,
        }),
        None
    );
    assert_eq!(
        router.handle(ClientMessage::EditSignal {
            session,
            kind: EditSignalKind::Delete,
        }),
        None
    );
    type_word_and_commit_first(&mut router, session, "fangong");

    assert!(
        rules
            .lock()
            .unwrap()
            .iter()
            .any(|(w, r, count)| w == "反攻" && r == "返工" && *count == 2),
        "expected learned rule 反攻=>返工 x2, got {:?}",
        rules.lock().unwrap()
    );
    assert_eq!(router.engine.preview_voice("反攻"), "返工");
}

#[test]
fn private_session_ignores_edit_signal_and_selected_surrounding() {
    let (mut router, rules) = test_router();
    let session = SessionId(1);
    router.handle(ClientMessage::OpenSession {
        session,
        app: None,
        protocol: PROTOCOL_VERSION,
    });
    router.engine.commit_voice("反攻");
    router.handle(ClientMessage::Privacy {
        session,
        private: true,
    });
    assert_eq!(
        router.handle(ClientMessage::Surrounding {
            session,
            text: String::new(),
            selected: Some("反攻".to_owned()),
        }),
        None
    );
    assert_eq!(
        router.handle(ClientMessage::EditSignal {
            session,
            kind: EditSignalKind::Delete,
        }),
        None
    );
    assert_eq!(
        router.handle(ClientMessage::EditSignal {
            session,
            kind: EditSignalKind::Backspace,
        }),
        None
    );
    type_word_and_commit_first(&mut router, session, "fangong");
    assert!(rules.lock().unwrap().is_empty());
}

#[test]
fn remote_voice_transcribe_does_not_block_router_key_loop_and_limits_concurrency() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use base64::Engine as _;
    use qingjian_platform::protocol::MAX_REMOTE_VOICE_WAV_B64;

    let (mut router, _) = test_router();
    let session = SessionId(9);
    router.handle(ClientMessage::OpenSession {
        session,
        app: None,
        protocol: PROTOCOL_VERSION,
    });

    let (entered_tx, entered_rx) = mpsc::channel::<()>();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let captured_hotwords = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));

    let in_flight_ref = Arc::clone(&in_flight);
    let max_in_flight_ref = Arc::clone(&max_in_flight);
    let hotwords_ref = Arc::clone(&captured_hotwords);
    let release_ref = Arc::clone(&release_rx);
    router.set_remote_voice_decoder(Arc::new(move |_cfg, rate, pcm, hotwords| {
        let active = in_flight_ref.fetch_add(1, Ordering::SeqCst) + 1;
        max_in_flight_ref.fetch_max(active, Ordering::SeqCst);
        hotwords_ref.lock().unwrap().push(hotwords.to_vec());
        let _ = entered_tx.send(());
        let _ = release_ref
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(2));
        in_flight_ref.fetch_sub(1, Ordering::SeqCst);
        Ok(format!("ok:{rate}:{}", pcm[0]))
    }));

    let wav_b64 = |tag: i16| {
        let wav = qingjian_voice::audio::encode_wav_16k(&[tag, -tag, 0], 16_000).unwrap();
        base64::engine::general_purpose::STANDARD.encode(wav)
    };

    let (tx1, rx1) = mpsc::channel();
    router.handle_with_reply(
        ClientMessage::RemoteVoiceTranscribe {
            wav_base64: wav_b64(101),
            hotwords: vec!["  币安  ".to_owned(), String::new(), "猛人".to_owned()],
            encoding: Some("wav".to_owned()),
            sample_rate: Some(16_000),
            trace_id: Some("trace-1".to_owned()),
        },
        tx1,
    );
    entered_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("worker enters first request");

    let started = Instant::now();
    let key_reply = router.handle(ClientMessage::Key {
        session,
        event: KeyEvent::new(0x41, Some('a'), KeyModifiers::default()),
    });
    assert!(
        started.elapsed() < Duration::from_millis(50),
        "key loop blocked by remote voice: {:?}",
        started.elapsed()
    );
    assert!(matches!(key_reply, Some(ServerMessage::KeyResult { .. })));

    let (tx2, rx2) = mpsc::channel();
    let (tx3, rx3) = mpsc::channel();
    let (tx4, rx4) = mpsc::channel();
    for (tag, tx) in [(102, tx2), (103, tx3), (104, tx4)] {
        router.handle_with_reply(
            ClientMessage::RemoteVoiceTranscribe {
                wav_base64: wav_b64(tag),
                hotwords: Vec::new(),
                encoding: None,
                sample_rate: None,
                trace_id: None,
            },
            tx,
        );
    }

    let busy = rx4
        .recv_timeout(Duration::from_millis(50))
        .expect("fourth request rejected immediately");
    match busy {
        Some(ServerMessage::RemoteVoiceResult { ok, error, .. }) => {
            assert!(!ok);
            assert!(
                error.as_deref().unwrap_or_default().contains("正忙"),
                "unexpected busy error: {error:?}"
            );
        }
        other => panic!("expected RemoteVoiceResult busy error, got {other:?}"),
    }

    let (tx_big, rx_big) = mpsc::channel();
    router.handle_with_reply(
        ClientMessage::RemoteVoiceTranscribe {
            wav_base64: "A".repeat(MAX_REMOTE_VOICE_WAV_B64 + 1),
            hotwords: Vec::new(),
            encoding: None,
            sample_rate: None,
            trace_id: None,
        },
        tx_big,
    );
    assert!(matches!(
        rx_big.recv_timeout(Duration::from_millis(50)),
        Ok(Some(ServerMessage::RemoteVoiceResult { ok: false, .. }))
    ));

    let (tx_status, rx_status) = mpsc::channel();
    router.handle_with_reply(ClientMessage::RemoteVoiceStatus, tx_status);
    assert!(matches!(
        rx_status.recv_timeout(Duration::from_millis(50)),
        Ok(Some(ServerMessage::RemoteVoiceStatusResult(_)))
    ));

    for _ in 0..3 {
        let _ = release_tx.send(());
    }
    for (rx, expected) in [
        (rx1, "ok:16000:101"),
        (rx2, "ok:16000:102"),
        (rx3, "ok:16000:103"),
    ] {
        match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
            Some(ServerMessage::RemoteVoiceResult {
                ok,
                text,
                error,
                queue_ms,
                decode_ms,
                infer_ms,
                model_loaded_before,
            }) => {
                assert!(ok);
                assert_eq!(text, expected);
                assert!(error.is_none());
                assert!(queue_ms.is_some());
                assert!(decode_ms.is_some());
                assert!(infer_ms.is_some());
                assert!(model_loaded_before.is_some());
            }
            other => panic!("expected RemoteVoiceResult ok, got {other:?}"),
        }
    }
    assert_eq!(max_in_flight.load(Ordering::SeqCst), 1);
    assert_eq!(
        captured_hotwords.lock().unwrap()[0],
        vec!["币安".to_owned(), "猛人".to_owned()]
    );
}

#[test]
fn remote_voice_transcribe_decodes_wav_and_dpcm_deflate_with_timings() {
    use std::sync::mpsc;
    use std::time::Duration;

    use base64::Engine as _;

    let (mut router, _) = test_router();
    let captured = Arc::new(Mutex::new(Vec::<(u32, Vec<i16>)>::new()));
    let captured_ref = Arc::clone(&captured);
    router.set_remote_voice_decoder(Arc::new(move |_cfg, rate, pcm, _hotwords| {
        captured_ref.lock().unwrap().push((rate, pcm.to_vec()));
        Ok(format!("decoded:{}", pcm.len()))
    }));

    let samples: Vec<i16> = (0i32..1600)
        .map(|i| (((i * 97) % 16000) - 8000) as i16)
        .collect();
    let dpcm_bytes = qingjian_voice::encode_pcm16_dpcm_deflate(&samples, 16_000).unwrap();
    let wav_bytes = qingjian_voice::audio::encode_wav_16k(&samples, 16_000).unwrap();

    let cases = [
        (
            base64::engine::general_purpose::STANDARD.encode(&dpcm_bytes),
            Some("pcm16_dpcm_deflate".to_owned()),
            Some("trace-dpcm".to_owned()),
        ),
        (
            base64::engine::general_purpose::STANDARD.encode(&wav_bytes),
            Some("wav".to_owned()),
            Some("trace-wav".to_owned()),
        ),
        (
            base64::engine::general_purpose::STANDARD.encode(&wav_bytes),
            None,
            None,
        ),
    ];

    for (payload, encoding, trace_id) in cases {
        let (tx, rx) = mpsc::channel();
        router.handle_with_reply(
            ClientMessage::RemoteVoiceTranscribe {
                wav_base64: payload,
                hotwords: Vec::new(),
                encoding,
                sample_rate: Some(16_000),
                trace_id,
            },
            tx,
        );
        match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
            Some(ServerMessage::RemoteVoiceResult {
                ok,
                text,
                error,
                queue_ms,
                decode_ms,
                infer_ms,
                model_loaded_before,
            }) => {
                assert!(ok);
                assert_eq!(text, "decoded:1600");
                assert!(error.is_none());
                assert!(queue_ms.is_some());
                assert!(decode_ms.is_some());
                assert!(infer_ms.is_some());
                assert!(model_loaded_before.is_some());
            }
            other => panic!("expected ok RemoteVoiceResult, got {other:?}"),
        }
    }

    let decoded = captured.lock().unwrap();
    assert_eq!(decoded.len(), 3);
    for (rate, pcm) in decoded.iter() {
        assert_eq!(*rate, 16_000);
        assert_eq!(pcm, &samples);
    }

    let (tx_bad, rx_bad) = mpsc::channel();
    router.handle_with_reply(
        ClientMessage::RemoteVoiceTranscribe {
            wav_base64: base64::engine::general_purpose::STANDARD.encode(&wav_bytes),
            hotwords: Vec::new(),
            encoding: Some("opus".to_owned()),
            sample_rate: Some(16_000),
            trace_id: Some("trace-bad".to_owned()),
        },
        tx_bad,
    );
    match rx_bad.recv_timeout(Duration::from_secs(1)).unwrap() {
        Some(ServerMessage::RemoteVoiceResult {
            ok,
            error,
            queue_ms,
            decode_ms,
            infer_ms,
            model_loaded_before,
            ..
        }) => {
            assert!(!ok);
            assert!(error.is_some());
            assert!(queue_ms.is_some());
            assert!(decode_ms.is_some());
            assert!(infer_ms.is_none());
            assert!(model_loaded_before.is_some());
        }
        other => panic!("expected error RemoteVoiceResult, got {other:?}"),
    }
}

#[test]
fn stale_close_session_from_old_connection_does_not_destroy_reconnected_session() {
    let (mut router, _) = test_router();
    let session = SessionId(34164);
    let conn1 = ConnId::new(1);
    let conn2 = ConnId::new(2);

    router.handle_conn(
        conn1,
        ClientMessage::OpenSession {
            session,
            app: Some("Obsidian.exe".to_owned()),
            protocol: PROTOCOL_VERSION,
        },
    );
    router.handle_conn(
        conn2,
        ClientMessage::OpenSession {
            session,
            app: Some("Obsidian.exe".to_owned()),
            protocol: PROTOCOL_VERSION,
        },
    );
    router.handle_conn(
        conn2,
        ClientMessage::Key {
            session,
            event: KeyEvent::new(0x46, Some('f'), KeyModifiers::default()),
        },
    );
    assert_eq!(router.focused_app(), Some("Obsidian.exe"));
    assert!(!router.engine.composition().is_empty());

    router.handle_conn(conn1, ClientMessage::CloseSession { session });
    assert_eq!(router.session_count(), 1);
    assert_eq!(router.focused_app(), Some("Obsidian.exe"));
    assert!(!router.engine.composition().is_empty());

    router.handle_conn(conn2, ClientMessage::CloseSession { session });
    assert_eq!(router.session_count(), 0);
    assert_eq!(router.focused_app(), None);
    assert!(router.engine.composition().is_empty());
}

#[test]
fn stale_connection_cannot_steal_voice_commit_or_corrupt_session_while_ime_switched_exempt() {
    let (mut router, _) = test_router();
    let session = SessionId(51200);
    let conn1 = ConnId::new(1);
    let conn2 = ConnId::new(2);
    let transient = ConnId::new(3);

    router.handle_conn(
        conn1,
        ClientMessage::OpenSession {
            session,
            app: Some("Code.exe".to_owned()),
            protocol: PROTOCOL_VERSION,
        },
    );
    router.handle_conn(
        conn2,
        ClientMessage::OpenSession {
            session,
            app: Some("Code.exe".to_owned()),
            protocol: PROTOCOL_VERSION,
        },
    );
    router.handle_conn(
        conn2,
        ClientMessage::SyncMode {
            session,
            accepts_commit: true,
            reads_selection: false,
            in_place_review: false,
        },
    );
    router.handle_hotkey_voice(true);
    router.handle_hotkey_voice(false);
    router.advance_voice();
    router.handle_conn(
        conn2,
        ClientMessage::Key {
            session,
            event: KeyEvent::new(0x46, Some('f'), KeyModifiers::default()),
        },
    );
    router.handle_hotkey_voice(true);
    router.handle_hotkey_voice(false);
    router.advance_voice();

    assert_eq!(
        router.handle_conn(
            conn1,
            ClientMessage::SyncMode {
                session,
                accepts_commit: true,
                reads_selection: false,
                in_place_review: false,
            },
        ),
        None
    );
    assert_eq!(
        router.handle_conn(conn1, ClientMessage::Poll { session }),
        None
    );
    assert_eq!(
        router.handle_conn(conn1, ClientMessage::Commit { session }),
        None
    );
    assert_eq!(
        router.handle_conn(conn1, ClientMessage::HideCandidates { session }),
        None
    );
    assert_eq!(
        router.handle_conn(
            conn1,
            ClientMessage::Privacy {
                session,
                private: true,
            },
        ),
        None
    );
    assert!(!router.is_private());
    assert!(!router.engine.composition().is_empty());

    let synced = router.handle_conn(
        conn2,
        ClientMessage::SyncMode {
            session,
            accepts_commit: true,
            reads_selection: false,
            in_place_review: false,
        },
    );
    assert!(matches!(
        synced,
        Some(ServerMessage::ModeSync { commit: Some(text), .. }) if text == "保留语音"
    ));

    router.handle_conn(transient, ClientMessage::ImeSwitched { session });
    assert_eq!(router.focused_app(), None);
}

#[test]
fn out_of_order_open_and_post_close_messages_from_older_connection_are_rejected() {
    let (mut router, _) = test_router();
    let session = SessionId(61200);
    let conn1 = ConnId::new(1);
    let conn2 = ConnId::new(2);

    router.handle_conn(
        conn2,
        ClientMessage::OpenSession {
            session,
            app: Some("Code.exe".to_owned()),
            protocol: PROTOCOL_VERSION,
        },
    );
    router.handle_conn(
        conn2,
        ClientMessage::Key {
            session,
            event: KeyEvent::new(0x46, Some('f'), KeyModifiers::default()),
        },
    );
    assert!(!router.engine.composition().is_empty());

    assert_eq!(
        router.handle_conn(
            conn1,
            ClientMessage::OpenSession {
                session,
                app: Some("Code.exe".to_owned()),
                protocol: PROTOCOL_VERSION,
            },
        ),
        None
    );
    assert!(!router.engine.composition().is_empty());
    let next_key = router.handle_conn(
        conn2,
        ClientMessage::Key {
            session,
            event: KeyEvent::new(0x41, Some('a'), KeyModifiers::default()),
        },
    );
    assert!(matches!(next_key, Some(ServerMessage::KeyResult { .. })));

    router.handle_conn(conn2, ClientMessage::CloseSession { session });
    assert_eq!(router.session_count(), 0);
    assert_eq!(
        router.handle_conn(
            conn1,
            ClientMessage::Key {
                session,
                event: KeyEvent::new(0x46, Some('f'), KeyModifiers::default()),
            },
        ),
        None
    );
    assert_eq!(
        router.handle_conn(
            conn1,
            ClientMessage::SyncMode {
                session,
                accepts_commit: true,
                reads_selection: false,
                in_place_review: false,
            },
        ),
        None
    );
    assert_eq!(router.focused_app(), None);
    assert!(router.engine.composition().is_empty());
}
