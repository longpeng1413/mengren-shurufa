//! 常驻长连接的建连与首次对账：局域网优先，中转兜底；握手用短超时，成功后切回常驻 I/O 超时。

use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use super::super::state::Shared;
use super::super::{LAN_CONNECT_TIMEOUT, PERSISTENT_IO_TIMEOUT, device_id_of, lock};
use super::client::pull_missing_from_peer;
use super::{
    ActiveConn, FRAME_PING, FRAME_PONG, Transport, lan_address, send_full_sync, send_metadata,
    send_phrases,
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

pub(super) fn try_connect_persistent(
    shared: &Shared,
    peer: &Peer,
) -> Result<ActiveConn, (SyncError, bool)> {
    let lan = lan_address(shared, peer);
    let mut lan_handshake_rejected = false;
    let channel = if let Some(addr) = lan {
        match dial_lan_persistent(shared, peer, addr) {
            Ok(channel) => Some(channel),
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

    let relay = channel.is_relay();
    let mut conn = ActiveConn {
        channel,
        pushed: Default::default(),
        supports_pull: false,
        last_remote_newest: None,
        phrases_v2: false,
    };
    let started = Instant::now();
    let capabilities = send_metadata(shared, &mut conn).map_err(|err| {
        let rejected = matches!(err, SyncError::Protocol(_) | SyncError::Handshake);
        (err, rejected)
    })?;
    conn.phrases_v2 = capabilities & crate::service::metadata::CAP_PHRASES_V2 != 0;
    let rtt = (started.elapsed().as_millis() as u32).clamp(1, 9999);
    if let Err(err) = send_full_sync(shared, &mut conn) {
        return Err((err, false));
    }
    // 探测对端是否支持 FRAME_PULL_REQ（旧版仅返回 1 字节 FRAME_PONG，不发送新帧以免断连）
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
    if pong.len() >= 9 {
        conn.supports_pull = true;
        let newest: [u8; 8] = pong[1..9]
            .try_into()
            .map_err(|_| (SyncError::Protocol("bad pong".into()), false))?;
        let remote_newest = i64::from_le_bytes(newest);
        if remote_newest > i64::MIN {
            pull_missing_from_peer(shared, peer, &mut conn).map_err(|err| (err, false))?;
            conn.last_remote_newest = Some(remote_newest);
        }
    }
    send_phrases(shared, &mut conn).map_err(|err| (err, false))?;
    lock(&shared.routes).insert(peer.device_id.clone(), relay);
    shared.record_link(&peer.device_id, true);
    shared.record_metrics(&peer.device_id, Some(rtt), true);
    Ok(conn)
}
