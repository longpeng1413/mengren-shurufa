use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use super::SharedSlot;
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

    // 加载阻塞期间，loaded() 与 touch() 必须纳秒/微秒级返回，不被 838MB 加载持锁阻塞。
    let query_start = Instant::now();
    assert!(!slot.loaded());
    slot.touch();
    assert!(slot.is_ready_or_loading(&dir));
    assert!(query_start.elapsed() < Duration::from_millis(20));

    // 同目录并发请求单飞等待，不会触发第二次加载。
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

    // 返回 Err 同样清理状态并允许后续加载。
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

    // SlowDrop::drop 阻塞期间，loaded() 与 touch() 必须在锁外立即返回。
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

    // 加载尚未完成时外部触发 release()（如用户删除或切换模型）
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

    // dir_a 正在加载时，线程 B 请求不同目录 dir_b：先等待 A 结束，再替换并收敛到 dir_b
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
