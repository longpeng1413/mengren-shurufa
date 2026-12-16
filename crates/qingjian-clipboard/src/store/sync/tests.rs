//! 剪贴板 SQLite 存储与同步副本桥接测试。

use std::path::PathBuf;
use std::sync::Mutex;

use rusqlite::Connection;

use super::*;
use crate::kind::ClipFilter;

fn replica() -> StoreReplica {
    StoreReplica {
        store: ClipStore::with_connection(Connection::open_in_memory().unwrap(), 2).unwrap(),
        decode: |bytes| Some((bytes.to_vec(), vec![0])),
    }
}

fn plain(text: &str) -> Capture {
    Capture::text(text.to_owned(), String::new(), Vec::new())
}

#[test]
fn local_copies_and_received_records_share_ids() {
    let mut one = replica();
    one.store.add(&plain("hello"), 5).unwrap();
    let stamp = one.stamps().unwrap().remove(0);
    assert_eq!(stamp.id, Record::text("hello".into(), 5).stamp.id);
    let record = one.record(&stamp.id).unwrap().unwrap();
    assert!(record.is_consistent());

    let mut two = replica();
    two.apply(record).unwrap();
    assert_eq!(two.stamps().unwrap(), vec![stamp]);
}

#[test]
fn user_delete_spreads_but_eviction_only_forgets() {
    let mut store = replica();
    store.store.add(&plain("a"), 1).unwrap();
    store.store.add(&plain("b"), 2).unwrap();
    store.store.add(&plain("c"), 3).unwrap();
    let stamps = store.stamps().unwrap();
    let evicted = stamps
        .iter()
        .find(|stamp| stamp.id == Record::text("a".into(), 0).stamp.id)
        .unwrap();
    assert!(evicted.deleted && evicted.forgotten);

    let item = store
        .store
        .search("b", ClipFilter::All, 1)
        .unwrap()
        .remove(0);
    store.store.delete(&item.id, 9).unwrap();
    let id = Record::text("b".into(), 0).stamp.id;
    let stamps = store.stamps().unwrap();
    let deleted = stamps.iter().find(|stamp| stamp.id == id).unwrap();
    assert!(deleted.deleted && !deleted.forgotten);
    assert!(store.record(&id).unwrap().unwrap().is_consistent());
}

#[test]
fn remote_delete_erases_content_and_newer_copy_comes_back() {
    let mut store = replica();
    store.store.add(&plain("secret"), 1).unwrap();
    let stamp = store.stamps().unwrap().remove(0);
    let gone = Stamp {
        at: 2,
        ..stamp.clone()
    };
    store
        .apply(Record::tombstone(gone, RecordKind::Text))
        .unwrap();
    assert!(
        store
            .store
            .search("", ClipFilter::All, 9)
            .unwrap()
            .is_empty()
    );

    store.apply(Record::text("secret".into(), 3)).unwrap();
    let items = store.store.search("", ClipFilter::All, 9).unwrap();
    assert_eq!(items[0].text, "secret");
    assert_eq!(store.stamps().unwrap().len(), 1);
}

#[test]
fn converted_images_still_send_the_original_bytes() {
    let mut store = replica();
    store.decode = |_| Some((vec![9, 9], vec![1]));
    let jpeg = Record::image(vec![1, 2, 3], "jpg".into(), 4);
    let id = jpeg.stamp.id.clone();
    store.apply(jpeg).unwrap();
    let back = store.record(&id).unwrap().unwrap();
    assert!(back.is_consistent());
    assert_eq!(back.image, vec![1, 2, 3]);
    assert_eq!(back.extension, "jpg");
}

#[test]
fn editing_leaves_a_delete_for_the_old_text() {
    let mut store = replica();
    store.store.add(&plain("old"), 1).unwrap();
    let item = store
        .store
        .search("", ClipFilter::All, 1)
        .unwrap()
        .remove(0);
    store.store.edit_text(&item.id, "new", 2).unwrap();
    let stamps = store.stamps().unwrap();
    let old = Record::text("old".into(), 0).stamp.id;
    let new = Record::text("new".into(), 0).stamp.id;
    assert!(stamps.iter().any(|stamp| stamp.id == old && stamp.deleted));
    assert!(stamps.iter().any(|stamp| stamp.id == new && !stamp.deleted));
}

#[test]
fn v2_databases_keep_their_history() {
    let connection = Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE items (id TEXT PRIMARY KEY, device_id TEXT NOT NULL, kind TEXT NOT NULL,
                 text TEXT NOT NULL, source TEXT NOT NULL, fingerprint TEXT NOT NULL,
                 created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                 deleted INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE formats (item_id TEXT NOT NULL, name TEXT NOT NULL, data BLOB NOT NULL,
                 PRIMARY KEY (item_id, name));
             INSERT INTO items VALUES ('x', 'd', 'text', 'kept', '', 'f', 1, 1, 0);
             PRAGMA user_version = 2;",
        )
        .unwrap();
    let store = StoreReplica {
        store: ClipStore::with_connection(connection, 10).unwrap(),
        decode: |_| None,
    };
    let items = store.store.search("", ClipFilter::All, 9).unwrap();
    assert_eq!(items[0].text, "kept");
    assert_eq!(
        store.stamps().unwrap()[0].id,
        Record::text("kept".into(), 0).stamp.id
    );
}

#[test]
fn future_remote_timestamps_are_clamped_before_ordering() {
    let mut store = replica();
    let now = now_millis();
    let future = now + 24 * 60 * 60 * 1000;
    store
        .apply(Record::text("from skewed peer".into(), future))
        .unwrap();
    let stamps = store.stamps().unwrap();
    let stamp = stamps.first().unwrap();
    assert!(stamp.at <= now + 5 * 60 * 1000 + 1_000);
    assert!(stamp.at >= now - 1_000);
    // 本机随后复制的新内容仍能排到它前面。
    store
        .store
        .add(&plain("local now"), now_millis() + 6 * 60 * 1000)
        .unwrap();
    let items = store.store.search("", ClipFilter::All, 10).unwrap();
    assert_eq!(items[0].text, "local now");
}

static DECODE_PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

fn decode_while_writing(bytes: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let path = DECODE_PATH.lock().unwrap().clone()?;
    let writer = Connection::open(path).unwrap();
    writer
        .execute(
            "INSERT INTO meta (key, value) VALUES ('decode_probe', '1')",
            [],
        )
        .unwrap();
    Some((bytes.to_vec(), vec![0]))
}

#[test]
fn image_decode_runs_before_the_write_transaction() {
    let path =
        std::env::temp_dir().join(format!("qj-clip-store-decode-{}.db", std::process::id()));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    *DECODE_PATH.lock().unwrap() = Some(path.clone());
    let mut store = StoreReplica::open(&path, 10, decode_while_writing).unwrap();
    let record = Record::image(vec![1, 2, 3], "png".into(), 10);
    store.apply(record.clone()).unwrap();
    assert_eq!(store.record(&record.stamp.id).unwrap(), Some(record));
    let probe: i64 = store
        .store
        .connection
        .query_row(
            "SELECT COUNT(*) FROM meta WHERE key = 'decode_probe'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(probe, 1);
    *DECODE_PATH.lock().unwrap() = None;
    drop(store);
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}
