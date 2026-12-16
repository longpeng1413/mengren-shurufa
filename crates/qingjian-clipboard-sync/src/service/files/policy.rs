//! 用户明确选择的文件设备；运行中的传输用修订号检测撤销。
use crate::SyncError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(in crate::service) struct Policy {
    pub directory: PathBuf,
    pub enabled: bool,
    pub peers: BTreeSet<String>,
    pub revision: u64,
    #[cfg(test)]
    pub test_loopback: bool,
}

#[derive(Default, Deserialize, Serialize)]
struct Preferences {
    enabled: bool,
    peers: BTreeSet<String>,
}

impl Policy {
    pub fn load(directory: PathBuf) -> Self {
        let preferences = load_preferences(&directory.join("lan-files.json"));
        super::cache::clean(&directory.join("received-files"), true);
        Self {
            directory,
            enabled: cfg!(target_os = "android") && preferences.enabled,
            peers: preferences.peers,
            ..Self::default()
        }
    }

    pub fn update(&mut self, enabled: bool, peers: BTreeSet<String>) -> Result<(), SyncError> {
        if self.enabled == enabled && self.peers == peers {
            return Ok(());
        }
        save(
            &self.directory,
            &Preferences {
                enabled,
                peers: peers.clone(),
            },
        )?;
        self.enabled = enabled;
        self.peers = peers;
        self.revision += 1;
        Ok(())
    }

    pub fn stop(&mut self) {
        self.enabled = false;
        self.revision += 1;
    }
}

fn load_preferences(path: &Path) -> Preferences {
    match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<Preferences>(&bytes) {
            Ok(preferences) => return preferences,
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    %error,
                    "corrupt lan-files.json; falling back to backup"
                );
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Preferences::default();
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "cannot read lan-files.json");
            return Preferences::default();
        }
    }
    let backup = crate::peers::backup_path(path);
    if let Ok(backup_bytes) = std::fs::read(&backup)
        && let Ok(preferences) = serde_json::from_slice::<Preferences>(&backup_bytes)
    {
        if let Err(error) = crate::peers::write_atomic(path, &backup_bytes) {
            tracing::warn!(
                path = %path.display(),
                %error,
                "cannot restore lan-files.json from backup"
            );
        } else {
            tracing::warn!(
                path = %path.display(),
                backup = %backup.display(),
                "corrupt lan-files.json restored from backup"
            );
        }
        return preferences;
    }
    Preferences::default()
}

fn save(directory: &Path, preferences: &Preferences) -> Result<(), SyncError> {
    let path = directory.join("lan-files.json");
    let bytes = serde_json::to_vec_pretty(preferences)?;
    crate::peers::write_private_checked(&path, &bytes, |raw| {
        serde_json::from_slice::<Preferences>(raw).is_ok()
    })?;
    Ok(())
}
