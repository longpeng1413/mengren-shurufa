//! 会话：DLL 每个应用线程一条，Server 记宿主应用；焦点在哪个会话，组句就属于谁。

mod conn_id;
mod info;

use qingjian_platform::protocol::SessionId;

pub use self::conn_id::ConnId;
pub(super) use self::info::SessionInfo;
use super::Router;

impl Router {
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// 聚焦会话所在应用的 exe 名；DLL 没报时为 `None`。
    pub(super) fn focused_app(&self) -> Option<&str> {
        self.focused
            .and_then(|session| self.sessions.get(&session))
            .and_then(|info| info.app.as_deref())
    }

    pub(super) fn ensure_focus(&mut self, session: SessionId) {
        if self.focused != Some(session) {
            self.reset_composition();
            self.focused = Some(session);
            let app = self.focused_app().map(str::to_owned);
            self.engine.set_application(app);
            let private = self.focused_private();
            self.apply_privacy(private);
        }
    }

    /// 当前聚焦的会话在私密输入框里（Engine 不学不记不发云端）。
    pub fn is_private(&self) -> bool {
        self.engine.is_private()
    }

    pub(super) fn focused_private(&self) -> bool {
        self.focused
            .and_then(|session| self.sessions.get(&session))
            .is_some_and(|info| info.private)
    }

    /// DLL 报来该会话的输入框私密与否变了：记下；是当前会话就立刻让 Engine 进 / 出私密。
    pub(super) fn set_privacy(&mut self, session: SessionId, private: bool) {
        if let Some(info) = self.sessions.get_mut(&session) {
            info.private = private;
        }
        if self.focused == Some(session) {
            self.apply_privacy(private);
        }
        if self.foreground_session() == Some(session) {
            self.sync_lookup_privacy();
        }
        if private {
            self.cancel_translator_selection(session);
            if self
                .in_place
                .is_some_and(|pending| pending.session == session)
            {
                self.in_place = None;
            }
            // 录音 / 待上屏的听写结果是冲着原来的输入框来的，别跟着落进刚变成密码框的输入框
            self.voice_field_became_private(session);
        }
    }

    pub(super) fn apply_privacy(&mut self, private: bool) {
        if self.engine.is_private() != private {
            self.engine.discard_input();
            self.reset_composition();
            self.engine.set_private(private);
        }
        self.sync_lookup_privacy();
    }

    pub(super) fn sync_lookup_privacy(&self) {
        #[cfg(windows)]
        crate::lookup::set_private(
            self.foreground_session()
                .and_then(|session| self.sessions.get(&session))
                .is_some_and(|info| info.private),
        );
    }

    /// 焦点离开：把缓冲区原样交出并清组句。组句不属于 `session` 时只清不交，别把 A 应用的拼音落进 B。
    pub(super) fn commit_raw_for(&mut self, session: SessionId) -> Option<String> {
        let text = if self.focused != Some(session) || self.is_private() {
            None
        } else if !self.vietnamese.is_empty() {
            Some(self.vietnamese.commit())
        } else if !self.engine.composition().is_empty() {
            Some(self.engine.take_raw())
        } else {
            None
        };
        if self.is_private() {
            self.engine.discard_input();
        }
        self.reset_composition();
        text
    }

    /// 清掉组句、展示状态、在飞的云联想与翻译评审，收起候选窗口。
    pub(super) fn reset_composition(&mut self) {
        self.engine.break_chain();
        self.engine.clear();
        self.vietnamese.clear();
        self.cancel_prediction();
        self.stop_rescoring();
        self.composed = None;
        self.grid = None;
        self.translation = None;
        self.pending_selection = None;
        self.sentence = None;
        self.notice = None;
        self.highlight = 0;
        self.navigated = false;
        self.panel = None;
        self.hide_candidate_window();
    }
}
