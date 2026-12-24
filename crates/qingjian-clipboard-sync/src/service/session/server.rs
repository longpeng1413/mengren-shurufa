//! 接收端处理常驻加密长连接：每条记录直接流式收进最终缓冲，短语、私密和语音帧原样兼容。

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::atomic::Ordering;

use zeroize::Zeroizing;

use super::super::event::SyncEvent;
use super::super::received_item::ReceivedItem;
use super::super::round::{Watcher, peer_name, remember_new_ip};
use super::super::state::{Shared, now_millis};
use super::super::{device_id_of, lock};
use super::{
    FRAME_ACK, FRAME_FLICK_SYMBOLS_ACK, FRAME_FLICK_SYMBOLS_SYNC, FRAME_FULL_SYNC_REQ,
    FRAME_FULL_SYNC_WANT, FRAME_METADATA, FRAME_PHRASES_DATA, FRAME_PHRASES_DIGEST,
    FRAME_PHRASES_V2_DATA, FRAME_PHRASES_V2_DIGEST, FRAME_PHRASES_V2_WANT, FRAME_PHRASES_WANT,
    FRAME_PING, FRAME_PONG, FRAME_PRIVATE, FRAME_PRIVATE_ACK, FRAME_PULL_REQ, FRAME_RECORD,
    FRAME_VOICE_ACK, FRAME_VOICE_ASR_REQ, FRAME_VOICE_ASR_RESP, FRAME_VOICE_TEXT,
    MAX_VOICE_TEXT_BYTES, PeerCmd, secret_id_of, stamps_digest, tagged,
};
use crate::channel::{NOT_PAIRED, accept};
use crate::error::SyncError;
use crate::private::{MAX_SECRET_BYTES, Secret};
use crate::record::{Stamp, clamp_future_time};
use crate::relay::BoundedReplica;
use crate::sync::wire::{ReceivedFrame, receive_frame, send_record};
use crate::sync::{Progress, Replica, wanted};

/// 接收端处理常驻加密长连接。
pub(crate) fn respond<S: Read + Write>(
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
    let relay = address.is_none();
    lock(&shared.routes).insert(device_id.clone(), relay);
    shared.record_link(&device_id, true);
    shared.record_metrics(&device_id, None, true);

    let mut remote_caps: u32 = 0;
    let mut replica = shared.replica.clone();
    while !shared.stop.load(Ordering::Relaxed) {
        let mut watcher = Watcher::new(shared, peer.clone());
        let incoming = match receive_frame(&mut channel, FRAME_RECORD, &mut |received, total| {
            watcher.observe(Progress::Bytes { received, total });
        }) {
            Ok(incoming) => incoming,
            Err(_) => break,
        };
        let frame = match incoming {
            ReceivedFrame::Record(record) => {
                handle_record(
                    shared,
                    &remote_key,
                    relay,
                    &mut replica,
                    record,
                    &mut channel,
                    &mut watcher,
                )?;
                continue;
            }
            ReceivedFrame::Frame(frame) => frame,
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
                let stamps = replica.stamps().unwrap_or_default();
                let newest = stamps
                    .iter()
                    .filter(|stamp| !stamp.deleted && !stamp.forgotten)
                    .map(|stamp| stamp.at)
                    .max()
                    .unwrap_or(i64::MIN);
                let digest = stamps_digest(&stamps);
                let mut pong = Vec::with_capacity(16);
                pong.push(FRAME_PONG);
                pong.extend_from_slice(&newest.to_le_bytes());
                pong.extend_from_slice(&digest);
                channel.send(&pong)?;
            }
            FRAME_METADATA => {
                let prev_caps = lock(&shared.peer_caps)
                    .get(&device_id)
                    .copied()
                    .unwrap_or(0);
                remote_caps =
                    super::super::metadata::apply_remote_hello(&remote_key, body, shared)?;
                let voice_caps = super::super::metadata::CAP_VOICE_ASR
                    | super::super::metadata::CAP_VOICE_ASR_DPCM_DEFLATE;
                let reply_caps = super::super::metadata::CAP_PHRASES_V2
                    | super::super::metadata::CAP_FLICK_SYMBOLS
                    | voice_caps;
                if remote_caps & reply_caps != 0 {
                    let hello = super::super::metadata::local_hello(shared)?;
                    channel.send(&tagged(FRAME_METADATA, &hello))?;
                }
                channel.send(&[FRAME_ACK])?;
                if (prev_caps & voice_caps) != (remote_caps & voice_caps) {
                    shared
                        .sessions
                        .try_send(&device_id, PeerCmd::RefreshMetadata);
                }
            }
            FRAME_PHRASES_DIGEST => {
                if body.len() != 33 || body[0] > 1 {
                    return Err(SyncError::Handshake);
                }
                let local_enabled = lock(&shared.phrases).is_some();
                let want = local_enabled
                    && body[0] == 1
                    && super::super::phrases::wants_digest(shared, &device_id, &body[1..]);
                channel.send(&[FRAME_PHRASES_WANT, u8::from(want)])?;
                if want {
                    let data = channel.receive_limited(super::super::phrases::MAX_BYTES + 1)?;
                    if data.first().copied() != Some(FRAME_PHRASES_DATA) {
                        return Err(SyncError::Handshake);
                    }
                    super::super::phrases::apply_remote_phrases(
                        shared,
                        &remote_key,
                        &body[1..],
                        &data[1..],
                    )?;
                    channel.send(&[FRAME_ACK])?;
                }
            }
            FRAME_PHRASES_V2_DIGEST => {
                if remote_caps & super::super::metadata::CAP_PHRASES_V2 == 0
                    || body.len() != 33
                    || body[0] > 1
                {
                    return Err(SyncError::Handshake);
                }
                let local_enabled = lock(&shared.phrases).is_some();
                let want = local_enabled
                    && body[0] == 1
                    && super::super::phrases::wants_digest(shared, &device_id, &body[1..]);
                channel.send(&[FRAME_PHRASES_V2_WANT, u8::from(want)])?;
                if want {
                    let data = channel.receive_limited(super::super::phrases::MAX_BYTES + 1)?;
                    if data.first().copied() != Some(FRAME_PHRASES_V2_DATA) {
                        return Err(SyncError::Handshake);
                    }
                    super::super::phrases::apply_remote_phrases_v2(
                        shared,
                        &remote_key,
                        &body[1..],
                        &data[1..],
                    )?;
                    channel.send(&[FRAME_ACK])?;
                }
            }
            FRAME_FLICK_SYMBOLS_SYNC => {
                if remote_caps & super::super::metadata::CAP_FLICK_SYMBOLS == 0 {
                    return Err(SyncError::Handshake);
                }
                let remote = super::super::flick_symbols::decode_remote(body, now_millis())?;
                let (reply, updated_snapshot) = {
                    let book = lock(&shared.book);
                    if !book.contains(&remote_key) {
                        drop(book);
                        let _ = channel.send(NOT_PAIRED);
                        return Err(SyncError::NotPaired);
                    }
                    let mut state = lock(&shared.flick_symbols);
                    if remote.updated_at_ms > state.snapshot.updated_at_ms {
                        let _ = super::super::flick_symbols::save_snapshot(
                            state.directory.as_deref(),
                            &remote,
                        )?;
                        state.snapshot = remote.clone();
                        (vec![FRAME_FLICK_SYMBOLS_ACK], Some(remote))
                    } else if state.snapshot.updated_at_ms > remote.updated_at_ms {
                        let local_bytes = state.snapshot.encode_canonical()?;
                        (tagged(FRAME_FLICK_SYMBOLS_ACK, &local_bytes), None)
                    } else {
                        (vec![FRAME_FLICK_SYMBOLS_ACK], None)
                    }
                };
                channel.send(&reply)?;
                shared.record_link(&device_id, true);
                if let Some(snapshot) = updated_snapshot {
                    shared.emit(SyncEvent::FlickSymbolsReceived { snapshot });
                    shared
                        .sessions
                        .broadcast_except(&device_id, || PeerCmd::PushFlickSymbols);
                }
            }
            FRAME_PRIVATE => {
                let accepted = handle_private_frame(shared, &remote_key, &device_id, body);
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
                    if shared.record_voice_if_fresh(&device_id, text) {
                        shared.emit(SyncEvent::VoiceTextReceived {
                            peer: peer.clone(),
                            text: text.to_owned(),
                        });
                    } else {
                        tracing::info!(
                            peer = %peer,
                            chars = text.chars().count(),
                            "skipped duplicate remote voice text within dedup window"
                        );
                    }
                    true
                } else {
                    false
                };
                channel.send(&[FRAME_VOICE_ACK, u8::from(accepted)])?;
                shared.record_link(&device_id, true);
            }
            FRAME_VOICE_ASR_REQ => {
                if !lock(&shared.book).contains(&remote_key) {
                    let _ = channel.send(NOT_PAIRED);
                    return Err(SyncError::NotPaired);
                }
                let resp = match super::super::voice_asr::decode_request_body(body) {
                    Err(err) => super::super::voice_asr::VoiceAsrResponse::error(err.describe()),
                    Ok(mut req) => {
                        req.meta.route = if relay {
                            super::super::voice_bench::VoiceRouteKind::Relay
                        } else {
                            super::super::voice_bench::VoiceRouteKind::Lan
                        };
                        let handler = lock(&shared.voice_asr_handler).clone();
                        match handler {
                            Some(handler) => handler(req),
                            None => super::super::voice_asr::VoiceAsrResponse::error(
                                "对方设备未开启电脑语音服务",
                            ),
                        }
                    }
                };
                let payload = serde_json::to_vec(&resp)?;
                channel.send(&tagged(FRAME_VOICE_ASR_RESP, &payload))?;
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
                    let selected: &mut dyn Replica = if relay { &mut filtered } else { filtered.0 };
                    let mut newest_item: Option<(i64, ReceivedItem)> = None;
                    let res: Result<usize, SyncError> = (|| {
                        let mut applied = 0;
                        for id in &want {
                            let incoming = receive_frame(
                                &mut channel,
                                FRAME_RECORD,
                                &mut |received, total| {
                                    sync_watcher.observe(Progress::Bytes { received, total });
                                },
                            )?;
                            let mut record = match incoming {
                                ReceivedFrame::Record(record) => record,
                                ReceivedFrame::Frame(frame) => {
                                    if frame.first().copied() == Some(FRAME_RECORD) {
                                        continue;
                                    }
                                    if frame.as_slice() == NOT_PAIRED {
                                        return Err(SyncError::NotPaired);
                                    }
                                    return Err(SyncError::Protocol("bad full sync record".into()));
                                }
                            };
                            let announced = remote_stamps.iter().any(|stamp| &stamp.id == id);
                            if &record.stamp.id != id || !announced || !record.is_consistent() {
                                return Err(SyncError::Protocol("record does not match".into()));
                            }
                            record.stamp.at = clamp_future_time(record.stamp.at, now_millis());
                            let is_new = !selected.contains(&record.stamp.id)?;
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
                    let applied = res?;
                    channel.send(&[FRAME_ACK])?;
                    if applied > 0 {
                        shared
                            .sessions
                            .broadcast_except(&device_id, || PeerCmd::PushClipboard);
                    }
                }
                shared.record_link(&device_id, true);
            }
            FRAME_PULL_REQ => {
                if !lock(&shared.book).contains(&remote_key) {
                    let _ = channel.send(NOT_PAIRED);
                    return Err(SyncError::NotPaired);
                }
                let remote_stamps: Vec<Stamp> = serde_json::from_slice(body)?;
                let filtered = BoundedReplica(&mut replica);
                let selected: &dyn Replica = if relay { &filtered } else { filtered.0 };
                let local_stamps = selected.stamps()?;
                let give = wanted(&remote_stamps, &local_stamps);
                channel.send(&tagged(FRAME_FULL_SYNC_WANT, &serde_json::to_vec(&give)?))?;
                for id in &give {
                    if let Ok(Some(record)) = selected.record(id) {
                        send_record(&mut channel, FRAME_RECORD, &record)?;
                    } else {
                        channel.send(&[FRAME_RECORD])?;
                    }
                }
                shared.record_link(&device_id, true);
            }
            FRAME_RECORD => {
                if body.is_empty() {
                    channel.send(&[FRAME_ACK])?;
                    shared.record_link(&device_id, true);
                }
            }
            _ => return Err(SyncError::Protocol("unknown persistent frame".into())),
        }
    }
    Ok(())
}

fn handle_record<S: Read + Write>(
    shared: &Shared,
    remote_key: &[u8; 32],
    relay: bool,
    replica: &mut dyn Replica,
    mut record: crate::Record,
    channel: &mut crate::channel::SecureChannel<S>,
    watcher: &mut Watcher<'_>,
) -> Result<(), SyncError> {
    if !lock(&shared.book).contains(remote_key) {
        let _ = channel.send(NOT_PAIRED);
        return Err(SyncError::NotPaired);
    }
    watcher.observe(Progress::Receiving);
    let device_id = device_id_of(remote_key);
    let mut filtered = BoundedReplica(replica);
    let mut newest_item: Option<ReceivedItem> = None;
    let res: Result<bool, SyncError> = (|| {
        if !record.is_consistent() {
            return Err(SyncError::Protocol("inconsistent record".into()));
        }
        record.stamp.at = clamp_future_time(record.stamp.at, now_millis());
        // 直接查底层副本 stamps，避免中转模式下 BoundedReplica 逐条加锁扫描 record_size()
        let own = filtered
            .0
            .stamps()?
            .into_iter()
            .find(|stamp| stamp.id == record.stamp.id);
        let is_new = own.is_none();
        let changed = !record.stamp.forgotten
            && own.is_none_or(|stamp| {
                (record.stamp.at, record.stamp.deleted) > (stamp.at, stamp.deleted)
            });
        if !changed {
            return Ok(false);
        }
        if is_new && !record.stamp.deleted {
            newest_item = Some(ReceivedItem {
                id: record.stamp.id.clone(),
                kind: record.kind,
            });
        }
        let selected: &mut dyn Replica = if relay { &mut filtered } else { filtered.0 };
        selected.apply(record)?;
        Ok(true)
    })();
    let watcher_res = res
        .as_ref()
        .map(|&changed| usize::from(changed))
        .map_err(|_| SyncError::Protocol("record apply failed".into()));
    watcher.finish_with_item(&watcher_res, newest_item);
    let changed = res?;
    channel.send(&[FRAME_ACK])?;
    shared.record_link(&device_id, true);
    if changed {
        shared
            .sessions
            .broadcast_except(&device_id, || PeerCmd::PushClipboard);
    }
    Ok(())
}

fn handle_private_frame(
    shared: &Shared,
    remote_key: &[u8; 32],
    device_id: &str,
    body: &[u8],
) -> bool {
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
    let secret_id = secret_id_of(expires, text);
    let _permission = lock(&shared.private_gate);
    let book = lock(&shared.book);
    if !shared.private_receiver.load(Ordering::SeqCst)
        || !book.contains(remote_key)
        || !shared.private_vault.store_once(
            device_id,
            &secret_id,
            secret,
            std::time::Duration::from_millis(remaining as u64),
        )
    {
        return false;
    }
    drop(book);
    shared.emit(SyncEvent::PrivateReceived);
    true
}
