//! 已配对设备的常驻后台线程：建连、心跳、增量推送、主动拉取与断线重连。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use super::super::lock;
use super::super::round::{Watcher, newest_at, sync_peer as legacy_sync_peer};
use super::super::state::{Shared, now_millis};
use super::dial::{dial_lan_persistent, try_connect_persistent};
use super::{
    ActiveConn, BACKOFF_MS, FRAME_ACK, FRAME_FULL_SYNC_WANT, FRAME_PING, FRAME_PONG,
    FRAME_PULL_REQ, FRAME_RECORD, HEARTBEAT_INTERVAL, LEGACY_COOLDOWN, PeerCmd, handle_not_paired,
    handle_private_command, lan_address, push_voice_text_frame, send_full_sync, send_metadata,
    send_phrases, tagged,
};
use crate::channel::NOT_PAIRED;
use crate::error::SyncError;
use crate::peers::Peer;
use crate::record::{Stamp, clamp_future_time};
use crate::relay::BoundedReplica;
use crate::sync::wire::ReceivedFrame;
use crate::sync::{Progress, Replica};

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

fn deliver_voice_on_conn(
    shared: &Shared,
    peer: &Peer,
    active: &mut ActiveConn,
    text: &str,
) -> Result<bool, SyncError> {
    if !active.supports_pull {
        let _ = probe_peer(shared, peer, active)?;
    }
    if !active.supports_pull {
        return Ok(false);
    }
    push_voice_text_frame(active, text)
}

pub(super) fn handle_voice_command(
    shared: &Shared,
    peer: &Peer,
    conn: &mut Option<ActiveConn>,
    text: &str,
    reply: Sender<bool>,
) {
    if conn.is_none() {
        match try_connect_persistent(shared, peer) {
            Ok(active) => *conn = Some(active),
            Err((SyncError::NotPaired, _)) => {
                handle_not_paired(shared, peer);
                let _ = reply.send(false);
                return;
            }
            Err(_) => {
                shared.record_link(&peer.device_id, false);
                let _ = reply.send(false);
                return;
            }
        }
    }
    if let Some(active) = conn.as_mut() {
        match deliver_voice_on_conn(shared, peer, active, text) {
            Ok(accepted) => {
                shared.record_link(&peer.device_id, true);
                let _ = reply.send(accepted);
                return;
            }
            Err(SyncError::NotPaired) => {
                *conn = None;
                handle_not_paired(shared, peer);
                let _ = reply.send(false);
                return;
            }
            Err(_) => {
                *conn = None;
            }
        }
    }
    match try_connect_persistent(shared, peer) {
        Ok(mut reconnected) => match deliver_voice_on_conn(shared, peer, &mut reconnected, text) {
            Ok(accepted) => {
                shared.record_link(&peer.device_id, true);
                *conn = Some(reconnected);
                let _ = reply.send(accepted);
            }
            Err(SyncError::NotPaired) => {
                handle_not_paired(shared, peer);
                let _ = reply.send(false);
            }
            Err(_) => {
                shared.record_metrics(&peer.device_id, None, false);
                let _ = reply.send(false);
            }
        },
        Err((SyncError::NotPaired, _)) => {
            handle_not_paired(shared, peer);
            let _ = reply.send(false);
        }
        Err(_) => {
            shared.record_metrics(&peer.device_id, None, false);
            let _ = reply.send(false);
        }
    }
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
    if pong.len() >= 9 {
        active.supports_pull = true;
        let newest: [u8; 8] = pong[1..9]
            .try_into()
            .map_err(|_| SyncError::Protocol("bad pong".into()))?;
        let remote_newest = i64::from_le_bytes(newest);
        let local_newest = newest_at(&shared.replica);
        if let Some(remote_newest) = newest_worth_pulling(
            remote_newest,
            local_newest,
            active.last_remote_newest,
            now_millis(),
        ) {
            pull_missing_from_peer(shared, peer, active)?;
            active.last_remote_newest = Some(remote_newest);
        }
    }
    Ok(rtt)
}

fn switch_to_lan(
    shared: &Shared,
    peer: &Peer,
    addr: std::net::SocketAddr,
) -> Result<(ActiveConn, u32), SyncError> {
    let channel = dial_lan_persistent(shared, peer, addr)?;
    let mut switched = ActiveConn {
        channel,
        pushed: HashMap::new(),
        supports_pull: false,
        last_remote_newest: None,
        phrases_v2: false,
    };
    let capabilities = send_metadata(shared, &mut switched)?;
    switched.phrases_v2 = capabilities & crate::service::metadata::CAP_PHRASES_V2 != 0;
    send_full_sync(shared, &mut switched)?;
    let rtt = probe_peer(shared, peer, &mut switched)?;
    send_phrases(shared, &mut switched)?;
    Ok((switched, rtt))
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
                        let wait = Duration::from_millis(
                            BACKOFF_MS[backoff_idx.min(BACKOFF_MS.len() - 1)],
                        );
                        backoff_idx = (backoff_idx + 1).min(BACKOFF_MS.len() - 1);
                        match rx.recv_timeout(wait) {
                            Ok(PeerCmd::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                            Ok(PeerCmd::PushPrivate { reply, .. }) => {
                                let _ = reply.send(false);
                            }
                            Ok(PeerCmd::PushVoiceText { text, reply }) => {
                                backoff_idx = 0;
                                handle_voice_command(&shared, &peer, &mut conn, &text, reply);
                            }
                            Ok(
                                PeerCmd::PushClipboard
                                | PeerCmd::PushPhrases
                                | PeerCmd::AddressUpdated
                                | PeerCmd::ForceResync,
                            )
                            | Err(RecvTimeoutError::Timeout) => {}
                            Ok(PeerCmd::Reconnect) => backoff_idx = 0,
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

        if let Some(command @ PeerCmd::PushPrivate { .. }) = cmd {
            handle_private_command(&shared, &mut conn, command);
            continue;
        }

        if let Some(PeerCmd::PushVoiceText { text, reply }) = cmd {
            handle_voice_command(&shared, &peer, &mut conn, &text, reply);
            continue;
        }

        // 合并连续的 PushClipboard，减少重复扫描
        let mut need_clip = matches!(cmd, Some(PeerCmd::PushClipboard));
        let mut need_phrases = matches!(cmd, Some(PeerCmd::PushPhrases));
        let mut need_resync = matches!(cmd, Some(PeerCmd::ForceResync));
        let mut addr_updated = matches!(cmd, Some(PeerCmd::AddressUpdated));
        let mut need_probe = matches!(cmd, Some(PeerCmd::Reconnect));
        while let Ok(extra) = rx.try_recv() {
            match extra {
                PeerCmd::Stop => return,
                PeerCmd::PushClipboard => need_clip = true,
                PeerCmd::PushPhrases => need_phrases = true,
                PeerCmd::ForceResync => need_resync = true,
                PeerCmd::AddressUpdated => addr_updated = true,
                PeerCmd::Reconnect => need_probe = true,
                command @ PeerCmd::PushPrivate { .. } => {
                    handle_private_command(&shared, &mut conn, command);
                }
                PeerCmd::PushVoiceText { text, reply } => {
                    handle_voice_command(&shared, &peer, &mut conn, &text, reply);
                }
            }
        }

        if need_probe {
            backoff_idx = 0;
        }
        if legacy_until.is_some_and(|until| Instant::now() < until) {
            if need_probe {
                legacy_until = None;
                continue;
            }
            if need_clip || need_phrases || need_resync || addr_updated {
                legacy_sync_peer(&shared, &peer);
            }
            continue;
        }

        // 中转时如检测到新 LAN 地址、主动重连或心跳空闲，尝试切回更快的 LAN 长连接
        if (addr_updated || need_probe || cmd.is_none())
            && conn.as_ref().is_some_and(|c| c.channel.is_relay())
            && let Some(addr) = lan_address(&shared, &peer)
            && let Ok((switched, rtt)) = switch_to_lan(&shared, &peer, addr)
        {
            lock(&shared.routes).insert(peer.device_id.clone(), false);
            shared.record_link(&peer.device_id, true);
            shared.record_metrics(&peer.device_id, Some(rtt), true);
            conn = Some(switched);
        }

        if let Some(active) = conn.as_mut() {
            let mut measured_rtt = None;
            let result = (|| -> Result<(), SyncError> {
                if need_resync {
                    send_full_sync(&shared, active)?;
                    if active.supports_pull {
                        pull_missing_from_peer(&shared, &peer, active)?;
                    }
                } else if need_clip {
                    let started = Instant::now();
                    push_incremental(&shared, active)?;
                    measured_rtt = Some((started.elapsed().as_millis() as u32).clamp(1, 9999));
                }
                if need_phrases {
                    send_phrases(&shared, active)?;
                }
                if cmd.is_none() {
                    measured_rtt = Some(probe_peer(&shared, &peer, active)?);
                }
                if need_probe {
                    measured_rtt = Some(probe_peer(&shared, &peer, active)?);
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
                if (need_clip || need_resync || need_phrases || need_probe)
                    && let Ok(mut reconnected) = try_connect_persistent(&shared, &peer)
                {
                    let mut resent = true;
                    if need_clip {
                        resent = push_incremental(&shared, &mut reconnected).is_ok();
                    }
                    if resent && need_phrases {
                        resent = send_phrases(&shared, &mut reconnected).is_ok();
                    }
                    if resent {
                        conn = Some(reconnected);
                    } else {
                        shared.record_metrics(&peer.device_id, None, false);
                    }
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

#[cfg(test)]
mod tests {
    use super::{FRAME_FULL_SYNC_WANT, NOT_PAIRED, newest_worth_pulling, parse_pull_want};
    use crate::error::SyncError;
    use crate::record::{MAX_FUTURE_SKEW_MS, clamp_future_time};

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
}
