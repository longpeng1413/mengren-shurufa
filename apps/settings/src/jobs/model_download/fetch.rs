//! 下载与安装，跑在下载线程里：清单 → 逐块下载并核对 → 核对整个压缩包 → 解到临时目录 → 换进模型目录。

use std::fs::File;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use super::manifest::Manifest;
use super::pack::Pack;
use super::{Shared, Stage};

use crate::i18n::{tr, tr_args};

/// 两边的附件一模一样：同时取清单，先回来的那边先用（大陆多半是 Gitee，海外多半是 GitHub），不通再换另一边。
const HOSTS: [&str; 2] = [
    "https://gitee.com/qingjian-team/qingjian-models/releases/download",
    "https://github.com/qingjian-team/qingjian-models/releases/download",
];

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// 两次数据之间最多等这么久；整个下载不设上限，Gitee 限速时知意要一分多钟。
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// 进度最多这么久报一次，免得每个数据块都重画窗口。
const REPORT_EVERY: Duration = Duration::from_millis(100);

const MAX_MANIFEST_BYTES: usize = 64 * 1024;

pub(super) fn run(pack: Pack, user_dir: &Path, shared: &Shared) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| tr_args("download.cant_start", &[("error", &error)]))?;
    let models = user_dir.join("models");
    let work = models.join(format!(".download-{}", pack.tag));
    prepare_work_dir(&work, &models, pack.tag);
    std::fs::create_dir_all(&work)
        .map_err(|error| tr_args("download.cant_create_dir", &[("error", &error)]))?;
    let result = runtime.block_on(download(pack, &work, shared));
    let result = result.and_then(|archive| {
        shared.set(Stage::Installing);
        install(pack, &archive, &work, user_dir)
    });
    cleanup_work_dir(&work);
    result
}

fn backup_destination(models_dir: &Path, pack_id: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let base = models_dir.join(format!("{pack_id}.backup-{stamp}"));
    if !base.exists() {
        return base;
    }
    for seq in 1u32.. {
        let candidate = models_dir.join(format!("{pack_id}.backup-{stamp}-{seq}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    base
}

fn evacuate_old_backup(old: &Path, models_dir: &Path, pack_id: &str) -> PathBuf {
    let _ = std::fs::create_dir_all(models_dir);
    let safe_backup = backup_destination(models_dir, pack_id);
    match std::fs::rename(old, &safe_backup) {
        Ok(()) => safe_backup,
        Err(_) => old.to_path_buf(),
    }
}

fn prepare_work_dir(work: &Path, models_dir: &Path, pack_id: &str) {
    let old = work.join("old");
    if old.exists() {
        let preserved = evacuate_old_backup(&old, models_dir, pack_id);
        if preserved == old {
            cleanup_work_dir(work);
            return;
        }
    }
    let _ = std::fs::remove_dir_all(work);
}

fn cleanup_work_dir(work: &Path) {
    // 若回滚失败留下了 work/old，严禁连同 work 一起删掉，防止永久销毁用户旧模型。
    if work.join("old").exists() {
        let _ = std::fs::remove_dir_all(work.join("extracted"));
        if let Ok(entries) = std::fs::read_dir(work) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        return;
    }
    let _ = std::fs::remove_dir_all(work);
}

/// 下载全部分块拼成一个压缩包，返回它的路径。
async fn download(pack: Pack, work: &Path, shared: &Shared) -> Result<std::path::PathBuf, String> {
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .user_agent(format!("qingjian/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| tr_args("download.cant_start", &[("error", &error)]))?;
    let (manifest, hosts) = manifest(&client, pack).await?;
    let archive_path = work.join(format!("{}.tar.gz", pack.tag));
    let mut archive = File::create(&archive_path)
        .map_err(|error| tr_args("download.cant_write", &[("error", &error)]))?;
    let mut whole = Sha256::new();
    let total = manifest.parts.iter().map(|part| part.bytes).sum();
    let mut done = 0;
    shared.set(Stage::Downloading { done, total });
    for part in &manifest.parts {
        let mut last_error = String::new();
        let mut fetched = None;
        for host in hosts {
            let url = format!("{host}/{}/{}", pack.tag, part.name);
            match fetch_part(&client, &url, part.bytes, done, total, shared).await {
                Ok(bytes) if sha256(&bytes) == part.sha256 => {
                    fetched = Some(bytes);
                    break;
                }
                Ok(_) => last_error = tr_args("download.bad_checksum", &[("name", &part.name)]),
                Err(error) => last_error = error,
            }
            if shared.cancelled() {
                return Err(CANCELLED.to_owned());
            }
            tracing::warn!(url, error = last_error, "这一块没下好，换下一个地址");
        }
        let bytes = fetched.ok_or(last_error)?;
        whole.update(&bytes);
        archive
            .write_all(&bytes)
            .map_err(|error| tr_args("download.cant_write", &[("error", &error)]))?;
        done += part.bytes;
        shared.set(Stage::Downloading { done, total });
    }
    archive
        .flush()
        .map_err(|error| tr_args("download.cant_write", &[("error", &error)]))?;
    if hex(&whole.finalize()) != manifest.archive.sha256 {
        return Err(tr("download.bad_archive").to_owned());
    }
    Ok(archive_path)
}

pub(super) const CANCELLED: &str = "已取消";

/// 两边同时取清单，返回先取到的那份和接下来下分块的顺序（先回来的在前）；一边失败就等另一边。
async fn manifest(
    client: &reqwest::Client,
    pack: Pack,
) -> Result<(Manifest, [&'static str; 2]), String> {
    let [first, second] = HOSTS;
    let from_first = manifest_from(client, first, pack);
    let from_second = manifest_from(client, second, pack);
    tokio::pin!(from_first, from_second);
    tokio::select! {
        result = &mut from_first => match result {
            Ok(manifest) => Ok((manifest, [first, second])),
            Err(_) => from_second.await.map(|manifest| (manifest, [second, first])),
        },
        result = &mut from_second => match result {
            Ok(manifest) => Ok((manifest, [second, first])),
            Err(_) => from_first.await.map(|manifest| (manifest, [first, second])),
        },
    }
}

/// 一边的清单，标签与大小要对得上。
async fn manifest_from(
    client: &reqwest::Client,
    host: &str,
    pack: Pack,
) -> Result<Manifest, String> {
    let url = format!("{host}/{}/manifest.json", pack.tag);
    let result = match get_small(client, &url).await {
        Ok(bytes) => match serde_json::from_slice::<Manifest>(&bytes) {
            Ok(manifest) if manifest.tag != pack.tag || manifest.parts.is_empty() => {
                Err(tr("download.wrong_manifest").to_owned())
            }
            Ok(manifest) => {
                let sum: u64 = manifest.parts.iter().map(|part| part.bytes).sum();
                if sum == manifest.archive.bytes {
                    Ok(manifest)
                } else {
                    Err(tr("download.manifest_size").to_owned())
                }
            }
            Err(error) => Err(tr_args("download.bad_manifest", &[("error", &error)])),
        },
        Err(error) => Err(error),
    };
    if let Err(error) = &result {
        tracing::warn!(url, error, "下载清单没取到");
    }
    result
}

async fn get_small(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
    let response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(describe)?;
    let bytes = response.bytes().await.map_err(describe)?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(tr("download.manifest_too_large").to_owned());
    }
    Ok(bytes.to_vec())
}

/// 下一块，边下边报进度（`before` 是这块之前已下好的字节数）；超过清单写的大小就停。
async fn fetch_part(
    client: &reqwest::Client,
    url: &str,
    expected: u64,
    before: u64,
    total: u64,
    shared: &Shared,
) -> Result<Vec<u8>, String> {
    let mut response = client
        .get(url)
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
        .map_err(describe)?;
    let mut bytes = Vec::with_capacity(expected as usize);
    let mut reported = Instant::now();
    while let Some(chunk) = response.chunk().await.map_err(describe)? {
        if shared.cancelled() {
            return Err(CANCELLED.to_owned());
        }
        bytes.extend_from_slice(&chunk);
        if bytes.len() as u64 > expected {
            return Err(tr("download.too_large").to_owned());
        }
        if reported.elapsed() >= REPORT_EVERY {
            reported = Instant::now();
            shared.set(Stage::Downloading {
                done: before + bytes.len() as u64,
                total,
            });
        }
    }
    Ok(bytes)
}

/// 解到临时目录，再把旧的模型目录换掉；中途失败不动原来装着的。
fn install(pack: Pack, archive: &Path, work: &Path, user_dir: &Path) -> Result<(), String> {
    let extracted = work.join("extracted");
    let file =
        File::open(archive).map_err(|error| tr_args("download.cant_open", &[("error", &error)]))?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(BufReader::new(file)));
    // unpack 不放行绝对路径与 `..`，解不出包外
    tar.unpack(&extracted)
        .map_err(|error| tr_args("download.unpack_failed", &[("error", &error)]))?;
    let source = pack.archive_path(&extracted);
    if !source.is_dir() {
        return Err(tr("download.no_model_dir").to_owned());
    }
    let target = pack.install_path(user_dir);
    let models_dir = target.parent().unwrap_or(user_dir);
    std::fs::create_dir_all(models_dir)
        .map_err(|error| tr_args("download.cant_create_model_dir", &[("error", &error)]))?;
    let pack_id = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(pack.tag);
    replace_installed_dir(&source, &target, work, models_dir, pack_id, |from, to| {
        std::fs::rename(from, to)
    })
}

fn replace_installed_dir<F>(
    source: &Path,
    target: &Path,
    work: &Path,
    models_dir: &Path,
    pack_id: &str,
    mut rename_fn: F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> std::io::Result<()>,
{
    let old = work.join("old");
    let had_old = target.exists();
    if had_old {
        rename_fn(target, &old)
            .map_err(|error| tr_args("download.cant_move_old", &[("error", &error)]))?;
    }
    if let Err(error) = rename_fn(source, target) {
        if had_old && let Err(rollback) = rename_fn(&old, target) {
            let preserved = evacuate_old_backup(&old, models_dir, pack_id);
            tracing::error!(
                %error,
                %rollback,
                backup = %preserved.display(),
                "model install and rollback both failed, preserving old backup outside work dir"
            );
            return Err(tr_args(
                "download.rollback_failed",
                &[
                    ("error", &error),
                    ("rollback", &rollback),
                    ("backup", &preserved.display()),
                ],
            ));
        }
        return Err(tr_args("download.cant_install", &[("error", &error)]));
    }
    if had_old {
        let _ = std::fs::remove_dir_all(&old);
    }
    Ok(())
}

fn describe(error: reqwest::Error) -> String {
    if error.is_timeout() {
        tr("download.timeout").to_owned()
    } else if let Some(status) = error.status() {
        tr_args("download.status", &[("status", &status.as_u16())])
    } else if error.is_connect() {
        tr("download.unreachable").to_owned()
    } else {
        tr_args("download.network", &[("error", &error)])
    }
}

fn sha256(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    use qingjian_platform::LocalModel;

    use super::*;

    #[test]
    #[ignore = "联网从模型仓库下 43 MB"]
    fn downloads_and_installs_tongbian() {
        let dir = std::env::temp_dir().join("qingjian-model-download-test");
        let _ = std::fs::remove_dir_all(&dir);
        let shared = Shared {
            stage: Mutex::new(Stage::Installing),
            cancel: AtomicBool::new(false),
            waker: None,
        };
        let pack = Pack::of(LocalModel::Tongbian).unwrap();
        run(pack, &dir, &shared).unwrap();
        let installed = pack.install_path(&dir);
        assert!(installed.join("hanzhang-tongbian-small.qjm").is_file());
        assert!(installed.join("LICENSE").is_file());
        assert!(
            !dir.join("models/.download-hanzhang-tongbian-v1.0.0")
                .exists()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn hashes_as_lowercase_hex() {
        assert_eq!(
            sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn reads_the_manifest_pack_sh_writes() {
        let text = r#"{
  "model": "zhiyi",
  "version": "1.0.0",
  "tag": "zhiyi-v1.0.0",
  "archive": {"bytes": 3, "sha256": "aa"},
  "parts": [
    {"name": "zhiyi-v1.0.0.tar.gz.part1", "bytes": 2, "sha256": "bb"},
    {"name": "zhiyi-v1.0.0.tar.gz.part2", "bytes": 1, "sha256": "cc"}
  ]
}"#;
        let manifest: Manifest = serde_json::from_str(text).unwrap();
        assert_eq!(manifest.tag, "zhiyi-v1.0.0");
        assert_eq!(manifest.archive.bytes, 3);
        assert_eq!(manifest.parts[1].name, "zhiyi-v1.0.0.tar.gz.part2");
    }

    #[test]
    fn cleanup_preserves_old_backup_when_rollback_directory_exists() {
        let dir =
            std::env::temp_dir().join(format!("qingjian-model-rollback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let work = dir.join(".download-test");
        let old = work.join("old");
        let extracted = work.join("extracted");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&extracted).unwrap();
        std::fs::write(old.join("keep.qjm"), b"old-model").unwrap();
        std::fs::write(extracted.join("tmp.qjm"), b"new-model").unwrap();
        std::fs::write(work.join("pack.tar.gz"), b"archive").unwrap();

        cleanup_work_dir(&work);
        assert!(old.join("keep.qjm").is_file());
        assert!(!extracted.exists());
        assert!(!work.join("pack.tar.gz").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn successful_upgrade_removes_old_and_work_without_residue() {
        let dir = std::env::temp_dir().join(format!(
            "qingjian-model-upgrade-clean-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let models = dir.join("models");
        let target = models.join("hanzhang-tongbian");
        let work = models.join(".download-hanzhang-tongbian-v1.0.0");
        let source = work.join("extracted/hanzhang/tongbian");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(target.join("hanzhang-tongbian-small.qjm"), b"v1-old").unwrap();
        std::fs::write(source.join("hanzhang-tongbian-small.qjm"), b"v2-new").unwrap();

        replace_installed_dir(
            &source,
            &target,
            &work,
            &models,
            "hanzhang-tongbian",
            |from, to| std::fs::rename(from, to),
        )
        .unwrap();
        assert!(
            !work.join("old").exists(),
            "old backup must be removed after upgrade"
        );
        cleanup_work_dir(&work);
        assert!(!work.exists(), "work dir must be completely cleaned");
        assert_eq!(
            std::fs::read(target.join("hanzhang-tongbian-small.qjm")).unwrap(),
            b"v2-new"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn double_failure_evacuates_backup_outside_work_and_survives_retry_wipe() {
        let dir =
            std::env::temp_dir().join(format!("qingjian-model-double-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let models = dir.join("models");
        let target = models.join("zhiyi-onnx");
        let work = models.join(".download-zhiyi-onnx-v1.0.0");
        let source = work.join("extracted/zhiyi-onnx");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(target.join("laya.int8g.onnx"), b"precious-old-model").unwrap();
        std::fs::write(source.join("laya.int8g.onnx"), b"incoming-model").unwrap();

        let mut step = 0usize;
        let err = replace_installed_dir(
            &source,
            &target,
            &work,
            &models,
            "zhiyi-onnx",
            |from, to| {
                step += 1;
                if step == 1 {
                    std::fs::rename(from, to)
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "simulated target locked",
                    ))
                }
            },
        );
        assert!(err.is_err());
        assert!(
            !work.join("old").exists(),
            "old must be evacuated out of work"
        );
        cleanup_work_dir(&work);
        assert!(!work.exists());

        // 模拟用户点重试下载：prepare_work_dir 清空重建 work，独立备份目录必须完好保留
        std::fs::create_dir_all(&work).unwrap();
        std::fs::write(work.join("stale.part"), b"partial").unwrap();
        prepare_work_dir(&work, &models, "zhiyi-onnx");
        assert!(!work.exists());

        let backups: Vec<_> = std::fs::read_dir(&models)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("zhiyi-onnx.backup-"))
            })
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(
            std::fs::read(backups[0].join("laya.int8g.onnx")).unwrap(),
            b"precious-old-model"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
