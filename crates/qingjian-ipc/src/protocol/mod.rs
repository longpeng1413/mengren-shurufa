//! Server ↔ DLL / Linux 前端的 IPC 协议类型。

mod client;
mod codec;
mod indicator;
mod remote_voice;
mod screen_rect;
mod server;
mod session;

/// 协议版本，DLL 开会话时带上。
pub const PROTOCOL_VERSION: u32 = 10;

/// 从哪个协议版本起 DLL 会在 `OpenSession` 后阻塞读一条 [`ServerMessage::SessionOpened`]。
pub const SESSION_OPENED_SINCE: u32 = 6;

pub mod frame;
pub mod key;
pub mod linux;

pub use client::{ClientMessage, EditSignalKind};
pub use codec::{CodecError, DEFAULT_PIPE_NAME, read_message, write_message};
pub use frame::{Frame, PreeditKind, PreeditSegment};
pub use indicator::{IndicatorCommand, IndicatorState};
pub use key::{KeyEvent, KeyModifiers, KeyOutcome};
pub use remote_voice::{
    MAX_REMOTE_VOICE_HOTWORDS, MAX_REMOTE_VOICE_WAV_B64, RemoteVoiceStatusInfo,
};
pub use screen_rect::ScreenRect;
pub use server::{InputSettings, ServerMessage, VoiceInputSettings};
pub use session::SessionId;
