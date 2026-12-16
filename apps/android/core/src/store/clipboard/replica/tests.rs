//! 安卓剪贴板同步副本与图片落盘缓存一致性测试。

use super::*;

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("qj-android-sync-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn stamp_of<'a>(stamps: &'a [Stamp], text: &str) -> &'a Stamp {
    let id = content_id(RecordKind::Text, text.as_bytes());
    stamps.iter().find(|stamp| stamp.id == id).unwrap()
}

#[test]
fn received_millis_survive_the_second_only_history() {
    let dir = folder("millis");
    let mut replica = HistoryReplica::new(&dir, 10);
    let record = Record::text("from pc".into(), 1_700_000_000_123);
    replica.apply(record.clone()).unwrap();
    let stamps = replica.stamps().unwrap();
    assert_eq!(stamps, vec![record.stamp.clone()]);
    assert_eq!(replica.record(&record.stamp.id).unwrap(), Some(record));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn older_items_do_not_jump_to_the_top() {
    let dir = folder("order");
    let mut replica = HistoryReplica::new(&dir, 10);
    replica.apply(Record::text("new".into(), 9_000)).unwrap();
    replica.apply(Record::text("old".into(), 1_000)).unwrap();
    let history = ClipboardHistory::open(&dir);
    assert_eq!(history.entries()[0].text, "new");
    assert_eq!(history.entries()[1].text, "old");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn panel_delete_spreads_and_clear_only_forgets() {
    let dir = folder("delete");
    let replica = HistoryReplica::new(&dir, 10);
    let mut history = ClipboardHistory::open(&dir);
    history.add_at("gone", 1).unwrap();
    history.add_at("kept", 2).unwrap();
    replica.stamps().unwrap();

    mark_deleted(&dir, 1);
    history.remove(1).unwrap();
    let stamps = replica.stamps().unwrap();
    let gone = stamp_of(&stamps, "gone");
    assert!(gone.deleted && !gone.forgotten);

    history.clear().unwrap();
    let stamps = replica.stamps().unwrap();
    let kept = stamp_of(&stamps, "kept");
    assert!(kept.deleted && kept.forgotten);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn copying_again_after_a_delete_brings_it_back() {
    let dir = folder("again");
    let mut replica = HistoryReplica::new(&dir, 10);
    let record = Record::text("x".into(), 1_000);
    replica.apply(record.clone()).unwrap();
    replica
        .apply(Record::tombstone(
            Stamp {
                at: 2_000,
                ..record.stamp.clone()
            },
            RecordKind::Text,
        ))
        .unwrap();
    assert!(ClipboardHistory::open(&dir).entries().is_empty());
    replica.apply(Record::text("x".into(), 3_000)).unwrap();
    let stamps = replica.stamps().unwrap();
    assert!(!stamp_of(&stamps, "x").deleted);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn images_round_trip_with_their_bytes() {
    let dir = folder("image");
    let mut replica = HistoryReplica::new(&dir, 10);
    let record = Record::image(vec![1, 2, 3], "jpg".into(), 5_000);
    replica.apply(record.clone()).unwrap();
    assert_eq!(replica.record(&record.stamp.id).unwrap(), Some(record));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn text_too_long_to_store_is_not_asked_for_again() {
    let dir = folder("long");
    let mut replica = HistoryReplica::new(&dir, 10);
    let record = Record::text("好".repeat(MAX_CLIPBOARD_TEXT_CHARS + 1), 1_000);
    replica.apply(record.clone()).unwrap();
    assert!(ClipboardHistory::open(&dir).entries().is_empty());
    let stamps = replica.stamps().unwrap();
    assert!(stamps[0].forgotten);
    assert!(!record.stamp.newer_than(&stamps[0]));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn generation_change_refreshes_ready_cache() {
    let dir = folder("generation");
    let mut writer = HistoryReplica::new(&dir, 10);
    let record = Record::text("cached".into(), 1_000);
    writer.apply(record.clone()).unwrap();
    let reader = HistoryReplica::new(&dir, 10);
    assert_eq!(
        reader.record(&record.stamp.id).unwrap(),
        Some(record.clone())
    );
    {
        let mut cache = reader.cache.lock().unwrap();
        assert!(cache.ready);
        cache.history = ClipboardHistory::default();
        cache.generation = GENERATION.load(Ordering::Acquire).wrapping_sub(1);
    }
    assert_eq!(reader.record(&record.stamp.id).unwrap(), Some(record));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn same_second_same_length_history_rewrite_refreshes_reader() {
    let dir = folder("rewrite");
    let mut writer = HistoryReplica::new(&dir, 10);
    let first = Record::text("aaaa".into(), 1_000);
    writer.apply(first.clone()).unwrap();
    let reader = HistoryReplica::new(&dir, 10);
    assert_eq!(reader.record(&first.stamp.id).unwrap(), Some(first.clone()));
    let history_path = dir.join(CLIPBOARD_FILE);
    let before_len = std::fs::metadata(&history_path).unwrap().len();
    writer
        .apply(Record::tombstone(
            Stamp {
                at: 1_000,
                ..first.stamp.clone()
            },
            RecordKind::Text,
        ))
        .unwrap();
    let replacement = Record::text("bbbb".into(), 1_000);
    writer.apply(replacement.clone()).unwrap();
    assert_eq!(std::fs::metadata(&history_path).unwrap().len(), before_len);
    assert_eq!(
        reader.record(&replacement.stamp.id).unwrap(),
        Some(replacement)
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn file_mark_tracks_atomic_rewrite_with_same_length() {
    use std::os::unix::fs::MetadataExt;
    let dir = folder("mark");
    let path = dir.join("history");
    write_atomic_str(&path, "aaaa").unwrap();
    let first = file_mark(&path).unwrap();
    write_atomic_str(&path, "bbbb").unwrap();
    let metadata = std::fs::metadata(&path).unwrap();
    let second = file_mark(&path).unwrap();
    assert_eq!(first.len, second.len);
    assert_ne!(first.ino, second.ino);
    assert_eq!(second.dev, metadata.dev());
    assert_eq!(second.ino, metadata.ino());
    assert_eq!(second.ctime_nsec, metadata.ctime_nsec());
    assert_ne!(first, second);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn applied_image_id_is_cached_by_file_name() {
    let dir = folder("image-id");
    let mut replica = HistoryReplica::new(&dir, 10);
    let record = Record::image(vec![1, 2, 3], "jpg".into(), 5_000);
    replica.apply(record.clone()).unwrap();
    let (name, path) = {
        let cache = replica.cache.lock().unwrap();
        let entry = cache
            .history
            .entries()
            .iter()
            .find(|entry| entry.image.is_some())
            .unwrap();
        let name = entry.image.clone().unwrap();
        assert_eq!(cache.state.image_ids.get(&name), Some(&record.stamp.id));
        let path = dir.join("clipboard-images").join(&name);
        (name, path)
    };
    assert_eq!(replica.image_path(&record.stamp.id), Some(path.clone()));
    std::fs::remove_file(&path).unwrap();
    assert_eq!(replica.image_path(&record.stamp.id), Some(path));
    assert!(name.ends_with(".jpg"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn reconcile_drops_image_ids_no_longer_referenced_by_history() {
    let dir = folder("image-prune");
    let mut writer = HistoryReplica::new(&dir, 10);
    let record = Record::image(vec![9, 8, 7], "png".into(), 1_000);
    writer.apply(record.clone()).unwrap();
    let reader = HistoryReplica::new(&dir, 10);
    reader.stamps().unwrap();
    let name = {
        let cache = reader.cache.lock().unwrap();
        assert_eq!(cache.state.image_ids.len(), 1);
        cache.state.image_ids.keys().next().unwrap().clone()
    };
    writer
        .apply(Record::tombstone(
            Stamp {
                at: 2_000,
                ..record.stamp.clone()
            },
            RecordKind::Image,
        ))
        .unwrap();
    assert!(reader.record(&record.stamp.id).unwrap().is_some());
    let cache = reader.cache.lock().unwrap();
    assert!(!cache.state.image_ids.contains_key(&name));
    assert!(cache.state.image_ids.is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn failed_apply_leaves_cache_not_ready_until_reload() {
    let dir = folder("not-ready");
    let state_path = dir.join(STATE_FILE);
    std::fs::create_dir_all(&state_path).unwrap();
    let mut replica = HistoryReplica::new(&dir, 10);
    let record = Record::text("kept".into(), 1_000);
    assert!(replica.apply(record.clone()).is_err());
    assert!(!replica.cache.lock().unwrap().ready);
    std::fs::remove_dir_all(&state_path).unwrap();
    assert_eq!(replica.record(&record.stamp.id).unwrap(), Some(record));
    assert!(replica.cache.lock().unwrap().ready);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn missing_image_file_returns_none_and_does_not_break_relay_stamps() {
    let dir = folder("missing-image");
    let mut replica = HistoryReplica::new(&dir, 10);
    let image = Record::image(vec![10, 20, 30, 40], "png".into(), 1_000);
    let text = Record::text("still-valid".into(), 2_000);
    replica.apply(image.clone()).unwrap();
    replica.apply(text.clone()).unwrap();
    assert_eq!(replica.record_size(&image.stamp.id).unwrap(), Some(4));
    assert_eq!(
        replica.record_size(&text.stamp.id).unwrap(),
        Some("still-valid".len())
    );

    // 删除底层图片文件，模拟系统清理或异常丢失
    let path = replica.image_path(&image.stamp.id).unwrap();
    std::fs::remove_file(&path).unwrap();

    // 缺图必须优雅返回 Ok(None)，不得返回 Err 炸毁中转同步清单遍历
    assert_eq!(replica.record_size(&image.stamp.id).unwrap(), None);
    assert_eq!(replica.record(&image.stamp.id).unwrap(), None);
    let valid_ids: Vec<String> = replica
        .stamps()
        .unwrap()
        .into_iter()
        .filter(|stamp| replica.record_size(&stamp.id).unwrap().is_some())
        .map(|stamp| stamp.id)
        .collect();
    assert_eq!(valid_ids, vec![text.stamp.id]);
    std::fs::remove_dir_all(&dir).unwrap();
}
