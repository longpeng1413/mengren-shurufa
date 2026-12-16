//! 已配对设备的名单及其落盘。

mod book;
mod peer;
#[cfg(test)]
mod tests;

use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub use book::PeerBook;
pub use peer::Peer;

pub(crate) fn backup_path(path: &Path) -> PathBuf {
    let mut raw = path.as_os_str().to_os_string();
    raw.push(".bak");
    PathBuf::from(raw)
}

/// 在应用私有目录内写唯一临时文件、`sync_all` 刷盘并关闭句柄后原子替换目标文件。
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = parent_dir(path);
    std::fs::create_dir_all(parent)?;
    write_atomic_in(parent, path, bytes)?;
    sync_dir(parent)
}

/// 若原目标文件存在且通过 `is_valid` 校验，先安全原子备份为 `<path>.bak`，再原子刷盘写入新内容。
pub(crate) fn write_private_checked(
    path: &Path,
    bytes: &[u8],
    is_valid: impl FnOnce(&[u8]) -> bool,
) -> io::Result<()> {
    let parent = parent_dir(path);
    std::fs::create_dir_all(parent)?;
    match std::fs::read(path) {
        Ok(existing) => {
            if is_valid(&existing) {
                write_atomic_in(parent, &backup_path(path), &existing)?;
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    write_atomic_in(parent, path, bytes)?;
    sync_dir(parent)
}

/// 先写唯一临时文件并刷盘再替换；原文件存在且含非全零字节时先备份 `<path>.bak`。
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_private_checked(path, bytes, |existing| {
        !existing.is_empty() && existing.iter().any(|&byte| byte != 0)
    })
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn write_atomic_in(parent: &Path, target: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    let temp_path = temporary.into_temp_path();
    temp_path.persist(target).map_err(|error| error.error)
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    match std::fs::File::open(dir) {
        Ok(handle) => match handle.sync_all() {
            Ok(()) => Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
                ) =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        },
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
