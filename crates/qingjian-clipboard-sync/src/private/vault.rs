//! 有界的单槽保险箱，取用即清空，不实现序列化。

use super::{Secret, Slot};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

const MAX_RECENT_HASHES: usize = 32;

fn hash_text(text: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    hasher.finalize().into()
}

pub struct PrivateVault {
    slot: Mutex<Option<Slot>>,

    accepting: AtomicBool,

    next_id: AtomicU64,

    /// 最近收过的 (peer, secret_id)；同一对长连接与回退短连接只接受一次。
    seen: Mutex<VecDeque<(String, String, Instant)>>,

    /// 最近接触过的私密文本 SHA-256 指纹，用于 120s 内拦截远控回声与剪贴板污染。
    recent_hashes: Mutex<VecDeque<([u8; 32], Instant)>>,
}

impl Default for PrivateVault {
    fn default() -> Self {
        Self {
            slot: Mutex::new(None),
            accepting: AtomicBool::new(true),
            next_id: AtomicU64::new(1),
            seen: Mutex::new(VecDeque::new()),
            recent_hashes: Mutex::new(VecDeque::new()),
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
        let digest = hash_text(secret.as_str());
        {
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
        }
        self.record_hash_at(digest, now);
        true
    }

    fn record_hash_at(&self, digest: [u8; 32], now: Instant) {
        let mut recent = self
            .recent_hashes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        recent.retain(|(_, at)| now.saturating_duration_since(*at) < super::LIFETIME);
        recent.retain(|(existing, _)| *existing != digest);
        while recent.len() >= MAX_RECENT_HASHES {
            recent.pop_front();
        }
        recent.push_back((digest, now));
    }

    pub fn remember_secret(&self, secret: &Secret) {
        self.remember_secret_at(secret, Instant::now());
    }

    pub(crate) fn remember_secret_at(&self, secret: &Secret, now: Instant) {
        self.record_hash_at(hash_text(secret.as_str()), now);
    }

    pub fn is_recent_secret(&self, text: &str) -> bool {
        self.is_recent_secret_at(text, Instant::now())
    }

    pub(crate) fn is_recent_secret_at(&self, text: &str, now: Instant) -> bool {
        let digest = hash_text(text);
        let mut recent = self
            .recent_hashes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        recent.retain(|(_, at)| now.saturating_duration_since(*at) < super::LIFETIME);
        recent.iter().any(|(existing, _)| *existing == digest)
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
        self.recent_hashes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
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
