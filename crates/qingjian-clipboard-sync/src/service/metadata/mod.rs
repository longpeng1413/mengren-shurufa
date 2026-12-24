//! 公钥认证后的名称交换。旧客户端拒绝未知模式时保留原配对和普通同步。

mod hello;
#[cfg(test)]
mod tests;

use super::{IO_TIMEOUT, SyncEvent, device_id_of, lock, state::Shared};
use crate::channel::{Opening, SecureChannel, accept, connect_mode};
use crate::{Peer, SyncError};
use hello::DeviceHello;
use std::io::{Read, Write};
use std::net::TcpStream;

pub(in crate::service) const CAP_PHRASES_V2: u32 = 1;
pub(in crate::service) const CAP_VOICE_ASR: u32 = 2;
pub(in crate::service) const CAP_VOICE_ASR_DPCM_DEFLATE: u32 = 4;
pub(in crate::service) const CAP_FLICK_SYMBOLS: u32 = 8;

pub(in crate::service) fn local_hello(shared: &Shared) -> Result<Vec<u8>, SyncError> {
    let mut capabilities = CAP_PHRASES_V2 | CAP_FLICK_SYMBOLS;
    if lock(&shared.voice_asr_handler).is_some() {
        capabilities |= CAP_VOICE_ASR | CAP_VOICE_ASR_DPCM_DEFLATE;
    }
    let own = DeviceHello {
        version: 1,
        name: shared.name.clone(),
        capabilities,
    };
    if !own.valid() {
        return Err(SyncError::Protocol("invalid local device name".into()));
    }
    Ok(serde_json::to_vec(&own)?)
}

pub(in crate::service) fn apply_remote_hello(
    remote_key: &[u8; 32],
    bytes: &[u8],
    shared: &Shared,
) -> Result<u32, SyncError> {
    let remote: DeviceHello = serde_json::from_slice(bytes)?;
    if !remote.valid() {
        return Err(SyncError::Protocol("invalid remote device name".into()));
    }
    lock(&shared.peer_caps).insert(device_id_of(remote_key), remote.capabilities);
    // 只更新仍在名单中的已认证公钥；发现广播或中转路由信息不能改配对显示名。
    let changed = lock(&shared.book).rename(remote_key, &remote.name)?;
    if changed {
        shared.emit(SyncEvent::NearbyChanged);
    }
    Ok(remote.capabilities)
}

fn exchange<S: Read + Write>(
    channel: &mut SecureChannel<S>,
    shared: &Shared,
) -> Result<(), SyncError> {
    channel.send(&local_hello(shared)?)?;
    let remote_key = *channel.remote();
    let bytes = channel.receive_limited(2048)?;
    apply_remote_hello(&remote_key, &bytes, shared)?;
    // 双方确认读完名称后再关连接，避免 Windows 最后一帧被 close 重置。
    channel.send(&[1])?;
    if channel.receive_limited(1)? != [1] {
        return Err(SyncError::Protocol(
            "invalid device name acknowledgement".into(),
        ));
    }
    Ok(())
}

pub(in crate::service) fn respond<S: Read + Write>(
    stream: S,
    shared: &Shared,
) -> Result<(), SyncError> {
    let mut channel = accept(stream, &shared.identity, |key| {
        lock(&shared.book).contains(key)
    })?;
    exchange(&mut channel, shared)
}

fn initiate<S: Read + Write>(stream: S, shared: &Shared, peer: &Peer) -> Result<(), SyncError> {
    let mut channel = connect_mode(
        stream,
        &shared.identity,
        |key| device_id_of(key) == peer.device_id,
        Opening::Metadata,
    )?;
    exchange(&mut channel, shared)
}

pub(in crate::service) fn sync_peer(shared: &Shared, peer: &Peer) {
    let address = lock(&shared.nearby)
        .get(&peer.device_id)
        .map(|value| value.address)
        .or_else(|| peer.last_address.as_deref()?.parse().ok());
    let lan = || -> Result<(), SyncError> {
        let address = address.ok_or(SyncError::Handshake)?;
        if super::local_ip::is_self_endpoint(address, shared.port) {
            return Err(SyncError::Handshake);
        }
        let stream = TcpStream::connect_timeout(&address, super::LAN_CONNECT_TIMEOUT)?;
        let _ = stream.set_nodelay(true);
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        initiate(stream, shared, peer)
    };
    if lan().is_err() && lock(&shared.relay_peers).contains(&peer.device_id) {
        let config = lock(&shared.relay).clone();
        if config.enabled {
            let _ =
                crate::relay::client::dial(&config, &shared.identity.device_id(), &peer.device_id)
                    .and_then(|stream| initiate(stream, shared, peer));
        }
    }
}
