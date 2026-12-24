//! [`SessionHub`]：每台已配对设备一条后台线程和一个命令通道，按名单补齐、移除与广播。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use super::super::lock;
use super::super::state::Shared;
use super::PeerCmd;
use crate::private::Secret;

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
        if shared.stop.load(std::sync::atomic::Ordering::Relaxed) {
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
                        .spawn(move || super::client::run_peer_session(shared_clone, id, rx))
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

    pub fn broadcast_except(&self, except: &str, cmd: impl Fn() -> PeerCmd) {
        let map = lock(&self.peers);
        for (device_id, handle) in map.iter() {
            if device_id != except {
                let _ = handle.tx.send(cmd());
            }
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
        device_id: &str,
        generation: u64,
        secret: Arc<Secret>,
        secret_id: String,
        expires: i64,
        claimed: Arc<AtomicBool>,
    ) -> Option<Receiver<bool>> {
        let (tx, rx) = channel();
        let map = lock(&self.peers);
        let handle = map.get(device_id)?;
        handle
            .tx
            .send(PeerCmd::PushPrivate {
                generation,
                secret,
                secret_id,
                expires,
                claimed,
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

    pub fn try_send_voice_asr(
        &self,
        shared: &Arc<Shared>,
        device_id: &str,
        req: super::super::voice_asr::VoiceAsrRequest,
    ) -> Option<
        Receiver<
            Result<
                super::super::voice_asr::VoiceAsrMeasured,
                super::super::voice_asr::VoiceAsrError,
            >,
        >,
    > {
        self.sync_peers(shared);
        let (tx, rx) = channel();
        let map = lock(&self.peers);
        let handle = map.get(device_id)?;
        handle.tx.send(PeerCmd::VoiceAsr { req, reply: tx }).ok()?;
        Some(rx)
    }

    pub fn try_sync_flick_symbols(
        &self,
        shared: &Arc<Shared>,
        device_id: &str,
    ) -> Option<Receiver<super::super::flick_symbols::FlickSyncPeerOutcome>> {
        self.sync_peers(shared);
        let (tx, rx) = channel();
        let map = lock(&self.peers);
        let handle = map.get(device_id)?;
        handle
            .tx
            .send(PeerCmd::SyncFlickSymbols { reply: tx })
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
