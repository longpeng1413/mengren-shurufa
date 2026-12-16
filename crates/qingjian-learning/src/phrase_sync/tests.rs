//! 同步合并、重复、删除、本机并发编辑与坏文件保护。

use super::*;
use crate::PhraseBook;

fn directory(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("phrase-sync-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn merges_groups_codes_and_preserves_local_deletion() {
    let dir = directory("merge");
    let sync = SyncedPhrases::new(&dir);
    let coded = Phrase {
        text: "第一行\n第二行 {date}".into(),
        group: "工作".into(),
        code: "hello".into(),
        weight: 77,
        enabled: false,
    };
    let mut uncoded = coded.clone();
    uncoded.code.clear();
    uncoded.text = "点击填写".into();
    assert_eq!(sync.receive(&[coded.clone(), uncoded.clone()]).unwrap(), 2);
    assert_eq!(sync.receive(std::slice::from_ref(&coded)).unwrap(), 0);
    let mut book = PhraseBook::open(&dir);
    assert_eq!(book.phrases(), &[coded.clone(), uncoded]);
    assert_eq!(book.custom_phrases()[0].weight, 77);
    assert!(!book.custom_phrases()[0].enabled);
    book.remove(0).unwrap();
    sync.receive(std::slice::from_ref(&coded)).unwrap();
    assert_eq!(PhraseBook::open(&dir).phrases().len(), 1);
    book.add(&coded.text, &coded.group, &coded.code).unwrap();
    assert_eq!(PhraseBook::open(&dir).phrases().len(), 2);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn rejects_invalid_batch_without_partial_write_or_corrupt_overwrite() {
    let dir = directory("reject");
    let sync = SyncedPhrases::new(&dir);
    let good = Phrase::from_custom(&CustomPhrase::new("ok", "fixture"));
    let mut bad = good.clone();
    bad.code = "UPPER".into();
    assert!(sync.receive(&[good.clone(), bad]).is_err());
    assert!(!dir.join("phrase-sync.json").exists());
    std::fs::write(dir.join("phrase-sync.json"), "damaged fixture").unwrap();
    assert!(sync.receive(&[good]).is_err());
    assert_eq!(
        std::fs::read_to_string(dir.join("phrase-sync.json")).unwrap(),
        "damaged fixture"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn network_receive_does_not_overwrite_a_concurrent_local_edit() {
    let dir = directory("concurrent");
    let sync = SyncedPhrases::new(&dir);
    let mut book = PhraseBook::open(&dir);
    book.add("local", "", "aa").unwrap();
    sync.receive(&[Phrase::from_custom(&CustomPhrase::new(
        "aa",
        "remote conflict",
    ))])
    .unwrap();
    book.update(0, "edited locally", "", "aa").unwrap();
    let reopened = PhraseBook::open(&dir);
    assert_eq!(reopened.phrases().len(), 2);
    assert_eq!(reopened.phrases()[0].text, "edited locally");
    assert_eq!(reopened.phrases()[1].text, "remote conflict");
    std::fs::remove_dir_all(dir).unwrap();
}

fn fixture(
    text: &str,
    group: &str,
    weight: u32,
    enabled: bool,
    at: i64,
    deleted: bool,
) -> SyncedPhrase {
    let phrase = Phrase {
        text: text.into(),
        group: group.into(),
        code: "aa".into(),
        weight,
        enabled,
    };
    if deleted {
        SyncedPhrase::tombstone(&phrase, at)
    } else {
        SyncedPhrase::live(&phrase, at)
    }
}

#[test]
fn v2_add_edit_delete_converges_across_three_devices() {
    let dirs: Vec<_> = (0..3)
        .map(|i| directory(&format!("v2-converge-{i}")))
        .collect();
    let syncs: Vec<_> = dirs.iter().map(|dir| SyncedPhrases::new(dir)).collect();
    let added = fixture("一起吃饭", "工作", 10, true, 100, false);
    assert_eq!(
        syncs[1].receive_v2(std::slice::from_ref(&added)).unwrap(),
        1
    );
    assert_eq!(
        syncs[2].receive_v2(std::slice::from_ref(&added)).unwrap(),
        1
    );

    let edited = fixture("一起吃饭", "生活", 55, false, 200, false);
    assert_eq!(
        syncs[0].receive_v2(std::slice::from_ref(&edited)).unwrap(),
        1
    );
    assert_eq!(
        syncs[2].receive_v2(std::slice::from_ref(&edited)).unwrap(),
        1
    );
    let on_zero = syncs[0].v2_snapshot(&[]).unwrap().remove(0);
    assert_eq!(on_zero.group, "生活");
    assert_eq!(on_zero.weight, 55);
    assert!(!on_zero.enabled);

    let deleted = fixture("一起吃饭", "生活", 55, false, 300, true);
    assert_eq!(
        syncs[0].receive_v2(std::slice::from_ref(&deleted)).unwrap(),
        1
    );
    assert_eq!(
        syncs[1].receive_v2(std::slice::from_ref(&deleted)).unwrap(),
        1
    );
    assert_eq!(
        syncs[2].receive_v2(std::slice::from_ref(&deleted)).unwrap(),
        1
    );
    for sync in &syncs {
        assert!(
            sync.v2_snapshot(&[])
                .unwrap()
                .iter()
                .all(|entry| entry.deleted)
        );
    }
    // 迟到的旧 live 快照不能把删除复活；更新的 live 才能。
    assert_eq!(
        syncs[1].receive_v2(std::slice::from_ref(&edited)).unwrap(),
        0
    );
    let revived = fixture("一起吃饭", "生活", 55, false, 400, false);
    assert_eq!(
        syncs[1].receive_v2(std::slice::from_ref(&revived)).unwrap(),
        1
    );
    assert_eq!(syncs[1].v2_snapshot(&[]).unwrap().len(), 1);
    assert!(!syncs[1].v2_snapshot(&[]).unwrap()[0].deleted);
    for dir in dirs {
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[test]
fn v2_order_of_arrival_does_not_change_winner() {
    let one_dir = directory("v2-order-one");
    let two_dir = directory("v2-order-two");
    let old = fixture("同一时刻", "旧", 10, true, 1_000, false);
    let new = fixture("同一时刻", "新", 20, false, 2_000, false);
    let one = SyncedPhrases::new(&one_dir);
    one.receive_v2(&[old.clone(), new.clone()]).unwrap();
    let two = SyncedPhrases::new(&two_dir);
    two.receive_v2(&[new, old]).unwrap();
    assert_eq!(one.v2_snapshot(&[]).unwrap(), two.v2_snapshot(&[]).unwrap());
    std::fs::remove_dir_all(one_dir).unwrap();
    std::fs::remove_dir_all(two_dir).unwrap();
}

#[test]
fn v1_hidden_is_migrated_to_v2_tombstones_without_resurrection() {
    let dir = directory("v2-migrate-hidden");
    let keep = Phrase {
        text: "保留".into(),
        group: "默认".into(),
        code: "keep".into(),
        weight: 10,
        enabled: true,
    };
    let removed = Phrase {
        text: "已删".into(),
        group: "默认".into(),
        code: "gone".into(),
        weight: 10,
        enabled: true,
    };
    let unknown = Phrase {
        text: "旧版只留了隐藏 id".into(),
        group: "默认".into(),
        code: "".into(),
        weight: 10,
        enabled: true,
    };
    let unknown_id = SyncedPhrases::id(&unknown);
    std::fs::write(
        dir.join("phrase-sync.json"),
        serde_json::to_string(&vec![keep.clone(), removed.clone()]).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.join("phrase-sync-hidden.json"),
        serde_json::to_string(&vec![SyncedPhrases::id(&removed), unknown_id.clone()]).unwrap(),
    )
    .unwrap();
    let sync = SyncedPhrases::new(&dir);
    assert_eq!(sync.merged(&[]).unwrap(), vec![keep]);
    let migrated: Vec<SyncedPhrase> =
        serde_json::from_slice(&std::fs::read(dir.join("phrase-sync-v2.json")).unwrap()).unwrap();
    assert!(
        migrated
            .iter()
            .any(|entry| entry.id == unknown_id && entry.deleted)
    );
    assert!(
        migrated
            .iter()
            .any(|entry| entry.id == SyncedPhrases::id(&removed) && entry.deleted)
    );
    assert!(
        sync.merged(&[])
            .unwrap()
            .iter()
            .all(|phrase| phrase != &unknown)
    );
    // 旧端再次发来已删条目，不能复活。
    sync.receive(&[removed]).unwrap();
    assert_eq!(sync.merged(&[]).unwrap().len(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn v2_revival_clears_hidden_and_is_visible_in_merged() {
    let dir = directory("v2-revive");
    let sync = SyncedPhrases::new(&dir);
    let phrase = Phrase {
        text: "远端复活".into(),
        group: "默认".into(),
        code: "fh".into(),
        weight: 10,
        enabled: true,
    };
    let id = SyncedPhrases::id(&phrase);
    sync.hide(std::slice::from_ref(&phrase), &[]).unwrap();
    let hidden: Vec<String> =
        serde_json::from_slice(&std::fs::read(dir.join("phrase-sync-hidden.json")).unwrap())
            .unwrap();
    assert!(hidden.contains(&id));
    assert!(sync.merged(&[]).unwrap().is_empty());

    let revived = SyncedPhrase::live(&phrase, now_millis() + 60_000);
    assert_eq!(sync.receive_v2(std::slice::from_ref(&revived)).unwrap(), 1);
    let hidden: Vec<String> =
        serde_json::from_slice(&std::fs::read(dir.join("phrase-sync-hidden.json")).unwrap())
            .unwrap();
    assert!(!hidden.contains(&id));
    assert_eq!(sync.merged(&[]).unwrap(), vec![phrase.clone()]);
    assert_eq!(
        sync.merged(std::slice::from_ref(&phrase)).unwrap(),
        vec![phrase.clone()]
    );

    // 旧 hidden 文件残留也不能永久屏蔽 V2 里已复活的条目。
    std::fs::write(
        dir.join("phrase-sync-hidden.json"),
        serde_json::to_string(&vec![id]).unwrap(),
    )
    .unwrap();
    assert_eq!(sync.merged(&[]).unwrap(), vec![phrase]);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn v1_receive_does_not_count_entries_blocked_by_v2_tombstones() {
    let dir = directory("v1-tombstone-count");
    let sync = SyncedPhrases::new(&dir);
    let phrase = Phrase {
        text: "已删短语".into(),
        group: "默认".into(),
        code: "del".into(),
        weight: 10,
        enabled: true,
    };
    sync.hide(std::slice::from_ref(&phrase), &[]).unwrap();
    assert_eq!(sync.receive(std::slice::from_ref(&phrase)).unwrap(), 0);
    assert!(sync.merged(&[]).unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn legacy_migration_skips_damaged_entries_and_uses_low_timestamps() {
    let dir = directory("v1-migrate-tolerance");
    let keep = Phrase {
        text: "保留".into(),
        group: "默认".into(),
        code: "keep".into(),
        weight: 10,
        enabled: true,
    };
    let hidden_only = Phrase {
        text: "旧隐藏".into(),
        group: "默认".into(),
        code: "gone".into(),
        weight: 10,
        enabled: true,
    };
    let mut broken = keep.clone();
    broken.code = "UPPER".into();
    let hidden_id = SyncedPhrases::id(&hidden_only);
    let unknown_id = "b".repeat(64);
    std::fs::write(
        dir.join("phrase-sync.json"),
        serde_json::to_string(&serde_json::json!([
            keep.clone(),
            {"text": 7},
            broken.clone(),
        ]))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.join("phrase-sync-hidden.json"),
        serde_json::to_string(&serde_json::json!([
            5,
            "bad id",
            hidden_id.clone(),
            unknown_id.clone(),
        ]))
        .unwrap(),
    )
    .unwrap();
    let sync = SyncedPhrases::new(&dir);
    assert_eq!(sync.merged(&[]).unwrap(), vec![keep.clone()]);
    let migrated: Vec<SyncedPhrase> =
        serde_json::from_slice(&std::fs::read(dir.join("phrase-sync-v2.json")).unwrap()).unwrap();
    let keep_entry = migrated
        .iter()
        .find(|entry| entry.id == SyncedPhrases::id(&keep))
        .unwrap();
    assert!(!keep_entry.deleted);
    assert_eq!(keep_entry.updated_at, 1);
    let hidden_entry = migrated.iter().find(|entry| entry.id == hidden_id).unwrap();
    assert!(hidden_entry.deleted);
    assert_eq!(hidden_entry.updated_at, 2);
    let unknown_entry = migrated
        .iter()
        .find(|entry| entry.id == unknown_id)
        .unwrap();
    assert!(unknown_entry.deleted);
    assert_eq!(unknown_entry.updated_at, 2);
    assert!(
        !migrated
            .iter()
            .any(|entry| entry.id == SyncedPhrases::id(&broken))
    );
    assert_eq!(migrated.len(), 3);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn damaged_legacy_files_do_not_block_local_save() {
    let dir = directory("v1-migrate-damaged");
    std::fs::write(dir.join("phrase-sync.json"), "damaged").unwrap();
    std::fs::write(dir.join("phrase-sync-hidden.json"), "damaged").unwrap();
    let sync = SyncedPhrases::new(&dir);
    assert!(sync.merged(&[]).unwrap().is_empty());
    let phrase = Phrase {
        text: "本地新短语".into(),
        group: "默认".into(),
        code: "new".into(),
        weight: 10,
        enabled: true,
    };
    sync.hide(&[], std::slice::from_ref(&phrase)).unwrap();
    assert_eq!(sync.merged(&[]).unwrap(), vec![phrase]);
    std::fs::remove_dir_all(dir).unwrap();
}
