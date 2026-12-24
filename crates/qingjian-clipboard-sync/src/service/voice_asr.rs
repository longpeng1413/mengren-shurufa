use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::voice_bench::VoiceRouteKind;

pub const MAX_VOICE_ASR_AUDIO_BYTES: usize = 2_500_000;
pub(crate) const MAX_VOICE_ASR_HEADER_BYTES: usize = 8 * 1024;
pub(crate) const MAX_VOICE_ASR_RESP_BYTES: usize = 64 * 1024;
pub(crate) const VOICE_ASR_IO_TIMEOUT: Duration = Duration::from_secs(35);
pub(crate) const VOICE_ASR_PROBE_TIMEOUT: Duration = Duration::from_secs(8);

fn default_wav_encoding() -> String {
    "wav".to_owned()
}

fn default_sample_rate() -> u32 {
    16_000
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceAsrEncoding {
    Wav,
    Pcm16DpcmDeflate,
    Unsupported,
}

impl VoiceAsrEncoding {
    pub fn from_wire(raw: &str) -> Self {
        match raw.trim() {
            "" | "wav" => Self::Wav,
            "pcm16_dpcm_deflate" => Self::Pcm16DpcmDeflate,
            _ => Self::Unsupported,
        }
    }

    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Wav => "wav",
            Self::Pcm16DpcmDeflate => "pcm16_dpcm_deflate",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceAsrOp {
    Probe,
    Transcribe,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceAsrHeader {
    pub op: VoiceAsrOp,
    #[serde(default = "default_wav_encoding")]
    pub encoding: String,
    #[serde(default = "default_sample_rate")]
    pub sample_rate: u32,
    #[serde(default)]
    pub hotwords: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_bytes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_ms: Option<u32>,
}

impl VoiceAsrHeader {
    pub fn encoding_kind(&self) -> VoiceAsrEncoding {
        VoiceAsrEncoding::from_wire(&self.encoding)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VoiceAsrTransportMeta {
    pub route: VoiceRouteKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceAsrRequest {
    pub header: VoiceAsrHeader,
    pub audio: Vec<u8>,
    pub meta: VoiceAsrTransportMeta,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct VoiceAsrServerTiming {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipe_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infer_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_loaded_before: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceAsrResponse {
    pub ok: bool,
    #[serde(default)]
    pub ready: bool,
    #[serde(default)]
    pub loaded: bool,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<VoiceAsrServerTiming>,
}

impl VoiceAsrResponse {
    pub(crate) fn error(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            ready: false,
            loaded: false,
            model: String::new(),
            text: String::new(),
            error: Some(message.into()),
            timing: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceAsrMeasured {
    pub response: VoiceAsrResponse,
    pub route: VoiceRouteKind,
    pub reused_conn: bool,
    pub retried: bool,
    pub dial_ms: u32,
    pub exchange_ms: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceAsrError {
    NoPairedPeer,
    NoOnlinePeer,
    PeerUnsupported,
    AudioTooLarge,
    Timeout,
    Cancelled,
    Transport(String),
    Remote(String),
}

impl VoiceAsrError {
    pub fn describe(&self) -> String {
        match self {
            Self::NoPairedPeer => "未配对任何设备，请先配对电脑".to_owned(),
            Self::NoOnlinePeer => "未连接到在线电脑设备，请确认电脑已开机并在线".to_owned(),
            Self::PeerUnsupported => "对方设备未开启电脑语音服务或版本过旧".to_owned(),
            Self::AudioTooLarge => "录音超过 2.5MB 上限，请缩短单次说话时长".to_owned(),
            Self::Timeout => "等待电脑语音识别超时，请检查网络后重试".to_owned(),
            Self::Cancelled => "已取消语音识别".to_owned(),
            Self::Transport(detail) => format!("跨设备语音传输失败：{detail}"),
            Self::Remote(detail) => format!("电脑语音识别失败：{detail}"),
        }
    }
}

impl fmt::Display for VoiceAsrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.describe())
    }
}

impl std::error::Error for VoiceAsrError {}

pub type VoiceAsrHandler = Arc<dyn Fn(VoiceAsrRequest) -> VoiceAsrResponse + Send + Sync>;

pub fn encode_request_frame(req: &VoiceAsrRequest) -> Result<Vec<u8>, VoiceAsrError> {
    if req.audio.len() > MAX_VOICE_ASR_AUDIO_BYTES {
        return Err(VoiceAsrError::AudioTooLarge);
    }
    let header_json = serde_json::to_vec(&req.header)
        .map_err(|err| VoiceAsrError::Transport(format!("encode header failed: {err}")))?;
    if header_json.len() > MAX_VOICE_ASR_HEADER_BYTES {
        return Err(VoiceAsrError::Transport(
            "voice asr header exceeds 8KB limit".to_owned(),
        ));
    }
    let header_len = u32::try_from(header_json.len())
        .map_err(|_| VoiceAsrError::Transport("voice asr header length overflow".to_owned()))?;
    let mut frame = Vec::with_capacity(1 + 4 + header_json.len() + req.audio.len());
    frame.push(super::session::FRAME_VOICE_ASR_REQ);
    frame.extend_from_slice(&header_len.to_be_bytes());
    frame.extend_from_slice(&header_json);
    frame.extend_from_slice(&req.audio);
    Ok(frame)
}

pub fn decode_request_body(body: &[u8]) -> Result<VoiceAsrRequest, VoiceAsrError> {
    let (len_bytes, rest) = body
        .split_first_chunk::<4>()
        .ok_or_else(|| VoiceAsrError::Transport("truncated voice asr request".to_owned()))?;
    let header_len = u32::from_be_bytes(*len_bytes) as usize;
    if header_len > MAX_VOICE_ASR_HEADER_BYTES {
        return Err(VoiceAsrError::Transport(
            "voice asr header exceeds 8KB limit".to_owned(),
        ));
    }
    if rest.len() < header_len {
        return Err(VoiceAsrError::Transport(
            "truncated voice asr header".to_owned(),
        ));
    }
    let (header_bytes, audio_bytes) = rest.split_at(header_len);
    if audio_bytes.len() > MAX_VOICE_ASR_AUDIO_BYTES {
        return Err(VoiceAsrError::AudioTooLarge);
    }
    let header: VoiceAsrHeader = serde_json::from_slice(header_bytes)
        .map_err(|err| VoiceAsrError::Transport(format!("invalid voice asr header: {err}")))?;
    Ok(VoiceAsrRequest {
        header,
        audio: audio_bytes.to_vec(),
        meta: VoiceAsrTransportMeta::default(),
    })
}
