//! 已配对设备的常驻后台线程：建连、心跳、增量推送、主动拉取与断线重连。

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use super::super::flick_symbols::FlickSyncPeerOutcome;
use super::super::lock;
use super::super::round::{Watcher, newest_at, sync_peer as legacy_sync_peer};
use super::super::state::{Shared, now_millis};
use super::super::voice_asr::{
    MAX_VOICE_ASR_RESP_BYTES, VOICE_ASR_IO_TIMEOUT, VoiceAsrError, VoiceAsrMeasured, VoiceAsrOp,
    VoiceAsrRequest, VoiceAsrResponse, encode_request_frame,
};
use super::super::voice_bench::VoiceRouteKind;
use super::dial::{
    dial_lan_persistent, finish_persistent_handshake, finish_persistent_post_metadata,
    open_persistent_fast, open_persistent_voice_asr_fast, try_connect_persistent,
    try_connect_persistent_with_flick,
};
use super::{
    ActiveConn, BACKOFF_MS, FRAME_ACK, FRAME_FULL_SYNC_WANT, FRAME_PING, FRAME_PONG,
    FRAME_PULL_REQ, FRAME_RECORD, FRAME_VOICE_ASR_RESP, HEARTBEAT_INTERVAL, LEGACY_COOLDOWN,
    PeerCmd, VoiceSendError, handle_not_paired, handle_private_command, lan_address,
    nearby_lan_address, push_voice_text_frame, send_flick_symbols, send_full_sync, send_metadata,
    send_phrases, tagged,
};
use crate::channel::NOT_PAIRED;
use crate::error::SyncError;
use crate::peers::Peer;
use crate::record::{Stamp, clamp_future_time};
use crate::relay::BoundedReplica;
use crate::sync::wire::ReceivedFrame;
use crate::sync::{Progress, Replica};

/// 兼容 0.6.6/0.6.7 旧端（9 字节 PONG 无摘要）时，每 N 轮心跳兜底轻拉一次，避免跨端时间戳精度偏差永久漏拉。
const LEGACY_FALLBACK_PULL_PINGS: u8 = 3;

fn parse_pull_want(first: &[u8]) -> Result<Vec<String>, SyncError> {
    if first == NOT_PAIRED {
        return Err(SyncError::NotPaired);
    }
    if first.first().copied() != Some(FRAME_FULL_SYNC_WANT) {
        return Err(SyncError::Protocol("unexpected pull response".into()));
    }
    Ok(serde_json::from_slice(&first[1..])?)
}

/// 主动向对端拉取本地缺失的最新剪贴板记录，实现长连接双向实时同步。
pub(super) fn pull_missing_from_peer(
    shared: &Shared,
    peer: &Peer,
    conn: &mut ActiveConn,
) -> Result<usize, SyncError> {
    let mut replica = shared.replica.clone();
    let local_stamps = replica.stamps()?;
    conn.channel
        .send(&tagged(FRAME_PULL_REQ, &serde_json::to_vec(&local_stamps)?))?;
    let first = conn.channel.receive_limited(1 << 20)?;
    let want: Vec<String> = parse_pull_want(&first)?;
    if want.is_empty() {
        return Ok(0);
    }
    let mut watcher = Watcher::new(shared, peer.name.clone());
    watcher.observe(Progress::Receiving);
    let relay = conn.channel.is_relay();
    let mut filtered = BoundedReplica(&mut replica);
    let selected: &mut dyn Replica = if relay { &mut filtered } else { filtered.0 };
    let mut newest_item: Option<(i64, crate::ReceivedItem)> = None;
    let res: Result<usize, SyncError> = (|| {
        let mut applied = 0;
        for id in &want {
            let incoming = conn.channel.receive_record(&mut |received, total| {
                watcher.observe(Progress::Bytes { received, total });
            })?;
            let mut record = match incoming {
                ReceivedFrame::Record(record) => record,
                ReceivedFrame::Frame(frame) => {
                    if frame.first().copied() == Some(FRAME_RECORD) {
                        continue;
                    }
                    if frame.as_slice() == NOT_PAIRED {
                        return Err(SyncError::NotPaired);
                    }
                    return Err(SyncError::Protocol("bad pull record".into()));
                }
            };
            if &record.stamp.id != id || !record.is_consistent() {
                return Err(SyncError::Protocol("pull record does not match".into()));
            }
            record.stamp.at = clamp_future_time(record.stamp.at, now_millis());
            let is_new = !selected.contains(&record.stamp.id)?;
            let candidate =
                (is_new && !record.stamp.deleted && !record.stamp.forgotten).then(|| {
                    (
                        record.stamp.at,
                        crate::ReceivedItem {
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
        .filter(|stamp| !stamp.forgotten)
        .filter(|stamp| {
            conn.pushed.get(&stamp.id).is_none_or(|&(at, deleted)| {
                stamp.at > at || (stamp.at == at && stamp.deleted != deleted)
            })
        })
        .collect();
    for stamp in pending {
        let Some(record) = selected.record(&stamp.id)? else {
            continue;
        };
        conn.channel.send_record(FRAME_RECORD, &record)?;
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

fn probe_capabilities_only(active: &mut ActiveConn) -> Result<bool, SyncError> {
    active.channel.send(&[FRAME_PING])?;
    let pong = active.channel.receive_limited(16)?;
    if pong == NOT_PAIRED {
        return Err(SyncError::NotPaired);
    }
    if pong.first().copied() != Some(FRAME_PONG) {
        return Err(SyncError::Protocol("bad pong".into()));
    }
    active.last_ping_at = Instant::now();
    if pong.len() >= 9 {
        active.supports_pull = true;
    }
    Ok(active.supports_pull)
}

fn deliver_voice_on_conn(active: &mut ActiveConn, text: &str) -> Result<bool, VoiceSendError> {
    if !active.supports_pull {
        let supported = probe_capabilities_only(active).map_err(|err| match err {
            SyncError::NotPaired => VoiceSendError::NotPaired,
            other => VoiceSendError::BeforeSent(other),
        })?;
        if !supported {
            return Ok(false);
        }
    }
    push_voice_text_frame(active, text)
}

fn send_voice_on_fast_conn(
    shared: &Shared,
    peer: &Peer,
    conn: &mut Option<ActiveConn>,
    text: &str,
    reply: Sender<bool>,
) {
    let mut fast = match open_persistent_fast(shared, peer) {
        Ok(active) => active,
        Err((SyncError::NotPaired, _)) => {
            handle_not_paired(shared, peer);
            if reply.send(false).is_err() {
                tracing::debug!(peer = %peer.name, "voice reply receiver dropped");
            }
            return;
        }
        Err(_) => {
            shared.record_metrics(&peer.device_id, None, false);
            shared.record_link(&peer.device_id, false);
            if reply.send(false).is_err() {
                tracing::debug!(peer = %peer.name, "voice reply receiver dropped");
            }
            return;
        }
    };
    match push_voice_text_frame(&mut fast, text) {
        Ok(accepted) => {
            fast.supports_pull = true;
            shared.record_link(&peer.device_id, true);
            if reply.send(accepted).is_err() {
                tracing::debug!(peer = %peer.name, "voice reply receiver dropped");
            }
            match finish_persistent_handshake(shared, peer, &mut fast) {
                Ok(()) => *conn = Some(fast),
                Err((SyncError::NotPaired, _)) => handle_not_paired(shared, peer),
                Err((err, _)) => {
                    tracing::debug!(peer = %peer.name, %err, "post-voice full sync failed");
                }
            }
        }
        Err(VoiceSendError::NotPaired) => {
            handle_not_paired(shared, peer);
            if reply.send(false).is_err() {
                tracing::debug!(peer = %peer.name, "voice reply receiver dropped");
            }
        }
        Err(VoiceSendError::BeforeSent(err) | VoiceSendError::AfterSentAckLost(err)) => {
            tracing::warn!(peer = %peer.name, %err, "fast voice frame delivery failed");
            shared.record_metrics(&peer.device_id, None, false);
            shared.record_link(&peer.device_id, false);
            if reply.send(false).is_err() {
                tracing::debug!(peer = %peer.name, "voice reply receiver dropped");
            }
        }
    }
}

pub(super) fn handle_voice_command(
    shared: &Shared,
    peer: &Peer,
    conn: &mut Option<ActiveConn>,
    text: &str,
    reply: Sender<bool>,
) {
    if let Some(active) = conn.as_mut() {
        match deliver_voice_on_conn(active, text) {
            Ok(accepted) => {
                shared.record_link(&peer.device_id, true);
                if reply.send(accepted).is_err() {
                    tracing::debug!(peer = %peer.name, "voice reply receiver dropped");
                }
                return;
            }
            Err(VoiceSendError::NotPaired) => {
                *conn = None;
                handle_not_paired(shared, peer);
                if reply.send(false).is_err() {
                    tracing::debug!(peer = %peer.name, "voice reply receiver dropped");
                }
                return;
            }
            Err(VoiceSendError::AfterSentAckLost(err)) => {
                *conn = None;
                shared.record_metrics(&peer.device_id, None, false);
                tracing::warn!(
                    peer = %peer.name,
                    %err,
                    "voice frame sent but ack lost; skipping resend to avoid duplicate injection"
                );
                if reply.send(false).is_err() {
                    tracing::debug!(peer = %peer.name, "voice reply receiver dropped");
                }
                return;
            }
            Err(VoiceSendError::BeforeSent(err)) => {
                tracing::debug!(
                    peer = %peer.name,
                    %err,
                    "voice send failed before transmit, falling back to fast connection"
                );
                *conn = None;
            }
        }
    }
    send_voice_on_fast_conn(shared, peer, conn, text, reply);
}

fn next_heartbeat_wait(now: Instant, last_ping_at: Instant, interval: Duration) -> Duration {
    interval.saturating_sub(now.saturating_duration_since(last_ping_at))
}

fn heartbeat_due(now: Instant, last_ping_at: Instant, interval: Duration) -> bool {
    now.saturating_duration_since(last_ping_at) >= interval
}

fn should_reset_backoff(cmd: &PeerCmd) -> bool {
    matches!(
        cmd,
        PeerCmd::PushClipboard
            | PeerCmd::PushFlickSymbols
            | PeerCmd::SyncFlickSymbols { .. }
            | PeerCmd::PushVoiceText { .. }
            | PeerCmd::VoiceAsr { .. }
            | PeerCmd::Reconnect
    )
}

fn reply_flick_syncs(replies: Vec<Sender<FlickSyncPeerOutcome>>, outcome: FlickSyncPeerOutcome) {
    for reply in replies {
        let _ = reply.send(outcome);
    }
}

fn handle_flick_sync_commands(
    shared: &Shared,
    peer: &Peer,
    conn: &mut Option<ActiveConn>,
    legacy_until: &mut Option<Instant>,
    replies: Vec<Sender<FlickSyncPeerOutcome>>,
) -> bool {
    if let Some(active) = conn.as_mut() {
        match send_flick_symbols(shared, &peer.device_id, active, true) {
            Ok(outcome) => {
                shared.record_link(&peer.device_id, true);
                reply_flick_syncs(replies, outcome);
                return false;
            }
            Err(SyncError::NotPaired) => {
                *conn = None;
                handle_not_paired(shared, peer);
                reply_flick_syncs(replies, FlickSyncPeerOutcome::Offline);
                return true;
            }
            Err(_) => {
                *conn = None;
            }
        }
    }
    match try_connect_persistent_with_flick(shared, peer) {
        Ok((active, outcome)) => {
            *conn = Some(active);
            reply_flick_syncs(replies, outcome);
            false
        }
        Err((SyncError::NotPaired, _)) => {
            handle_not_paired(shared, peer);
            reply_flick_syncs(replies, FlickSyncPeerOutcome::Offline);
            true
        }
        Err((_, rejected)) => {
            if rejected {
                *legacy_until = Some(Instant::now() + LEGACY_COOLDOWN);
                reply_flick_syncs(replies, FlickSyncPeerOutcome::Unsupported);
            } else {
                shared.record_metrics(&peer.device_id, None, false);
                shared.record_link(&peer.device_id, false);
                reply_flick_syncs(replies, FlickSyncPeerOutcome::Offline);
            }
            false
        }
    }
}

const MAX_SKIPPED_STALE_FRAMES: usize = 8;
const VOICE_ASR_RETRY_MIN_REMAINING: Duration = Duration::from_secs(2);

enum VoiceAsrIoError {
    NotPaired,
    BeforeSent(SyncError),
    Timeout,
    AfterSent(SyncError),
}

fn elapsed_ms_u32(started: Instant) -> u32 {
    u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX)
}

fn is_timeout_error(err: &SyncError) -> bool {
    let SyncError::Io(io_err) = err else {
        return false;
    };
    if matches!(
        io_err.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ) {
        return true;
    }
    io_err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<tungstenite::Error>())
        .is_some_and(|ws_err| {
            matches!(
                ws_err,
                tungstenite::Error::Io(inner_io)
                    if matches!(
                        inner_io.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    )
            )
        })
}

pub(super) fn is_retryable_disconnect_error(err: &SyncError) -> bool {
    let SyncError::Io(io_err) = err else {
        return false;
    };
    let is_disconnect_kind = |kind: std::io::ErrorKind| {
        matches!(
            kind,
            std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::UnexpectedEof
        )
    };
    if is_disconnect_kind(io_err.kind()) {
        return true;
    }
    io_err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<tungstenite::Error>())
        .is_some_and(|ws_err| match ws_err {
            tungstenite::Error::ConnectionClosed
            | tungstenite::Error::AlreadyClosed
            | tungstenite::Error::Protocol(
                tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
            ) => true,
            tungstenite::Error::Io(inner_io) => is_disconnect_kind(inner_io.kind()),
            _ => false,
        })
}

fn exchange_voice_asr_frame(
    active: &mut ActiveConn,
    frame: &[u8],
    deadline: Instant,
) -> Result<VoiceAsrResponse, VoiceAsrIoError> {
    let prev_timeout = active.channel.read_timeout();
    let result = (|| {
        let send_left = deadline.saturating_duration_since(Instant::now());
        if send_left.is_zero() {
            return Err(VoiceAsrIoError::Timeout);
        }
        active.channel.set_read_timeout(Some(send_left));
        active
            .channel
            .send(frame)
            .map_err(VoiceAsrIoError::BeforeSent)?;
        let mut skipped = 0_usize;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(VoiceAsrIoError::Timeout);
            }
            active.channel.set_read_timeout(Some(left));
            let packet = active
                .channel
                .receive_limited(MAX_VOICE_ASR_RESP_BYTES + 1)
                .map_err(|err| {
                    if is_timeout_error(&err) {
                        VoiceAsrIoError::Timeout
                    } else {
                        VoiceAsrIoError::AfterSent(err)
                    }
                })?;
            if packet == NOT_PAIRED {
                return Err(VoiceAsrIoError::NotPaired);
            }
            if packet.first().copied() == Some(FRAME_VOICE_ASR_RESP) {
                let resp: VoiceAsrResponse =
                    serde_json::from_slice(&packet[1..]).map_err(|err| {
                        VoiceAsrIoError::AfterSent(SyncError::Protocol(format!(
                            "bad voice asr response: {err}"
                        )))
                    })?;
                return Ok(resp);
            }
            skipped += 1;
            if skipped >= MAX_SKIPPED_STALE_FRAMES {
                return Err(VoiceAsrIoError::AfterSent(SyncError::Protocol(
                    "too many unexpected frames awaiting voice asr response".into(),
                )));
            }
        }
    })();
    active.channel.set_read_timeout(prev_timeout);
    result
}

fn complete_post_metadata(
    shared: &Shared,
    peer: &Peer,
    conn: &mut Option<ActiveConn>,
    post_metadata_rtt: Option<u32>,
) {
    let Some(rtt) = post_metadata_rtt else {
        return;
    };
    let Some(active) = conn.as_mut() else {
        return;
    };
    match finish_persistent_post_metadata(shared, peer, active, rtt) {
        Ok(_) => {}
        Err((SyncError::NotPaired, _)) => {
            *conn = None;
            handle_not_paired(shared, peer);
        }
        Err((err, _)) => {
            tracing::debug!(peer = %peer.name, %err, "post-voice-asr full sync failed");
            *conn = None;
        }
    }
}

pub(super) fn handle_voice_asr_command(
    shared: &Shared,
    peer: &Peer,
    conn: &mut Option<ActiveConn>,
    req: VoiceAsrRequest,
    reply: Sender<Result<VoiceAsrMeasured, VoiceAsrError>>,
) {
    let frame = match encode_request_frame(&req) {
        Ok(frame) => frame,
        Err(err) => {
            let _ = reply.send(Err(err));
            return;
        }
    };
    let deadline = Instant::now() + VOICE_ASR_IO_TIMEOUT;
    let mut reused_conn = conn.is_some();
    let mut retried = false;
    let mut dial_ms: u32 = 0;
    let mut post_metadata_rtt: Option<u32> = None;

    if conn.is_none() {
        let dial_started = Instant::now();
        match open_persistent_voice_asr_fast(shared, peer) {
            Ok((active, rtt)) => {
                dial_ms = dial_ms.saturating_add(elapsed_ms_u32(dial_started));
                *conn = Some(active);
                post_metadata_rtt = Some(rtt);
                reused_conn = false;
            }
            Err((SyncError::NotPaired, _)) => {
                handle_not_paired(shared, peer);
                let _ = reply.send(Err(VoiceAsrError::NoOnlinePeer));
                return;
            }
            Err((err, _)) => {
                shared.record_metrics(&peer.device_id, None, false);
                shared.record_link(&peer.device_id, false);
                let _ = reply.send(Err(VoiceAsrError::Transport(err.to_string())));
                return;
            }
        }
    }

    let need_refresh = conn.as_ref().is_some_and(|active| !active.voice_asr)
        && (req.header.op == VoiceAsrOp::Probe
            || lock(&shared.peer_caps)
                .get(&peer.device_id)
                .is_some_and(|caps| caps & crate::service::metadata::CAP_VOICE_ASR != 0));
    if need_refresh && let Some(active) = conn.as_mut() {
        match send_metadata(shared, active) {
            Ok(caps) => active.apply_capabilities(caps),
            Err(SyncError::NotPaired) => {
                *conn = None;
                handle_not_paired(shared, peer);
                let _ = reply.send(Err(VoiceAsrError::NoOnlinePeer));
                return;
            }
            Err(_) => {
                *conn = None;
                let dial_started = Instant::now();
                match open_persistent_voice_asr_fast(shared, peer) {
                    Ok((reconnected, rtt)) => {
                        dial_ms = dial_ms.saturating_add(elapsed_ms_u32(dial_started));
                        *conn = Some(reconnected);
                        post_metadata_rtt = Some(rtt);
                        reused_conn = false;
                    }
                    Err((SyncError::NotPaired, _)) => {
                        handle_not_paired(shared, peer);
                        let _ = reply.send(Err(VoiceAsrError::NoOnlinePeer));
                        return;
                    }
                    Err((err, _)) => {
                        shared.record_metrics(&peer.device_id, None, false);
                        shared.record_link(&peer.device_id, false);
                        let _ = reply.send(Err(VoiceAsrError::Transport(err.to_string())));
                        return;
                    }
                }
            }
        }
    }

    loop {
        let Some(active) = conn.as_mut() else {
            let _ = reply.send(Err(VoiceAsrError::NoOnlinePeer));
            return;
        };
        if !active.voice_asr {
            let _ = reply.send(Err(VoiceAsrError::PeerUnsupported));
            complete_post_metadata(shared, peer, conn, post_metadata_rtt);
            return;
        }
        let route = if active.channel.is_relay() {
            VoiceRouteKind::Relay
        } else {
            VoiceRouteKind::Lan
        };
        let exchange_started = Instant::now();
        match exchange_voice_asr_frame(active, &frame, deadline) {
            Ok(resp) => {
                let exchange_ms = elapsed_ms_u32(exchange_started);
                shared.record_link(&peer.device_id, true);
                let _ = reply.send(Ok(VoiceAsrMeasured {
                    response: resp,
                    route,
                    reused_conn,
                    retried,
                    dial_ms,
                    exchange_ms,
                }));
                complete_post_metadata(shared, peer, conn, post_metadata_rtt);
                return;
            }
            Err(VoiceAsrIoError::NotPaired) => {
                *conn = None;
                handle_not_paired(shared, peer);
                let _ = reply.send(Err(VoiceAsrError::NoOnlinePeer));
                return;
            }
            Err(VoiceAsrIoError::Timeout) => {
                *conn = None;
                shared.record_metrics(&peer.device_id, None, false);
                let _ = reply.send(Err(VoiceAsrError::Timeout));
                return;
            }
            Err(err @ (VoiceAsrIoError::BeforeSent(_) | VoiceAsrIoError::AfterSent(_))) => {
                let (sync_err, retryable) = match err {
                    VoiceAsrIoError::BeforeSent(e) => (e, true),
                    VoiceAsrIoError::AfterSent(e) => {
                        let ok = is_retryable_disconnect_error(&e);
                        (e, ok)
                    }
                    VoiceAsrIoError::NotPaired | VoiceAsrIoError::Timeout => unreachable!(),
                };
                *conn = None;
                let remaining = deadline.saturating_duration_since(Instant::now());
                if !retried && retryable && remaining > VOICE_ASR_RETRY_MIN_REMAINING {
                    retried = true;
                    reused_conn = false;
                    let dial_started = Instant::now();
                    match open_persistent_voice_asr_fast(shared, peer) {
                        Ok((reconnected, rtt)) => {
                            dial_ms = dial_ms.saturating_add(elapsed_ms_u32(dial_started));
                            *conn = Some(reconnected);
                            post_metadata_rtt = Some(rtt);
                            continue;
                        }
                        Err((SyncError::NotPaired, _)) => {
                            handle_not_paired(shared, peer);
                            let _ = reply.send(Err(VoiceAsrError::NoOnlinePeer));
                            return;
                        }
                        Err((dial_err, _)) => {
                            shared.record_metrics(&peer.device_id, None, false);
                            shared.record_link(&peer.device_id, false);
                            let _ = reply.send(Err(VoiceAsrError::Transport(dial_err.to_string())));
                            return;
                        }
                    }
                }
                shared.record_metrics(&peer.device_id, None, false);
                shared.record_link(&peer.device_id, false);
                let _ = reply.send(Err(VoiceAsrError::Transport(sync_err.to_string())));
                return;
            }
        }
    }
}

fn should_pull_on_pong(
    raw_newest: i64,
    local_newest: i64,
    last_remote_newest: Option<i64>,
    remote_digest: Option<[u8; 7]>,
    last_remote_digest: Option<[u8; 7]>,
    pings_since_pull: u8,
    now: i64,
) -> bool {
    if let Some(digest) = remote_digest {
        return last_remote_digest != Some(digest);
    }
    newest_worth_pulling(raw_newest, local_newest, last_remote_newest, now).is_some()
        || pings_since_pull.saturating_add(1) >= LEGACY_FALLBACK_PULL_PINGS
}

fn newest_worth_pulling(
    raw_newest: i64,
    local_newest: i64,
    last_remote_newest: Option<i64>,
    now: i64,
) -> Option<i64> {
    if raw_newest == i64::MIN {
        return None;
    }
    let remote_newest = clamp_future_time(raw_newest, now);
    (remote_newest > local_newest && last_remote_newest != Some(raw_newest)).then_some(raw_newest)
}

fn probe_peer(shared: &Shared, peer: &Peer, active: &mut ActiveConn) -> Result<u32, SyncError> {
    let started = Instant::now();
    active.channel.send(&[FRAME_PING])?;
    let pong = active.channel.receive_limited(16)?;
    if pong.first().copied() != Some(FRAME_PONG) {
        return Err(SyncError::Protocol("bad pong".into()));
    }
    let rtt = (started.elapsed().as_millis() as u32).clamp(1, 9999);
    active.last_ping_at = Instant::now();
    if pong.len() >= 9 {
        active.supports_pull = true;
        let newest: [u8; 8] = pong[1..9]
            .try_into()
            .map_err(|_| SyncError::Protocol("bad pong".into()))?;
        let remote_newest = i64::from_le_bytes(newest);
        let remote_digest = if pong.len() >= 16 {
            let digest: [u8; 7] = pong[9..16]
                .try_into()
                .map_err(|_| SyncError::Protocol("bad pong".into()))?;
            Some(digest)
        } else {
            None
        };
        let local_newest = newest_at(&shared.replica);
        if should_pull_on_pong(
            remote_newest,
            local_newest,
            active.last_remote_newest,
            remote_digest,
            active.last_remote_digest,
            active.pings_since_pull,
            now_millis(),
        ) {
            pull_missing_from_peer(shared, peer, active)?;
            active.last_remote_newest = Some(remote_newest);
            active.last_remote_digest = remote_digest;
            active.pings_since_pull = 0;
        } else if remote_digest.is_none() {
            active.pings_since_pull = active.pings_since_pull.saturating_add(1);
        }
    }
    Ok(rtt)
}

fn switch_to_lan(
    shared: &Shared,
    peer: &Peer,
    addr: SocketAddr,
) -> Result<(ActiveConn, u32), SyncError> {
    let channel = dial_lan_persistent(shared, peer, addr)?;
    let mut switched = ActiveConn::new(channel);
    let capabilities = send_metadata(shared, &mut switched)?;
    switched.apply_capabilities(capabilities);
    send_full_sync(shared, &mut switched)?;
    let rtt = probe_peer(shared, peer, &mut switched)?;
    send_phrases(shared, &mut switched)?;
    send_flick_symbols(shared, &peer.device_id, &mut switched, true)?;
    Ok((switched, rtt))
}

fn lan_switch_candidate(
    shared: &Shared,
    peer: &Peer,
    active: &mut ActiveConn,
    explicit_trigger: bool,
) -> Option<SocketAddr> {
    if !active.channel.is_relay() {
        return None;
    }
    if explicit_trigger {
        return lan_address(shared, peer);
    }
    let discovered = nearby_lan_address(shared, peer)?;
    if active.last_lan_probe_addr == Some(discovered) {
        return None;
    }
    active.last_lan_probe_addr = Some(discovered);
    Some(discovered)
}

pub(super) fn run_peer_session(shared: Arc<Shared>, device_id: String, rx: Receiver<PeerCmd>) {
    let mut conn: Option<ActiveConn> = None;
    let mut legacy_until: Option<Instant> = None;
    let mut backoff_idx: usize = 0;

    while !shared.stop.load(Ordering::Relaxed) {
        let Some(peer) = super::find_peer(&shared, &device_id) else {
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
                        let mut deadline = Instant::now()
                            + Duration::from_millis(
                                BACKOFF_MS[backoff_idx.min(BACKOFF_MS.len() - 1)],
                            );
                        backoff_idx = (backoff_idx + 1).min(BACKOFF_MS.len() - 1);
                        while !shared.stop.load(Ordering::Relaxed) {
                            let wait = deadline.saturating_duration_since(Instant::now());
                            match rx.recv_timeout(wait) {
                                Ok(first) => {
                                    let mut stop = false;
                                    let mut wake_reconnect = false;
                                    let mut reset_backoff = false;
                                    let mut voices = Vec::new();
                                    let mut voice_asrs = Vec::new();
                                    let mut flick_syncs = Vec::new();
                                    let mut drain = |item: PeerCmd| match item {
                                        PeerCmd::Stop => stop = true,
                                        PeerCmd::PushPrivate { reply, .. } => {
                                            if reply.send(false).is_err() {
                                                tracing::debug!(
                                                    peer = %peer.name,
                                                    "private reply receiver dropped"
                                                );
                                            }
                                        }
                                        PeerCmd::PushVoiceText { text, reply } => {
                                            voices.push((text, reply));
                                        }
                                        PeerCmd::VoiceAsr { req, reply } => {
                                            voice_asrs.push((req, reply));
                                        }
                                        PeerCmd::SyncFlickSymbols { reply } => {
                                            flick_syncs.push(reply);
                                        }
                                        PeerCmd::RefreshMetadata => {}
                                        cmd @ (PeerCmd::PushClipboard
                                        | PeerCmd::PushFlickSymbols
                                        | PeerCmd::Reconnect) => {
                                            if should_reset_backoff(&cmd) {
                                                reset_backoff = true;
                                            }
                                            wake_reconnect = true;
                                        }
                                        PeerCmd::AddressUpdated
                                        | PeerCmd::ForceResync
                                        | PeerCmd::PushPhrases => {
                                            wake_reconnect = true;
                                        }
                                    };
                                    drain(first);
                                    while let Ok(extra) = rx.try_recv() {
                                        drain(extra);
                                    }
                                    if stop {
                                        for (_, reply) in voices {
                                            if reply.send(false).is_err() {
                                                tracing::debug!(
                                                    peer = %peer.name,
                                                    "voice reply receiver dropped"
                                                );
                                            }
                                        }
                                        for (_, reply) in voice_asrs {
                                            let _ = reply.send(Err(VoiceAsrError::Cancelled));
                                        }
                                        reply_flick_syncs(
                                            flick_syncs,
                                            FlickSyncPeerOutcome::Offline,
                                        );
                                        return;
                                    }
                                    let had_direct = !voices.is_empty()
                                        || !voice_asrs.is_empty()
                                        || !flick_syncs.is_empty();
                                    for (text, reply) in voices {
                                        handle_voice_command(
                                            &shared, &peer, &mut conn, &text, reply,
                                        );
                                    }
                                    for (req, reply) in voice_asrs {
                                        handle_voice_asr_command(
                                            &shared, &peer, &mut conn, req, reply,
                                        );
                                    }
                                    if !flick_syncs.is_empty()
                                        && handle_flick_sync_commands(
                                            &shared,
                                            &peer,
                                            &mut conn,
                                            &mut legacy_until,
                                            flick_syncs,
                                        )
                                    {
                                        return;
                                    }
                                    if conn.is_some() || legacy_until.is_some() {
                                        backoff_idx = 0;
                                        break;
                                    }
                                    if reset_backoff {
                                        backoff_idx = 0;
                                    }
                                    if wake_reconnect {
                                        break;
                                    }
                                    if had_direct {
                                        deadline = Instant::now()
                                            + Duration::from_millis(
                                                BACKOFF_MS[backoff_idx.min(BACKOFF_MS.len() - 1)],
                                            );
                                        backoff_idx = (backoff_idx + 1).min(BACKOFF_MS.len() - 1);
                                    }
                                }
                                Err(RecvTimeoutError::Timeout) => break,
                                Err(RecvTimeoutError::Disconnected) => return,
                            }
                        }
                        continue;
                    }
                }
            }
        }

        let wait = conn.as_ref().map_or(HEARTBEAT_INTERVAL, |active| {
            next_heartbeat_wait(Instant::now(), active.last_ping_at, HEARTBEAT_INTERVAL)
        });
        let cmd = match rx.recv_timeout(wait) {
            Ok(cmd) => Some(cmd),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };

        if matches!(cmd, Some(PeerCmd::Stop)) {
            break;
        }

        let mut need_clip = false;
        let mut need_phrases = false;
        let mut need_flick_push = false;
        let mut flick_syncs = Vec::new();
        let mut need_resync = false;
        let mut addr_updated = false;
        let mut need_probe = false;
        let mut need_metadata = false;
        let mut stop_requested = false;
        let mut consume = |item: PeerCmd, conn: &mut Option<ActiveConn>| match item {
            PeerCmd::Stop => stop_requested = true,
            PeerCmd::PushClipboard => need_clip = true,
            PeerCmd::PushPhrases => need_phrases = true,
            PeerCmd::PushFlickSymbols => need_flick_push = true,
            PeerCmd::SyncFlickSymbols { reply } => flick_syncs.push(reply),
            PeerCmd::ForceResync => need_resync = true,
            PeerCmd::AddressUpdated => addr_updated = true,
            PeerCmd::Reconnect => need_probe = true,
            PeerCmd::RefreshMetadata => need_metadata = true,
            command @ PeerCmd::PushPrivate { .. } => {
                handle_private_command(&shared, conn, command);
            }
            PeerCmd::PushVoiceText { text, reply } => {
                handle_voice_command(&shared, &peer, conn, &text, reply);
            }
            PeerCmd::VoiceAsr { req, reply } => {
                handle_voice_asr_command(&shared, &peer, conn, req, reply);
            }
        };
        if let Some(first) = cmd {
            consume(first, &mut conn);
        }
        // 合并连续命令，减少重复扫描，同时保留到期的心跳探测
        while let Ok(extra) = rx.try_recv() {
            consume(extra, &mut conn);
        }
        if stop_requested {
            reply_flick_syncs(flick_syncs, FlickSyncPeerOutcome::Offline);
            break;
        }

        if need_probe {
            backoff_idx = 0;
        }
        if legacy_until.is_some_and(|until| Instant::now() < until) {
            if !flick_syncs.is_empty() {
                reply_flick_syncs(flick_syncs, FlickSyncPeerOutcome::Unsupported);
            }
            if need_probe {
                legacy_until = None;
                continue;
            }
            if need_clip || need_phrases || need_resync || addr_updated {
                legacy_sync_peer(&shared, &peer);
            }
            continue;
        }

        // 中转时仅在 nearby 实时发现新地址或显式 AddressUpdated/Reconnect 时尝试切回 LAN
        if let Some(active) = conn.as_mut()
            && let Some(addr) =
                lan_switch_candidate(&shared, &peer, active, addr_updated || need_probe)
            && let Ok((switched, rtt)) = switch_to_lan(&shared, &peer, addr)
        {
            lock(&shared.routes).insert(peer.device_id.clone(), false);
            shared.record_link(&peer.device_id, true);
            shared.record_metrics(&peer.device_id, Some(rtt), true);
            conn = Some(switched);
        }

        if conn.is_none() && !flick_syncs.is_empty() {
            if handle_flick_sync_commands(&shared, &peer, &mut conn, &mut legacy_until, flick_syncs)
            {
                break;
            }
            continue;
        }

        if let Some(active) = conn.as_mut() {
            let due_ping = heartbeat_due(Instant::now(), active.last_ping_at, HEARTBEAT_INTERVAL);
            if !need_resync
                && !need_clip
                && !need_phrases
                && !need_flick_push
                && flick_syncs.is_empty()
                && !need_probe
                && !need_metadata
                && !due_ping
            {
                continue;
            }
            let mut measured_rtt = None;
            let mut flick_outcome = None;
            let result = (|| -> Result<(), SyncError> {
                if need_metadata {
                    let caps = send_metadata(&shared, active)?;
                    active.apply_capabilities(caps);
                }
                if need_resync {
                    send_full_sync(&shared, active)?;
                    if active.supports_pull {
                        pull_missing_from_peer(&shared, &peer, active)?;
                    }
                    flick_outcome =
                        Some(send_flick_symbols(&shared, &peer.device_id, active, true)?);
                } else if need_clip {
                    let started = Instant::now();
                    push_incremental(&shared, active)?;
                    measured_rtt = Some((started.elapsed().as_millis() as u32).clamp(1, 9999));
                }
                if need_phrases {
                    send_phrases(&shared, active)?;
                }
                if !need_resync {
                    if !flick_syncs.is_empty() {
                        flick_outcome =
                            Some(send_flick_symbols(&shared, &peer.device_id, active, true)?);
                    } else if need_flick_push {
                        let _ = send_flick_symbols(&shared, &peer.device_id, active, false)?;
                    }
                }
                if due_ping || need_probe {
                    measured_rtt = Some(probe_peer(&shared, &peer, active)?);
                }
                Ok(())
            })();
            if let Err(err) = result {
                if matches!(err, SyncError::NotPaired) {
                    reply_flick_syncs(flick_syncs, FlickSyncPeerOutcome::Offline);
                    handle_not_paired(&shared, &peer);
                    break;
                }
                tracing::debug!(peer = %peer.name, %err, "persistent session lost, reconnecting");
                conn = None;
                if need_clip
                    || need_resync
                    || need_phrases
                    || need_flick_push
                    || !flick_syncs.is_empty()
                    || need_probe
                {
                    match try_connect_persistent_with_flick(&shared, &peer) {
                        Ok((mut reconnected, reconnect_flick)) => {
                            let mut resent = true;
                            if need_clip {
                                resent = push_incremental(&shared, &mut reconnected).is_ok();
                            }
                            if resent && need_phrases {
                                resent = send_phrases(&shared, &mut reconnected).is_ok();
                            }
                            if resent {
                                conn = Some(reconnected);
                                reply_flick_syncs(flick_syncs, reconnect_flick);
                            } else {
                                shared.record_metrics(&peer.device_id, None, false);
                                reply_flick_syncs(flick_syncs, reconnect_flick);
                            }
                        }
                        Err((SyncError::NotPaired, _)) => {
                            handle_not_paired(&shared, &peer);
                            reply_flick_syncs(flick_syncs, FlickSyncPeerOutcome::Offline);
                            break;
                        }
                        Err((_, rejected)) => {
                            if rejected {
                                legacy_until = Some(Instant::now() + LEGACY_COOLDOWN);
                                reply_flick_syncs(flick_syncs, FlickSyncPeerOutcome::Unsupported);
                            } else {
                                shared.record_metrics(&peer.device_id, None, false);
                                reply_flick_syncs(flick_syncs, FlickSyncPeerOutcome::Offline);
                            }
                        }
                    }
                } else {
                    shared.record_metrics(&peer.device_id, None, false);
                }
            } else {
                shared.record_link(&peer.device_id, true);
                if let Some(rtt) = measured_rtt {
                    shared.record_metrics(&peer.device_id, Some(rtt), true);
                }
                if let Some(outcome) = flick_outcome {
                    reply_flick_syncs(flick_syncs, outcome);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FRAME_FULL_SYNC_WANT, LEGACY_FALLBACK_PULL_PINGS, NOT_PAIRED, PeerCmd, heartbeat_due,
        newest_worth_pulling, next_heartbeat_wait, parse_pull_want, should_pull_on_pong,
        should_reset_backoff,
    };
    use crate::error::SyncError;
    use crate::record::{MAX_FUTURE_SKEW_MS, clamp_future_time};
    use std::sync::mpsc::channel;
    use std::time::{Duration, Instant};

    #[test]
    fn pull_response_distinguishes_not_paired_and_bad_frame() {
        assert!(matches!(
            parse_pull_want(NOT_PAIRED),
            Err(SyncError::NotPaired)
        ));
        assert!(matches!(
            parse_pull_want(b"bad"),
            Err(SyncError::Protocol(_))
        ));
        let valid = [&[FRAME_FULL_SYNC_WANT][..], br#"["id1"]"#].concat();
        assert_eq!(parse_pull_want(&valid).unwrap(), vec!["id1".to_owned()]);
    }

    #[test]
    fn fast_clock_peer_does_not_trigger_repeated_pull_every_heartbeat() {
        let now = 1_000_000_000_i64;
        let raw_newest = now + 60 * 60 * 1000;
        assert_eq!(
            newest_worth_pulling(raw_newest, now, None, now),
            Some(raw_newest)
        );
        let local_newest = now + MAX_FUTURE_SKEW_MS;
        assert!(clamp_future_time(raw_newest, now + 10_000) > local_newest);
        assert_eq!(
            newest_worth_pulling(raw_newest, local_newest, Some(raw_newest), now + 10_000),
            None
        );
        assert_eq!(
            newest_worth_pulling(raw_newest + 1, local_newest, Some(raw_newest), now + 10_000),
            Some(raw_newest + 1)
        );
    }

    #[test]
    fn explicit_ping_schedule_prevents_heartbeat_starvation() {
        let interval = Duration::from_secs(10);
        let start = Instant::now();
        let after_4s = start + Duration::from_secs(4);
        assert!(!heartbeat_due(after_4s, start, interval));
        assert_eq!(
            next_heartbeat_wait(after_4s, start, interval),
            Duration::from_secs(6)
        );
        let after_10s = start + Duration::from_secs(10);
        assert!(heartbeat_due(after_10s, start, interval));
        assert_eq!(
            next_heartbeat_wait(after_10s, start, interval),
            Duration::ZERO
        );
    }

    #[test]
    fn backoff_resets_immediately_on_clipboard_voice_or_reconnect() {
        let (tx, _rx) = channel();
        let (flick_tx, _flick_rx) = channel();
        assert!(should_reset_backoff(&PeerCmd::PushClipboard));
        assert!(should_reset_backoff(&PeerCmd::PushFlickSymbols));
        assert!(should_reset_backoff(&PeerCmd::SyncFlickSymbols {
            reply: flick_tx,
        }));
        assert!(should_reset_backoff(&PeerCmd::Reconnect));
        assert!(should_reset_backoff(&PeerCmd::PushVoiceText {
            text: "hi".into(),
            reply: tx,
        }));
        assert!(!should_reset_backoff(&PeerCmd::AddressUpdated));
    }

    #[test]
    fn pong_pull_recovers_from_second_vs_millis_timestamp_skew() {
        let now = 1_700_000_000_500_i64;
        let local_newest = 1_700_000_000_500_i64;
        let android_second_newest = 1_700_000_000_000_i64;
        let d1 = [1, 2, 3, 4, 5, 6, 7];
        let d2 = [9, 2, 3, 4, 5, 6, 7];

        // 新端带 7 字节集合摘要：哪怕时间戳小于本地毫秒，摘要变化也会立刻触发拉取
        assert!(should_pull_on_pong(
            android_second_newest,
            local_newest,
            Some(android_second_newest),
            Some(d2),
            Some(d1),
            0,
            now
        ));
        assert!(!should_pull_on_pong(
            android_second_newest,
            local_newest,
            Some(android_second_newest),
            Some(d1),
            Some(d1),
            0,
            now
        ));

        // 0.6.6/0.6.7 旧端无摘要：周期性兜底拉取，绝不永久漏拉
        assert!(!should_pull_on_pong(
            android_second_newest,
            local_newest,
            Some(android_second_newest),
            None,
            None,
            0,
            now
        ));
        assert!(should_pull_on_pong(
            android_second_newest,
            local_newest,
            Some(android_second_newest),
            None,
            None,
            LEGACY_FALLBACK_PULL_PINGS - 1,
            now
        ));
    }
}
