//! 单轮对账协议单元测试与 128 轮确定性多端状态机仿真套件。

mod clipboard_sim;
mod delayed_peer;
mod phrase_sim;
mod pipe;
mod private_sim;
mod prng;

use std::collections::BTreeMap;
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

use super::wire::{ReceivedFrame, encode_record, receive_frame};
use super::{Replica, run_initiator, run_responder, wanted, wanted_at};
use crate::channel::{Opening, accept, connect, read_opening};
use crate::error::SyncError;
use crate::identity::Identity;
use crate::record::{MAX_FUTURE_SKEW_MS, Record, RecordKind, Stamp};

const RECORD_TAG: u8 = 3;

#[derive(Default)]
struct Memory(BTreeMap<String, Record>);

impl Memory {
    fn with(records: Vec<Record>) -> Self {
        Self(
            records
                .into_iter()
                .map(|record| (record.stamp.id.clone(), record))
                .collect(),
        )
    }
}

impl Replica for Memory {
    fn stamps(&self) -> Result<Vec<Stamp>, SyncError> {
        Ok(self.0.values().map(|record| record.stamp.clone()).collect())
    }

    fn record(&self, id: &str) -> Result<Option<Record>, SyncError> {
        Ok(self.0.get(id).cloned())
    }

    fn apply(&mut self, record: Record) -> Result<(), SyncError> {
        self.0.insert(record.stamp.id.clone(), record);
        Ok(())
    }
}

fn round(mut left: Memory, mut right: Memory) -> (Memory, Memory, usize, usize) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let (one, two) = (Identity::generate().unwrap(), Identity::generate().unwrap());
    let (finished, wait) = std::sync::mpsc::channel();
    let responder = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_opening(&mut stream).unwrap();
        let mut channel = accept(stream, &two, |_| true).unwrap();
        let applied = run_responder(&mut channel, &mut right, &mut |_| {}).unwrap();
        wait.recv().unwrap();
        (right, applied)
    });
    let stream = TcpStream::connect(address).unwrap();
    let mut channel = connect(stream, &one, |_| true).unwrap();
    let left_applied = run_initiator(&mut channel, &mut left, &mut |_| {}).unwrap();
    finished.send(()).unwrap();
    let (right, right_applied) = responder.join().unwrap();
    (left, right, left_applied, right_applied)
}

#[test]
fn each_side_gets_what_it_lacks() {
    let left = Memory::with(vec![Record::text("from win".into(), 1)]);
    let right = Memory::with(vec![Record::image(vec![1, 2, 3], "png".into(), 2)]);
    let (left, right, left_applied, right_applied) = round(left, right);
    assert_eq!((left_applied, right_applied), (1, 1));
    assert_eq!(left.0, right.0);
    assert_eq!(left.0.len(), 2);
}

#[test]
fn second_round_transfers_nothing() {
    let left = Memory::with(vec![Record::text("a".into(), 1)]);
    let (left, right, _, _) = round(left, Memory::default());
    let (_, _, left_applied, right_applied) = round(left, right);
    assert_eq!((left_applied, right_applied), (0, 0));
}

#[test]
fn newer_delete_wins_and_older_delete_loses() {
    let text = Record::text("secret".into(), 5);
    let newer = Record::tombstone(
        Stamp {
            at: 6,
            ..text.stamp.clone()
        },
        RecordKind::Text,
    );
    let (left, right, _, _) = round(Memory::with(vec![text.clone()]), Memory::with(vec![newer]));
    assert!(left.0[&text.stamp.id].stamp.deleted);
    assert!(left.0[&text.stamp.id].text.is_empty());
    assert!(right.0[&text.stamp.id].stamp.deleted);

    let older = Record::tombstone(
        Stamp {
            at: 4,
            ..text.stamp.clone()
        },
        RecordKind::Text,
    );
    let (left, right, _, _) = round(Memory::with(vec![text.clone()]), Memory::with(vec![older]));
    assert!(!left.0[&text.stamp.id].stamp.deleted);
    assert_eq!(right.0[&text.stamp.id].text, "secret");
}

#[test]
fn same_second_prefers_the_delete() {
    let text = Record::text("x".into(), 5);
    let delete = Record::tombstone(text.stamp.clone(), RecordKind::Text);
    let (left, right, _, _) = round(Memory::with(vec![text.clone()]), Memory::with(vec![delete]));
    assert!(left.0[&text.stamp.id].stamp.deleted);
    assert!(right.0[&text.stamp.id].stamp.deleted);
}

#[test]
fn forged_content_is_detected() {
    let mut record = Record::text("real".into(), 1);
    assert!(record.is_consistent());
    record.text = "forged".into();
    assert!(!record.is_consistent());
}

#[test]
fn forgetting_stays_local_and_does_not_bring_the_item_back() {
    let text = Record::text("old".into(), 5);
    let mut forgotten = Record::tombstone(
        Stamp {
            at: 6,
            ..text.stamp.clone()
        },
        RecordKind::Text,
    );
    forgotten.stamp.forgotten = true;
    let (left, right, left_applied, right_applied) = round(
        Memory::with(vec![text.clone()]),
        Memory::with(vec![forgotten]),
    );
    assert_eq!((left_applied, right_applied), (0, 0));
    assert!(!left.0[&text.stamp.id].stamp.deleted);
    assert!(right.0[&text.stamp.id].stamp.forgotten);
}

fn receive_frame_after(message: &[u8]) -> Result<ReceivedFrame, SyncError> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server_identity = Identity::generate().unwrap();
    let client_identity = Identity::generate().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Sync);
        let mut channel = accept(stream, &server_identity, |_| true).unwrap();
        receive_frame(&mut channel, RECORD_TAG, &mut |_, _| {})
    });
    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut channel = connect(stream, &client_identity, |_| true).unwrap();
    channel.send(message).unwrap();
    server.join().unwrap()
}

fn is_truncated_record(result: &Result<ReceivedFrame, SyncError>) -> bool {
    matches!(result, Err(SyncError::Protocol(message)) if message == "truncated record")
}

#[test]
fn streaming_receive_frame_reassembles_records_across_chunks() {
    let image = Record::image(
        (0..300_000_u32).map(|index| index as u8).collect(),
        "png".into(),
        5,
    );
    let encoded = encode_record(&image).unwrap();
    let mut message = vec![RECORD_TAG];
    message.extend_from_slice(&encoded);
    match receive_frame_after(&message).unwrap() {
        ReceivedFrame::Record(got) => assert_eq!(got, image),
        _ => panic!("image record with chunked content was not decoded"),
    }

    let text = Record::text("x".repeat(120_000), 6);
    let encoded = encode_record(&text).unwrap();
    let mut message = vec![RECORD_TAG];
    message.extend_from_slice(&encoded);
    match receive_frame_after(&message).unwrap() {
        ReceivedFrame::Record(got) => assert_eq!(got, text),
        _ => panic!("record with chunked header was not decoded"),
    }
}

#[test]
fn streaming_receive_frame_rejects_oversized_and_truncated_headers() {
    assert!(is_truncated_record(&receive_frame_after(&[
        RECORD_TAG, 0xff, 0xff, 0xff, 0xff
    ])));
    assert!(is_truncated_record(&receive_frame_after(&[
        RECORD_TAG, 0, 0, 0, 10, b'{'
    ])));
    assert!(is_truncated_record(&receive_frame_after(&[
        RECORD_TAG, 0, 0
    ])));
}

#[test]
fn streaming_receive_frame_accepts_empty_message_and_content_boundaries() {
    match receive_frame_after(&[]).unwrap() {
        ReceivedFrame::Frame(frame) => assert!(frame.is_empty()),
        _ => panic!("empty message should stay an empty frame"),
    }
    match receive_frame_after(&[RECORD_TAG]).unwrap() {
        ReceivedFrame::Frame(frame) => assert_eq!(frame, vec![RECORD_TAG]),
        _ => panic!("tag-only message should stay a frame"),
    }
    let empty = Record::image(Vec::new(), "png".into(), 7);
    let encoded = encode_record(&empty).unwrap();
    let mut message = vec![RECORD_TAG];
    message.extend_from_slice(&encoded);
    match receive_frame_after(&message).unwrap() {
        ReceivedFrame::Record(got) => assert_eq!(got, empty),
        _ => panic!("record without image bytes was not decoded"),
    }
}

#[test]
fn wanted_clamps_future_remote_timestamps() {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let local = Record::text("clock-skew".into(), now + 10 * 60 * 1000);
    let mut future = local.stamp.clone();
    future.at = now + 60 * 60 * 1000;
    future.deleted = true;
    assert!(wanted(std::slice::from_ref(&local.stamp), &[future.clone()]).is_empty());

    let recent = Stamp {
        at: now,
        ..local.stamp.clone()
    };
    assert_eq!(
        wanted(std::slice::from_ref(&recent), &[future]),
        vec![local.stamp.id]
    );
}

#[test]
fn clamped_fast_clock_entry_does_not_retransmit_as_wall_clock_advances() {
    let t0 = 1_700_000_000_000_i64;
    let fast_remote = Record::text("fast-node-item".into(), t0 + 10 * 60 * 1000);
    let mut local_clamped = fast_remote.stamp.clone();
    local_clamped.at = t0 + MAX_FUTURE_SKEW_MS;

    for delta_ms in [1_i64, 50, 1_000, 60_000, 299_999] {
        assert!(
            wanted_at(
                std::slice::from_ref(&local_clamped),
                std::slice::from_ref(&fast_remote.stamp),
                t0 + delta_ms
            )
            .is_empty(),
            "unexpected retransmit at +{delta_ms}ms"
        );
    }

    // 快时钟节点随后真正删除该条目时，删除墓碑仍必须正常穿透同步。
    let mut fast_deleted = fast_remote.stamp.clone();
    fast_deleted.at += 1_000;
    fast_deleted.deleted = true;
    assert_eq!(
        wanted_at(
            std::slice::from_ref(&local_clamped),
            std::slice::from_ref(&fast_deleted),
            t0 + 500
        ),
        vec![fast_remote.stamp.id]
    );
}

#[test]
fn forgotten_clamped_fast_clock_entry_is_not_resurrected_as_wall_clock_advances() {
    let t0 = 1_700_000_000_000_i64;
    let fast_remote = Record::text("fast-forgotten-item".into(), t0 + 10 * 60 * 1000);
    let mut local_forgotten = Stamp {
        at: t0 + MAX_FUTURE_SKEW_MS,
        deleted: true,
        forgotten: true,
        ..fast_remote.stamp.clone()
    };

    for delta_ms in [1_i64, 2_000, 60_000, 299_999] {
        assert!(
            wanted_at(
                std::slice::from_ref(&local_forgotten),
                std::slice::from_ref(&fast_remote.stamp),
                t0 + delta_ms
            )
            .is_empty(),
            "forgotten fast-clock item resurrected at +{delta_ms}ms"
        );
    }

    local_forgotten.forgotten = false;
    local_forgotten.at = t0;
    assert_eq!(
        wanted_at(
            std::slice::from_ref(&local_forgotten),
            std::slice::from_ref(&fast_remote.stamp),
            t0 + 2_000
        ),
        vec![fast_remote.stamp.id]
    );
}
