//! 有界的单槽保险箱，取用即清空，不实现序列化。

use super::{Secret, Slot};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

pub struct PrivateVault {
    slot: Mutex<Option<Slot>>,

    accepting: AtomicBool,

    next_id: AtomicU64,
}

impl Default for PrivateVault {
    fn default() -> Self {
        Self {
            slot: Mutex::new(None),
            accepting: AtomicBool::new(true),
            next_id: AtomicU64::new(1),
        }
    }
}

impl PrivateVault {
    pub fn accepting(&self) -> bool {
        self.accepting.load(Ordering::SeqCst)
    }
    pub(crate) fn store(&self, secret: Secret, lifetime: Duration) -> bool {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.accepting.load(Ordering::SeqCst) {
            return false;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        *slot = Some(Slot {
            id,
            secret,
            expires: Instant::now() + lifetime.min(super::LIFETIME),
        });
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
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        if slot
            .as_ref()
            .is_some_and(|value| value.expires <= Instant::now())
        {
            slot.take();
        }
    }

    pub fn pending(&self) -> bool {
        self.expire();
        self.slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    pub fn take(&self) -> Option<Secret> {
        self.slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .filter(|value| value.expires > Instant::now())
            .map(|value| value.secret)
    }

    /// 读取当前未过期的密码副本与槽位 ID，但不销毁，确保填入失败后可继续重试。
    pub fn peek(&self) -> Option<(u64, Secret)> {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
        let value = slot.as_ref()?;
        if value.expires <= Instant::now() {
            slot.take();
            return None;
        }
        Some((value.id, value.secret.duplicate()))
    }

    /// 仅当槽位 ID 匹配时消费清除，避免误删刚刚到达的新密码。
    pub fn consume(&self, id: u64) -> bool {
        let mut slot = self.slot.lock().unwrap_or_else(PoisonError::into_inner);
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
