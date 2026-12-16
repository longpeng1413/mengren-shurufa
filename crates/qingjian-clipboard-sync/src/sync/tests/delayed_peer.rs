//! 模拟长连接私密帧半开延迟的真实加密接收节点，用于验证 `SyncService` 2 秒超时短连接回退与迟到重放去重。

use crate::channel::{Opening, accept, read_opening};
use crate::identity::Identity;
use crate::private::{MAX_SECRET_BYTES, PrivateVault, Secret};
use crate::record::{Record, Stamp};
use crate::sync::Replica;
use crate::{SyncError, SyncEvent, SyncOptions, SyncService};
use std::collections::BTreeMap;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone, Default)]
pub(super) struct GuardedHistory(Arc<Mutex<BTreeMap<String, Record>>>);

impl GuardedHistory {
    pub fn len(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

impl Replica for GuardedHistory {
    fn stamps(&self) -> Result<Vec<Stamp>, SyncError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .values()
            .map(|r| r.stamp.clone())
            .collect())
    }

    fn record(&self, id: &str) -> Result<Option<Record>, SyncError> {
        Ok(self.0.lock().unwrap().get(id).cloned())
    }

    fn apply(&mut self, record: Record) -> Result<(), SyncError> {
        self.0
            .lock()
            .unwrap()
            .insert(record.stamp.id.clone(), record);
        Ok(())
    }
}

pub(super) fn start_local_service(
    dir: &Path,
    name: &str,
) -> (SyncService, GuardedHistory, mpsc::Receiver<SyncEvent>) {
    let history = GuardedHistory::default();
    let (tx, rx) = mpsc::channel();
    let svc = SyncService::start(
        SyncOptions {
            directory: dir.to_path_buf(),
            name: name.to_owned(),
            model: String::new(),
            own_discovery: false,
            relay: Default::default(),
        },
        Box::new(history.clone()),
        tx,
    )
    .unwrap();
    (svc, history, rx)
}

pub(super) fn wait_event(
    rx: &mpsc::Receiver<SyncEvent>,
    pred: impl Fn(&SyncEvent) -> bool,
) -> SyncEvent {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let ev = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("expected SyncEvent within timeout");
        if pred(&ev) {
            return ev;
        }
    }
}

pub(super) fn assert_no_private_files_or_plaintext(dir: &Path, secrets: &[&str]) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        for entry in std::fs::read_dir(&cur).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            assert!(
                matches!(file_name, "identity.key" | "peers.json" | "peers.json.bak"),
                "unexpected private or cache file persisted on disk: {}",
                path.display()
            );
            let bytes = std::fs::read(&path).unwrap();
            for needle in secrets {
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == needle.as_bytes()),
                    "secret plaintext leaked into disk file {}",
                    path.display()
                );
            }
        }
    }
}

pub(super) struct DelayedLongReceiver {
    pub identity: Identity,

    pub address: SocketAddr,

    pub vault: Arc<PrivateVault>,

    pub short_hits: Arc<AtomicUsize>,

    pub long_done: Arc<AtomicUsize>,

    release: Arc<(Mutex<bool>, Condvar)>,

    stop: Arc<AtomicBool>,

    handle: Option<std::thread::JoinHandle<()>>,
}

impl DelayedLongReceiver {
    pub fn spawn() -> Self {
        let identity = Identity::generate().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let vault = Arc::new(PrivateVault::default());
        let short_hits = Arc::new(AtomicUsize::new(0));
        let long_done = Arc::new(AtomicUsize::new(0));
        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let (id_c, v_c, sh_c, ld_c, rel_c, st_c) = (
            identity.clone(),
            vault.clone(),
            short_hits.clone(),
            long_done.clone(),
            release.clone(),
            stop.clone(),
        );
        let handle = std::thread::spawn(move || {
            while !st_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                        let (id_s, v_s, sh_s, ld_s, rel_s) = (
                            id_c.clone(),
                            v_c.clone(),
                            sh_c.clone(),
                            ld_c.clone(),
                            rel_c.clone(),
                        );
                        std::thread::spawn(move || {
                            let _ = Self::serve(&mut stream, &id_s, &v_s, &sh_s, &ld_s, &rel_s);
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            identity,
            address,
            vault,
            short_hits,
            long_done,
            release,
            stop,
            handle: Some(handle),
        }
    }

    fn store_wire(vault: &PrivateVault, peer_pub: &[u8; 32], payload: &[u8]) -> bool {
        let Some((hdr, body)) = payload.split_at_checked(8) else {
            return false;
        };
        let expires = i64::from_be_bytes(hdr.try_into().unwrap());
        let Ok(text) = std::str::from_utf8(body) else {
            return false;
        };
        let Some(secret) = Secret::new(text.to_owned()) else {
            return false;
        };
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let rem = expires.saturating_sub(now_ms);
        if rem <= 0 {
            return false;
        }
        let peer_id = crate::service::device_id_of(peer_pub);
        let digest = <sha2::Sha256 as sha2::Digest>::digest(payload);
        let secret_id = format!("{digest:x}");
        vault.store_once(
            &peer_id,
            &secret_id,
            secret,
            Duration::from_millis(rem as u64),
        )
    }

    fn serve(
        stream: &mut TcpStream,
        identity: &Identity,
        vault: &PrivateVault,
        short_hits: &AtomicUsize,
        long_done: &AtomicUsize,
        release: &(Mutex<bool>, Condvar),
    ) -> Result<(), SyncError> {
        match read_opening(stream)? {
            Opening::Persistent => {
                let mut ch = accept(stream, identity, |_| true)?;
                while let Ok(frame) = ch.receive_limited(1 << 20) {
                    if frame.is_empty() {
                        break;
                    }
                    match frame[0] {
                        9 => ch.send(&[4])?,
                        5 => ch.send(&[6, b'[', b']'])?,
                        1 => ch.send(&[2])?,
                        10 => ch.send(&[11, 0])?,
                        7 => {
                            let guard = release.0.lock().unwrap();
                            let _ = release.1.wait_timeout_while(
                                guard,
                                Duration::from_secs(10),
                                |go| !*go,
                            );
                            let _ = Self::store_wire(vault, ch.remote(), &frame[1..]);
                            long_done.fetch_add(1, Ordering::Release);
                            break;
                        }
                        _ => break,
                    }
                }
                Ok(())
            }
            Opening::Capabilities => {
                let mut ch = accept(stream, identity, |_| true)?;
                if ch.receive_limited(64)? == b"private-capabilities-v1" {
                    ch.send(b"private-receiver-v1")?;
                    let _ = ch.receive_limited(8)?;
                }
                Ok(())
            }
            Opening::Private => {
                short_hits.fetch_add(1, Ordering::AcqRel);
                let mut ch = accept(stream, identity, |_| true)?;
                let bytes = ch.receive_limited(MAX_SECRET_BYTES + 8)?;
                if !Self::store_wire(vault, ch.remote(), &bytes) {
                    return Err(SyncError::Handshake);
                }
                ch.send(b"private-accepted-v1")?;
                let _ = ch.receive_limited(8)?;
                Ok(())
            }
            _ => Err(SyncError::Handshake),
        }
    }

    pub fn release_long(&self) {
        *self.release.0.lock().unwrap() = true;
        self.release.1.notify_all();
    }
}

impl Drop for DelayedLongReceiver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.release_long();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
