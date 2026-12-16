//! 有界的单槽保险箱，取用即清空，不实现序列化。

use super::{Secret, Slot};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

pub struct PrivateVault {
    slot: Mutex<Option<Slot>>,

    accepting: AtomicBool,

    next_id: AtomicU64,

    /// 最近收过的 (peer, secret_id)；同一对长连接与回退短连接只接受一次。
    seen: Mutex<VecDeque<(String, String, Instant)>>,
}

impl Default for PrivateVault {
    fn default() -> Self {
        Self {
            slot: Mutex::new(None),
            accepting: AtomicBool::new(true),
            next_id: AtomicU64::new(1),
            seen: Mutex::new(VecDeque::new()),
        }
    }
}

impl PrivateVault {
    pub fn accepting(&self) -> bool {
        self.accepting.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn store(&self, secret: Secret, lifetime: Duration) -> bool {
        self.store_at(secret, lifetime, Instant::now())
    }

    pub(crate) fn store_at(&self, secret: Secret, lifetime: Duration, now: Instant) -> bool {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.accepting.load(Ordering::SeqCst) {
            return false;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        *slot = Some(Slot {
            id,
            secret,
            expires: now + lifetime.min(super::LIFETIME),
        });
        true
    }

    pub(crate) fn store_once(
        &self,
        peer_id: &str,
        secret_id: &str,
        secret: Secret,
        lifetime: Duration,
    ) -> bool {
        self.store_once_at(peer_id, secret_id, secret, lifetime, Instant::now())
    }

    pub(crate) fn store_once_at(
        &self,
        peer_id: &str,
        secret_id: &str,
        secret: Secret,
        lifetime: Duration,
        now: Instant,
    ) -> bool {
        if !self.accepting() {
            return false;
        }
        {
            let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            seen.retain(|(_, _, at)| now.saturating_duration_since(*at) < super::LIFETIME);
            if seen
                .iter()
                .any(|(peer, id, _)| peer == peer_id && id == secret_id)
            {
                return false;
            }
            if seen.len() >= 128 {
                seen.pop_front();
            }
            seen.push_back((peer_id.to_owned(), secret_id.to_owned(), now));
        }
        if !self.store_at(secret, lifetime, now) {
            let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(pos) = seen
                .iter()
                .rposition(|(peer, id, at)| peer == peer_id && id == secret_id && *at == now)
            {
                seen.remove(pos);
            }
            return false;
        }
        true
    }

    pub fn clear(&self) {
        self.slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }

    pub fn suspend(&self) {
        self.accepting
            .store(false, std::sync::atomic::Ordering::SeqCst);
        self.clear();
    }

    pub fn resume(&self) {
        self.accepting
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn expire(&self) {
        let _ = self.expire_at(Instant::now());
    }

    pub(crate) fn expire_at(&self, now: Instant) -> bool {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.as_ref().is_some_and(|value| value.expires <= now) {
            slot.take();
            true
        } else {
            false
        }
    }

    pub fn pending(&self) -> bool {
        self.pending_at(Instant::now())
    }

    pub(crate) fn pending_at(&self, now: Instant) -> bool {
        let _ = self.expire_at(now);
        self.slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    pub fn take(&self) -> Option<Secret> {
        self.take_at(Instant::now())
    }

    pub(crate) fn take_at(&self, now: Instant) -> Option<Secret> {
        self.slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .filter(|value| value.expires > now)
            .map(|value| value.secret)
    }

    /// 读取当前未过期的密码副本与槽位 ID，但不销毁，确保填入失败后可继续重试。
    pub fn peek(&self) -> Option<(u64, Secret)> {
        self.peek_at(Instant::now())
    }

    pub(crate) fn peek_at(&self, now: Instant) -> Option<(u64, Secret)> {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        let value = slot.as_ref()?;
        if value.expires <= now {
            slot.take();
            return None;
        }
        Some((value.id, value.secret.duplicate()))
    }

    /// 仅当槽位 ID 匹配且未过期时消费清除，避免误删刚刚到达的新密码。
    pub fn consume(&self, id: u64) -> bool {
        self.consume_at(id, Instant::now())
    }

    pub(crate) fn consume_at(&self, id: u64, now: Instant) -> bool {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.as_ref().is_some_and(|value| value.expires <= now) {
            slot.take();
            return false;
        }
        if slot.as_ref().is_some_and(|value| value.id == id) {
            slot.take();
            true
        } else {
            false
        }
    }
}

impl std::fmt::Debug for PrivateVault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PrivateVault([REDACTED])")
    }
}
