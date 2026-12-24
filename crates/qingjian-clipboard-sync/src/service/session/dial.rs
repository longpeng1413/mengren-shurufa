//! 常驻长连接的建连与首次对账：局域网优先，中转兜底；握手用短超时，成功后切回常驻 I/O 超时。

use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use super::super::flick_symbols::FlickSyncPeerOutcome;
use super::super::state::Shared;
use super::super::{LAN_CONNECT_TIMEOUT, PERSISTENT_IO_TIMEOUT, device_id_of, lock};
use super::client::pull_missing_from_peer;
use super::{
    ActiveConn, FRAME_PING, FRAME_PONG, Transport, lan_address, nearby_lan_address,
    send_flick_symbols, send_full_sync, send_metadata, send_phrases,
};
use crate::channel::{Opening, connect_mode};
use crate::error::SyncError;
use crate::peers::Peer;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) fn dial_lan_persistent(
    shared: &Shared,
    peer: &Peer,
    addr: SocketAddr,
) -> Result<Transport, SyncError> {
    let stream = TcpStream::connect_timeout(&addr, LAN_CONNECT_TIMEOUT)?;
    crate::tcp::configure(&stream)?;
    let control = stream.try_clone()?;
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;
    let channel = connect_mode(
        stream,
        &shared.identity,
        |key| device_id_of(key) == peer.device_id,
        Opening::Persistent,
    )?;
    control.set_read_timeout(Some(PERSISTENT_IO_TIMEOUT))?;
    control.set_write_timeout(Some(PERSISTENT_IO_TIMEOUT))?;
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

/// 仅建立加密长连接（LAN 优先、中转兜底），不执行全量同步，供语音直输等低延迟通道立即发帧。
pub(super) fn open_persistent_fast(
    shared: &Shared,
    peer: &Peer,
) -> Result<ActiveConn, (SyncError, bool)> {
    let relay_ready =
        lock(&shared.relay).enabled && lock(&shared.relay_peers).contains(&peer.device_id);
    let known_relay = lock(&shared.routes)
        .get(&peer.device_id)
        .copied()
        .unwrap_or(false);
    let lan = if let Some(addr) = nearby_lan_address(shared, peer) {
        Some(addr)
    } else if known_relay && relay_ready {
        None
    } else {
        lan_address(shared, peer)
    };
    let mut lan_handshake_rejected = false;
    let channel = if let Some(addr) = lan {
        match dial_lan_persistent(shared, peer, addr) {
            Ok(channel) => Some(channel),
            Err(SyncError::NotPaired) => return Err((SyncError::NotPaired, false)),
            Err(err) => {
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
        Some(channel) => channel,
        None if !lan_handshake_rejected => match dial_relay_persistent(shared, peer) {
            Ok(channel) => channel,
            Err(SyncError::NotPaired) => return Err((SyncError::NotPaired, false)),
            Err(err) => {
                let relay_rejected = matches!(err, SyncError::Protocol(_) | SyncError::Handshake);
                return Err((err, relay_rejected));
            }
        },
        None => return Err((SyncError::Handshake, true)),
    };

    Ok(ActiveConn::new(channel))
}

pub(super) fn open_persistent_voice_asr_fast(
    shared: &Shared,
    peer: &Peer,
) -> Result<(ActiveConn, u32), (SyncError, bool)> {
    let mut conn = open_persistent_fast(shared, peer)?;
    let relay = conn.channel.is_relay();
    let started = Instant::now();
    let capabilities = send_metadata(shared, &mut conn).map_err(|err| {
        let rejected = matches!(err, SyncError::Protocol(_) | SyncError::Handshake);
        (err, rejected)
    })?;
    conn.apply_capabilities(capabilities);
    let rtt = (started.elapsed().as_millis() as u32).clamp(1, 9999);
    lock(&shared.routes).insert(peer.device_id.clone(), relay);
    shared.record_link(&peer.device_id, true);
    Ok((conn, rtt))
}

pub(super) fn finish_persistent_post_metadata(
    shared: &Shared,
    peer: &Peer,
    conn: &mut ActiveConn,
    rtt: u32,
) -> Result<FlickSyncPeerOutcome, (SyncError, bool)> {
    let relay = conn.channel.is_relay();
    if let Err(err) = send_full_sync(shared, conn) {
        return Err((err, false));
    }
    conn.channel
        .send(&[FRAME_PING])
        .map_err(|err| (err, false))?;
    let pong = conn
        .channel
        .receive_limited(16)
        .map_err(|err| (err, false))?;
    if pong.first().copied() != Some(FRAME_PONG) {
        return Err((SyncError::Protocol("bad pong".into()), false));
    }
    conn.last_ping_at = Instant::now();
    if pong.len() >= 9 {
        conn.supports_pull = true;
        let newest: [u8; 8] = pong[1..9]
            .try_into()
            .map_err(|_| (SyncError::Protocol("bad pong".into()), false))?;
        let remote_newest = i64::from_le_bytes(newest);
        let remote_digest = if pong.len() >= 16 {
            let digest: [u8; 7] = pong[9..16]
                .try_into()
                .map_err(|_| (SyncError::Protocol("bad pong".into()), false))?;
            Some(digest)
        } else {
            None
        };
        if remote_newest > i64::MIN || remote_digest.is_some() {
            pull_missing_from_peer(shared, peer, conn).map_err(|err| (err, false))?;
            conn.last_remote_newest = Some(remote_newest);
            conn.last_remote_digest = remote_digest;
            conn.pings_since_pull = 0;
        }
    }
    send_phrases(shared, conn).map_err(|err| (err, false))?;
    let flick_outcome =
        send_flick_symbols(shared, &peer.device_id, conn, true).map_err(|err| (err, false))?;
    lock(&shared.routes).insert(peer.device_id.clone(), relay);
    shared.record_link(&peer.device_id, true);
    shared.record_metrics(&peer.device_id, Some(rtt), true);
    Ok(flick_outcome)
}

pub(super) fn finish_persistent_handshake(
    shared: &Shared,
    peer: &Peer,
    conn: &mut ActiveConn,
) -> Result<(), (SyncError, bool)> {
    let started = Instant::now();
    let capabilities = send_metadata(shared, conn).map_err(|err| {
        let rejected = matches!(err, SyncError::Protocol(_) | SyncError::Handshake);
        (err, rejected)
    })?;
    conn.apply_capabilities(capabilities);
    let rtt = (started.elapsed().as_millis() as u32).clamp(1, 9999);
    finish_persistent_post_metadata(shared, peer, conn, rtt).map(|_| ())
}

pub(super) fn try_connect_persistent_with_flick(
    shared: &Shared,
    peer: &Peer,
) -> Result<(ActiveConn, FlickSyncPeerOutcome), (SyncError, bool)> {
    let (mut conn, rtt) = open_persistent_voice_asr_fast(shared, peer)?;
    let flick_outcome = finish_persistent_post_metadata(shared, peer, &mut conn, rtt)?;
    Ok((conn, flick_outcome))
}

pub(super) fn try_connect_persistent(
    shared: &Shared,
    peer: &Peer,
) -> Result<ActiveConn, (SyncError, bool)> {
    try_connect_persistent_with_flick(shared, peer).map(|(conn, _)| conn)
}
