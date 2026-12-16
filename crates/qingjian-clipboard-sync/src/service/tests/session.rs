//! 长连接私密推送失败或半开超时后，短连接兜底仍能送达且只入槽一次。

use super::{Device, device, wait_for};
use crate::SyncEvent;
use crate::channel::{Opening, accept, read_opening};
use crate::identity::Identity;
use crate::private::{MAX_SECRET_BYTES, PrivateVault, Secret};
use crate::service::lock;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const FRAME_PING: u8 = 1;
const FRAME_PONG: u8 = 2;
const FRAME_ACK: u8 = 4;
const FRAME_FULL_SYNC_REQ: u8 = 5;
const FRAME_FULL_SYNC_WANT: u8 = 6;
const FRAME_PRIVATE: u8 = 7;
const FRAME_METADATA: u8 = 9;
const FRAME_PHRASES_DIGEST: u8 = 10;
const FRAME_PHRASES_WANT: u8 = 11;

const REQUEST: &[u8] = b"private-capabilities-v1";
const AVAILABLE: &[u8] = b"private-receiver-v1";
const ACCEPTED: &[u8] = b"private-accepted-v1";

#[derive(Clone, Copy)]
enum Fault {
    CloseOnPrivate,
    HangOnPrivate,
}

struct FakeState {
    vault: PrivateVault,
    accepted: AtomicUsize,
    long_private_frames: AtomicUsize,
    long_private_finished: AtomicUsize,
    short_private_attempts: AtomicUsize,
    release: (Mutex<bool>, Condvar),
}

impl FakeState {
    fn new() -> Self {
        Self {
            vault: PrivateVault::default(),
            accepted: AtomicUsize::new(0),
            long_private_frames: AtomicUsize::new(0),
            long_private_finished: AtomicUsize::new(0),
            short_private_attempts: AtomicUsize::new(0),
            release: (Mutex::new(false), Condvar::new()),
        }
    }

    fn release(&self) {
        let mut released = self.release.0.lock().unwrap_or_else(|e| e.into_inner());
        *released = true;
        self.release.1.notify_all();
    }

    fn wait_release(&self, timeout: Duration) {
        let released = self.release.0.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self
            .release
            .1
            .wait_timeout_while(released, timeout, |released| !*released);
    }
}

struct FakeReceiver {
    identity: Identity,
    address: SocketAddr,
    state: Arc<FakeState>,
    stopping: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl FakeReceiver {
    fn start(fault: Fault) -> Self {
        let identity = Identity::generate().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let state = Arc::new(FakeState::new());
        let stopping = Arc::new(AtomicBool::new(false));
        let server_identity = identity.clone();
        let server_state = state.clone();
        let server_stopping = stopping.clone();
        let accept = thread::spawn(move || {
            while !server_stopping.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                        let identity = server_identity.clone();
                        let state = server_state.clone();
                        thread::spawn(move || {
                            let _ = handle_connection(stream, &identity, &state, fault);
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            identity,
            address,
            state,
            stopping,
            accept: Some(accept),
        }
    }

    fn shutdown(&mut self) {
        self.stopping.store(true, Ordering::SeqCst);
        self.state.release();
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for FakeReceiver {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn handle_connection(
    mut stream: TcpStream,
    identity: &Identity,
    state: &Arc<FakeState>,
    fault: Fault,
) -> Result<(), crate::SyncError> {
    match read_opening(&mut stream)? {
        Opening::Persistent => handle_persistent(stream, identity, state, fault),
        Opening::Capabilities => {
            let mut channel = accept(stream, identity, |_| true)?;
            if channel.receive_limited(64)? != REQUEST {
                return Err(crate::SyncError::Handshake);
            }
            channel.send(AVAILABLE)?;
            let _ = channel.receive_limited(8)?;
            Ok(())
        }
        Opening::Private => {
            state.short_private_attempts.fetch_add(1, Ordering::SeqCst);
            let mut channel = accept(stream, identity, |_| true)?;
            let bytes = channel.receive_limited(MAX_SECRET_BYTES + 8)?;
            if !store_secret(state, &channel, &bytes) {
                return Err(crate::SyncError::Handshake);
            }
            channel.send(ACCEPTED)?;
            let _ = channel.receive_limited(8)?;
            Ok(())
        }
        _ => Err(crate::SyncError::Handshake),
    }
}

fn handle_persistent(
    stream: TcpStream,
    identity: &Identity,
    state: &Arc<FakeState>,
    fault: Fault,
) -> Result<(), crate::SyncError> {
    let mut channel = accept(stream, identity, |_| true)?;
    loop {
        let frame = match channel.receive_limited(1 << 20) {
            Ok(frame) => frame,
            Err(_) => return Ok(()),
        };
        if frame.is_empty() {
            return Ok(());
        }
        match frame[0] {
            FRAME_METADATA => channel.send(&[FRAME_ACK])?,
            FRAME_FULL_SYNC_REQ => channel.send(&[FRAME_FULL_SYNC_WANT, b'[', b']'])?,
            FRAME_PING => channel.send(&[FRAME_PONG])?,
            FRAME_PHRASES_DIGEST => channel.send(&[FRAME_PHRASES_WANT, 0])?,
            FRAME_PRIVATE => {
                state.long_private_frames.fetch_add(1, Ordering::SeqCst);
                match fault {
                    Fault::CloseOnPrivate => return Ok(()),
                    Fault::HangOnPrivate => {
                        state.wait_release(Duration::from_secs(10));
                        let _ = store_secret(state, &channel, &frame[1..]);
                        state.long_private_finished.fetch_add(1, Ordering::SeqCst);
                        return Ok(());
                    }
                }
            }
            _ => return Ok(()),
        }
    }
}

fn store_secret<S: std::io::Read + std::io::Write>(
    state: &FakeState,
    channel: &crate::channel::SecureChannel<S>,
    bytes: &[u8],
) -> bool {
    let Some((header, text)) = bytes.split_at_checked(8) else {
        return false;
    };
    let Ok(header) = header.try_into() else {
        return false;
    };
    let expires = i64::from_be_bytes(header);
    let Ok(text) = std::str::from_utf8(text) else {
        return false;
    };
    let Some(secret) = Secret::new(text.to_owned()) else {
        return false;
    };
    let peer_id = crate::service::device_id_of(channel.remote());
    let secret_id = crate::service::session::secret_id_of(expires, text);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64);
    let remaining = expires.saturating_sub(now);
    if remaining <= 0 {
        return false;
    }
    let accepted = state.vault.store_once(
        &peer_id,
        &secret_id,
        secret,
        Duration::from_millis(remaining as u64),
    );
    if accepted {
        state.accepted.fetch_add(1, Ordering::SeqCst);
    }
    accepted
}

fn phone_for(fake: &FakeReceiver, tag: &str) -> Device {
    let phone = device(tag, "手机");
    lock(&phone.service.shared.book)
        .add(
            &fake.identity.public,
            "接收端".into(),
            Some(fake.address.to_string()),
        )
        .unwrap();
    phone
        .service
        .shared
        .sessions
        .sync_peers(&phone.service.shared);
    phone
}

#[test]
fn long_private_push_failure_falls_back_to_single_short_delivery() {
    let mut fake = FakeReceiver::start(Fault::CloseOnPrivate);
    let phone = phone_for(&fake, "priv-long-fail");
    assert!(
        phone
            .service
            .send_private(Secret::new("fallback-pw".into()).unwrap())
    );
    let event = wait_for(&phone, |event| {
        matches!(
            event,
            SyncEvent::PrivateSent { .. } | SyncEvent::PrivateFailed
        )
    });
    assert!(matches!(event, SyncEvent::PrivateSent { count: 1 }));
    assert_eq!(fake.state.long_private_frames.load(Ordering::SeqCst), 1);
    assert_eq!(fake.state.short_private_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(fake.state.accepted.load(Ordering::SeqCst), 1);
    let (id, secret) = fake.state.vault.peek().expect("fallback delivered secret");
    assert_eq!(secret.as_str(), "fallback-pw");
    assert!(fake.state.vault.consume(id));
    assert!(fake.state.vault.peek().is_none());
    fake.shutdown();
    drop(phone);
}

#[test]
fn half_open_private_push_timeout_falls_back_to_short_delivery() {
    let mut fake = FakeReceiver::start(Fault::HangOnPrivate);
    let phone = phone_for(&fake, "priv-long-timeout");
    let started = Instant::now();
    assert!(
        phone
            .service
            .send_private(Secret::new("timeout-pw".into()).unwrap())
    );
    let event = wait_for(&phone, |event| {
        matches!(
            event,
            SyncEvent::PrivateSent { .. } | SyncEvent::PrivateFailed
        )
    });
    assert!(matches!(event, SyncEvent::PrivateSent { count: 1 }));
    assert!(
        started.elapsed() >= Duration::from_millis(1500),
        "private fallback skipped the long-connection timeout"
    );
    assert_eq!(fake.state.long_private_frames.load(Ordering::SeqCst), 1);
    assert_eq!(fake.state.short_private_attempts.load(Ordering::SeqCst), 1);
    assert_eq!(fake.state.accepted.load(Ordering::SeqCst), 1);
    let (id, secret) = fake.state.vault.peek().expect("fallback delivered secret");
    assert_eq!(secret.as_str(), "timeout-pw");
    fake.state.release();
    let deadline = Instant::now() + Duration::from_secs(5);
    while fake.state.long_private_finished.load(Ordering::SeqCst) == 0 {
        assert!(
            Instant::now() < deadline,
            "late long private delivery did not finish"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(fake.state.accepted.load(Ordering::SeqCst), 1);
    assert_eq!(
        fake.state
            .vault
            .peek()
            .expect("secret stays once")
            .1
            .as_str(),
        "timeout-pw"
    );
    assert!(fake.state.vault.consume(id));
    assert!(fake.state.vault.peek().is_none());
    fake.shutdown();
    drop(phone);
}
