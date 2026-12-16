//! 配对名单原子写盘、`.bak` 无损自愈、损坏隔离与身份文件严格报错回归测试。

use std::path::PathBuf;
use std::sync::mpsc::channel;

use super::*;
use crate::error::SyncError;
use crate::identity::Identity;
use crate::record::{Record, Stamp};
use crate::service::{SyncOptions, SyncService};
use crate::sync::Replica;

struct EmptyReplica;

impl Replica for EmptyReplica {
    fn stamps(&self) -> Result<Vec<Stamp>, SyncError> {
        Ok(Vec::new())
    }

    fn record(&self, _id: &str) -> Result<Option<Record>, SyncError> {
        Ok(None)
    }

    fn apply(&mut self, _record: Record) -> Result<(), SyncError> {
        Ok(())
    }
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("qj-sync-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn peers_persist_create_backup_and_can_be_removed() {
    let dir = folder("peers");
    let path = dir.join("peers.json");
    let bak = backup_path(&path);
    let key_a = [7_u8; 32];
    let key_b = [9_u8; 32];

    let mut book = PeerBook::open(&path).unwrap();
    assert!(!book.contains(&key_a));
    book.add(&key_a, "手机".into(), Some("192.168.1.5:4000".into()))
        .unwrap();
    assert!(!bak.exists(), "first write has no previous file to back up");

    book.add(&key_b, "平板".into(), Some("192.168.1.6:4000".into()))
        .unwrap();
    assert!(
        bak.exists(),
        "second write must back up previous valid peers.json"
    );

    let mut book = PeerBook::open(&path).unwrap();
    assert!(book.contains(&key_a));
    assert!(book.contains(&key_b));
    book.remove(&hex(&key_a)).unwrap();
    book.remove(&hex(&key_b)).unwrap();
    assert!(!PeerBook::open(&path).unwrap().contains(&key_a));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn zero_filled_or_truncated_peers_recover_losslessly_from_backup() {
    let dir = folder("recover-bak");
    let path = dir.join("peers.json");
    let bak = backup_path(&path);
    let key_a = [3_u8; 32];
    let key_b = [4_u8; 32];

    let mut book = PeerBook::open(&path).unwrap();
    book.add(&key_a, "主机A".into(), Some("10.0.0.2:53319".into()))
        .unwrap();
    book.add(&key_b, "手机B".into(), Some("10.0.0.3:53319".into()))
        .unwrap();
    let latest_bytes = std::fs::read(&path).unwrap();
    // 再次保存以让 `.bak` 持有包含两台设备的最新快照
    book.touch(&hex(&key_a), 120_000, None).unwrap();
    let expected_bak = std::fs::read(&bak).unwrap();
    assert_eq!(expected_bak, latest_bytes);

    // 场景①-A：模拟系统断电产生等长全 0x00 坏文件
    std::fs::write(&path, vec![0_u8; expected_bak.len()]).unwrap();
    let recovered = PeerBook::open(&path).unwrap();
    assert!(recovered.contains(&key_a));
    assert!(recovered.contains(&key_b));
    assert_eq!(std::fs::read(&path).unwrap(), expected_bak);

    // 场景①-B：模拟强杀进程产生截断 JSON 坏文件
    std::fs::write(&path, b"[{\"device_id\":\"deadbeef\"").unwrap();
    let recovered = PeerBook::open(&path).unwrap();
    assert_eq!(recovered.peers().len(), 2);
    assert_eq!(std::fs::read(&path).unwrap(), expected_bak);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn corrupt_primary_and_backup_quarantine_and_allow_service_start() {
    let dir = folder("quarantine");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("peers.json");
    let bak = backup_path(&path);

    // 主文件全 0x00，.bak 也是截断坏文件
    std::fs::write(&path, [0_u8; 64]).unwrap();
    std::fs::write(&bak, b"{corrupt-bak").unwrap();

    let book = PeerBook::open(&path).unwrap();
    assert!(book.peers().is_empty());
    assert!(!path.exists(), "corrupt peers.json must be moved away");

    let quarantined: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("peers.json.corrupt-"))
        .collect();
    assert_eq!(quarantined.len(), 1, "expected quarantined primary file");

    // 再放入一个无 `.bak` 的坏 peers.json，直接验证 SyncService::start 不会崩溃退出
    std::fs::write(&path, b"{oops").unwrap();
    let (sender, _receiver) = channel();
    let service = SyncService::start(
        SyncOptions {
            directory: dir.clone(),
            name: "测试端".into(),
            model: String::new(),
            own_discovery: false,
            relay: Default::default(),
        },
        Box::new(EmptyReplica),
        sender,
    )
    .expect("SyncService::start must survive corrupt peers.json");
    drop(service);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn identity_corruption_remains_strict_error_and_valid_identity_is_stable() {
    let dir = folder("identity");
    std::fs::create_dir_all(&dir).unwrap();
    let bad_identity = dir.join("identity-corrupt.key");
    std::fs::write(&bad_identity, b"short").unwrap();
    assert!(Identity::load_or_create(&bad_identity).is_err());

    let zero_length = dir.join("identity-empty.key");
    std::fs::write(&zero_length, []).unwrap();
    assert!(Identity::load_or_create(&zero_length).is_err());

    let valid_path = dir.join("identity.key");
    let first = Identity::load_or_create(&valid_path).unwrap();
    let second = Identity::load_or_create(&valid_path).unwrap();
    assert_eq!(first.public, second.public);
    assert_eq!(first.device_id(), second.device_id());
    std::fs::remove_dir_all(&dir).unwrap();
}
