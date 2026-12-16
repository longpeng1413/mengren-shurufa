//! 下载前重新获取并验证签名索引，流式写入、校验大小与 SHA256 后才交给安装器。

mod cleanup;

use crate::{Asset, Target, UpdateError};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static PART_SEQUENCE: AtomicU64 = AtomicU64::new(0);

const MAX_PACKAGE: u64 = 512 * 1024 * 1024;
const ASSET_PREFIX: &str = "https://github.com/longpeng1413/mengren-shurufa/releases/download/";

pub fn download_release(
    current: &str,
    target: Target,
    beta: bool,
    expected: &str,
    cache: &Path,
    proxy: &str,
    progress: impl Fn(u64, u64) -> bool,
) -> Result<PathBuf, UpdateError> {
    let offer = crate::check_with_proxy(current, target, beta, proxy)?
        .filter(|offer| offer.version == expected)
        .ok_or(UpdateError::InvalidPackage)?;
    let asset = offer.asset.ok_or(UpdateError::InvalidPackage)?;
    validate(&asset, expected)?;
    if !progress(0, asset.size) {
        return Err(UpdateError::Cancelled);
    }
    let cache = std::path::absolute(cache)?;
    check_cache_path(&cache)?;
    std::fs::create_dir_all(&cache)?;
    check_cache_path(&cache)?;
    cleanup::prune(&cache, std::time::SystemTime::now());
    // 目的文件名取摘要，远程文件名、版本号均不参与本机路径拼接。
    let extension = match target.platform {
        "windows" => "exe",
        "android" => "apk",
        _ => return Err(UpdateError::InvalidPackage),
    };
    let destination = cache.join(format!(
        "{}.{}",
        asset.sha256.to_ascii_lowercase(),
        extension
    ));
    checked_metadata(&destination)?;
    if verified(&destination, &asset).is_ok() {
        if !progress(asset.size, asset.size) {
            return Err(UpdateError::Cancelled);
        }
        return Ok(destination);
    }
    let mut partial_to_clean = None;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let client = crate::http::builder(proxy)?
                .connect_timeout(Duration::from_secs(20))
                .read_timeout(Duration::from_secs(30))
                .timeout(Duration::from_secs(900))
                .user_agent("mengren-updater")
                .https_only(true)
                .build()?;
            let mut response = client.get(&asset.url).send().await?.error_for_status()?;
            let (partial, mut file) = create_partial(&cache, &destination, extension)?;
            partial_to_clean = Some(partial.clone());
            let mut total = 0u64;
            while let Some(chunk) = response.chunk().await? {
                total = total.saturating_add(chunk.len() as u64);
                if total > asset.size {
                    return Err(UpdateError::Integrity);
                }
                file.write_all(&chunk)?;
                if !progress(total, asset.size) {
                    return Err(UpdateError::Cancelled);
                }
            }
            file.sync_all()?;
            drop(file);
            check_cache_path(&cache)?;
            verified(&partial, &asset)?;
            checked_metadata(&destination)?;
            std::fs::rename(&partial, &destination)?;
            Ok(destination)
        });
    if result.is_err()
        && let Some(partial) = partial_to_clean
        && check_cache_path(&cache).is_ok()
        && checked_metadata(&partial).is_ok()
        && let Err(error) = std::fs::remove_file(&partial)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(kind = ?error.kind(), "Could not remove incomplete update");
    }
    result
}

fn validate(asset: &Asset, version: &str) -> Result<(), UpdateError> {
    let url = reqwest::Url::parse(&asset.url).map_err(|_| UpdateError::InvalidPackage)?;
    if !asset.url.starts_with(ASSET_PREFIX)
        || !url.path().starts_with(&format!(
            "/longpeng1413/mengren-shurufa/releases/download/v{version}/"
        ))
        || url.scheme() != "https"
        || url.host_str() != Some("github.com")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || asset.size == 0
        || asset.size > MAX_PACKAGE
        || asset.sha256.len() != 64
        || !asset.sha256.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(UpdateError::InvalidPackage);
    }
    Ok(())
}

fn create_partial(
    cache: &Path,
    destination: &Path,
    extension: &str,
) -> Result<(PathBuf, std::fs::File), UpdateError> {
    check_cache_path(cache)?;
    loop {
        let sequence = PART_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let partial = destination.with_extension(format!(
            "{extension}.part-{}-{sequence}",
            std::process::id()
        ));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)
        {
            Ok(file) => return Ok((partial, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

fn check_cache_path(cache: &Path) -> Result<(), UpdateError> {
    // 系统可将应用缓存放在路径别名下，只检查更新目录及创建它时的直接父目录。
    let metadata = match checked_metadata(cache)? {
        Some(metadata) => Some(metadata),
        None => cache.parent().map(checked_metadata).transpose()?.flatten(),
    };
    if metadata.is_some_and(|metadata| !metadata.is_dir()) {
        return Err(UpdateError::InvalidPackage);
    }
    Ok(())
}

fn checked_metadata(path: &Path) -> Result<Option<std::fs::Metadata>, UpdateError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if is_redirected(&metadata) {
        return Err(UpdateError::InvalidPackage);
    }
    Ok(Some(metadata))
}

pub(super) fn is_redirected(metadata: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

fn verified(path: &Path, asset: &Asset) -> Result<(), UpdateError> {
    if !checked_metadata(path)?.is_some_and(|metadata| metadata.is_file()) {
        return Err(UpdateError::InvalidPackage);
    }
    let mut file = std::fs::File::open(path)?;
    if file.metadata()?.len() != asset.size {
        return Err(UpdateError::Integrity);
    }
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    let digest: String = hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if !digest.eq_ignore_ascii_case(&asset.sha256) {
        return Err(UpdateError::Integrity);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{validate, verified};
    use crate::Asset;
    #[test]
    fn crashed_partial_does_not_reserve_the_next_download_name() {
        use std::io::Write;
        let directory = std::env::temp_dir().join(format!("qj-update-part-{}", std::process::id()));
        std::fs::create_dir_all(&directory).expect("temporary directory");
        let destination = directory.join("package.exe");
        let (old, mut first) =
            super::create_partial(&directory, &destination, "exe").expect("first partial");
        first.write_all(b"old").expect("fixture");
        drop(first);
        let (new, second) =
            super::create_partial(&directory, &destination, "exe").expect("second partial");
        assert_ne!(old, new);
        assert_eq!(std::fs::read(&old).expect("stale fixture"), b"old");
        drop(second);
        std::fs::remove_file(old).expect("remove old fixture");
        std::fs::remove_file(new).expect("remove new fixture");
        std::fs::remove_dir(directory).expect("remove empty directory");
    }

    #[cfg(windows)]
    #[test]
    fn cache_allows_system_ancestor_alias_but_rejects_managed_links() {
        let base = std::env::temp_dir().join(format!("qj-update-link-{}", std::process::id()));
        let real = base.join("real");
        let alias = base.join("alias");
        std::fs::create_dir_all(&real).expect("fixture directories");
        if let Err(error) = std::os::windows::fs::symlink_dir(&real, &alias) {
            std::fs::remove_dir(&real).expect("remove fixture");
            std::fs::remove_dir(&base).expect("remove empty directory");
            assert_eq!(error.raw_os_error(), Some(1314), "unexpected link error");
            return;
        }
        for path in [alias.clone(), alias.join("updates")] {
            assert!(matches!(
                super::check_cache_path(&path),
                Err(crate::UpdateError::InvalidPackage)
            ));
        }
        let app_cache = alias.join("app-cache");
        std::fs::create_dir(&app_cache).expect("cache below system alias");
        let cache = app_cache.join("updates");
        super::check_cache_path(&cache).expect("system ancestor alias is allowed");
        std::fs::create_dir(&cache).expect("updates directory");
        super::check_cache_path(&cache).expect("existing updates directory is allowed");

        let outside = real.join("outside");
        std::fs::write(&outside, b"fixture").expect("test package");
        for name in ["package.exe", "package.exe.part-123-0"] {
            let target = cache.join(name);
            std::os::windows::fs::symlink_file(&outside, &target).expect("test file link");
            assert!(matches!(
                verified(&target, &Asset::default()),
                Err(crate::UpdateError::InvalidPackage)
            ));
            std::fs::remove_file(target).expect("remove file link only");
        }
        std::fs::remove_file(outside).expect("remove test package");
        std::fs::remove_dir(cache).expect("remove updates directory");
        std::fs::remove_dir(app_cache).expect("remove empty cache");
        std::fs::remove_dir(&alias).expect("remove link only");
        std::fs::remove_dir(&real).expect("remove real fixture");
        std::fs::remove_dir(&base).expect("remove empty directory");
    }

    #[test]
    fn rejects_foreign_urls_and_tampered_packages() {
        let mut asset = Asset {
            url: "https://github.com/longpeng1413/mengren-shurufa/releases/download/v1/pkg.exe"
                .into(),
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
            size: 3,
            ..Asset::default()
        };
        assert!(validate(&asset, "1").is_ok());
        let path =
            std::env::temp_dir().join(format!("mengren-update-integrity-{}", std::process::id()));
        std::fs::write(&path, b"abc").unwrap();
        assert!(verified(&path, &asset).is_ok());
        std::fs::write(&path, b"abd").unwrap();
        assert!(verified(&path, &asset).is_err());
        asset.url = "https://github.com/other/repo/releases/download/v1/pkg.exe".into();
        assert!(validate(&asset, "1").is_err());
        let _ = std::fs::remove_file(path);
    }
}
