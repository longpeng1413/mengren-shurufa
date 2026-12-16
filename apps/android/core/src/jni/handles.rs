//! 句柄不复用编号，表锁只负责定位，单个会话锁负责串行执行与销毁。

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

type Entry<T> = Arc<Mutex<Option<T>>>;

pub(super) struct HandleTable<T> {
    next: AtomicI64,

    entries: Mutex<HashMap<i64, Entry<T>>>,
}

impl<T> Default for HandleTable<T> {
    fn default() -> Self {
        Self {
            next: AtomicI64::new(1),
            entries: Mutex::new(HashMap::new()),
        }
    }
}

impl<T> HandleTable<T> {
    pub(super) fn insert(&self, value: T) -> Option<i64> {
        let token = self
            .next
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .ok()?;
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(token, Arc::new(Mutex::new(Some(value))));
        Some(token)
    }

    pub(super) fn with<R>(&self, token: i64, call: impl FnOnce(&mut T) -> R) -> Option<R> {
        let entry = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&token)
            .cloned()?;
        let mut value = entry.lock().unwrap_or_else(PoisonError::into_inner);
        value.as_mut().map(call)
    }

    pub(super) fn remove(&self, token: i64, dispose: impl FnOnce(T)) {
        let entry = self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&token);
        if let Some(entry) = entry {
            let value = entry.lock().unwrap_or_else(PoisonError::into_inner).take();
            if let Some(value) = value {
                dispose(value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_tokens_never_address_a_new_session() {
        let table = HandleTable::default();
        let old = table.insert(3).expect("first token");
        assert_eq!(table.with(0, |value| *value), None);
        table.remove(old, |value| assert_eq!(value, 3));
        table.remove(old, |_| panic!("duplicate disposal"));
        let fresh = table.insert(5).expect("next token");
        assert_ne!(old, fresh);
        assert_eq!(table.with(old, |value| *value), None);
        assert_eq!(table.with(fresh, |value| *value), Some(5));
    }

    #[test]
    fn concurrent_access_and_disposal_are_serialized() {
        let table = HandleTable::default();
        let token = table.insert(0).expect("handle token");
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..100 {
                        assert!(table.with(token, |value| *value += 1).is_some());
                    }
                });
            }
        });
        let (entered, enter) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                table.with(token, move |value| {
                    entered.send(()).expect("access started");
                    released.recv().expect("release access");
                    *value += 1;
                })
            });
            enter.recv().expect("access started");
            let remove = scope.spawn(|| table.remove(token, |value| assert_eq!(value, 401)));
            while table
                .entries
                .lock()
                .expect("table mutex")
                .contains_key(&token)
            {
                std::thread::yield_now();
            }
            assert!(table.with(token, |value| *value).is_none());
            release.send(()).expect("release access");
            remove.join().expect("disposal finished");
        });
    }
}
