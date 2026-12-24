//! 剪贴板设备间同步：局域网直连，或可选的自有公网中转；内容始终端到端加密。打开同步时才建 [`SyncService`]，平台只提供 [`Replica`]。
//!
//! 通道只要求一条可靠的字节流（[`std::io::Read`] + [`std::io::Write`]），换一种传输方式时配对、加密与合并都不用改：
//! - 配对（[`channel::pair_host`]、[`channel::pair_join`]）：一台显示 6 位配对码，另一台输入。码经 SPAKE2 换出密钥，猜错就作废，抓包也算不出来。
//! - 通信（[`channel::connect`]、[`channel::accept`]）：Noise XX 加密，对方的公钥不在已配对名单里就断开。
//! - 合并（[`sync`]）：每条按内容取 id，比较修改时刻，新的覆盖旧的，删除也同步。

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::wildcard_imports)
)]

pub mod channel;
pub mod default_name;
pub mod discovery;
pub mod error;
pub mod identity;
pub mod peers;
pub mod private;
pub mod record;
pub mod relay;
pub mod service;
pub mod sync;
mod tcp;

pub use error::SyncError;
pub use identity::Identity;
pub use peers::{Peer, PeerBook};
pub use record::{Record, RecordKind, Stamp};
pub use service::{
    FLICK_SYMBOLS_FILE_NAME, FlickSymbolsSnapshot, FlickSymbolsSyncSummary,
    KEEP_BENCH_RECORDS_AFTER_TRIM, MAX_BENCH_BYTES, MAX_BENCH_RECORDS, MAX_FLICK_SYMBOLS_BYTES,
    MAX_VOICE_ASR_AUDIO_BYTES, Nearby, PeerState, PeerStatus, PhraseSource, ReceivedItem,
    SyncEvent, SyncOptions, SyncService, TARGET_BENCH_BYTES_AFTER_TRIM, TRIM_CHECK_EVERY_WRITES,
    VOICE_BENCH_FILE_NAME, VoiceAsrClient, VoiceAsrEncoding, VoiceAsrError, VoiceAsrHandler,
    VoiceAsrHeader, VoiceAsrMeasured, VoiceAsrOp, VoiceAsrRequest, VoiceAsrResponse,
    VoiceAsrServerTiming, VoiceAsrTransportMeta, VoiceBenchRecord, VoiceRouteKind,
    reconcile_flick_symbols_file,
};
pub use sync::Replica;
