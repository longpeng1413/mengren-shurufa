//! 客户端（TSF DLL）发给 Server 的消息。

use serde::{Deserialize, Serialize};

use super::indicator::IndicatorCommand;
use super::key::KeyEvent;
use super::screen_rect::ScreenRect;
use super::session::SessionId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditSignalKind {
    Backspace,
    Delete,
}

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

        #[serde(default, skip_serializing_if = "Option::is_none")]
        selected: Option<String>,
    },

    EditSignal {
        session: SessionId,

        kind: EditSignalKind,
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

    RemoteVoiceStatus,

    RemoteVoiceTranscribe {
        wav_base64: String,
        #[serde(default)]
        hotwords: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encoding: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sample_rate: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        trace_id: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{ClientMessage, EditSignalKind};
    use crate::protocol::{SessionId, read_message, write_message};

    #[test]
    fn surrounding_without_selected_deserializes_as_none_and_skips_none_on_serialize() {
        let raw = r#"{"Surrounding":{"session":7,"text":"前文"}}"#;
        let parsed: ClientMessage = serde_json::from_str(raw).unwrap();
        assert_eq!(
            parsed,
            ClientMessage::Surrounding {
                session: SessionId(7),
                text: "前文".to_owned(),
                selected: None,
            }
        );
        let serialized = serde_json::to_value(&parsed).unwrap();
        assert!(
            serialized["Surrounding"].get("selected").is_none(),
            "selected=None should be omitted for backward compatibility: {serialized}"
        );
    }

    #[test]
    fn surrounding_with_selected_roundtrips() {
        let msg = ClientMessage::Surrounding {
            session: SessionId(8),
            text: "前文".to_owned(),
            selected: Some("选中片段".to_owned()),
        };
        let mut buf = Vec::new();
        write_message(&mut buf, &msg).unwrap();
        let decoded: Option<ClientMessage> = read_message(&mut Cursor::new(buf)).unwrap();
        assert_eq!(decoded, Some(msg));
    }

    #[test]
    fn edit_signal_roundtrips() {
        for kind in [EditSignalKind::Backspace, EditSignalKind::Delete] {
            let msg = ClientMessage::EditSignal {
                session: SessionId(11),
                kind,
            };
            let mut buf = Vec::new();
            write_message(&mut buf, &msg).unwrap();
            let decoded: Option<ClientMessage> = read_message(&mut Cursor::new(buf)).unwrap();
            assert_eq!(decoded, Some(msg));
        }
    }
}
