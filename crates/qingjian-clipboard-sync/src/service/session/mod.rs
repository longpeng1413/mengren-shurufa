//! 每设备独立后台线程加常驻加密长连接：局域网与中转选路、增量直推、私密单帧与短语、语音帧都复用这条连接。

mod client;
mod dial;
mod hub;
mod server;
#[cfg(test)]
mod tests;

pub(in crate::service) use hub::SessionHub;
pub(super) use server::respond;

use std::collections::{HashMap, HashSet};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use super::lock;
use super::state::Shared;
use crate::channel::{NOT_PAIRED, SecureChannel};
use crate::error::SyncError;
use crate::peers::Peer;
use crate::private::Secret;
use crate::record::{RecordKind, content_id};
use crate::relay::{BoundedReplica, RelayStream};
use crate::sync::Replica;
use crate::sync::wire::send_record;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const LEGACY_COOLDOWN: Duration = Duration::from_secs(30);
const BACKOFF_MS: [u64; 5] = [300, 800, 2000, 5000, 10000];

const FRAME_PING: u8 = 1;
const FRAME_PONG: u8 = 2;
const FRAME_RECORD: u8 = 3;
const FRAME_ACK: u8 = 4;
const FRAME_FULL_SYNC_REQ: u8 = 5;
const FRAME_FULL_SYNC_WANT: u8 = 6;
const FRAME_PRIVATE: u8 = 7;
const FRAME_PRIVATE_ACK: u8 = 8;
const FRAME_METADATA: u8 = 9;
const FRAME_PHRASES_DIGEST: u8 = 10;
const FRAME_PHRASES_WANT: u8 = 11;
const FRAME_PHRASES_DATA: u8 = 12;
const FRAME_PULL_REQ: u8 = 13;
const FRAME_VOICE_TEXT: u8 = 14;
const FRAME_VOICE_ACK: u8 = 15;
const FRAME_PHRASES_V2_DIGEST: u8 = 16;
const FRAME_PHRASES_V2_WANT: u8 = 17;
const FRAME_PHRASES_V2_DATA: u8 = 18;
pub(in crate::service) const FRAME_VOICE_ASR_REQ: u8 = 19;
pub(in crate::service) const FRAME_VOICE_ASR_RESP: u8 = 20;
const FRAME_FLICK_SYMBOLS_SYNC: u8 = 21;
const FRAME_FLICK_SYMBOLS_ACK: u8 = 22;
const MAX_VOICE_TEXT_BYTES: usize = 16 * 1024;

pub(in crate::service) enum PeerCmd {
    PushClipboard,
    PushPhrases,
    PushFlickSymbols,
    SyncFlickSymbols {
        reply: Sender<super::flick_symbols::FlickSyncPeerOutcome>,
    },
    PushPrivate {
        generation: u64,
        secret: Arc<Secret>,
        secret_id: String,
        expires: i64,
        claimed: Arc<AtomicBool>,
        reply: Sender<bool>,
    },
    PushVoiceText {
        text: String,
        reply: Sender<bool>,
    },
    VoiceAsr {
        req: super::voice_asr::VoiceAsrRequest,
        reply: Sender<Result<super::voice_asr::VoiceAsrMeasured, super::voice_asr::VoiceAsrError>>,
    },
    RefreshMetadata,
    AddressUpdated,
    Reconnect,
    ForceResync,
    Stop,
}

enum Transport {
    Tcp(SecureChannel<TcpStream>),
    Relay(Box<SecureChannel<RelayStream>>),
}

impl Transport {
    fn send(&mut self, msg: &[u8]) -> Result<(), SyncError> {
        match self {
            Self::Tcp(channel) => channel.send(msg),
            Self::Relay(channel) => channel.send(msg),
        }
    }

    fn send_record(&mut self, tag: u8, record: &crate::Record) -> Result<(), SyncError> {
        match self {
            Self::Tcp(channel) => send_record(channel, tag, record),
            Self::Relay(channel) => send_record(channel, tag, record),
        }
    }

    fn receive(&mut self) -> Result<Vec<u8>, SyncError> {
        match self {
            Self::Tcp(channel) => channel.receive(),
            Self::Relay(channel) => channel.receive(),
        }
    }

    fn receive_limited(&mut self, limit: usize) -> Result<Vec<u8>, SyncError> {
        match self {
            Self::Tcp(channel) => channel.receive_limited(limit),
            Self::Relay(channel) => channel.receive_limited(limit),
        }
    }

    fn remote(&self) -> &[u8; 32] {
        match self {
            Self::Tcp(channel) => channel.remote(),
            Self::Relay(channel) => channel.remote(),
        }
    }

    fn receive_record(
        &mut self,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<crate::sync::wire::ReceivedFrame, SyncError> {
        match self {
            Self::Tcp(channel) => crate::sync::wire::receive_frame(channel, FRAME_RECORD, progress),
            Self::Relay(channel) => {
                crate::sync::wire::receive_frame(channel, FRAME_RECORD, progress)
            }
        }
    }

    fn is_relay(&self) -> bool {
        matches!(self, Self::Relay(_))
    }

    fn read_timeout(&self) -> Option<Duration> {
        match self {
            Self::Tcp(channel) => channel.stream().read_timeout().ok().flatten(),
            Self::Relay(channel) => channel.stream().read_timeout().ok().flatten(),
        }
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) {
        match self {
            Self::Tcp(channel) => {
                let _ = channel.stream().set_read_timeout(timeout);
            }
            Self::Relay(channel) => {
                let _ = channel.stream().set_read_timeout(timeout);
            }
        }
    }
}

struct ActiveConn {
    channel: Transport,
    pushed: HashMap<String, (i64, bool)>,
    supports_pull: bool,
    last_remote_newest: Option<i64>,
    last_remote_digest: Option<[u8; 7]>,
    pings_since_pull: u8,
    last_ping_at: Instant,
    last_lan_probe_addr: Option<SocketAddr>,

    phrases_v2: bool,
    voice_asr: bool,
    voice_asr_dpcm: bool,
    flick_symbols: bool,
    last_flick_digest: Option<[u8; 32]>,
}

impl ActiveConn {
    fn new(channel: Transport) -> Self {
        Self {
            channel,
            pushed: HashMap::new(),
            supports_pull: false,
            last_remote_newest: None,
            last_remote_digest: None,
            pings_since_pull: 0,
            last_ping_at: Instant::now(),
            last_lan_probe_addr: None,
            phrases_v2: false,
            voice_asr: false,
            voice_asr_dpcm: false,
            flick_symbols: false,
            last_flick_digest: None,
        }
    }

    fn apply_capabilities(&mut self, capabilities: u32) {
        self.phrases_v2 = capabilities & super::metadata::CAP_PHRASES_V2 != 0;
        self.voice_asr = capabilities & super::metadata::CAP_VOICE_ASR != 0;
        self.voice_asr_dpcm = capabilities & super::metadata::CAP_VOICE_ASR_DPCM_DEFLATE != 0;
        self.flick_symbols = capabilities & super::metadata::CAP_FLICK_SYMBOLS != 0;
    }
}

/// 计算本地非遗忘条目的顺序无关 56-bit 集合摘要，随 16 字节 `FRAME_PONG` 传回，兼容旧端 `receive_limited(16)`。
pub(super) fn stamps_digest(stamps: &[crate::record::Stamp]) -> [u8; 7] {
    let mut acc: u64 = 0;
    let mut count: u64 = 0;
    for stamp in stamps {
        if stamp.forgotten {
            continue;
        }
        count = count.wrapping_add(1);
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in stamp.id.as_bytes() {
            h ^= u64::from(*byte);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        for byte in stamp.at.to_le_bytes() {
            h ^= u64::from(byte);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h ^= u64::from(u8::from(stamp.deleted));
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        acc = acc.wrapping_add(h);
    }
    let mixed = acc ^ count.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let bytes = mixed.to_le_bytes();
    [
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6],
    ]
}

fn tagged(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + body.len());
    out.push(tag);
    out.extend_from_slice(body);
    out
}

fn find_peer(shared: &Shared, device_id: &str) -> Option<Peer> {
    lock(&shared.book)
        .peers()
        .iter()
        .find(|peer| peer.device_id == device_id)
        .cloned()
}

fn nearby_lan_address(shared: &Shared, peer: &Peer) -> Option<SocketAddr> {
    let addr = lock(&shared.nearby)
        .get(&peer.device_id)
        .map(|value| value.address)?;
    if super::local_ip::is_self_endpoint(addr, shared.port) {
        tracing::debug!(peer = %peer.name, %addr, "ignoring self-pointing nearby endpoint");
        return None;
    }
    Some(addr)
}

fn lan_address(shared: &Shared, peer: &Peer) -> Option<SocketAddr> {
    if let Some(addr) = nearby_lan_address(shared, peer) {
        return Some(addr);
    }
    let addr = peer.last_address.as_deref()?.parse().ok()?;
    if super::local_ip::is_self_endpoint(addr, shared.port) {
        tracing::debug!(peer = %peer.name, %addr, "ignoring self-pointing peer endpoint");
        return None;
    }
    Some(addr)
}

/// 同一次私密发送的长连接与回退短连接共用一个去重标识；它由过期时刻和正文决定，接收端无需改帧格式。
pub(in crate::service) fn secret_id_of(expires: i64, secret: &str) -> String {
    format!(
        "{expires:016x}:{}",
        content_id(RecordKind::Text, secret.as_bytes())
    )
}

fn handle_private_command(shared: &Shared, conn: &mut Option<ActiveConn>, command: PeerCmd) {
    let PeerCmd::PushPrivate {
        generation,
        secret,
        secret_id,
        expires,
        claimed,
        reply,
    } = command
    else {
        return;
    };
    if generation
        < shared
            .private_generation
            .load(std::sync::atomic::Ordering::SeqCst)
        || super::state::now_millis() >= expires
        || secret_id != secret_id_of(expires, secret.as_str())
    {
        let _ = reply.send(false);
        return;
    }
    let Some(active) = conn.as_mut() else {
        let _ = reply.send(false);
        return;
    };
    if claimed
        .compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_err()
    {
        let _ = reply.send(false);
        return;
    }
    let result = push_private_frame(active, &secret, expires);
    match result {
        Ok(accepted) => {
            let _ = reply.send(accepted);
        }
        Err(_) => {
            claimed.store(false, std::sync::atomic::Ordering::Release);
            *conn = None;
            let _ = reply.send(false);
        }
    }
}

fn send_metadata(shared: &Shared, conn: &mut ActiveConn) -> Result<u32, SyncError> {
    let hello = super::metadata::local_hello(shared)?;
    conn.channel.send(&tagged(FRAME_METADATA, &hello))?;
    let mut ack = conn.channel.receive_limited(2048)?;
    if ack == NOT_PAIRED {
        return Err(SyncError::NotPaired);
    }
    let mut capabilities = 0;
    // 新端在客户端声明能力后会先回自己的 Hello 再回 ACK；旧端只有 ACK。
    if ack.first().copied() == Some(FRAME_METADATA) {
        let remote = *conn.channel.remote();
        capabilities = super::metadata::apply_remote_hello(&remote, &ack[1..], shared)?;
        ack = conn.channel.receive_limited(32)?;
        if ack == NOT_PAIRED {
            return Err(SyncError::NotPaired);
        }
    }
    if ack.as_slice() != [FRAME_ACK] {
        return Err(SyncError::Protocol("bad metadata ack".into()));
    }
    Ok(capabilities)
}

fn send_phrases(shared: &Shared, conn: &mut ActiveConn) -> Result<(), SyncError> {
    if conn.phrases_v2 {
        return send_phrases_v2(shared, conn);
    }
    let enabled = lock(&shared.phrases).is_some();
    let bytes = super::phrases::snapshot(shared)?;
    let digest = super::phrases::digest_of(&bytes);
    let mut payload = Vec::with_capacity(34);
    payload.push(FRAME_PHRASES_DIGEST);
    payload.push(u8::from(enabled));
    payload.extend_from_slice(&digest);
    conn.channel.send(&payload)?;
    let reply = conn.channel.receive_limited(32)?;
    if reply == NOT_PAIRED {
        return Err(SyncError::NotPaired);
    }
    if reply.len() != 2 || reply[0] != FRAME_PHRASES_WANT || reply[1] > 1 {
        return Err(SyncError::Protocol("bad phrases reply".into()));
    }
    if reply[1] == 1 {
        conn.channel.send(&tagged(FRAME_PHRASES_DATA, &bytes))?;
        let ack = conn.channel.receive_limited(32)?;
        if ack == NOT_PAIRED {
            return Err(SyncError::NotPaired);
        }
        if ack.as_slice() != [FRAME_ACK] {
            return Err(SyncError::Protocol("bad phrases ack".into()));
        }
    }
    Ok(())
}

fn send_phrases_v2(shared: &Shared, conn: &mut ActiveConn) -> Result<(), SyncError> {
    let enabled = lock(&shared.phrases).is_some();
    let bytes = super::phrases::snapshot_v2(shared)?;
    let digest = super::phrases::digest_of(&bytes);
    let mut payload = Vec::with_capacity(34);
    payload.push(FRAME_PHRASES_V2_DIGEST);
    payload.push(u8::from(enabled));
    payload.extend_from_slice(&digest);
    conn.channel.send(&payload)?;
    let reply = conn.channel.receive_limited(32)?;
    if reply == NOT_PAIRED {
        return Err(SyncError::NotPaired);
    }
    if reply.len() != 2 || reply[0] != FRAME_PHRASES_V2_WANT || reply[1] > 1 {
        return Err(SyncError::Protocol("bad phrases v2 reply".into()));
    }
    if reply[1] == 1 {
        conn.channel.send(&tagged(FRAME_PHRASES_V2_DATA, &bytes))?;
        let ack = conn.channel.receive_limited(32)?;
        if ack == NOT_PAIRED {
            return Err(SyncError::NotPaired);
        }
        if ack.as_slice() != [FRAME_ACK] {
            return Err(SyncError::Protocol("bad phrases v2 ack".into()));
        }
    }
    Ok(())
}

fn send_flick_symbols(
    shared: &Shared,
    peer_id: &str,
    conn: &mut ActiveConn,
    force: bool,
) -> Result<super::flick_symbols::FlickSyncPeerOutcome, SyncError> {
    use super::flick_symbols::FlickSyncPeerOutcome;
    if !conn.flick_symbols {
        return Ok(FlickSyncPeerOutcome::Unsupported);
    }
    let local_bytes = super::flick_symbols::encoded_snapshot(shared)?;
    let local_digest = super::flick_symbols::digest_of(&local_bytes);
    if !force && conn.last_flick_digest == Some(local_digest) {
        return Ok(FlickSyncPeerOutcome::Synced {
            updated_local: false,
        });
    }
    conn.channel
        .send(&tagged(FRAME_FLICK_SYMBOLS_SYNC, &local_bytes))?;
    let reply = conn
        .channel
        .receive_limited(super::flick_symbols::MAX_FLICK_SYMBOLS_BYTES + 1)?;
    if reply == NOT_PAIRED {
        return Err(SyncError::NotPaired);
    }
    if reply.first().copied() != Some(FRAME_FLICK_SYMBOLS_ACK) {
        return Err(SyncError::Protocol("bad flick symbols ack".into()));
    }
    let body = &reply[1..];
    if body.is_empty() {
        conn.last_flick_digest = Some(local_digest);
        return Ok(FlickSyncPeerOutcome::Synced {
            updated_local: false,
        });
    }
    let (updated_local, synced_digest) =
        super::flick_symbols::apply_remote_snapshot(shared, peer_id, body)?;
    conn.last_flick_digest = synced_digest;
    Ok(FlickSyncPeerOutcome::Synced { updated_local })
}

fn send_full_sync(shared: &Shared, conn: &mut ActiveConn) -> Result<(), SyncError> {
    let mut replica = shared.replica.clone();
    let filtered = BoundedReplica(&mut replica);
    let selected: &dyn Replica = if conn.channel.is_relay() {
        &filtered
    } else {
        filtered.0
    };
    let local = selected.stamps()?;
    conn.channel
        .send(&tagged(FRAME_FULL_SYNC_REQ, &serde_json::to_vec(&local)?))?;
    let first = conn.channel.receive()?;
    if first == NOT_PAIRED {
        return Err(SyncError::NotPaired);
    }
    if first.first().copied() != Some(FRAME_FULL_SYNC_WANT) {
        return Err(SyncError::Protocol("bad full sync reply".into()));
    }
    let they_want: Vec<String> = serde_json::from_slice(&first[1..])?;
    let mut skipped = HashSet::new();
    for id in &they_want {
        if let Some(record) = selected.record(id)? {
            conn.channel.send_record(FRAME_RECORD, &record)?;
        } else {
            skipped.insert(id.as_str());
            conn.channel.send(&[FRAME_RECORD])?;
        }
    }
    if !they_want.is_empty() {
        let ack = conn.channel.receive_limited(32)?;
        if ack == NOT_PAIRED {
            return Err(SyncError::NotPaired);
        }
        if ack.as_slice() != [FRAME_ACK] {
            return Err(SyncError::Protocol("bad full sync ack".into()));
        }
    }
    conn.pushed = local
        .into_iter()
        .filter(|stamp| !stamp.forgotten && !skipped.contains(stamp.id.as_str()))
        .map(|stamp| (stamp.id, (stamp.at, stamp.deleted)))
        .collect();
    Ok(())
}

fn push_private_frame(
    conn: &mut ActiveConn,
    secret: &Secret,
    expires: i64,
) -> Result<bool, SyncError> {
    let mut payload = Zeroizing::new(Vec::with_capacity(1 + 8 + secret.as_str().len()));
    payload.push(FRAME_PRIVATE);
    payload.extend_from_slice(&expires.to_be_bytes());
    payload.extend_from_slice(secret.as_str().as_bytes());
    conn.channel.send(&payload)?;
    let ack = conn.channel.receive_limited(8)?;
    if ack.len() != 2 || ack[0] != FRAME_PRIVATE_ACK {
        return Err(SyncError::Protocol("bad private ack".into()));
    }
    Ok(ack[1] == 1)
}

pub(super) enum VoiceSendError {
    NotPaired,
    BeforeSent(SyncError),
    AfterSentAckLost(SyncError),
}

fn push_voice_text_frame(conn: &mut ActiveConn, text: &str) -> Result<bool, VoiceSendError> {
    if text.is_empty() || text.len() > MAX_VOICE_TEXT_BYTES {
        return Ok(false);
    }
    conn.channel
        .send(&tagged(FRAME_VOICE_TEXT, text.as_bytes()))
        .map_err(VoiceSendError::BeforeSent)?;
    let ack = conn
        .channel
        .receive_limited(32)
        .map_err(VoiceSendError::AfterSentAckLost)?;
    if ack == NOT_PAIRED {
        return Err(VoiceSendError::NotPaired);
    }
    if ack.len() != 2 || ack[0] != FRAME_VOICE_ACK {
        return Err(VoiceSendError::AfterSentAckLost(SyncError::Protocol(
            "bad voice ack".into(),
        )));
    }
    Ok(ack[1] == 1)
}

fn handle_not_paired(shared: &Shared, peer: &Peer) {
    tracing::info!(peer = %peer.name, "peer unpaired this device, forgetting it");
    lock(&shared.peer_caps).remove(&peer.device_id);
    if let Err(error) = lock(&shared.book).remove(&peer.device_id) {
        tracing::warn!(%error, "cannot forget peer");
    }
    shared.emit(super::event::SyncEvent::NearbyChanged);
}
