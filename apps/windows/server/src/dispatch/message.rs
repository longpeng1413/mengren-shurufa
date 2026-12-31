//! 按消息类型分派：会话开关、按键、轮询、失焦上屏、选区 / 光标矩形 / 中英模式的通知。

use qingjian_platform::protocol::{
    ClientMessage, EditSignalKind, Frame, KeyEvent, KeyOutcome, PROTOCOL_VERSION,
    SESSION_OPENED_SINCE, ServerMessage, SessionId,
};

use std::time::Instant;

use super::key::Effect;
use super::session::SessionInfo;
use super::{ConnId, Router};

impl Router {
    fn is_stale_conn(&self, conn_id: Option<ConnId>, session: SessionId) -> bool {
        let Some(conn_id) = conn_id else {
            return false;
        };
        match self.sessions.get(&session) {
            Some(info) => info.conn_id.is_some_and(|active| active != conn_id),
            None => true,
        }
    }

    pub(super) fn dispatch_conn(
        &mut self,
        conn_id: Option<ConnId>,
        message: ClientMessage,
    ) -> Option<ServerMessage> {
        if let Some(session) = stale_guarded_session(&message)
            && self.is_stale_conn(conn_id, session)
        {
            tracing::debug!(
                ?session,
                stale_conn = conn_id.map(ConnId::get),
                active_conn = self
                    .sessions
                    .get(&session)
                    .and_then(|info| info.conn_id)
                    .map(ConnId::get),
                kind = qingjian_platform::logs::CompositionTrace::message_label(&message).1,
                "ignoring message from superseded connection"
            );
            return None;
        }
        match message {
            ClientMessage::OpenSession {
                session,
                app,
                protocol,
            } => {
                if let Some(id) = conn_id
                    && let Some(active) = self.sessions.get(&session).and_then(|info| info.conn_id)
                    && id < active
                {
                    tracing::debug!(
                        ?session,
                        stale_conn = id.get(),
                        active_conn = active.get(),
                        "ignoring out-of-order OpenSession from older connection"
                    );
                    return None;
                }
                tracing::debug!(
                    ?session,
                    app,
                    protocol,
                    conn_id = conn_id.map(ConnId::get),
                    "会话打开"
                );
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
                        conn_id,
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
                tracing::debug!(?session, conn_id = conn_id.map(ConnId::get), "会话关闭");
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
#[path = "message_tests.rs"]
mod tests;

fn stale_guarded_session(message: &ClientMessage) -> Option<SessionId> {
    match message {
        ClientMessage::OpenSession { .. }
        | ClientMessage::ImeSwitched { .. }
        | ClientMessage::RemoteVoiceStatus
        | ClientMessage::RemoteVoiceTranscribe { .. } => None,
        ClientMessage::Key { session, .. }
        | ClientMessage::Poll { session }
        | ClientMessage::Commit { session }
        | ClientMessage::Surrounding { session, .. }
        | ClientMessage::EditSignal { session, .. }
        | ClientMessage::Privacy { session, .. }
        | ClientMessage::Selection { session, .. }
        | ClientMessage::PositionCandidates { session, .. }
        | ClientMessage::HideCandidates { session }
        | ClientMessage::ModeChanged { session, .. }
        | ClientMessage::SyncMode { session, .. }
        | ClientMessage::Indicator { session, .. }
        | ClientMessage::VoiceStart { session }
        | ClientMessage::VoiceStop { session }
        | ClientMessage::VoiceCancel { session }
        | ClientMessage::CloseSession { session } => Some(*session),
    }
}
