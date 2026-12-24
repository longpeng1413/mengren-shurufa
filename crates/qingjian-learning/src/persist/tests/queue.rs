//! 持久化栅栏、溢出与异常恢复。

use std::path::PathBuf;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use super::{EncounterOp, FileJob, MAX_PENDING_APPEND_BYTES, PersistQueue, append_bounded};

#[test]
fn bounded_log_keeps_utf8_when_cutting_both_buffers() {
    let mut buf = "词".repeat(80_000) + "\n";
    append_bounded(&mut buf, &("日😀".repeat(9000) + "\n尾\n"), "test");
    assert!(buf.len() <= MAX_PENDING_APPEND_BYTES && buf.ends_with("尾\n"));
    append_bounded(&mut buf, &("世界😀".repeat(30_000) + "\n最后\n"), "test");
    assert_eq!(buf, "最后\n");
}

#[test]
fn encounter_backpressure_keeps_all_records() {
    let temp = crate::persist::tests::TempDir::new("timeline-cap");
    let path = temp.0.join("vocab-log.tsv");
    let queue = PersistQueue::spawn();
    let first = "中文😀\n".repeat(17_000);
    let second = "日文あ\n".repeat(17_000);
    let pause = queue.pause_for_test();
    queue.enqueue_encounter_op(path.clone(), EncounterOp::Append(first.clone()));
    thread::scope(|scope| {
        let (started, waiting) = mpsc::channel();
        let (sent, done) = mpsc::channel();
        let path = path.clone();
        let queue = &queue;
        let second = &second;
        scope.spawn(move || {
            started.send(()).expect("started");
            queue.enqueue_encounter_op(path, EncounterOp::Append(second.clone()));
            sent.send(()).expect("second accepted");
        });
        waiting.recv().expect("writer started");
        let blocked = done.recv_timeout(Duration::from_millis(30)).is_err();
        drop(pause);
        assert!(blocked);
        done.recv_timeout(Duration::from_secs(3))
            .expect("space opened");
    });
    queue.flush_blocking();
    assert_eq!(
        std::fs::read_to_string(path).expect("timeline"),
        first + &second
    );
}

#[test]
fn merged_generation_keeps_original_fence_until_execution_completes() {
    let queue = Arc::new(PersistQueue::spawn());
    let pause = queue.pause_for_test();
    let path = PathBuf::from("fence-key");
    queue.enqueue(path.clone(), FileJob::Custom(Box::new(|| {})));
    let (entered, executing) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    queue.enqueue(
        path,
        FileJob::Custom(Box::new(move || {
            entered.send(()).expect("job executing");
            blocked
                .recv_timeout(Duration::from_secs(3))
                .expect("release");
        })),
    );
    let (finished, result) = mpsc::channel();
    let waiter = Arc::clone(&queue);
    thread::spawn(move || {
        let state = waiter.inner.state.lock().expect("queue");
        waiter.wait_through(state, 1);
        finished.send(()).expect("flush complete");
    });
    assert!(result.recv_timeout(Duration::from_millis(25)).is_err());
    drop(pause);
    executing
        .recv_timeout(Duration::from_secs(3))
        .expect("worker entered");
    let still_blocked = result.recv_timeout(Duration::from_millis(25)).is_err();
    release.send(()).expect("release job");
    assert!(still_blocked);
    result
        .recv_timeout(Duration::from_secs(3))
        .expect("flush after completion");
}

#[test]
fn panicked_worker_job_releases_fence_and_worker_can_write_again() {
    let queue = Arc::new(PersistQueue::spawn());
    queue.enqueue(
        PathBuf::from("panic-key"),
        FileJob::Custom(Box::new(|| panic!("test task"))),
    );
    let (done, result) = mpsc::channel();
    thread::spawn(move || {
        queue.flush_blocking();
        queue.enqueue(
            PathBuf::from("next-key"),
            FileJob::Custom(Box::new(move || {
                done.send(()).expect("fence has released");
            })),
        );
    });
    result
        .recv_timeout(Duration::from_secs(3))
        .expect("continued after panic");
}

#[test]
fn pending_status_and_last_written_mtime_track_queue_lifecycle() {
    let temp = crate::persist::tests::TempDir::new("mtime-track");
    let path = temp.0.join("tracked.tsv");
    let queue = PersistQueue::spawn();
    assert!(!queue.is_path_pending(&path));
    assert!(queue.last_written_mtime(&path).is_none());

    let pause = queue.pause_for_test();
    queue.enqueue(path.clone(), FileJob::AtomicWrite("v1\n".to_owned()));
    assert!(queue.is_path_pending(&path));
    assert!(queue.last_written_mtime(&path).is_none());
    drop(pause);

    queue.flush_blocking();
    assert!(!queue.is_path_pending(&path));
    let disk_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert_eq!(queue.last_written_mtime(&path), Some(disk_mtime));

    let (entered, executing) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let write_path = path.clone();
    queue.enqueue(
        path.clone(),
        FileJob::Custom(Box::new(move || {
            entered.send(()).expect("in flight");
            blocked
                .recv_timeout(Duration::from_secs(3))
                .expect("release");
            std::fs::write(&write_path, "v2\n").expect("write v2");
        })),
    );
    executing
        .recv_timeout(Duration::from_secs(3))
        .expect("worker executing");
    assert!(queue.is_path_pending(&path));
    release.send(()).expect("release");

    queue.flush_blocking();
    assert!(!queue.is_path_pending(&path));
    let updated_mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert_eq!(queue.last_written_mtime(&path), Some(updated_mtime));
}
