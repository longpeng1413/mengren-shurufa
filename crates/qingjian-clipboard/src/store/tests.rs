use rusqlite::Connection;

use super::ClipStore;
use crate::capture::{Capture, ClipFormat, FORMAT_HTML, FORMAT_THUMBNAIL};
use crate::kind::{ClipFilter, ClipKind};

fn store(limit: usize) -> ClipStore {
    ClipStore::with_connection(Connection::open_in_memory().unwrap(), limit).unwrap()
}

fn plain(text: &str) -> Capture {
    Capture::text(text.to_owned(), String::new(), Vec::new())
}

fn texts(store: &ClipStore, query: &str) -> Vec<String> {
    store
        .search(query, ClipFilter::All, 100)
        .unwrap()
        .into_iter()
        .map(|item| item.text)
        .collect()
}

#[test]
fn newest_first_and_repeats_move_to_front() {
    let mut store = store(10);
    store.add(&plain("a"), 1).unwrap();
    store.add(&plain("b"), 2).unwrap();
    store.add(&plain("a"), 3).unwrap();
    assert_eq!(texts(&store, ""), ["a", "b"]);
}

#[test]
fn blank_text_is_ignored_and_formatting_is_kept() {
    let mut store = store(10);
    store.add(&plain(" \n\t"), 1).unwrap();
    store.add(&plain("  fn main() {\n\t}\n"), 2).unwrap();
    assert_eq!(texts(&store, ""), ["  fn main() {\n\t}\n"]);
}

#[test]
fn search_treats_wildcards_literally() {
    let mut store = store(10);
    store.add(&plain("100% 完成"), 1).unwrap();
    store.add(&plain("100 完成"), 2).unwrap();
    store.add(&plain("Snake_Case"), 3).unwrap();
    assert_eq!(texts(&store, "0%"), ["100% 完成"]);
    assert_eq!(texts(&store, "e_c"), ["Snake_Case"]);
    assert_eq!(texts(&store, "完成").len(), 2);
}

#[test]
fn over_the_limit_drops_the_oldest_with_its_formats() {
    let mut store = store(2);
    store
        .add(&Capture::image(vec![1], vec![2], String::new()), 0)
        .unwrap();
    let image = store.search("", ClipFilter::Image, 1).unwrap().remove(0);
    store.add(&plain("b"), 1).unwrap();
    store.add(&plain("c"), 2).unwrap();
    assert_eq!(texts(&store, ""), ["c", "b"]);
    assert!(store.formats(&image.id).unwrap().is_empty());
}

#[test]
fn delete_erases_everything_but_keeps_a_tombstone() {
    let mut store = store(10);
    let html = vec![ClipFormat::new(FORMAT_HTML, b"<b>secret</b>".to_vec())];
    let capture = Capture::text("secret".to_owned(), "app.exe".to_owned(), html);
    store.add(&capture, 1).unwrap();
    let id = store.search("", ClipFilter::All, 1).unwrap().remove(0).id;
    store.delete(&id, 2).unwrap();
    assert!(texts(&store, "").is_empty());
    assert!(store.formats(&id).unwrap().is_empty());
    let (text, source, deleted): (String, String, i64) = store
        .connection
        .query_row(
            "SELECT text, source, deleted FROM items WHERE id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!((text.as_str(), source.as_str(), deleted), ("", "", 1));
    store.add(&capture, 3).unwrap();
    assert_ne!(store.search("", ClipFilter::All, 1).unwrap()[0].id, id);
}

#[test]
fn ids_stay_unique_across_inserts() {
    let mut store = store(10);
    store.add(&plain("a"), 1).unwrap();
    store.add(&plain("b"), 2).unwrap();
    let items = store.search("", ClipFilter::All, 10).unwrap();
    assert_ne!(items[0].id, items[1].id);
    assert!(items[0].id.starts_with(&store.device_id));
}

#[test]
fn kinds_are_classified_and_filtered() {
    let mut store = store(10);
    store.add(&plain("plain"), 1).unwrap();
    let html = vec![ClipFormat::new(FORMAT_HTML, b"<b>rich</b>".to_vec())];
    store
        .add(&Capture::text("rich".to_owned(), String::new(), html), 2)
        .unwrap();
    store.add(&plain("fn main() {\n    run();\n}"), 3).unwrap();
    store
        .add(&Capture::image(vec![1], vec![2], String::new()), 4)
        .unwrap();
    let paths = ["C:\\a.txt".to_owned()];
    store
        .add(&Capture::files(&paths, vec![9], String::new(), None), 5)
        .unwrap();
    let kinds = |filter| -> Vec<ClipKind> {
        store
            .search("", filter, 10)
            .unwrap()
            .into_iter()
            .map(|item| item.kind)
            .collect()
    };
    assert_eq!(kinds(ClipFilter::All).len(), 5);
    assert_eq!(kinds(ClipFilter::Text), [ClipKind::Rich, ClipKind::Text]);
    assert_eq!(kinds(ClipFilter::Code), [ClipKind::Code]);
    assert_eq!(kinds(ClipFilter::Image), [ClipKind::Image]);
    assert_eq!(kinds(ClipFilter::Files), [ClipKind::Files]);
}

#[test]
fn same_image_with_another_thumbnail_is_the_same_item() {
    let mut store = store(10);
    store
        .add(&Capture::image(vec![1], vec![2], String::new()), 1)
        .unwrap();
    store
        .add(&Capture::image(vec![1], vec![3], String::new()), 2)
        .unwrap();
    let items = store.search("", ClipFilter::All, 10).unwrap();
    assert_eq!(items.len(), 1);
    let thumbnail = store.format(&items[0].id, FORMAT_THUMBNAIL).unwrap();
    assert_eq!(thumbnail, Some(vec![2]));
}

#[test]
fn editing_replaces_the_text_and_drops_stale_formats() {
    let mut store = store(10);
    let html = vec![ClipFormat::new(FORMAT_HTML, b"<b>old</b>".to_vec())];
    store
        .add(&Capture::text("old".to_owned(), String::new(), html), 1)
        .unwrap();
    let id = store.search("", ClipFilter::All, 1).unwrap().remove(0).id;
    store.edit_text(&id, "fn new() {\n    go();\n}", 2).unwrap();
    let item = store.search("", ClipFilter::All, 1).unwrap().remove(0);
    assert_eq!(item.id, id);
    assert_eq!(item.kind, ClipKind::Code);
    assert_eq!(item.updated_at, 2);
    assert!(store.formats(&id).unwrap().is_empty());
}

#[test]
fn touching_moves_an_item_to_the_front() {
    let mut store = store(10);
    store.add(&plain("a"), 1).unwrap();
    store.add(&plain("b"), 2).unwrap();
    let last = store.search("", ClipFilter::All, 10).unwrap().remove(1);
    store.touch(&last.id, 3).unwrap();
    assert_eq!(texts(&store, ""), ["a", "b"]);
}

#[test]
fn clear_removes_everything_but_keeps_tombstones() {
    let path = std::env::temp_dir().join(format!("qj-clip-clear-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut store = ClipStore::open(&path, 10).unwrap();
    let capture = Capture::text(
        "QJ-very-secret".to_owned(),
        "app.exe".to_owned(),
        Vec::new(),
    );
    store.add(&capture, 1).unwrap();
    assert_eq!(store.search("", ClipFilter::All, 10).unwrap().len(), 1);
    store.clear(2).unwrap();
    assert!(store.search("", ClipFilter::All, 10).unwrap().is_empty());
    let tombstones: i64 = store
        .connection
        .query_row(
            "SELECT COUNT(*) FROM items WHERE deleted = 1 AND fingerprint = ''",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tombstones, 1);
    // 同样的内容再复制是新的一条
    store.add(&capture, 3).unwrap();
    store.clear(4).unwrap();
    drop(store);
    let bytes = std::fs::read(&path).unwrap();
    assert!(!bytes.windows(14).any(|window| window == b"QJ-very-secret"));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn too_long_text_is_skipped_not_truncated() {
    let mut store = ClipStore::with_connection(Connection::open_in_memory().unwrap(), 10).unwrap();
    let longest = "好".repeat(crate::capture::MAX_TEXT_CHARS);
    store
        .add(
            &Capture::text(longest.clone(), String::new(), Vec::new()),
            1,
        )
        .unwrap();
    store
        .add(
            &Capture::text(format!("{longest}好"), String::new(), Vec::new()),
            2,
        )
        .unwrap();
    let items = store.search("", ClipFilter::All, 10).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0].text.chars().count(),
        crate::capture::MAX_TEXT_CHARS
    );
}

#[test]
fn oldest_items_go_first_when_over_the_size_budget() {
    let mut store = ClipStore::with_connection(Connection::open_in_memory().unwrap(), 100).unwrap();
    store.byte_limit = 100;
    let image = |byte: u8| Capture::image(vec![byte; 60], vec![byte; 1], String::new());
    store.add(&image(1), 1).unwrap();
    store.add(&image(2), 2).unwrap();
    store.add(&image(3), 3).unwrap();
    let items = store.search("", ClipFilter::All, 10).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(
        store
            .format(&items[0].id, crate::capture::FORMAT_PNG)
            .unwrap()
            .unwrap()[0],
        3
    );
    let left: i64 = store
        .connection
        .query_row("SELECT COUNT(*) FROM formats", [], |row| row.get(0))
        .unwrap();
    assert_eq!(left, 2);
    // 单独一条超了也留着：刚复制的不能一记就丢
    store
        .add(&Capture::image(vec![9; 500], vec![9; 1], String::new()), 4)
        .unwrap();
    assert_eq!(store.search("", ClipFilter::All, 10).unwrap().len(), 1);
}

#[test]
fn lowering_the_limit_drops_the_oldest_at_once() {
    let mut store = ClipStore::with_connection(Connection::open_in_memory().unwrap(), 10).unwrap();
    for (index, text) in ["one", "two", "three"].into_iter().enumerate() {
        store.add(&plain(text), index as i64).unwrap();
    }
    store.set_limit(2, 9).unwrap();
    let items = store.search("", ClipFilter::All, 10).unwrap();
    let texts: Vec<_> = items.iter().map(|item| item.text.as_str()).collect();
    assert_eq!(texts, ["three", "two"]);
    store.set_limit(10, 10).unwrap();
    assert_eq!(store.search("", ClipFilter::All, 10).unwrap().len(), 2);
}

#[test]
fn image_info_reads_the_png_header() {
    let mut store = ClipStore::with_connection(Connection::open_in_memory().unwrap(), 10).unwrap();
    let mut png = vec![0; 16];
    png.extend_from_slice(&1920_u32.to_be_bytes());
    png.extend_from_slice(&1080_u32.to_be_bytes());
    png.extend_from_slice(&[0; 100]);
    let size = png.len() as u64;
    store
        .add(&Capture::image(png, vec![1], String::new()), 1)
        .unwrap();
    store
        .add(&Capture::image(vec![1, 2], vec![2], String::new()), 2)
        .unwrap();
    store.add(&plain("words"), 3).unwrap();
    let items = store.search("", ClipFilter::All, 10).unwrap();
    assert_eq!(
        store.image_info(&items[2].id).unwrap(),
        Some((1920, 1080, size))
    );
    // 存坏了的、不是图片的都没有
    assert_eq!(store.image_info(&items[1].id).unwrap(), None);
    assert_eq!(store.image_info(&items[0].id).unwrap(), None);
}

#[test]
fn delete_supersedes_an_item_with_a_future_timestamp() {
    let mut store = ClipStore::with_connection(Connection::open_in_memory().unwrap(), 10).unwrap();
    store
        .add(
            &Capture::text("remote".into(), String::new(), vec![]),
            10_000,
        )
        .unwrap();
    let id = store.search("", ClipFilter::All, 1).unwrap()[0].id.clone();
    store.delete(&id, 500).unwrap();
    let state: (bool, i64) = store
        .connection
        .query_row(
            "SELECT deleted,updated_at FROM items WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(state, (true, 10_001));
}

#[test]
fn clear_supersedes_items_with_future_timestamps() {
    let mut store = ClipStore::with_connection(Connection::open_in_memory().unwrap(), 10).unwrap();
    store
        .add(
            &Capture::text("remote".into(), String::new(), vec![]),
            10_000,
        )
        .unwrap();
    store
        .add(&Capture::text("local".into(), String::new(), vec![]), 300)
        .unwrap();
    store.clear(500).unwrap();
    let mut stamps: Vec<(bool, i64)> = store
        .connection
        .prepare("SELECT deleted,updated_at FROM items ORDER BY updated_at")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    stamps.sort_unstable();
    assert_eq!(stamps, [(true, 500), (true, 10_001)]);
}

#[test]
fn item_lookup_uses_the_local_key_and_skips_deleted() {
    let mut store = store(10);
    store.add(&plain("hello"), 1).unwrap();
    let listed = store.search("", ClipFilter::All, 1).unwrap().remove(0);
    let found = store.item(&listed.id).unwrap().expect("found by local id");
    assert_eq!(found.id, listed.id);
    assert_eq!(found.text, "hello");
    assert!(store.item("missing").unwrap().is_none());
    store.delete(&listed.id, 2).unwrap();
    assert!(store.item(&listed.id).unwrap().is_none());
}

#[test]
fn a_write_connection_waits_for_a_busy_database() {
    let path = std::env::temp_dir().join(format!("qj-clip-busy-write-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut writer = ClipStore::open(&path, 10).unwrap();
        writer.add(&plain("first"), 1).unwrap();
        let mut contender = ClipStore::open(&path, 10).unwrap();
        let transaction = writer.connection.transaction().unwrap();
        transaction
            .execute("INSERT INTO meta (key, value) VALUES ('busy', '1')", [])
            .unwrap();
        let handle = std::thread::spawn(move || {
            let result = contender.add(&plain("second"), 2);
            (contender, result)
        });
        std::thread::sleep(std::time::Duration::from_millis(150));
        transaction.commit().unwrap();
        let (contender, result) = handle.join().unwrap();
        result.unwrap();
        assert_eq!(texts(&contender, ""), ["second", "first"]);
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn a_read_only_connection_waits_for_a_busy_database() {
    let path = std::env::temp_dir().join(format!("qj-clip-busy-read-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut store = ClipStore::open(&path, 10).unwrap();
        store.add(&plain("fixture"), 1).unwrap();
        drop(store);
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let reader_path = path.clone();
        let handle = std::thread::spawn(move || {
            let reader = ClipStore::open_read_only(&reader_path).unwrap();
            texts(&reader, "")
        });
        std::thread::sleep(std::time::Duration::from_millis(150));
        writer.execute_batch("COMMIT").unwrap();
        assert_eq!(handle.join().unwrap(), ["fixture"]);
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn readonly_connection_observes_commits_without_creating_a_database() {
    let path = std::env::temp_dir().join(format!("qj-clip-cache-read-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    assert!(ClipStore::open_read_only(&path).is_err());
    {
        let mut writer = ClipStore::open(&path, 10).unwrap();
        let reader = ClipStore::open_read_only(&path).unwrap();
        let version = reader.data_version().unwrap();
        writer.add(&plain("fixture"), 1).unwrap();
        assert_ne!(reader.data_version().unwrap(), version);
        assert_eq!(texts(&reader, ""), ["fixture"]);
    }
    std::fs::remove_file(&path).unwrap();
}

fn remove_database(path: &std::path::Path) {
    for suffix in ["", "-wal", "-shm"] {
        let target = if suffix.is_empty() {
            path.to_path_buf()
        } else {
            std::path::PathBuf::from(format!("{}{suffix}", path.display()))
        };
        let _ = std::fs::remove_file(target);
    }
}

#[test]
fn wal_mode_and_synchronous_normal_are_enabled() {
    let path = std::env::temp_dir().join(format!("qj-clip-wal-{}.db", std::process::id()));
    remove_database(&path);
    {
        let store = ClipStore::open(&path, 10).unwrap();
        let journal: String = store
            .connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal.to_ascii_lowercase(), "wal");
        let sync: i64 = store
            .connection
            .query_row("PRAGMA synchronous", [], |row| row.get(0))
            .unwrap();
        assert_eq!(sync, 1);
        let secure: i64 = store
            .connection
            .query_row("PRAGMA secure_delete", [], |row| row.get(0))
            .unwrap();
        assert_eq!(secure, 1);
    }
    {
        let reader = ClipStore::open_read_only(&path).unwrap();
        let journal: String = reader
            .connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal.to_ascii_lowercase(), "wal");
    }
    remove_database(&path);
}

#[test]
fn wal_readers_keep_reading_while_writer_commits() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let path = std::env::temp_dir().join(format!("qj-clip-wal-rw-{}.db", std::process::id()));
    remove_database(&path);
    {
        let mut writer = ClipStore::open(&path, 200).unwrap();
        writer.add(&plain("seed"), 1).unwrap();
        drop(writer);
        let reader_path = path.clone();
        let done = Arc::new(AtomicBool::new(false));
        let reader_done = done.clone();
        let reader = std::thread::spawn(move || {
            let store = ClipStore::open_read_only(&reader_path).unwrap();
            while !reader_done.load(Ordering::Relaxed) {
                let items = store.search("", ClipFilter::All, 200).unwrap();
                assert!(!items.is_empty());
            }
        });
        let mut writer = ClipStore::open(&path, 200).unwrap();
        for index in 0..50 {
            writer
                .add(&plain(&format!("concurrent-{index}")), 10 + index)
                .unwrap();
        }
        done.store(true, Ordering::Relaxed);
        reader.join().unwrap();
        assert_eq!(texts(&writer, "").len(), 51);
    }
    remove_database(&path);
}
