//! [`PeerBook`]：已配对设备的名单，存成一个 JSON 文件。连接时靠它判断对方能不能进。

use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use super::{Peer, backup_path, hex, write_atomic, write_private_checked};
use crate::error::SyncError;

/// 连上的时刻多久落一次盘。
const TOUCH_SAVE_MILLIS: i64 = 60_000;

#[derive(Debug, Default)]
pub struct PeerBook {
    peers: Vec<Peer>,

    path: PathBuf,
}

impl PeerBook {
    /// 读取已配对名单；主文件损坏时尝试从 `.bak` 无损恢复，均损坏则隔离留证并以空名单启动。
    pub fn open(path: &Path) -> Result<Self, SyncError> {
        let peers = match std::fs::read(path) {
            Ok(bytes) => match serde_json::from_slice::<Vec<Peer>>(&bytes) {
                Ok(peers) => peers,
                Err(primary_error) => recover_or_quarantine(path, &primary_error)?,
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(SyncError::Storage(error.to_string())),
        };
        Ok(Self {
            peers,
            path: path.to_owned(),
        })
    }

    pub fn peers(&self) -> &[Peer] {
        &self.peers
    }

    pub fn contains(&self, public: &[u8; 32]) -> bool {
        let id = hex(public);
        self.peers.iter().any(|peer| peer.device_id == id)
    }

    /// 配对成功后记下对方；已有的更新名字和地址。
    pub fn add(
        &mut self,
        public: &[u8; 32],
        name: String,
        last_address: Option<String>,
    ) -> Result<(), SyncError> {
        let device_id = hex(public);
        self.peers.retain(|peer| peer.device_id != device_id);
        self.peers.push(Peer {
            device_id,
            name,
            last_address,
            last_seen: None,
        });
        self.save()
    }

    /// 记一次连上。时刻每分钟才落一次盘，同步频繁时不反复写文件；地址变了马上写。
    pub fn touch(
        &mut self,
        device_id: &str,
        now: i64,
        address: Option<String>,
    ) -> Result<(), SyncError> {
        let Some(peer) = self
            .peers
            .iter_mut()
            .find(|peer| peer.device_id == device_id)
        else {
            return Ok(());
        };
        let moved = address.is_some() && address != peer.last_address;
        let stale = peer
            .last_seen
            .is_none_or(|seen| now - seen >= TOUCH_SAVE_MILLIS);
        if moved {
            peer.last_address = address;
        }
        if moved || stale {
            peer.last_seen = Some(now);
            self.save()?;
        }
        Ok(())
    }

    /// 已认证连接更新已有名字；不能添加未知公钥，保存失败恢复内存原值。
    pub(crate) fn rename(&mut self, public: &[u8; 32], name: &str) -> Result<bool, SyncError> {
        let id = hex(public);
        let peer = self
            .peers
            .iter_mut()
            .find(|peer| peer.device_id == id)
            .ok_or(SyncError::UnknownPeer)?;
        if peer.name == name {
            return Ok(false);
        }
        let previous = std::mem::replace(&mut peer.name, name.to_owned());
        if let Err(error) = self.save() {
            if let Some(peer) = self.peers.iter_mut().find(|peer| peer.device_id == id) {
                peer.name = previous;
            }
            return Err(error);
        }
        Ok(true)
    }

    /// 解除配对，之后对方连不进来。
    pub fn remove(&mut self, device_id: &str) -> Result<(), SyncError> {
        self.peers.retain(|peer| peer.device_id != device_id);
        self.save()
    }

    fn save(&self) -> Result<(), SyncError> {
        let storage = |error: io::Error| SyncError::Storage(error.to_string());
        let bytes = serde_json::to_vec_pretty(&self.peers)?;
        write_private_checked(&self.path, &bytes, |raw| {
            serde_json::from_slice::<Vec<Peer>>(raw).is_ok()
        })
        .map_err(storage)
    }
}

fn recover_or_quarantine(
    path: &Path,
    primary_error: &serde_json::Error,
) -> Result<Vec<Peer>, SyncError> {
    let storage = |error: io::Error| SyncError::Storage(error.to_string());
    let backup = backup_path(path);
    let mut backup_corrupt = false;

    match std::fs::read(&backup) {
        Ok(backup_bytes) => match serde_json::from_slice::<Vec<Peer>>(&backup_bytes) {
            Ok(peers) => {
                write_atomic(path, &backup_bytes).map_err(storage)?;
                tracing::warn!(
                    path = %path.display(),
                    backup = %backup.display(),
                    error = %primary_error,
                    restored_peers = peers.len(),
                    "corrupt peers.json restored from backup"
                );
                return Ok(peers);
            }
            Err(backup_error) => {
                backup_corrupt = true;
                tracing::warn!(
                    backup = %backup.display(),
                    error = %backup_error,
                    "peers.json backup is also corrupt"
                );
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(storage(error)),
    }

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis());
    let quarantined = quarantine_file(path, timestamp).map_err(storage)?;
    if backup_corrupt {
        quarantine_file(&backup, timestamp).map_err(storage)?;
    }
    tracing::warn!(
        path = %path.display(),
        quarantined = %quarantined.display(),
        error = %primary_error,
        "corrupt peers.json quarantined; starting with empty peer book"
    );
    Ok(Vec::new())
}

fn quarantine_file(path: &Path, timestamp: u128) -> io::Result<PathBuf> {
    let mut attempt = 0_u32;
    loop {
        let suffix = if attempt == 0 {
            format!(".corrupt-{timestamp}")
        } else {
            format!(".corrupt-{timestamp}-{attempt}")
        };
        let mut raw = path.as_os_str().to_os_string();
        raw.push(suffix);
        let destination = PathBuf::from(raw);
        if !destination.exists() {
            std::fs::rename(path, &destination)?;
            return Ok(destination);
        }
        attempt += 1;
    }
}
