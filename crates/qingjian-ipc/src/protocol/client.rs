//! 客户端（TSF DLL）发给 Server 的消息。

use serde::{Deserialize, Serialize};

use super::indicator::IndicatorCommand;
use super::key::KeyEvent;
use super::screen_rect::ScreenRect;
use super::session::SessionId;

/// DLL（客户端，每个应用进程里一个）发给 Server 的消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMessage {
    /// 进入一个 TSF 文档，开一个会话。
    OpenSession {
        session: SessionId,

        #[serde(default)]
        app: Option<String>,

        #[serde(default)]
        protocol: u32,
    },

    /// 一次按键，等 Server 回 [`super::ServerMessage::KeyResult`]。
    Key {
        session: SessionId,

        event: KeyEvent,
    },

    /// 焦点离开 / 文档要求结束组句。
    Commit {
        session: SessionId,
    },

    /// 组句期间 DLL 定时轮询。
    Poll {
        session: SessionId,
    },

    /// 组句起始时 DLL 主动送来的应用光标前文。
    Surrounding {
        session: SessionId,

        text: String,
    },

    /// 输入框私密与否变了。
    Privacy {
        session: SessionId,

        private: bool,
    },

    /// 回应 [`super::ServerMessage::RequestSelection`]。
    Selection {
        session: SessionId,

        request: u64,

        text: String,

        rect: ScreenRect,

        #[serde(default)]
        unreadable: bool,
    },

    /// 组句更新后，量到组句范围的屏幕矩形。
    PositionCandidates {
        session: SessionId,

        rect: ScreenRect,
    },

    /// 组句在 DLL 侧结束时让 Server 收起候选窗口。
    HideCandidates {
        session: SessionId,
    },

    /// 用户在这个应用里切了中英模式。
    ModeChanged {
        session: SessionId,

        english: bool,

        #[serde(default)]
        vietnamese: bool,
    },

    /// 取全局中英模式。
    SyncMode {
        #[serde(default)]
        accepts_commit: bool,

        #[serde(default)]
        reads_selection: bool,

        #[serde(default)]
        in_place_review: bool,

        session: SessionId,
    },

    /// 宿主线程把输入法切成了别的。
    ImeSwitched {
        session: SessionId,
    },

    /// 任务栏「中 / 英」图标右键菜单里点了一项。
    Indicator {
        session: SessionId,

        command: IndicatorCommand,
    },

    /// 语音：开始听（按住说话）。
    VoiceStart {
        session: SessionId,
    },

    /// 语音：说完（按键松开）。
    VoiceStop {
        session: SessionId,
    },

    /// 语音：取消。
    VoiceCancel {
        session: SessionId,
    },

    /// 关闭会话，释放 Server 侧状态。
    CloseSession {
        session: SessionId,
    },
}
