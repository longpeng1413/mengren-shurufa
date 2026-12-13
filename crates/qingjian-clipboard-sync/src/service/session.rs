//! 每设备独立后台线程 + 常驻加密长连接（`Opening::Persistent`）：
//! - 局域网与中转智能选路，过滤自撞本机 IP+端口；
//! - 普通文字/小图片 0-RTT 单帧增量直推，不再每 5 秒全量重连；
//! - 私密密码单帧直推（合并 Capabilities+Private），失败或旧端自动降级回退旧协议。

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use zeroize::Zeroizing;

use super::event::SyncEvent;
use super::received_item::ReceivedItem;
use super::round::{Watcher, newest_at, peer_name, remember_new_ip, sync_peer as legacy_sync_peer};
use super::state::{Shared, now_millis};
use super::{LAN_CONNECT_TIMEOUT, PERSISTENT_IO_TIMEOUT, device_id_of, local_ip, lock};
use crate::channel::{NOT_PAIRED, Opening, SecureChannel, accept, connect_mode};
use crate::error::SyncError;
use crate::peers::Peer;
use crate::private::{MAX_SECRET_BYTES, Secret};
use crate::record::Stamp;
use crate::relay::{BoundedReplica, RelayStream};
use crate::sync::wire::{decode_record, encode_record};
use crate::sync::{Progress, Replica, wanted};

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
const MAX_VOICE_TEXT_BYTES: usize = 16 * 1024;

pub(in crate::service) enum PeerCmd {
    PushClipboard,
    PushPhrases,
    PushPrivate {
        generation: u64,
        secret: Arc<Secret>,
        expires: i64,
        reply: Sender<bool>,
    },
    PushVoiceText {
        text: String,
        reply: Sender<bool>,
    },
    AddressUpdated,
    ForceResync,
    Stop,
}

struct PeerHandle {
    tx: Sender<PeerCmd>,
    join: JoinHandle<()>,
}

#[derive(Default)]
pub(in crate::service) struct SessionHub {
    peers: Mutex<HashMap<String, PeerHandle>>,
}

impl SessionHub {
    /// 按当前已配对名单补齐缺失会话、清理已解绑会话。
    pub fn sync_peers(&self, shared: &Arc<Shared>) {
        if shared.stop.load(Ordering::Relaxed) {
            return;
        }
        let book_peers = lock(&shared.book).peers().to_vec();
        let active: HashSet<String> = book_peers.iter().map(|p| p.device_id.clone()).collect();
        let mut removed = Vec::new();
        {
            let mut map = lock(&self.peers);
            let stale: Vec<String> = map
                .keys()
                .filter(|id| !active.contains(*id))
                .cloned()
                .collect();
            for id in stale {
                if let Some(handle) = map.remove(&id) {
                    let _ = handle.tx.send(PeerCmd::Stop);
                    removed.push(handle.join);
                }
            }
            for peer in book_peers {
                if let std::collections::hash_map::Entry::Vacant(entry) = map.entry(peer.device_id)
                {
                    let (tx, rx) = channel();
                    let shared_clone = shared.clone();
                    let id = entry.key().clone();
                    if let Ok(join) = thread::Builder::new()
                        .name(format!("sync-peer-{}", crate::default_name::short_id(&id)))
                        .spawn(move || run_peer_session(shared_clone, id, rx))
                    {
                        entry.insert(PeerHandle { tx, join });
                    }
                }
            }
        }
        for join in removed {
            let _ = join.join();
        }
    }

    pub fn broadcast(&self, shared: &Arc<Shared>, cmd: impl Fn() -> PeerCmd) {
        self.sync_peers(shared);
        let map = lock(&self.peers);
        for handle in map.values() {
            let _ = handle.tx.send(cmd());
        }
    }

    pub fn try_send(&self, device_id: &str, cmd: PeerCmd) {
        let map = lock(&self.peers);
        if let Some(handle) = map.get(device_id) {
            let _ = handle.tx.send(cmd);
        }
    }

    pub fn send_to(&self, shared: &Arc<Shared>, device_id: &str, cmd: PeerCmd) {
        self.sync_peers(shared);
        let map = lock(&self.peers);
        if let Some(handle) = map.get(device_id) {
            let _ = handle.tx.send(cmd);
        }
    }

    pub fn try_send_private(
        &self,
        shared: &Arc<Shared>,
        device_id: &str,
        generation: u64,
        secret: Arc<Secret>,
        expires: i64,
    ) -> Option<Receiver<bool>> {
        self.sync_peers(shared);
        let (tx, rx) = channel();
        let map = lock(&self.peers);
        let handle = map.get(device_id)?;
        handle
            .tx
            .send(PeerCmd::PushPrivate {
                generation,
                secret,
                expires,
                reply: tx,
            })
            .ok()?;
        Some(rx)
    }

    pub fn try_send_voice_text(
        &self,
        shared: &Arc<Shared>,
        device_id: &str,
        text: String,
    ) -> Option<Receiver<bool>> {
        self.sync_peers(shared);
        let (tx, rx) = channel();
        let map = lock(&self.peers);
        let handle = map.get(device_id)?;
        handle
            .tx
            .send(PeerCmd::PushVoiceText { text, reply: tx })
            .ok()?;
        Some(rx)
    }

    #[cfg(test)]
    pub fn reset_all(&self) {
        self.stop_all();
    }

    pub fn stop_all(&self) {
        let handles: Vec<PeerHandle> = lock(&self.peers).drain().map(|(_, h)| h).collect();
        for handle in &handles {
            let _ = handle.tx.send(PeerCmd::Stop);
        }
        for handle in handles {
            let _ = handle.join.join();
        }
    }
}

enum Transport {
    Tcp(SecureChannel<TcpStream>),
    Relay(Box<SecureChannel<RelayStream>>),
}

impl Transport {
    fn send(&mut self, msg: &[u8]) -> Result<(), SyncError> {
        match self {
            Self::Tcp(c) => c.send(msg),
            Self::Relay(c) => c.send(msg),
        }
    }

    fn receive(&mut self) -> Result<Vec<u8>, SyncError> {
        match self {
            Self::Tcp(c) => c.receive(),
            Self::Relay(c) => c.receive(),
        }
    }

    fn receive_limited(&mut self, limit: usize) -> Result<Vec<u8>, SyncError> {
        match self {
            Self::Tcp(c) => c.receive_limited(limit),
            Self::Relay(c) => c.receive_limited(limit),
        }
    }

    fn is_relay(&self) -> bool {
        matches!(self, Self::Relay(_))
    }
}

struct ActiveConn {
    channel: Transport,
    pushed: HashMap<String, (i64, bool)>,
    supports_pull: bool,
    last_remote_newest: Option<i64>,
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
        .find(|p| p.device_id == device_id)
        .cloned()
}

fn lan_address(shared: &Shared, peer: &Peer) -> Option<SocketAddr> {
    let online = lock(&shared.nearby).get(&peer.device_id).map(|n| n.address);
    let addr = online.or_else(|| peer.last_address.as_deref()?.parse().ok())?;
    if local_ip::is_self_endpoint(addr, shared.port) {
        tracing::debug!(peer = %peer.name, %addr, "ignoring self-pointing peer endpoint");
        return None;
    }
    Some(addr)
}

fn dial_lan_persistent(
    shared: &Shared,
    peer: &Peer,
    addr: SocketAddr,
) -> Result<Transport, SyncError> {
    let stream = TcpStream::connect_timeout(&addr, LAN_CONNECT_TIMEOUT)?;
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(PERSISTENT_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(PERSISTENT_IO_TIMEOUT))?;
    let channel = connect_mode(
        stream,
        &shared.identity,
        |key| device_id_of(key) == peer.device_id,
        Opening::Persistent,
    )?;
    Ok(Transport::Tcp(channel))
}

fn dial_relay_persistent(shared: &Shared, peer: &Peer) -> Result<Transport, SyncError> {
    let config = lock(&shared.relay).clone();
    if !config.enabled || !lock(&shared.relay_peers).contains(&peer.device_id) {
        return Err(SyncError::Io(std::io::Error::other("relay unavailable")));
    }
    let stream =
        crate::relay::client::dial(&config, &shared.identity.device_id(), &peer.device_id)?;
    let channel = connect_mode(
        stream,
        &shared.identity,
        |key| device_id_of(key) == peer.device_id,
        Opening::Persistent,
    )?;
    Ok(Transport::Relay(Box::new(channel)))
}

fn send_metadata(shared: &Shared, conn: &mut ActiveConn) -> Result<(), SyncError> {
    let hello = super::metadata::local_hello(shared)?;
    conn.channel.send(&tagged(FRAME_METADATA, &hello))?;
    let ack = conn.channel.receive_limited(32)?;
    if ack == NOT_PAIRED {
        return Err(SyncError::NotPaired);
    }
    if ack.as_slice() != [FRAME_ACK] {
        return Err(SyncError::Protocol("bad metadata ack".into()));
    }
    Ok(())
}

fn send_phrases(shared: &Shared, conn: &mut ActiveConn) -> Result<(), SyncError> {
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
    for id in &they_want {
        let body = match selected.record(id)? {
            Some(record) => encode_record(&record)?,
            None => Vec::new(),
        };
        conn.channel.send(&tagged(FRAME_RECORD, &body))?;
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
        .filter(|s| !s.forgotten)
        .map(|s| (s.id, (s.at, s.deleted)))
        .collect();
    Ok(())
}

fn push_incremental(shared: &Shared, conn: &mut ActiveConn) -> Result<(), SyncError> {
    let mut replica = shared.replica.clone();
    let filtered = BoundedReplica(&mut replica);
    let selected: &dyn Replica = if conn.channel.is_relay() {
        &filtered
    } else {
        filtered.0
    };
    let stamps = selected.stamps()?;
    let pending: Vec<Stamp> = stamps
        .into_iter()
        .filter(|s| !s.forgotten)
        .filter(|s| {
            conn.pushed
                .get(&s.id)
                .is_none_or(|&(at, deleted)| s.at > at || (s.at == at && s.deleted != deleted))
        })
        .collect();
    for stamp in pending {
        let Some(record) = selected.record(&stamp.id)? else {
            continue;
        };
        let encoded = encode_record(&record)?;
        conn.channel.send(&tagged(FRAME_RECORD, &encoded))?;
        let ack = conn.channel.receive_limited(32)?;
        if ack == NOT_PAIRED {
            return Err(SyncError::NotPaired);
        }
        if ack.as_slice() != [FRAME_ACK] {
            return Err(SyncError::Protocol("bad record ack".into()));
        }
        conn.pushed.insert(stamp.id, (stamp.at, stamp.deleted));
    }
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

fn push_voice_text_frame(conn: &mut ActiveConn, text: &str) -> Result<bool, SyncError> {
    if text.is_empty() || text.len() > MAX_VOICE_TEXT_BYTES {
        return Ok(false);
    }
    conn.channel
        .send(&tagged(FRAME_VOICE_TEXT, text.as_bytes()))?;
    let ack = conn.channel.receive_limited(8)?;
    if ack.len() != 2 || ack[0] != FRAME_VOICE_ACK {
        return Err(SyncError::Protocol("bad voice ack".into()));
    }
    Ok(ack[1] == 1)
}

fn handle_not_paired(shared: &Shared, peer: &Peer) {
    tracing::info!(peer = %peer.name, "peer unpaired this device, forgetting it");
    if let Err(error) = lock(&shared.book).remove(&peer.device_id) {
        tracing::warn!(%error, "cannot forget peer");
    }
    shared.emit(SyncEvent::NearbyChanged);
}

fn try_connect_persistent(shared: &Shared, peer: &Peer) -> Result<ActiveConn, (SyncError, bool)> {
    let lan = lan_address(shared, peer);
    let mut lan_handshake_rejected = false;
    let channel = if let Some(addr) = lan {
        match dial_lan_persistent(shared, peer, addr) {
            Ok(ch) => Some(ch),
            Err(SyncError::NotPaired) => return Err((SyncError::NotPaired, false)),
            Err(err) => {
                // 只有明确收到协议/握手错误才视为旧协议拒连；网络 EOF / ConnectionReset 等断线一律继续走中转与快重连
                if matches!(err, SyncError::Protocol(_) | SyncError::Handshake) {
                    lan_handshake_rejected = true;
                }
                None
            }
        }
    } else {
        None
    };

    let channel = match channel {
        Some(ch) => ch,
        None if !lan_handshake_rejected => match dial_relay_persistent(shared, peer) {
            Ok(ch) => ch,
            Err(SyncError::NotPaired) => return Err((SyncError::NotPaired, false)),
            Err(err) => {
                let relay_rejected = matches!(err, SyncError::Protocol(_) | SyncError::Handshake);
                return Err((err, relay_rejected));
            }
        },
        None => return Err((SyncError::Handshake, true)),
    };

    let relay = channel.is_relay();
    let mut conn = ActiveConn {
        channel,
        pushed: HashMap::new(),
        supports_pull: false,
        last_remote_newest: None,
    };
    let t0 = Instant::now();
    if let Err(err) = send_metadata(shared, &mut conn) {
        let rejected = matches!(err, SyncError::Protocol(_) | SyncError::Handshake);
        return Err((err, rejected));
    }
    let rtt = (t0.elapsed().as_millis() as u32).clamp(1, 9999);
    if let Err(err) = send_full_sync(shared, &mut conn) {
        return Err((err, false));
    }
    // 探测对端是否支持 FRAME_PULL_REQ（旧版仅返回 1 字节 FRAME_PONG，不发送新帧以免断连）
    if conn.channel.send(&[FRAME_PING]).is_ok()
        && let Ok(pong) = conn.channel.receive_limited(16)
        && pong.first().copied() == Some(FRAME_PONG)
        && pong.len() >= 9
    {
        conn.supports_pull = true;
        let remote_newest = i64::from_le_bytes(pong[1..9].try_into().unwrap());
        if remote_newest > i64::MIN {
            conn.last_remote_newest = Some(remote_newest);
            let _ = pull_missing_from_peer(shared, peer, &mut conn);
        }
    }
    let _ = send_phrases(shared, &mut conn);
    lock(&shared.routes).insert(peer.device_id.clone(), relay);
    shared.record_link(&peer.device_id, true);
    shared.record_metrics(&peer.device_id, Some(rtt), true);
    Ok(conn)
}

/// 主动向对端拉取本地缺失的最新剪贴板记录，实现长连接双向实时同步。
fn pull_missing_from_peer(
    shared: &Shared,
    peer: &Peer,
    conn: &mut ActiveConn,
) -> Result<usize, SyncError> {
    let mut replica = shared.replica.clone();
    let local_stamps = replica.stamps()?;
    conn.channel
        .send(&tagged(FRAME_PULL_REQ, &serde_json::to_vec(&local_stamps)?))?;
    let first = conn.channel.receive_limited(1 << 20)?;
    if first.first().copied() != Some(FRAME_FULL_SYNC_WANT) {
        // 兼容旧版不认 FRAME_PULL_REQ 的对端，静默跳过
        return Ok(0);
    }
    let want: Vec<String> = serde_json::from_slice(&first[1..])?;
    if want.is_empty() {
        return Ok(0);
    }
    let mut watcher = Watcher::new(shared, peer.name.clone());
    watcher.observe(Progress::Receiving);
    let relay = conn.channel.is_relay();
    let mut filtered = BoundedReplica(&mut replica);
    let selected: &mut dyn Replica = if relay { &mut filtered } else { filtered.0 };
    let mut newest_item: Option<(i64, ReceivedItem)> = None;
    let res: Result<usize, SyncError> = (|| {
        let mut applied = 0;
        for id in &want {
            let msg = conn.channel.receive()?;
            if msg.first().copied() != Some(FRAME_RECORD) {
                return Err(SyncError::Protocol("bad pull record".into()));
            }
            if msg.len() == 1 {
                continue;
            }
            let record = decode_record(msg[1..].to_vec())?;
            if &record.stamp.id != id || !record.is_consistent() {
                return Err(SyncError::Protocol("pull record does not match".into()));
            }
            let is_new = selected.record(&record.stamp.id).ok().flatten().is_none();
            let candidate =
                (is_new && !record.stamp.deleted && !record.stamp.forgotten).then(|| {
                    (
                        record.stamp.at,
                        ReceivedItem {
                            id: record.stamp.id.clone(),
                            kind: record.kind,
                        },
                    )
                });
            selected.apply(record)?;
            if let Some((at, item)) = candidate
                && newest_item
                    .as_ref()
                    .is_none_or(|(prev_at, _)| at > *prev_at)
            {
                newest_item = Some((at, item));
            }
            applied += 1;
        }
        Ok(applied)
    })();
    watcher.finish_with_item(&res, newest_item.map(|(_, item)| item));
    res
}

fn run_peer_session(shared: Arc<Shared>, device_id: String, rx: Receiver<PeerCmd>) {
    let mut conn: Option<ActiveConn> = None;
    let mut legacy_until: Option<Instant> = None;
    let mut backoff_idx: usize = 0;

    while !shared.stop.load(Ordering::Relaxed) {
        let Some(peer) = find_peer(&shared, &device_id) else {
            break;
        };
        let in_legacy = legacy_until.is_some_and(|until| Instant::now() < until);

        if conn.is_none() && !in_legacy {
            match try_connect_persistent(&shared, &peer) {
                Ok(active) => {
                    conn = Some(active);
                    backoff_idx = 0;
                }
                Err((SyncError::NotPaired, _)) => {
                    handle_not_paired(&shared, &peer);
                    break;
                }
                Err((_err, rejected)) => {
                    if rejected {
                        legacy_until = Some(Instant::now() + LEGACY_COOLDOWN);
                        legacy_sync_peer(&shared, &peer);
                        backoff_idx = 0;
                    } else {
                        shared.record_link(&device_id, false);
                        // 若未配置中转或中转也失败，顺手尝试一轮旧版短连接同步，但不阻断后续长连接快速重连
                        if !lock(&shared.relay).enabled {
                            legacy_sync_peer(&shared, &peer);
                        }
                        let wait = Duration::from_millis(
                            BACKOFF_MS[backoff_idx.min(BACKOFF_MS.len() - 1)],
                        );
                        backoff_idx = (backoff_idx + 1).min(BACKOFF_MS.len() - 1);
                        match rx.recv_timeout(wait) {
                            Ok(PeerCmd::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                            Ok(
                                PeerCmd::PushPrivate { reply, .. }
                                | PeerCmd::PushVoiceText { reply, .. },
                            ) => {
                                // 未建立长连接，通知调用方走快速直连/回退路径
                                let _ = reply.send(false);
                            }
                            Ok(
                                PeerCmd::PushClipboard
                                | PeerCmd::PushPhrases
                                | PeerCmd::AddressUpdated
                                | PeerCmd::ForceResync,
                            )
                            | Err(RecvTimeoutError::Timeout) => {}
                        }
                        continue;
                    }
                }
            }
        }

        let cmd = match rx.recv_timeout(HEARTBEAT_INTERVAL) {
            Ok(cmd) => Some(cmd),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };

        if matches!(cmd, Some(PeerCmd::Stop)) {
            break;
        }

        if let Some(PeerCmd::PushPrivate {
            generation,
            secret,
            expires,
            reply,
        }) = cmd
        {
            if generation < shared.private_generation.load(Ordering::SeqCst)
                || now_millis() >= expires
            {
                let _ = reply.send(false);
                continue;
            }
            if let Some(active) = conn.as_mut() {
                match push_private_frame(active, &secret, expires) {
                    Ok(accepted) => {
                        let _ = reply.send(accepted);
                    }
                    Err(_) => {
                        conn = None;
                        let _ = reply.send(false);
                    }
                }
            } else {
                let _ = reply.send(false);
            }
            continue;
        }

        if let Some(PeerCmd::PushVoiceText { text, reply }) = cmd {
            if let Some(active) = conn.as_mut()
                && active.supports_pull
            {
                match push_voice_text_frame(active, &text) {
                    Ok(accepted) => {
                        let _ = reply.send(accepted);
                    }
                    Err(_) => {
                        conn = None;
                        let _ = reply.send(false);
                    }
                }
            } else {
                let _ = reply.send(false);
            }
            continue;
        }

        // 合并连续的 PushClipboard，减少重复扫描
        let mut need_clip = matches!(cmd, Some(PeerCmd::PushClipboard));
        let mut need_phrases = matches!(cmd, Some(PeerCmd::PushPhrases));
        let mut need_resync = matches!(cmd, Some(PeerCmd::ForceResync));
        let mut addr_updated = matches!(cmd, Some(PeerCmd::AddressUpdated));
        while let Ok(extra) = rx.try_recv() {
            match extra {
                PeerCmd::Stop => return,
                PeerCmd::PushClipboard => need_clip = true,
                PeerCmd::PushPhrases => need_phrases = true,
                PeerCmd::ForceResync => need_resync = true,
                PeerCmd::AddressUpdated => addr_updated = true,
                PeerCmd::PushPrivate {
                    generation,
                    secret,
                    expires,
                    reply,
                } => {
                    if generation >= shared.private_generation.load(Ordering::SeqCst)
                        && now_millis() < expires
                        && let Some(active) = conn.as_mut()
                        && let Ok(accepted) = push_private_frame(active, &secret, expires)
                    {
                        let _ = reply.send(accepted);
                    } else {
                        let _ = reply.send(false);
                    }
                }
                PeerCmd::PushVoiceText { text, reply } => {
                    if let Some(active) = conn.as_mut()
                        && active.supports_pull
                        && let Ok(accepted) = push_voice_text_frame(active, &text)
                    {
                        let _ = reply.send(accepted);
                    } else {
                        let _ = reply.send(false);
                    }
                }
            }
        }

        if legacy_until.is_some_and(|until| Instant::now() < until) {
            if need_clip || need_phrases || need_resync || addr_updated {
                legacy_sync_peer(&shared, &peer);
            }
            continue;
        }

        // 中转时如检测到新 LAN 地址或心跳空闲，尝试切回更快的 LAN 长连接
        if (addr_updated || cmd.is_none())
            && conn.as_ref().is_some_and(|c| c.channel.is_relay())
            && let Some(addr) = lan_address(&shared, &peer)
            && let Ok(lan_ch) = dial_lan_persistent(&shared, &peer, addr)
        {
            let mut switched = ActiveConn {
                channel: lan_ch,
                pushed: HashMap::new(),
                supports_pull: false,
                last_remote_newest: None,
            };
            if send_metadata(&shared, &mut switched).is_ok()
                && send_full_sync(&shared, &mut switched).is_ok()
            {
                let _ = send_phrases(&shared, &mut switched);
                lock(&shared.routes).insert(peer.device_id.clone(), false);
                shared.record_link(&peer.device_id, true);
                conn = Some(switched);
            }
        }

        if let Some(active) = conn.as_mut() {
            let mut measured_rtt = None;
            let result = (|| -> Result<(), SyncError> {
                if need_resync {
                    send_full_sync(&shared, active)?;
                    if active.supports_pull {
                        let _ = pull_missing_from_peer(&shared, &peer, active);
                    }
                } else if need_clip {
                    let t0 = Instant::now();
                    push_incremental(&shared, active)?;
                    measured_rtt = Some((t0.elapsed().as_millis() as u32).clamp(1, 9999));
                }
                if need_phrases {
                    send_phrases(&shared, active)?;
                }
                if cmd.is_none() {
                    let t0 = Instant::now();
                    active.channel.send(&[FRAME_PING])?;
                    let pong = active.channel.receive_limited(16)?;
                    if pong.first().copied() != Some(FRAME_PONG) {
                        return Err(SyncError::Protocol("bad pong".into()));
                    }
                    measured_rtt = Some((t0.elapsed().as_millis() as u32).clamp(1, 9999));
                    if pong.len() >= 9 {
                        active.supports_pull = true;
                        let remote_newest = i64::from_le_bytes(pong[1..9].try_into().unwrap());
                        let local_newest = newest_at(&shared.replica);
                        if remote_newest > i64::MIN
                            && (remote_newest > local_newest
                                || active.last_remote_newest != Some(remote_newest))
                        {
                            active.last_remote_newest = Some(remote_newest);
                            let _ = pull_missing_from_peer(&shared, &peer, active);
                        }
                    }
                }
                Ok(())
            })();
            if let Err(err) = result {
                if matches!(err, SyncError::NotPaired) {
                    handle_not_paired(&shared, &peer);
                    break;
                }
                tracing::debug!(peer = %peer.name, %err, "persistent session lost, reconnecting");
                conn = None;
                // 如果推剪贴板时刚好旧连接断开，立刻重连一次补发；重连失败才清延迟指标，避免数字闪烁
                if (need_clip || need_resync || need_phrases)
                    && let Ok(mut reconnected) = try_connect_persistent(&shared, &peer)
                {
                    if need_clip {
                        let _ = push_incremental(&shared, &mut reconnected);
                    }
                    if need_phrases {
                        let _ = send_phrases(&shared, &mut reconnected);
                    }
                    conn = Some(reconnected);
                } else {
                    shared.record_metrics(&peer.device_id, None, false);
                }
            } else {
                shared.record_link(&peer.device_id, true);
                if let Some(rtt) = measured_rtt {
                    shared.record_metrics(&peer.device_id, Some(rtt), true);
                }
            }
        }
    }
}

/// 接收端处理常驻加密长连接。
pub(super) fn respond<S: Read + Write>(
    stream: S,
    address: Option<SocketAddr>,
    shared: &Shared,
) -> Result<(), SyncError> {
    let mut channel = accept(stream, &shared.identity, |key| {
        lock(&shared.book).contains(key)
    })?;
    let remote_key = *channel.remote();
    let device_id = device_id_of(&remote_key);
    let peer = peer_name(shared, &device_id);
    if let Some(addr) = address {
        remember_new_ip(shared, &device_id, addr);
    }
    lock(&shared.routes).insert(device_id.clone(), address.is_none());
    shared.record_link(&device_id, true);
    shared.record_metrics(&device_id, None, true);

    let mut replica = shared.replica.clone();
    while !shared.stop.load(Ordering::Relaxed) {
        let mut watcher = Watcher::new(shared, peer.clone());
        let frame = match channel.receive_with(&mut |received, total| {
            watcher.observe(Progress::Bytes { received, total });
        }) {
            Ok(frame) => frame,
            Err(_) => break,
        };
        if frame.is_empty() {
            break;
        }
        let tag = frame[0];
        let body = &frame[1..];
        match tag {
            FRAME_PING => {
                if !lock(&shared.book).contains(&remote_key) {
                    let _ = channel.send(NOT_PAIRED);
                    return Err(SyncError::NotPaired);
                }
                let mut pong = Vec::with_capacity(9);
                pong.push(FRAME_PONG);
                pong.extend_from_slice(&newest_at(&replica).to_le_bytes());
                channel.send(&pong)?;
            }
            FRAME_METADATA => {
                super::metadata::apply_remote_hello(&remote_key, body, shared)?;
                channel.send(&[FRAME_ACK])?;
            }
            FRAME_PHRASES_DIGEST => {
                if body.len() != 33 || body[0] > 1 {
                    return Err(SyncError::Handshake);
                }
                let local_enabled = lock(&shared.phrases).is_some();
                let want = local_enabled
                    && body[0] == 1
                    && super::phrases::wants_digest(shared, &device_id, &body[1..]);
                channel.send(&[FRAME_PHRASES_WANT, u8::from(want)])?;
                if want {
                    let data = channel.receive_limited(super::phrases::MAX_BYTES + 1)?;
                    if data.first().copied() != Some(FRAME_PHRASES_DATA) {
                        return Err(SyncError::Handshake);
                    }
                    super::phrases::apply_remote_phrases(
                        shared,
                        &remote_key,
                        &body[1..],
                        &data[1..],
                    )?;
                    channel.send(&[FRAME_ACK])?;
                }
            }
            FRAME_PRIVATE => {
                let accepted = handle_private_frame(shared, &remote_key, body);
                channel.send(&[FRAME_PRIVATE_ACK, u8::from(accepted)])?;
            }
            FRAME_VOICE_TEXT => {
                if !lock(&shared.book).contains(&remote_key) {
                    let _ = channel.send(NOT_PAIRED);
                    return Err(SyncError::NotPaired);
                }
                let accepted = if !body.is_empty()
                    && body.len() <= MAX_VOICE_TEXT_BYTES
                    && let Ok(text) = std::str::from_utf8(body)
                    && !text.trim().is_empty()
                {
                    shared.emit(SyncEvent::VoiceTextReceived {
                        peer: peer.clone(),
                        text: text.to_owned(),
                    });
                    true
                } else {
                    false
                };
                channel.send(&[FRAME_VOICE_ACK, u8::from(accepted)])?;
                shared.record_link(&device_id, true);
            }
            FRAME_FULL_SYNC_REQ => {
                if !lock(&shared.book).contains(&remote_key) {
                    let _ = channel.send(NOT_PAIRED);
                    return Err(SyncError::NotPaired);
                }
                let remote_stamps: Vec<Stamp> = serde_json::from_slice(body)?;
                let local_stamps = replica.stamps()?;
                let want = wanted(&local_stamps, &remote_stamps);
                channel.send(&tagged(FRAME_FULL_SYNC_WANT, &serde_json::to_vec(&want)?))?;
                if !want.is_empty() {
                    let mut sync_watcher = Watcher::new(shared, peer.clone());
                    sync_watcher.observe(Progress::Receiving);
                    let mut filtered = BoundedReplica(&mut replica);
                    let selected: &mut dyn Replica = if address.is_none() {
                        &mut filtered
                    } else {
                        filtered.0
                    };
                    let mut newest_item: Option<(i64, ReceivedItem)> = None;
                    let res: Result<usize, SyncError> = (|| {
                        let mut applied = 0;
                        for id in &want {
                            let msg = channel.receive_with(&mut |received, total| {
                                sync_watcher.observe(Progress::Bytes { received, total });
                            })?;
                            if msg.first().copied() != Some(FRAME_RECORD) {
                                return Err(SyncError::Protocol("bad full sync record".into()));
                            }
                            if msg.len() == 1 {
                                continue;
                            }
                            let record = decode_record(msg[1..].to_vec())?;
                            let announced = remote_stamps.iter().any(|s| &s.id == id);
                            if &record.stamp.id != id || !announced || !record.is_consistent() {
                                return Err(SyncError::Protocol("record does not match".into()));
                            }
                            let is_new = selected.record(&record.stamp.id).ok().flatten().is_none();
                            let candidate = (is_new
                                && !record.stamp.deleted
                                && !record.stamp.forgotten)
                                .then(|| {
                                    (
                                        record.stamp.at,
                                        ReceivedItem {
                                            id: record.stamp.id.clone(),
                                            kind: record.kind,
                                        },
                                    )
                                });
                            selected.apply(record)?;
                            if let Some((at, item)) = candidate
                                && newest_item
                                    .as_ref()
                                    .is_none_or(|(prev_at, _)| at > *prev_at)
                            {
                                newest_item = Some((at, item));
                            }
                            applied += 1;
                        }
                        Ok(applied)
                    })();
                    sync_watcher.finish_with_item(&res, newest_item.map(|(_, item)| item));
                    res?;
                    channel.send(&[FRAME_ACK])?;
                }
                shared.record_link(&device_id, true);
            }
            FRAME_PULL_REQ => {
                if !lock(&shared.book).contains(&remote_key) {
                    let _ = channel.send(NOT_PAIRED);
                    return Err(SyncError::NotPaired);
                }
                let remote_stamps: Vec<Stamp> = serde_json::from_slice(body)?;
                let relay = address.is_none();
                let filtered = BoundedReplica(&mut replica);
                let selected: &dyn Replica = if relay { &filtered } else { filtered.0 };
                let local_stamps = selected.stamps()?;
                let give = wanted(&remote_stamps, &local_stamps);
                channel.send(&tagged(FRAME_FULL_SYNC_WANT, &serde_json::to_vec(&give)?))?;
                for id in &give {
                    if let Ok(Some(record)) = selected.record(id) {
                        channel.send(&tagged(FRAME_RECORD, &encode_record(&record)?))?;
                    } else {
                        channel.send(&[FRAME_RECORD])?;
                    }
                }
                shared.record_link(&device_id, true);
            }
            FRAME_RECORD => {
                if !lock(&shared.book).contains(&remote_key) {
                    let _ = channel.send(NOT_PAIRED);
                    return Err(SyncError::NotPaired);
                }
                watcher.observe(Progress::Receiving);
                let mut filtered = BoundedReplica(&mut replica);
                let selected: &mut dyn Replica = if address.is_none() {
                    &mut filtered
                } else {
                    filtered.0
                };
                let mut newest_item: Option<ReceivedItem> = None;
                let res = (|| -> Result<usize, SyncError> {
                    if body.is_empty() {
                        return Ok(0);
                    }
                    let record = decode_record(body.to_vec())?;
                    if !record.is_consistent() {
                        return Err(SyncError::Protocol("inconsistent record".into()));
                    }
                    let is_new = selected.record(&record.stamp.id).ok().flatten().is_none();
                    if is_new && !record.stamp.deleted && !record.stamp.forgotten {
                        newest_item = Some(ReceivedItem {
                            id: record.stamp.id.clone(),
                            kind: record.kind,
                        });
                    }
                    selected.apply(record)?;
                    Ok(1)
                })();
                watcher.finish_with_item(&res, newest_item);
                res?;
                channel.send(&[FRAME_ACK])?;
                shared.record_link(&device_id, true);
            }
            _ => return Err(SyncError::Protocol("unknown persistent frame".into())),
        }
    }
    Ok(())
}

fn handle_private_frame(shared: &Shared, remote_key: &[u8; 32], body: &[u8]) -> bool {
    if !shared.private_receiver.load(Ordering::SeqCst) {
        return false;
    }
    let bytes = Zeroizing::new(body.to_vec());
    if bytes.len() > MAX_SECRET_BYTES + 8 {
        return false;
    }
    let Some((header, text)) = bytes.split_at_checked(8) else {
        return false;
    };
    let Ok(header) = header.try_into() else {
        return false;
    };
    let expires = i64::from_be_bytes(header);
    let remaining = expires.saturating_sub(now_millis());
    if remaining <= 0 {
        return false;
    }
    let Ok(text) = std::str::from_utf8(text) else {
        return false;
    };
    let Some(secret) = Secret::new(text.to_owned()) else {
        return false;
    };
    let _permission = lock(&shared.private_gate);
    let book = lock(&shared.book);
    if !shared.private_receiver.load(Ordering::SeqCst)
        || !book.contains(remote_key)
        || !shared
            .private_vault
            .store(secret, Duration::from_millis(remaining as u64))
    {
        return false;
    }
    drop(book);
    shared.emit(SyncEvent::PrivateReceived);
    true
}
