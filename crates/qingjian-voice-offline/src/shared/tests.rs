use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use super::{SharedSlot, TrimUrgency, trim_slot_async};
use crate::OfflineError;

#[derive(Debug)]
struct FakeModel {
    id: usize,
}

struct SlowDrop {
    drop_started: Option<mpsc::Sender<()>>,
    allow_finish: Option<Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>>,
}

impl Drop for SlowDrop {
    fn drop(&mut self) {
        if let Some(tx) = self.drop_started.take() {
            let _ = tx.send(());
        }
        if let Some(gate) = self.allow_finish.take() {
            let (lock, cv) = &*gate;
            let mut ready = lock.lock().unwrap();
            while !*ready {
                ready = cv.wait(ready).unwrap();
            }
        }
    }
}

#[test]
fn acquire_loads_outside_lock_and_coalesces_singleflight() {
    let slot = Arc::new(SharedSlot::<FakeModel>::new());
    let dir = PathBuf::from("/tmp/qwen3-asr");
    let load_calls = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (gate_tx, gate_rx) = mpsc::channel();

    let s1 = Arc::clone(&slot);
    let d1 = dir.clone();
    let c1 = Arc::clone(&load_calls);
    let t1 = std::thread::spawn(move || {
        s1.acquire_with(d1, move || {
            c1.fetch_add(1, Ordering::SeqCst);
            entered_tx.send(()).unwrap();
            gate_rx.recv().unwrap();
            Ok(FakeModel { id: 1 })
        })
        .unwrap()
        .0
    });

    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let query_start = Instant::now();
    assert!(!slot.loaded());
    slot.touch();
    assert!(slot.is_ready_or_loading(&dir));
    assert!(query_start.elapsed() < Duration::from_millis(20));

    let s2 = Arc::clone(&slot);
    let d2 = dir.clone();
    let c2 = Arc::clone(&load_calls);
    let t2 = std::thread::spawn(move || {
        s2.acquire_with(d2, move || {
            c2.fetch_add(1, Ordering::SeqCst);
            Ok(FakeModel { id: 2 })
        })
        .unwrap()
        .0
    });

    gate_tx.send(()).unwrap();
    let m1 = t1.join().unwrap();
    let m2 = t2.join().unwrap();

    assert_eq!(load_calls.load(Ordering::SeqCst), 1);
    assert!(Arc::ptr_eq(&m1, &m2));
    assert_eq!(m1.id, 1);
    assert!(slot.loaded());
}

#[test]
fn failed_or_panicking_load_resets_state_and_wakes_waiters() {
    let slot = Arc::new(SharedSlot::<FakeModel>::new());
    let dir = PathBuf::from("/tmp/sensevoice");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (gate_tx, gate_rx) = mpsc::channel();

    let s1 = Arc::clone(&slot);
    let d1 = dir.clone();
    let t1 = std::thread::spawn(move || {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = s1.acquire_with(d1, move || -> Result<FakeModel, OfflineError> {
                entered_tx.send(()).unwrap();
                gate_rx.recv().unwrap();
                panic!("simulated loader panic");
            });
        }))
    });

    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let s2 = Arc::clone(&slot);
    let d2 = dir.clone();
    let t2 =
        std::thread::spawn(move || s2.acquire_with(d2, || Ok(FakeModel { id: 42 })).unwrap().0);

    gate_tx.send(()).unwrap();
    assert!(t1.join().unwrap().is_err());
    let m2 = t2.join().unwrap();
    assert_eq!(m2.id, 42);
    assert!(slot.loaded());

    let dir_err = PathBuf::from("/tmp/broken");
    let err = slot.acquire_with(dir_err.clone(), || Err(OfflineError::CreateFailed));
    assert!(matches!(err, Err(OfflineError::CreateFailed)));
    assert!(!slot.loaded());
    let ok = slot.acquire_with(dir_err, || Ok(FakeModel { id: 99 }));
    assert_eq!(ok.unwrap().0.id, 99);
}

#[test]
fn release_and_eviction_drop_recognizer_outside_lock() {
    let slot = Arc::new(SharedSlot::<SlowDrop>::new());
    let dir = PathBuf::from("/tmp/slow-drop");
    let (drop_tx, drop_rx) = mpsc::channel();
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));

    let (model, _) = slot
        .acquire_with(dir, || {
            Ok(SlowDrop {
                drop_started: Some(drop_tx),
                allow_finish: Some(Arc::clone(&gate)),
            })
        })
        .unwrap();
    drop(model);

    let s1 = Arc::clone(&slot);
    let release_thread = std::thread::spawn(move || {
        s1.release();
    });

    drop_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let query_start = Instant::now();
    assert!(!slot.loaded());
    slot.touch();
    assert!(query_start.elapsed() < Duration::from_millis(20));

    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    release_thread.join().unwrap();
}

#[test]
fn release_during_inflight_load_does_not_write_stale_model_back_to_ready() {
    let slot = Arc::new(SharedSlot::<FakeModel>::new());
    let dir = PathBuf::from("/tmp/inflight-release");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (gate_tx, gate_rx) = mpsc::channel();

    let s1 = Arc::clone(&slot);
    let d1 = dir.clone();
    let loader = std::thread::spawn(move || {
        s1.acquire_with(d1, move || {
            entered_tx.send(()).unwrap();
            gate_rx.recv().unwrap();
            Ok(FakeModel { id: 77 })
        })
        .unwrap()
    });

    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(slot.is_ready_or_loading(&dir));

    slot.release();
    assert!(!slot.loaded());
    assert!(!slot.is_ready_or_loading(&dir));

    gate_tx.send(()).unwrap();
    let (model, installed) = loader.join().unwrap();
    assert_eq!(model.id, 77);
    assert!(
        !installed,
        "superseded generation must not install into Ready"
    );
    assert!(!slot.loaded());
    assert!(!slot.is_ready_or_loading(&dir));
}

#[test]
fn concurrent_acquire_with_different_dirs_converges_to_second_dir() {
    let slot = Arc::new(SharedSlot::<FakeModel>::new());
    let dir_a = PathBuf::from("/tmp/model-a");
    let dir_b = PathBuf::from("/tmp/model-b");
    let (entered_a_tx, entered_a_rx) = mpsc::channel();
    let (gate_a_tx, gate_a_rx) = mpsc::channel();

    let sa = Arc::clone(&slot);
    let da = dir_a.clone();
    let ta = std::thread::spawn(move || {
        sa.acquire_with(da, move || {
            entered_a_tx.send(()).unwrap();
            gate_a_rx.recv().unwrap();
            Ok(FakeModel { id: 1 })
        })
        .unwrap()
    });

    entered_a_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let sb = Arc::clone(&slot);
    let db = dir_b.clone();
    let tb = std::thread::spawn(move || sb.acquire_with(db, || Ok(FakeModel { id: 2 })).unwrap());

    while slot.waiting_count() == 0 {
        std::thread::yield_now();
    }
    gate_a_tx.send(()).unwrap();

    let (ma, installed_a) = ta.join().unwrap();
    let (mb, installed_b) = tb.join().unwrap();
    assert_eq!(ma.id, 1);
    assert!(installed_a);
    assert_eq!(mb.id, 2);
    assert!(installed_b);
    assert!(slot.loaded());
    assert!(slot.is_ready_or_loading(&dir_b));
    assert!(!slot.is_ready_or_loading(&dir_a));

    let (cached, installed_cached) = slot
        .acquire_with(dir_b, || Ok(FakeModel { id: 3 }))
        .unwrap();
    assert_eq!(cached.id, 2);
    assert!(!installed_cached);
}

struct DropCounter {
    id: usize,
    drops: Arc<AtomicUsize>,
}

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn trim_idle_only_respects_min_idle_and_active_arc() {
    let slot = Arc::new(SharedSlot::<FakeModel>::new());
    let dir = PathBuf::from("/tmp/trim-idle");

    let (active, _) = slot
        .acquire_with(dir.clone(), || Ok(FakeModel { id: 1 }))
        .unwrap();
    let (evicted, acted) = slot.trim(TrimUrgency::IdleOnly {
        min_idle: Duration::ZERO,
    });
    assert!(evicted.is_none());
    assert!(!acted);
    assert!(slot.loaded());

    drop(active);

    let (evicted, acted) = slot.trim(TrimUrgency::IdleOnly {
        min_idle: Duration::from_secs(60),
    });
    assert!(evicted.is_none());
    assert!(!acted);
    assert!(slot.loaded());

    std::thread::sleep(Duration::from_millis(20));
    let (evicted, acted) = slot.trim(TrimUrgency::IdleOnly {
        min_idle: Duration::from_millis(10),
    });
    assert!(evicted.is_some());
    assert!(acted);
    assert!(!slot.loaded());

    let (entered_tx, entered_rx) = mpsc::channel();
    let (gate_tx, gate_rx) = mpsc::channel();
    let s1 = Arc::clone(&slot);
    let d1 = dir.clone();
    let loader = std::thread::spawn(move || {
        s1.acquire_with(d1, move || {
            entered_tx.send(()).unwrap();
            gate_rx.recv().unwrap();
            Ok(FakeModel { id: 2 })
        })
        .unwrap()
    });

    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let (evicted, acted) = slot.trim(TrimUrgency::IdleOnly {
        min_idle: Duration::ZERO,
    });
    assert!(evicted.is_none());
    assert!(!acted);
    assert!(slot.is_ready_or_loading(&dir));

    gate_tx.send(()).unwrap();
    let (model, installed) = loader.join().unwrap();
    assert_eq!(model.id, 2);
    assert!(installed);
    assert!(slot.loaded());
}

#[test]
fn trim_aggressive_during_active_session_evicts_slot_without_dropping_live_arc() {
    let slot = SharedSlot::<DropCounter>::new();
    let drops = Arc::new(AtomicUsize::new(0));
    let dir = PathBuf::from("/tmp/trim-active");

    let d1 = Arc::clone(&drops);
    let (live, _) = slot
        .acquire_with(dir, || Ok(DropCounter { id: 7, drops: d1 }))
        .unwrap();
    assert!(slot.loaded());
    assert_eq!(Arc::strong_count(&live), 2);

    let (evicted, acted) = slot.trim(TrimUrgency::Aggressive);
    assert!(acted);
    assert!(!slot.loaded());
    drop(evicted);

    assert_eq!(drops.load(Ordering::SeqCst), 0);
    assert_eq!(live.id, 7);
    assert_eq!(Arc::strong_count(&live), 1);

    drop(live);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

#[test]
fn trim_aggressive_during_loading_marks_evict_preserves_singleflight_and_recovers_on_error() {
    let slot = Arc::new(SharedSlot::<FakeModel>::new());
    let dir = PathBuf::from("/tmp/trim-loading");
    let inflight = Arc::new(AtomicUsize::new(0));
    let max_inflight = Arc::new(AtomicUsize::new(0));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (gate_tx, gate_rx) = mpsc::channel();

    let s1 = Arc::clone(&slot);
    let d1 = dir.clone();
    let i1 = Arc::clone(&inflight);
    let m1 = Arc::clone(&max_inflight);
    let t1 = std::thread::spawn(move || {
        s1.acquire_with(d1, move || {
            let cur = i1.fetch_add(1, Ordering::SeqCst) + 1;
            m1.fetch_max(cur, Ordering::SeqCst);
            entered_tx.send(()).unwrap();
            gate_rx.recv().unwrap();
            i1.fetch_sub(1, Ordering::SeqCst);
            Ok(FakeModel { id: 10 })
        })
        .unwrap()
    });

    entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    let (evicted, acted) = slot.trim(TrimUrgency::Aggressive);
    assert!(evicted.is_none());
    assert!(acted);
    assert!(slot.is_ready_or_loading(&dir));

    let s2 = Arc::clone(&slot);
    let d2 = dir.clone();
    let i2 = Arc::clone(&inflight);
    let m2 = Arc::clone(&max_inflight);
    let t2 = std::thread::spawn(move || {
        s2.acquire_with(d2, move || {
            let cur = i2.fetch_add(1, Ordering::SeqCst) + 1;
            m2.fetch_max(cur, Ordering::SeqCst);
            i2.fetch_sub(1, Ordering::SeqCst);
            Ok(FakeModel { id: 11 })
        })
        .unwrap()
    });

    while slot.waiting_count() == 0 {
        std::thread::yield_now();
    }
    assert_eq!(inflight.load(Ordering::SeqCst), 1);

    gate_tx.send(()).unwrap();
    let (model1, installed1) = t1.join().unwrap();
    let (model2, installed2) = t2.join().unwrap();
    assert_eq!(model1.id, 10);
    assert!(!installed1);
    assert_eq!(model2.id, 11);
    assert!(installed2);
    assert_eq!(max_inflight.load(Ordering::SeqCst), 1);

    slot.release();

    let (err_entered_tx, err_entered_rx) = mpsc::channel();
    let (err_gate_tx, err_gate_rx) = mpsc::channel();
    let s3 = Arc::clone(&slot);
    let d3 = dir.clone();
    let t3 = std::thread::spawn(move || {
        s3.acquire_with(d3, move || -> Result<FakeModel, OfflineError> {
            err_entered_tx.send(()).unwrap();
            err_gate_rx.recv().unwrap();
            Err(OfflineError::CreateFailed)
        })
    });

    err_entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let (evicted, acted) = slot.trim(TrimUrgency::Aggressive);
    assert!(evicted.is_none());
    assert!(acted);

    err_gate_tx.send(()).unwrap();
    assert!(matches!(
        t3.join().unwrap(),
        Err(OfflineError::CreateFailed)
    ));
    assert!(!slot.loaded());
    assert!(!slot.is_ready_or_loading(&dir));

    let (recovered, installed) = slot.acquire_with(dir, || Ok(FakeModel { id: 12 })).unwrap();
    assert_eq!(recovered.id, 12);
    assert!(installed);
    assert!(slot.loaded());
}

#[test]
fn trim_async_returns_immediately_without_blocking_caller_on_slow_drop() {
    let slot = SharedSlot::<SlowDrop>::new();
    let dir = PathBuf::from("/tmp/trim-async-slow-drop");
    let (drop_tx, drop_rx) = mpsc::channel();
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));

    let (model, _) = slot
        .acquire_with(dir, || {
            Ok(SlowDrop {
                drop_started: Some(drop_tx),
                allow_finish: Some(Arc::clone(&gate)),
            })
        })
        .unwrap();
    drop(model);

    let start = Instant::now();
    let acted = trim_slot_async(&slot, TrimUrgency::Aggressive);
    let elapsed = start.elapsed();

    assert!(acted);
    assert!(elapsed < Duration::from_millis(20), "elapsed: {elapsed:?}");
    assert!(!slot.loaded());

    drop_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    assert!(!trim_slot_async(&slot, TrimUrgency::Aggressive));

    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
}
