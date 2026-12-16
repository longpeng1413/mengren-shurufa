//! 只保存在内存的在线设备集合、8 秒待接通表与 RAII 槽位守卫。

use super::io_wait::DeadlineStream;
use crate::service::lock;
use std::collections::{HashMap, HashSet};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};
use tungstenite::WebSocket;

pub(super) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const PENDING_TTL: Duration = Duration::from_secs(8);
pub(super) const MAX_ONLINE: usize = 16;
pub(super) const MAX_PENDING: usize = 16;
// 6 台全互联设备会维持 6×5=30 对常驻 Persistent 连接；对齐旧版 48 槽真实容量，总 FD 仍远低于 LimitNOFILE=256。
pub(super) const MAX_BRIDGE_PAIRS: usize = 48;
pub(super) const THREAD_STACK_BYTES: usize = 256 * 1024;

/// 原子槽位 RAII 守卫，任何退出路径都会归还配额。
pub(super) struct SlotGuard {
    counter: Arc<AtomicUsize>,
}

impl SlotGuard {
    pub fn try_acquire(counter: &Arc<AtomicUsize>, limit: usize) -> Option<Self> {
        counter
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < limit).then_some(current + 1)
            })
            .ok()
            .map(|_| Self {
                counter: counter.clone(),
            })
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) struct PendingSession {
    pub target: String,

    pub caller: WebSocket<DeadlineStream>,

    pub expires_at: Instant,

    pub _slot: SlotGuard,
}

/// 暂存 `connect` 会话直到成功唤醒目标设备，若中途失败则在析构时自动撤回。
pub(super) struct PendingCommitGuard<'a> {
    broker: &'a Broker,

    session: Option<String>,
}

impl<'a> PendingCommitGuard<'a> {
    pub fn commit(mut self) {
        self.session = None;
    }
}

impl Drop for PendingCommitGuard<'_> {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            lock(&self.broker.pending).remove(&session);
        }
    }
}

#[derive(Default)]
pub(super) struct Broker {
    pub online_ids: Mutex<HashSet<String>>,

    pub pending: Mutex<HashMap<String, PendingSession>>,

    pub pending_slots: Arc<AtomicUsize>,

    pub bridge_slots: Arc<AtomicUsize>,

    #[cfg(test)]
    pub openings: Mutex<Vec<u8>>,

    #[cfg(test)]
    pub register_wakes: AtomicUsize,

    #[cfg(test)]
    pub bridge_wakes: AtomicUsize,

    #[cfg(test)]
    pub peer_broadcasts: AtomicUsize,

    #[cfg(test)]
    pub backpressure_hits: AtomicUsize,
}

impl Broker {
    pub fn online_count(&self) -> usize {
        lock(&self.online_ids).len()
    }

    pub fn are_both_online(&self, source: &str, target: &str) -> bool {
        let online = lock(&self.online_ids);
        online.contains(source) && online.contains(target)
    }

    pub fn sweep_expired_pending(&self, now: Instant) {
        lock(&self.pending).retain(|_, entry| entry.expires_at > now);
    }

    pub fn next_pending_expiry(&self) -> Option<Instant> {
        lock(&self.pending)
            .values()
            .map(|entry| entry.expires_at)
            .min()
    }

    pub fn stage_pending<'a>(
        &'a self,
        session: String,
        entry: PendingSession,
    ) -> PendingCommitGuard<'a> {
        lock(&self.pending).insert(session.clone(), entry);
        PendingCommitGuard {
            broker: self,
            session: Some(session),
        }
    }

    pub fn take_matching_pending(
        &self,
        session: &str,
        target: &str,
        now: Instant,
    ) -> Option<PendingSession> {
        let mut pending = lock(&self.pending);
        pending.retain(|_, entry| entry.expires_at > now);
        if pending
            .get(session)
            .is_some_and(|entry| entry.target == target)
        {
            pending.remove(session)
        } else {
            None
        }
    }
}
