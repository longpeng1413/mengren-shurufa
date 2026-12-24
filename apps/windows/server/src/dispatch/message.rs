//! 按消息类型分派：会话开关、按键、轮询、失焦上屏、选区 / 光标矩形 / 中英模式的通知。

use qingjian_platform::protocol::{
    ClientMessage, EditSignalKind, Frame, KeyEvent, KeyOutcome, PROTOCOL_VERSION,
    SESSION_OPENED_SINCE, ServerMessage, SessionId,
};

use std::time::Instant;

use super::Router;
use super::key::Effect;
use super::session::SessionInfo;

impl Router {
    pub(super) fn dispatch(&mut self, message: ClientMessage) -> Option<ServerMessage> {
        match message {
            ClientMessage::OpenSession {
                session,
                app,
                protocol,
            } => {
                tracing::debug!(?session, app, protocol, "会话打开");
                if protocol != PROTOCOL_VERSION {
                    tracing::warn!(
                        ?session,
                        app,
                        dll = protocol,
                        server = PROTOCOL_VERSION,
                        "DLL 与 Server 的协议版本不同（应用还没重启、用着旧 DLL？），照常服务"
                    );
                }
                self.sessions.insert(
                    session,
                    SessionInfo {
                        app,
                        private: false,
                        english: None,
                        vietnamese: None,
                        protocol,
                    },
                );
                // 同一会话重开（DLL 断线重连）：从干净状态起。
                if self.focused == Some(session) {
                    self.focused = None;
                    self.apply_privacy(false);
                    self.reset_composition();
                }
                // 按键行为设置回一次，让 DLL 不必自己读配置文件。**只回给会读这条回包的 DLL**：
                // 更老的 DLL 的 `open` 是只写不读，多回一条会被它当成下一次 `Poll` 的应答而报错，
                // 那条连接就废了（老 DLL 在没重启的应用里还会活很久）。它们从 `ModeSync` 那一拍
                // 也能拿到同一份（新字段它直接忽略），只是慢一拍。
                (protocol >= SESSION_OPENED_SINCE).then(|| ServerMessage::SessionOpened {
                    session,
                    input: self.input_settings(session),
                })
            }
            ClientMessage::Key { session, event } => Some(self.handle_key(session, event)),
            ClientMessage::Poll { session } => Some(self.handle_poll(session)),
            ClientMessage::Commit { session } => {
                let text = self.commit_raw_for(session);
                tracing::debug!(
                    ?session,
                    chars = text.as_ref().map_or(0, |text| text.chars().count()),
                    "Composition ended on focus loss"
                );
                Some(ServerMessage::Committed { session, text })
            }
            ClientMessage::Surrounding {
                session,
                text,
                selected,
            } => {
                tracing::trace!(
                    ?session,
                    chars = text.chars().count(),
                    has_selected = selected.is_some(),
                    "收到光标前文"
                );
                self.set_surrounding(session, text, selected);
                None
            }
            ClientMessage::EditSignal { session, kind } => {
                let private = self.is_private()
                    || self.sessions.get(&session).is_some_and(|info| info.private);
                if !private {
                    match kind {
                        EditSignalKind::Backspace => self.engine.note_backspace(),
                        EditSignalKind::Delete => self.engine.note_voice_delete(),
                    }
                }
                None
            }
            ClientMessage::Privacy { session, private } => {
                tracing::debug!(?session, private, "输入框私密状态");
                self.set_privacy(session, private);
                None
            }
            ClientMessage::Selection {
                session,
                request,
                text,
                rect,
                unreadable,
            } => Some(self.handle_selection(session, request, text, rect, unreadable)),
            ClientMessage::PositionCandidates { session, rect } => {
                self.position_candidates(session, rect);
                None
            }
            ClientMessage::HideCandidates { session } => {
                if self.translation.is_some() {
                    tracing::info!(?session, "DLL ended the translation review");
                }
                // 组句在 DLL 侧结束（应用终止组句 / 翻译评审失焦）：只收窗口；缓冲留给下一键的 Commit 清。
                if self.focused == Some(session) {
                    self.end_translation();
                    self.cancel_prediction();
                    self.hide_candidate_window();
                }
                None
            }
            ClientMessage::ModeChanged {
                session,
                english,
                vietnamese,
            } => {
                tracing::debug!(?session, english, vietnamese, "输入模式");
                self.handle_mode_changed(session, english, vietnamese);
                None
            }
            ClientMessage::SyncMode {
                accepts_commit,
                reads_selection,
                in_place_review,
                session,
            } => {
                self.activate_mode(session);
                self.handle_ime_active();
                self.note_selection_reader(session, reads_selection, in_place_review);
                self.sync_lookup_privacy();
                // 读选区请求与进评审只交给空闲轮询那次同步（它声明能读选区并会处理）：
                // 失焦时补的同步不处理这两项，交给它就丢了
                let private = self.sessions.get(&session).is_some_and(|info| info.private);
                let (window_read, review_read, start_review) = if reads_selection && !private {
                    let window_read = self.translator_read_request(session);
                    let review_read = if window_read.is_none() {
                        self.in_place_read_request(session)
                    } else {
                        None
                    };
                    (window_read, review_read, self.in_place_start(session))
                } else {
                    (None, None, false)
                };
                Some(ServerMessage::ModeSync {
                    commit: if accepts_commit && !private {
                        self.take_async_commit(session)
                    } else {
                        None
                    },
                    session,
                    english: Some(self.english),
                    vietnamese: Some(self.vietnamese_mode),
                    input: self.input_settings(session),
                    indicator: self.indicator_state(),
                    read_selection: window_read.or(review_read),
                    review_selection: review_read.is_some(),
                    start_review,
                })
            }
            ClientMessage::ImeSwitched { session } => {
                tracing::debug!(?session, "切成了别的输入法");
                self.handle_ime_switched();
                let reset_privacy = self.focused.is_none() || self.focused == Some(session);
                if reset_privacy {
                    self.focused = None;
                }
                self.set_privacy(session, false);
                if reset_privacy {
                    self.apply_privacy(false);
                } else {
                    self.sync_lookup_privacy();
                }
                None
            }
            ClientMessage::Indicator { session, command } => {
                tracing::debug!(?session, ?command, "任务栏图标菜单");
                self.activate_mode(session);
                self.handle_indicator(command);
                None
            }
            ClientMessage::VoiceStart { session } => {
                self.handle_voice_start(session);
                None
            }
            ClientMessage::VoiceStop { session } => {
                self.handle_voice_stop(session);
                None
            }
            ClientMessage::VoiceCancel { session } => {
                self.handle_voice_cancel(session);
                None
            }
            ClientMessage::CloseSession { session } => {
                self.voice_abort_session(session);
                self.forget_selection_reader(session);
                self.sessions.remove(&session);
                if self.mode_session == Some(session) {
                    self.mode_session = None;
                }
                if self.focused == Some(session) {
                    self.focused = None;
                    self.apply_privacy(false);
                    self.reset_composition();
                }
                self.sync_lookup_privacy();
                tracing::debug!(?session, "会话关闭");
                None
            }
            ClientMessage::RemoteVoiceStatus => Some(self.remote_voice_status()),
            ClientMessage::RemoteVoiceTranscribe {
                wav_base64,
                hotwords,
                encoding,
                sample_rate,
                trace_id,
            } => {
                let (tx, rx) = std::sync::mpsc::channel();
                self.submit_remote_voice_transcribe(
                    wav_base64,
                    hotwords,
                    encoding,
                    sample_rate,
                    trace_id,
                    tx,
                );
                rx.recv().ok().flatten()
            }
        }
    }

    fn handle_key(&mut self, session: SessionId, event: KeyEvent) -> ServerMessage {
        self.ensure_focus(session);
        self.notice = None;
        self.candidates.close_menu();
        if self.translation.is_some() {
            return self.handle_translation_review(session, &event);
        }
        if !self.is_private()
            && self.engine.composition().is_empty()
            && !self.panel_open()
            && self.matches_translate_panel_combo(&event)
            && self.open_translate_panel()
        {
            tracing::debug!(?session, "translate panel opened by shortcut");
            let shown = self.self_drawn_frame();
            self.reconcile_candidates(&shown);
            return ServerMessage::KeyResult {
                session,
                outcome: KeyOutcome::Consumed,
                commit: None,
                frame: self.dll_frame_from(shown),
                english: None,
            };
        }
        // 只开有道、不开 AI 云联想时也能翻译选中文字：看翻译通道，不看云联想开关
        if !self.is_private()
            && self.engine.composition().is_empty()
            && !self.panel_open()
            && self.engine.translation_enabled()
            && self.matches_translate_combo(&event)
        {
            self.selection_seq += 1;
            self.pending_selection = Some(self.selection_seq);
            tracing::debug!(
                ?session,
                request = self.selection_seq,
                "翻译选中文字：请 DLL 读选区"
            );
            return ServerMessage::RequestSelection {
                session,
                request: self.selection_seq,
            };
        }
        let (commit, outcome) = match self.apply_key(&event) {
            Effect::Changed(commit) => {
                if !event.modifiers.vietnamese_mode {
                    self.recompose();
                }
                (commit, KeyOutcome::Consumed)
            }
            Effect::Navigated => (None, KeyOutcome::Consumed),
            Effect::Passthrough => (None, KeyOutcome::Passthrough),
        };
        let commit = if outcome == KeyOutcome::Consumed || commit.is_some() {
            match (self.take_async_commit(session), commit) {
                (Some(clicked), commit) => Some(clicked + commit.as_deref().unwrap_or_default()),
                (None, commit) => commit,
            }
        } else {
            commit
        };
        // 选词没选完一段拼音时 Core 把词留在组句里、上屏文本是空串：不让 DLL 结束组句
        let commit = commit.filter(|text| !text.is_empty());
        self.poll_prediction();
        self.engine.tick_panel_translation(Instant::now());
        // 自绘窗吃未降级的帧；直接由同一帧派生给 DLL 的协议帧，消灭双帧重算。
        let shown = self.self_drawn_frame();
        self.reconcile_candidates(&shown);
        ServerMessage::KeyResult {
            session,
            outcome,
            commit,
            frame: self.dll_frame_from(shown),
            english: None,
        }
    }

    /// 云联想轮询：聚焦会话拉一次异步结果回最新一帧，否则回空帧。释义兜底与本地整句模型也借这个节拍收。
    fn handle_poll(&mut self, session: SessionId) -> ServerMessage {
        self.tick();
        let learned = self.engine.poll_glosses();
        if learned > 0 {
            tracing::info!(learned, "释义兜底写入个人释义表");
        }
        let frame = if self.focused == Some(session) {
            // DLL 来轮询说明它已进评审：原地翻译的「进评审」送到了
            self.ack_in_place(session);
            self.poll_prediction();
            self.engine.tick_panel_translation(Instant::now());
            let shown = self.self_drawn_frame();
            self.reconcile_candidates(&shown);
            self.dll_frame_from(shown)
        } else {
            Frame::default()
        };
        ServerMessage::Update {
            session,
            frame,
            commit: self.take_async_commit(session),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use qingjian_core::{Engine, VoiceLearner};
    use qingjian_dictionary::Dictionary;
    use qingjian_platform::protocol::{
        ClientMessage, EditSignalKind, KeyEvent, KeyModifiers, KeyOutcome, PROTOCOL_VERSION,
        ServerMessage, SessionId,
    };

    use crate::dispatch::{Capture, Router, RouterConfig};
    use qingjian_core::{Transcriber, TranscriptEvent};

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
}
