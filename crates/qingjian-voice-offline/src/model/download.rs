use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use super::{ModelFile, SpeechModel};
use crate::OfflineError;

/// 下载进度与取消开关，壳和下载线程共用一份。
#[derive(Debug, Default)]
pub struct DownloadProgress {
    received: AtomicU64,

    total: AtomicU64,

    speed_bps: AtomicU64,

    cancelled: AtomicBool,
}

impl DownloadProgress {
    pub const fn new() -> Self {
        Self {
            received: AtomicU64::new(0),
            total: AtomicU64::new(0),
            speed_bps: AtomicU64::new(0),
            cancelled: AtomicBool::new(false),
        }
    }

    pub fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    pub fn speed_bps(&self) -> u64 {
        self.speed_bps.load(Ordering::Relaxed)
    }

    /// 让正在进行的下载尽快停下（留着半截文件，下次续传）。
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    #[doc(hidden)]
    pub fn set_test_progress(&self, received: u64, total: u64) {
        self.received.store(received, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }

    fn begin(&self, total: u64) {
        self.cancelled.store(false, Ordering::Relaxed);
        self.received.store(0, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
        self.speed_bps.store(0, Ordering::Relaxed);
    }

    fn check(&self) -> Result<(), OfflineError> {
        if self.cancelled.load(Ordering::Relaxed) {
            Err(OfflineError::Cancelled)
        } else {
            Ok(())
        }
    }
}

static ACTIVE_ROOTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn lock_active_roots() -> MutexGuard<'static, Vec<PathBuf>> {
    ACTIVE_ROOTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn running() -> bool {
    !lock_active_roots().is_empty()
}

pub(super) fn running_under(root: &Path) -> bool {
    lock_active_roots().iter().any(|active| active == root)
}

pub(super) struct RunningGuard {
    root: PathBuf,
}

impl RunningGuard {
    pub(super) fn acquire(root: &Path) -> Result<Self, OfflineError> {
        let mut active = lock_active_roots();
        if active.iter().any(|entry| entry == root) {
            return Err(OfflineError::Busy);
        }
        let root = root.to_path_buf();
        active.push(root.clone());
        Ok(Self { root })
    }
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        let mut active = lock_active_roots();
        if let Some(pos) = active.iter().position(|entry| entry == &self.root) {
            active.swap_remove(pos);
        }
    }
}

impl SpeechModel {
    /// 下载缺的文件；`proxy` 为空不走代理（形如 `http://host:port`）。已装好的直接返回。
    pub fn download(&self, proxy: &str, progress: &DownloadProgress) -> Result<(), OfflineError> {
        let _guard = RunningGuard::acquire(&self.root)?;
        progress.begin(self.total_bytes());
        if self.installed() {
            progress
                .received
                .store(self.total_bytes(), Ordering::Relaxed);
            return Ok(());
        }
        let dir = self.dir();
        std::fs::create_dir_all(&dir)?;
        let _dir_lock = acquire_dir_lock(&dir)?;
        if self.installed() {
            progress
                .received
                .store(self.total_bytes(), Ordering::Relaxed);
            return Ok(());
        }
        let marker = dir.join(Self::VERIFIED);
        if marker.exists() {
            std::fs::remove_file(&marker)?;
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        if let Some(archive) = self.archive {
            let file = ModelFile {
                name: archive.file_name,
                size: archive.size,
                sha256: archive.sha256,
            };
            let partial = dir.join(format!("{}.part", archive.file_name));
            let archive_path = dir.join(archive.file_name);
            download_with_proxy_fallback(
                &runtime,
                proxy,
                archive.url,
                &file,
                &partial,
                0,
                progress,
            )?;
            if let Err(error) = verify(&partial, &file) {
                let _ = std::fs::remove_file(&partial);
                return Err(error);
            }
            if archive_path.exists() {
                std::fs::remove_file(&archive_path)?;
            }
            std::fs::rename(&partial, &archive_path)?;
            extract_tar_bz2(&archive_path, &dir)?;
            let _ = std::fs::remove_file(&archive_path);
            std::fs::write(&marker, b"ok")?;
            tracing::info!(
                bytes = archive.size,
                model = self.kind.id(),
                "speech archive downloaded and extracted"
            );
            return Ok(());
        }
        let mut done = 0;
        for file in &self.files {
            let target = dir.join(file.name);
            if std::fs::metadata(&target).is_ok_and(|meta| meta.len() == file.size)
                && verify(&target, file).is_ok()
            {
                done += file.size;
                progress.received.store(done, Ordering::Relaxed);
                continue;
            }
            let url = format!("{}{}", self.base_url, file.name);
            let partial = dir.join(format!("{}.part", file.name));
            download_with_proxy_fallback(&runtime, proxy, &url, file, &partial, done, progress)?;
            if let Err(error) = verify(&partial, file) {
                let _ = std::fs::remove_file(&partial);
                return Err(error);
            }
            if target.exists() {
                std::fs::remove_file(&target)?;
            }
            std::fs::rename(&partial, &target)?;
            done += file.size;
        }
        std::fs::write(&marker, b"ok")?;
        tracing::info!(bytes = done, "speech model downloaded and verified");
        Ok(())
    }
}

pub(super) fn acquire_dir_lock(dir: &Path) -> Result<std::fs::File, OfflineError> {
    let lock_path = dir.join(".download.lock");
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(OfflineError::Busy),
        Err(std::fs::TryLockError::Error(error)) => Err(OfflineError::Io(error)),
    }
}

fn download_with_proxy_fallback(
    runtime: &tokio::runtime::Runtime,
    proxy: &str,
    url: &str,
    file: &ModelFile,
    partial: &Path,
    done: u64,
    progress: &DownloadProgress,
) -> Result<(), OfflineError> {
    let routes = candidate_routes(url, proxy);
    let last_idx = routes.len().saturating_sub(1);
    let mut last_error = None;
    for (idx, (target_url, route_proxy)) in routes.into_iter().enumerate() {
        progress.check()?;
        let http = client(&route_proxy)?;
        let allow_slow_abort = idx < last_idx;
        match runtime.block_on(fetch(
            &http,
            &target_url,
            file,
            partial,
            done,
            progress,
            allow_slow_abort,
        )) {
            Ok(()) => return Ok(()),
            Err(error @ (OfflineError::Cancelled | OfflineError::Integrity)) => return Err(error),
            Err(error) => {
                tracing::warn!(%error, url = %target_url, has_proxy = !route_proxy.is_empty(), "model download route failed, trying next");
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or(OfflineError::Network(
        "no available download route".to_owned(),
    )))
}

fn candidate_routes(url: &str, configured_proxy: &str) -> Vec<(String, String)> {
    let mut routes = Vec::new();
    if let Some(proxy) = resolve_proxy(configured_proxy) {
        routes.push((url.to_owned(), proxy));
    }
    if url.starts_with("https://github.com/") {
        routes.push((format!("https://cdn.gh-proxy.org/{url}"), String::new()));
        routes.push((format!("https://gh-proxy.org/{url}"), String::new()));
        routes.push((format!("https://hk.gh-proxy.org/{url}"), String::new()));
        routes.push((format!("https://edgeone.gh-proxy.org/{url}"), String::new()));
    }
    routes.push((url.to_owned(), String::new()));
    routes
}

fn resolve_proxy(configured: &str) -> Option<String> {
    if !configured.trim().is_empty() {
        return Some(normalize_proxy(configured));
    }
    for key in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"] {
        if let Ok(val) = std::env::var(key)
            && !val.trim().is_empty()
        {
            return Some(normalize_proxy(&val));
        }
    }
    #[cfg(windows)]
    {
        if let Some(sys) = windows_system_proxy() {
            return Some(sys);
        }
    }
    None
}

fn normalize_proxy(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    }
}

#[cfg(windows)]
fn windows_system_proxy() -> Option<String> {
    let key = windows_registry::CURRENT_USER
        .open(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings")
        .ok()?;
    let enabled = key.get_u32("ProxyEnable").ok()?;
    if enabled != 1 {
        return None;
    }
    let server = key.get_string("ProxyServer").ok()?;
    parse_windows_proxy_server(&server)
}

#[cfg(any(windows, test))]
fn parse_windows_proxy_server(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.contains('=') {
        return Some(normalize_proxy(trimmed));
    }
    let mut http = None;
    for part in trimmed.split(';') {
        let Some((scheme, addr)) = part.trim().split_once('=') else {
            continue;
        };
        let addr = addr.trim();
        if addr.is_empty() {
            continue;
        }
        if scheme.eq_ignore_ascii_case("https") {
            return Some(normalize_proxy(addr));
        }
        if scheme.eq_ignore_ascii_case("http") {
            http = Some(normalize_proxy(addr));
        }
    }
    http
}

fn extract_tar_bz2(archive: &Path, dest: &Path) -> Result<(), OfflineError> {
    let file = std::fs::File::open(archive)?;
    let reader = std::io::BufReader::new(file);
    let bz = bzip2_rs::DecoderReader::new(reader);
    let mut tar = tar::Archive::new(bz);
    let entries = tar
        .entries()
        .map_err(|error| OfflineError::Decode(format!("cannot read tar entries: {error}")))?;
    for entry in entries {
        let mut entry =
            entry.map_err(|error| OfflineError::Decode(format!("invalid tar entry: {error}")))?;
        let rel = {
            let path = entry
                .path()
                .map_err(|error| OfflineError::Decode(format!("invalid entry path: {error}")))?;
            strip_first_component(&path)
        };
        let Some(rel) = rel else {
            continue;
        };
        let out_path = dest.join(rel);
        let kind = entry.header().entry_type();
        if kind.is_dir() {
            std::fs::create_dir_all(&out_path)?;
        } else if kind.is_file() {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut out = std::fs::File::create(&out_path)?;
            std::io::copy(&mut entry, &mut out)?;
        }
    }
    Ok(())
}

fn strip_first_component(path: &Path) -> Option<std::path::PathBuf> {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    let mut skipped_root = false;
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(part) => {
                if !skipped_root {
                    skipped_root = true;
                    continue;
                }
                out.push(part);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if out.as_os_str().is_empty() {
        None
    } else {
        Some(out)
    }
}

async fn fetch(
    client: &reqwest::Client,
    url: &str,
    file: &ModelFile,
    partial: &Path,
    done: u64,
    progress: &DownloadProgress,
    allow_slow_abort: bool,
) -> Result<(), OfflineError> {
    let mut offset = std::fs::metadata(partial).map_or(0, |meta| meta.len());
    if offset > file.size {
        std::fs::remove_file(partial)?;
        offset = 0;
    }
    if offset == file.size {
        return Ok(());
    }
    let mut request = client.get(url);
    if offset > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={offset}-"));
    }
    let mut response = run_cancellable(progress, request.send()).await?;
    match response.status().as_u16() {
        200 => offset = 0,
        206 => {}
        status => return Err(OfflineError::Http(status)),
    }
    let mut sink = OpenOptions::new()
        .create(true)
        .write(true)
        .append(offset > 0)
        .truncate(offset == 0)
        .open(partial)?;
    let mut received = offset;
    let started = Instant::now();
    let mut last_tick = Instant::now();
    let mut window_bytes: u64 = 0;
    let mut session_bytes: u64 = 0;
    progress.received.store(done + received, Ordering::Relaxed);
    progress.speed_bps.store(0, Ordering::Relaxed);
    while let Some(chunk) = run_cancellable(progress, response.chunk()).await? {
        progress.check()?;
        let len = chunk.len() as u64;
        received += len;
        window_bytes += len;
        session_bytes += len;
        if received > file.size {
            drop(sink);
            std::fs::remove_file(partial)?;
            return Err(OfflineError::Integrity);
        }
        sink.write_all(&chunk)?;
        progress.received.store(done + received, Ordering::Relaxed);
        let tick_elapsed = last_tick.elapsed();
        if tick_elapsed >= Duration::from_millis(500) {
            let bps = ((window_bytes as f64) / tick_elapsed.as_secs_f64()) as u64;
            progress.speed_bps.store(bps, Ordering::Relaxed);
            window_bytes = 0;
            last_tick = Instant::now();
        }
        if allow_slow_abort {
            let total_elapsed = started.elapsed();
            if total_elapsed >= SLOW_CHECK_WINDOW {
                let avg_bps = ((session_bytes as f64) / total_elapsed.as_secs_f64()) as u64;
                if avg_bps < MIN_MIRROR_SPEED_BPS {
                    sink.sync_all()?;
                    return Err(OfflineError::Network(format!(
                        "route too slow ({} KB/s), switching",
                        avg_bps / 1024
                    )));
                }
            }
        }
    }
    sink.sync_all()?;
    Ok(())
}

async fn run_cancellable<T, F>(progress: &DownloadProgress, fut: F) -> Result<T, OfflineError>
where
    F: std::future::Future<Output = Result<T, reqwest::Error>>,
{
    let wait_cancel = async {
        loop {
            if progress.cancelled.load(Ordering::Relaxed) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::select! {
        res = fut => res.map_err(OfflineError::from),
        _ = wait_cancel => Err(OfflineError::Cancelled),
    }
}

fn verify(path: &Path, file: &ModelFile) -> Result<(), OfflineError> {
    let mut reader = std::fs::File::open(path)?;
    if reader.metadata()?.len() != file.size {
        return Err(OfflineError::Integrity);
    }
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; 1 << 16];
    loop {
        let n = reader.read(&mut buffer)?;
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
    if digest == file.sha256 {
        Ok(())
    } else {
        Err(OfflineError::Integrity)
    }
}

// 安卓无系统 TLS 链，固定使用 rustls + 内置根证书。
fn client(proxy: &str) -> Result<reqwest::Client, OfflineError> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|error| OfflineError::Network(error.to_string()))?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let mut builder = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .https_only(true)
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(STALL_TIMEOUT)
        .user_agent("mengren-voice-model");
    if !proxy.trim().is_empty() {
        builder = builder.proxy(reqwest::Proxy::all(proxy.trim())?);
    } else {
        builder = builder.no_proxy();
    }
    Ok(builder.build()?)
}

const STALL_TIMEOUT: Duration = Duration::from_secs(15);
const SLOW_CHECK_WINDOW: Duration = Duration::from_secs(10);
const MIN_MIRROR_SPEED_BPS: u64 = 250 * 1024;

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        DownloadProgress, acquire_dir_lock, candidate_routes, parse_windows_proxy_server,
        strip_first_component, verify,
    };
    use crate::OfflineError;
    use crate::model::{ModelFile, SpeechModel};

    #[test]
    fn strip_first_component_blocks_traversal() {
        assert_eq!(
            strip_first_component(Path::new("pkg/tokenizer/vocab.json")),
            Some(Path::new("tokenizer/vocab.json").to_path_buf())
        );
        assert_eq!(strip_first_component(Path::new("pkg/")), None);
        assert_eq!(strip_first_component(Path::new("pkg/../evil")), None);
        assert_eq!(strip_first_component(Path::new("/abs/path")), None);
    }

    #[test]
    fn candidate_routes_and_proxy_parser() {
        assert_eq!(
            parse_windows_proxy_server("127.0.0.1:7897").as_deref(),
            Some("http://127.0.0.1:7897")
        );
        assert_eq!(
            parse_windows_proxy_server("http=127.0.0.1:8080;https=127.0.0.1:7897").as_deref(),
            Some("http://127.0.0.1:7897")
        );
        let url = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/a.tar.bz2";
        let routes = candidate_routes(url, "127.0.0.1:7897");
        assert_eq!(
            routes[0],
            (url.to_owned(), "http://127.0.0.1:7897".to_owned())
        );
        assert_eq!(routes[1].0, format!("https://cdn.gh-proxy.org/{url}"));
        assert!(routes[1].1.is_empty());
        assert_eq!(routes.last().unwrap(), &(url.to_owned(), String::new()));
    }

    #[test]
    fn verify_checks_size_and_hash() {
        let dir = std::env::temp_dir().join(format!("mengren-voice-verify-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a");
        std::fs::write(&path, b"abc").unwrap();
        let file = ModelFile {
            name: "a",
            size: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        };
        assert!(verify(&path, &file).is_ok());
        std::fs::write(&path, b"abd").unwrap();
        assert!(verify(&path, &file).is_err());
        std::fs::write(&path, b"abcd").unwrap();
        assert!(verify(&path, &file).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dir_lock_blocks_concurrent_process_download_and_preserves_verified_marker() {
        let root = std::env::temp_dir().join(format!("mengren-voice-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let model = SpeechModel::with_source(
            &root,
            "https://example.invalid/",
            vec![ModelFile {
                name: "model.int8.onnx",
                size: 3,
                sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            }],
        );
        std::fs::create_dir_all(model.dir()).unwrap();
        let marker = model.dir().join(SpeechModel::VERIFIED);
        std::fs::write(&marker, b"ok").unwrap();
        assert!(marker.is_file());

        let lock_file = acquire_dir_lock(&model.dir()).unwrap();
        assert!(matches!(
            acquire_dir_lock(&model.dir()),
            Err(OfflineError::Busy)
        ));

        let progress = DownloadProgress::new();
        assert!(matches!(
            model.download("", &progress),
            Err(OfflineError::Busy)
        ));
        assert!(
            marker.is_file(),
            ".verified marker must be preserved when concurrent lock blocks download"
        );
        assert_eq!(std::fs::read(&marker).unwrap(), b"ok");

        drop(lock_file);
        assert!(acquire_dir_lock(&model.dir()).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }
}
