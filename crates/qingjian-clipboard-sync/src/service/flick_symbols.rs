//! 自定义上滑符号的 LWW 快照、校验、磁盘原子缓存与 1-RTT 双向同步入口。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::state::{Shared, now_millis};
use super::{SyncEvent, SyncService, lock};
use crate::error::SyncError;
use crate::record::clamp_future_time;

pub const FLICK_SYMBOLS_FILE_NAME: &str = "flick-symbols.json";
pub const MAX_FLICK_SYMBOLS_BYTES: usize = 4096;

const MAX_OVERRIDES: usize = 26;
const MAX_VALUE_CHARS: usize = 8;
const SYNC_PEER_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlickSymbolsSnapshot {
    pub updated_at_ms: i64,
    #[serde(default)]
    pub overrides: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlickSymbolsSyncSummary {
    pub total_peers: usize,
    pub synced_peers: usize,
    pub unsupported_peers: usize,
    pub offline_peers: usize,
    pub updated_local: bool,
}

#[derive(Default)]
pub(in crate::service) struct FlickSymbolsState {
    pub(in crate::service) directory: Option<PathBuf>,
    pub(in crate::service) snapshot: FlickSymbolsSnapshot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::service) enum FlickSyncPeerOutcome {
    Synced { updated_local: bool },
    Unsupported,
    Offline,
}

impl FlickSymbolsSnapshot {
    pub fn validate(&self) -> Result<(), SyncError> {
        if self.updated_at_ms < 0 {
            return Err(SyncError::Protocol(
                "negative flick symbols timestamp".into(),
            ));
        }
        if self.overrides.len() > MAX_OVERRIDES {
            return Err(SyncError::Protocol(
                "too many flick symbol overrides".into(),
            ));
        }
        for (key, value) in &self.overrides {
            if key.len() != 1 || !key.bytes().all(|byte| byte.is_ascii_lowercase()) {
                return Err(SyncError::Protocol("invalid flick symbol key".into()));
            }
            if value.is_empty() || value.chars().count() > MAX_VALUE_CHARS {
                return Err(SyncError::Protocol("invalid flick symbol length".into()));
            }
            if value
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
            {
                return Err(SyncError::Protocol("invalid flick symbol character".into()));
            }
        }
        Ok(())
    }

    pub fn encode_canonical(&self) -> Result<Vec<u8>, SyncError> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > MAX_FLICK_SYMBOLS_BYTES {
            return Err(SyncError::Protocol(
                "flick symbols payload too large".into(),
            ));
        }
        Ok(bytes)
    }

    pub fn decode_remote(bytes: &[u8], now_ms: i64) -> Result<Self, SyncError> {
        if bytes.len() > MAX_FLICK_SYMBOLS_BYTES {
            return Err(SyncError::Protocol(
                "flick symbols payload too large".into(),
            ));
        }
        let mut snapshot: Self = serde_json::from_slice(bytes)?;
        snapshot.validate()?;
        snapshot.updated_at_ms = clamp_future_time(snapshot.updated_at_ms, now_ms);
        Ok(snapshot)
    }
}

pub fn decode_remote(bytes: &[u8], now_ms: i64) -> Result<FlickSymbolsSnapshot, SyncError> {
    FlickSymbolsSnapshot::decode_remote(bytes, now_ms)
}

pub fn reconcile_flick_symbols_file(
    sync_directory: &Path,
    local: &FlickSymbolsSnapshot,
) -> Result<FlickSymbolsSnapshot, SyncError> {
    local.validate()?;
    let disk = load_snapshot_from_disk(&sync_directory.join(FLICK_SYMBOLS_FILE_NAME));
    if disk.updated_at_ms > local.updated_at_ms {
        return Ok(disk);
    }
    if local.updated_at_ms > disk.updated_at_ms {
        let _ = save_snapshot(Some(sync_directory), local)?;
    }
    Ok(local.clone())
}

pub(in crate::service) fn digest_of(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

pub(in crate::service) fn load_state(directory: &Path) -> FlickSymbolsState {
    let snapshot = load_snapshot_from_disk(&directory.join(FLICK_SYMBOLS_FILE_NAME));
    FlickSymbolsState {
        directory: Some(directory.to_path_buf()),
        snapshot,
    }
}

pub(in crate::service) fn save_snapshot(
    directory: Option<&Path>,
    snapshot: &FlickSymbolsSnapshot,
) -> Result<Vec<u8>, SyncError> {
    let bytes = snapshot.encode_canonical()?;
    if let Some(dir) = directory {
        crate::peers::write_atomic(&dir.join(FLICK_SYMBOLS_FILE_NAME), &bytes)?;
    }
    Ok(bytes)
}

pub(in crate::service) fn encoded_snapshot(shared: &Shared) -> Result<Vec<u8>, SyncError> {
    let guard = lock(&shared.flick_symbols);
    guard.snapshot.encode_canonical()
}

pub(in crate::service) fn apply_remote_snapshot(
    shared: &Shared,
    peer_id: &str,
    bytes: &[u8],
) -> Result<(bool, Option<[u8; 32]>), SyncError> {
    let remote = FlickSymbolsSnapshot::decode_remote(bytes, now_millis())?;
    let (updated_snapshot, synced_digest) = {
        let mut state = lock(&shared.flick_symbols);
        if remote.updated_at_ms > state.snapshot.updated_at_ms {
            let canonical = save_snapshot(state.directory.as_deref(), &remote)?;
            state.snapshot = remote.clone();
            (Some(remote), Some(digest_of(&canonical)))
        } else if state.snapshot.updated_at_ms == remote.updated_at_ms {
            let canonical = state.snapshot.encode_canonical()?;
            (None, Some(digest_of(&canonical)))
        } else {
            (None, None)
        }
    };
    if let Some(snapshot) = updated_snapshot {
        shared.emit(SyncEvent::FlickSymbolsReceived { snapshot });
        shared
            .sessions
            .broadcast_except(peer_id, || super::session::PeerCmd::PushFlickSymbols);
        Ok((true, synced_digest))
    } else {
        Ok((false, synced_digest))
    }
}

fn load_snapshot_from_disk(path: &Path) -> FlickSymbolsSnapshot {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return FlickSymbolsSnapshot::default();
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "cannot read flick-symbols.json");
            return FlickSymbolsSnapshot::default();
        }
    };
    if bytes.len() > MAX_FLICK_SYMBOLS_BYTES {
        tracing::warn!(
            path = %path.display(),
            len = bytes.len(),
            "flick-symbols.json exceeds limit; falling back to default"
        );
        return FlickSymbolsSnapshot::default();
    }
    match serde_json::from_slice::<FlickSymbolsSnapshot>(&bytes) {
        Ok(snapshot) => match snapshot.validate() {
            Ok(()) => snapshot,
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "invalid flick-symbols.json; falling back to default"
                );
                FlickSymbolsSnapshot::default()
            }
        },
        Err(error) => {
            tracing::warn!(
                path = %path.display(),
                %error,
                "corrupt flick-symbols.json; falling back to default"
            );
            FlickSymbolsSnapshot::default()
        }
    }
}

impl SyncService {
    pub fn flick_symbols_snapshot(&self) -> FlickSymbolsSnapshot {
        lock(&self.shared.flick_symbols).snapshot.clone()
    }

    pub fn update_flick_symbols(&self, snapshot: FlickSymbolsSnapshot) -> Result<bool, SyncError> {
        snapshot.validate()?;
        let updated = {
            let mut state = lock(&self.shared.flick_symbols);
            if snapshot.updated_at_ms > state.snapshot.updated_at_ms {
                let _ = save_snapshot(state.directory.as_deref(), &snapshot)?;
                state.snapshot = snapshot;
                true
            } else {
                false
            }
        };
        if updated {
            self.shared
                .sessions
                .broadcast(&self.shared, || super::session::PeerCmd::PushFlickSymbols);
        }
        Ok(updated)
    }

    pub fn sync_flick_symbols_now(&self) -> FlickSymbolsSyncSummary {
        self.shared.sessions.sync_peers(&self.shared);
        let peers = lock(&self.shared.book).peers().to_vec();
        let mut summary = FlickSymbolsSyncSummary {
            total_peers: peers.len(),
            ..FlickSymbolsSyncSummary::default()
        };
        if peers.is_empty() {
            return summary;
        }
        let outcomes = std::thread::scope(|scope| {
            let tasks: Vec<_> = peers
                .iter()
                .map(|peer| {
                    let id = peer.device_id.as_str();
                    scope.spawn(move || {
                        self.shared
                            .sessions
                            .try_sync_flick_symbols(&self.shared, id)
                            .and_then(|rx| rx.recv_timeout(SYNC_PEER_TIMEOUT).ok())
                            .unwrap_or(FlickSyncPeerOutcome::Offline)
                    })
                })
                .collect();
            tasks
                .into_iter()
                .map(|task| task.join().unwrap_or(FlickSyncPeerOutcome::Offline))
                .collect::<Vec<_>>()
        });
        for outcome in outcomes {
            match outcome {
                FlickSyncPeerOutcome::Synced { updated_local } => {
                    summary.synced_peers += 1;
                    summary.updated_local |= updated_local;
                }
                FlickSyncPeerOutcome::Unsupported => {
                    summary.unsupported_peers += 1;
                }
                FlickSyncPeerOutcome::Offline => {
                    summary.offline_peers += 1;
                }
            }
        }
        summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::MAX_FUTURE_SKEW_MS;

    fn snap(ts: i64, pairs: &[(&str, &str)]) -> FlickSymbolsSnapshot {
        FlickSymbolsSnapshot {
            updated_at_ms: ts,
            overrides: pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        }
    }

    #[test]
    fn validation_rejects_illegal_keys_values_timestamps_and_oversize_payload() {
        assert!(snap(-1, &[("a", "!")]).validate().is_err());

        for bad_key in ["", "A", "ab", "1", "中", "a "] {
            assert!(
                snap(10, &[(bad_key, "!")]).validate().is_err(),
                "expected key {bad_key:?} to be rejected"
            );
        }

        for bad_val in [
            "",
            "123456789",
            "一二三四五六七八九",
            " ",
            "a b",
            "a\tb",
            "a\nb",
            "a\rb",
            "a\0b",
            "a\u{3000}b",
        ] {
            assert!(
                snap(10, &[("a", bad_val)]).validate().is_err(),
                "expected value {bad_val:?} to be rejected"
            );
        }

        let valid_eight = snap(100, &[("a", "一二三四五六七八"), ("z", "🚀🔥✨🎯💡⚡🌟🎉")]);
        assert!(valid_eight.validate().is_ok());
        let encoded = valid_eight.encode_canonical().unwrap();
        assert!(encoded.len() <= MAX_FLICK_SYMBOLS_BYTES);

        let mut oversized = br#"{"updated_at_ms":100,"overrides":{"a":"!"}}"#.to_vec();
        oversized.resize(MAX_FLICK_SYMBOLS_BYTES + 1, b' ');
        assert!(FlickSymbolsSnapshot::decode_remote(&oversized, 1000).is_err());
    }

    #[test]
    fn lww_reset_to_default_and_future_clock_clamp() {
        let now = 1_700_000_000_000_i64;
        let future = snap(now + 60 * 60 * 1000, &[("q", "!")]);
        let encoded = future.encode_canonical().unwrap();
        let decoded = decode_remote(&encoded, now).unwrap();
        assert_eq!(decoded.updated_at_ms, now + MAX_FUTURE_SKEW_MS);
        assert_eq!(decoded.overrides.get("q").map(String::as_str), Some("!"));

        let dir = tempfile::tempdir().unwrap();
        let initial = snap(1000, &[("q", "!"), ("w", "@")]);
        assert_eq!(
            reconcile_flick_symbols_file(dir.path(), &initial).unwrap(),
            initial
        );

        let older = snap(900, &[("q", "#")]);
        assert_eq!(
            reconcile_flick_symbols_file(dir.path(), &older).unwrap(),
            initial
        );

        let equal = snap(1000, &[("q", "$")]);
        assert_eq!(
            reconcile_flick_symbols_file(dir.path(), &equal).unwrap(),
            equal
        );
        assert_eq!(load_state(dir.path()).snapshot, initial);

        let reset_default = snap(2000, &[]);
        assert_eq!(
            reconcile_flick_symbols_file(dir.path(), &reset_default).unwrap(),
            reset_default
        );
        assert_eq!(load_state(dir.path()).snapshot, reset_default);
        assert_eq!(
            reconcile_flick_symbols_file(dir.path(), &initial).unwrap(),
            reset_default
        );
    }

    #[test]
    fn missing_or_corrupt_file_falls_back_to_default() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            load_state(dir.path()).snapshot,
            FlickSymbolsSnapshot::default()
        );

        std::fs::write(dir.path().join(FLICK_SYMBOLS_FILE_NAME), b"{not-json").unwrap();
        assert_eq!(
            load_state(dir.path()).snapshot,
            FlickSymbolsSnapshot::default()
        );

        std::fs::write(
            dir.path().join(FLICK_SYMBOLS_FILE_NAME),
            br#"{"updated_at_ms":10,"overrides":{"INVALID":"!"}}"#,
        )
        .unwrap();
        assert_eq!(
            load_state(dir.path()).snapshot,
            FlickSymbolsSnapshot::default()
        );
    }
}
