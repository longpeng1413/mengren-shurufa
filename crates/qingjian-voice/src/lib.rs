//! 云端语音识别：实现 Core 的 [`qingjian_core::Transcriber`]，录音由壳喂进来，这里连云端、收结果。
//! 现在接的是火山引擎豆包流式语音识别（[`volcengine`]）；Core 不联网，所以放在这个独立 crate。
//! 设计见 `docs/design/voice-and-swipe.md`。

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::wildcard_imports)
)]

pub mod audio;
mod cancel;
mod error;
pub mod gemini;
mod tls;
pub mod volcengine;

pub use audio::{
    MAX_PCM16_SAMPLES, PCM16_DPCM_DEFLATE_MAGIC, decode_audio_pcm16, decode_pcm16_dpcm_deflate,
    encode_audio_16k_lossless, encode_pcm16_dpcm_deflate,
};
pub use error::VoiceError;
pub use gemini::{GeminiConfig, GeminiTranscriber, GeminiTranscriptionMode};
pub use volcengine::{VolcengineConfig, VolcengineTranscriber};
