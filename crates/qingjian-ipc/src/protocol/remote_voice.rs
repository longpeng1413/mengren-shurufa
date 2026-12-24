use serde::{Deserialize, Serialize};

pub const MAX_REMOTE_VOICE_WAV_B64: usize = 3_500_000;
pub const MAX_REMOTE_VOICE_HOTWORDS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteVoiceStatusInfo {
    pub ready: bool,
    pub loaded: bool,
    #[serde(default)]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{MAX_REMOTE_VOICE_HOTWORDS, MAX_REMOTE_VOICE_WAV_B64, RemoteVoiceStatusInfo};
    use crate::protocol::{
        ClientMessage, PROTOCOL_VERSION, ServerMessage, SessionId, read_message, write_message,
    };

    #[test]
    fn remote_voice_ipc_roundtrip_and_v10_backward_compat() {
        assert_eq!(PROTOCOL_VERSION, 10);
        assert_eq!(MAX_REMOTE_VOICE_WAV_B64, 3_500_000);
        assert_eq!(MAX_REMOTE_VOICE_HOTWORDS, 32);

        let client_cases = [
            ClientMessage::RemoteVoiceStatus,
            ClientMessage::RemoteVoiceTranscribe {
                wav_base64: "UklGRg==".to_owned(),
                hotwords: vec!["币安".to_owned(), "猛人输入法".to_owned()],
                encoding: Some("pcm16_dpcm_deflate".to_owned()),
                sample_rate: Some(16_000),
                trace_id: Some("trace-001".to_owned()),
            },
            ClientMessage::RemoteVoiceTranscribe {
                wav_base64: "AAAA".to_owned(),
                hotwords: Vec::new(),
                encoding: None,
                sample_rate: None,
                trace_id: None,
            },
        ];
        for msg in &client_cases {
            let mut buf = Vec::new();
            write_message(&mut buf, msg).unwrap();
            let decoded: Option<ClientMessage> = read_message(&mut Cursor::new(buf)).unwrap();
            assert_eq!(decoded.as_ref(), Some(msg));
        }

        let minimal_client_json = serde_json::to_value(&client_cases[2]).unwrap();
        assert!(
            minimal_client_json["RemoteVoiceTranscribe"]
                .get("encoding")
                .is_none()
        );
        assert!(
            minimal_client_json["RemoteVoiceTranscribe"]
                .get("sample_rate")
                .is_none()
        );
        assert!(
            minimal_client_json["RemoteVoiceTranscribe"]
                .get("trace_id")
                .is_none()
        );

        let no_hotwords: ClientMessage =
            serde_json::from_str(r#"{"RemoteVoiceTranscribe":{"wav_base64":"AAAA"}}"#).unwrap();
        assert_eq!(
            no_hotwords,
            ClientMessage::RemoteVoiceTranscribe {
                wav_base64: "AAAA".to_owned(),
                hotwords: Vec::new(),
                encoding: None,
                sample_rate: None,
                trace_id: None,
            }
        );

        let status_ready = ServerMessage::RemoteVoiceStatusResult(RemoteVoiceStatusInfo {
            ready: true,
            loaded: true,
            model: "qwen3-asr-0.6b".to_owned(),
            reason: None,
        });
        let status_json = serde_json::to_value(&status_ready).unwrap();
        assert!(
            status_json["RemoteVoiceStatusResult"]
                .get("reason")
                .is_none()
        );

        let server_cases = [
            status_ready,
            ServerMessage::RemoteVoiceStatusResult(RemoteVoiceStatusInfo {
                ready: false,
                loaded: false,
                model: String::new(),
                reason: Some("model not installed".to_owned()),
            }),
            ServerMessage::RemoteVoiceResult {
                ok: true,
                text: "测试语音识别".to_owned(),
                error: None,
                queue_ms: None,
                decode_ms: None,
                infer_ms: None,
                model_loaded_before: None,
            },
            ServerMessage::RemoteVoiceResult {
                ok: true,
                text: "带耗时识别".to_owned(),
                error: None,
                queue_ms: Some(3),
                decode_ms: Some(12),
                infer_ms: Some(420),
                model_loaded_before: Some(true),
            },
            ServerMessage::RemoteVoiceResult {
                ok: false,
                text: String::new(),
                error: Some("decode failed".to_owned()),
                queue_ms: Some(1),
                decode_ms: Some(4),
                infer_ms: None,
                model_loaded_before: Some(false),
            },
        ];
        for msg in &server_cases {
            let mut buf = Vec::new();
            write_message(&mut buf, msg).unwrap();
            let decoded: Option<ServerMessage> = read_message(&mut Cursor::new(buf)).unwrap();
            assert_eq!(decoded.as_ref(), Some(msg));
        }

        let ok_json = serde_json::to_value(&server_cases[2]).unwrap();
        assert!(ok_json["RemoteVoiceResult"].get("error").is_none());
        assert!(ok_json["RemoteVoiceResult"].get("queue_ms").is_none());
        assert!(ok_json["RemoteVoiceResult"].get("decode_ms").is_none());
        assert!(ok_json["RemoteVoiceResult"].get("infer_ms").is_none());
        assert!(
            ok_json["RemoteVoiceResult"]
                .get("model_loaded_before")
                .is_none()
        );

        let minimal_status: ServerMessage =
            serde_json::from_str(r#"{"RemoteVoiceStatusResult":{"ready":false,"loaded":false}}"#)
                .unwrap();
        assert_eq!(
            minimal_status,
            ServerMessage::RemoteVoiceStatusResult(RemoteVoiceStatusInfo {
                ready: false,
                loaded: false,
                model: String::new(),
                reason: None,
            })
        );

        let minimal_result: ServerMessage =
            serde_json::from_str(r#"{"RemoteVoiceResult":{"ok":false}}"#).unwrap();
        assert_eq!(
            minimal_result,
            ServerMessage::RemoteVoiceResult {
                ok: false,
                text: String::new(),
                error: None,
                queue_ms: None,
                decode_ms: None,
                infer_ms: None,
                model_loaded_before: None,
            }
        );

        let legacy_open: ClientMessage =
            serde_json::from_str(r#"{"OpenSession":{"session":42,"protocol":10}}"#).unwrap();
        assert_eq!(
            legacy_open,
            ClientMessage::OpenSession {
                session: SessionId(42),
                app: None,
                protocol: 10,
            }
        );
        let legacy_voice: ClientMessage =
            serde_json::from_str(r#"{"VoiceStart":{"session":42}}"#).unwrap();
        assert_eq!(
            legacy_voice,
            ClientMessage::VoiceStart {
                session: SessionId(42)
            }
        );
    }
}
