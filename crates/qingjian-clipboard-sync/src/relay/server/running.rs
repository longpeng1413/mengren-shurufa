//! 事件驱动有界线程中转服务：3-Reactor（`accept` / `register` / `bridge`）+ 有界短握手池。

use super::bridge::BridgeHandle;
use super::broker::{Broker, HANDSHAKE_TIMEOUT, THREAD_STACK_BYTES};
use super::handshake::HandshakePool;
use super::io_wait::{DeadlineStream, PollerGuard, alloc_unique_key, new_events};
use super::register::RegisterHandle;
use polling::Poller;
use std::collections::HashMap;
use std::io::Read;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const LISTENER_KEY: usize = 0;
const MAX_PRE_HANDSHAKE: usize = 32;
const MAX_HEADER_BYTES: usize = 8192;

pub struct RelayServer {
    address: SocketAddr,

    stop: Arc<AtomicBool>,

    accept_poller: Arc<Poller>,

    register: RegisterHandle,

    bridge: BridgeHandle,

    handshake_pool: Arc<HandshakePool>,

    accept_thread: Option<JoinHandle<()>>,

    register_thread: Option<JoinHandle<()>>,

    bridge_thread: Option<JoinHandle<()>>,

    #[cfg(test)]
    pub(super) recorder: Arc<Broker>,
}

impl RelayServer {
    pub fn start(address: SocketAddr, token: String) -> std::io::Result<Self> {
        if !(24..=256).contains(&token.len()) || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(std::io::Error::other("invalid relay access token"));
        }
        let listener = TcpListener::bind(address)?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let broker = Arc::new(Broker::default());
        #[cfg(test)]
        let recorder = broker.clone();

        let (register, register_thread) = RegisterHandle::spawn(broker.clone(), stop.clone())?;
        let (bridge, bridge_thread) = match BridgeHandle::spawn(broker.clone(), stop.clone()) {
            Ok(pair) => pair,
            Err(err) => {
                stop.store(true, Ordering::Release);
                register.wake();
                let _ = register_thread.join();
                return Err(err);
            }
        };
        let handshake_pool =
            match HandshakePool::spawn(token, broker, register.clone(), bridge.clone()) {
                Ok(pool) => Arc::new(pool),
                Err(err) => {
                    stop.store(true, Ordering::Release);
                    register.wake();
                    bridge.wake();
                    let _ = register_thread.join();
                    let _ = bridge_thread.join();
                    return Err(err);
                }
            };
        let accept_poller = match Poller::new() {
            Ok(poller) => Arc::new(poller),
            Err(err) => {
                stop.store(true, Ordering::Release);
                handshake_pool.shutdown();
                register.wake();
                bridge.wake();
                let _ = register_thread.join();
                let _ = bridge_thread.join();
                return Err(err);
            }
        };
        let listener_guard =
            match PollerGuard::new(accept_poller.clone(), listener, LISTENER_KEY, true, false) {
                Ok(guard) => guard,
                Err(err) => {
                    stop.store(true, Ordering::Release);
                    handshake_pool.shutdown();
                    register.wake();
                    bridge.wake();
                    let _ = register_thread.join();
                    let _ = bridge_thread.join();
                    return Err(err);
                }
            };

        let pool_for_accept = handshake_pool.clone();
        let reactor_poller = accept_poller.clone();
        let reactor_stop = stop.clone();
        let accept_thread = match std::thread::Builder::new()
            .name("relay-accept".into())
            .stack_size(THREAD_STACK_BYTES)
            .spawn(move || {
                let mut reactor = AcceptReactor {
                    poller: reactor_poller,
                    listener: listener_guard,
                    pool: pool_for_accept,
                    stop: reactor_stop,
                    pre_handshake: HashMap::with_capacity(MAX_PRE_HANDSHAKE),
                    next_key: 1,
                };
                reactor.run();
            }) {
            Ok(handle) => handle,
            Err(err) => {
                stop.store(true, Ordering::Release);
                handshake_pool.shutdown();
                register.wake();
                bridge.wake();
                let _ = register_thread.join();
                let _ = bridge_thread.join();
                return Err(err);
            }
        };

        Ok(Self {
            address,
            stop,
            accept_poller,
            register,
            bridge,
            handshake_pool,
            accept_thread: Some(accept_thread),
            register_thread: Some(register_thread),
            bridge_thread: Some(bridge_thread),
            #[cfg(test)]
            recorder,
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }
}

impl Drop for RelayServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.accept_poller.notify();
        self.handshake_pool.shutdown();
        self.register.wake();
        self.bridge.wake();
        if let Some(thread) = self.accept_thread.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.register_thread.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.bridge_thread.take() {
            let _ = thread.join();
        }
    }
}

struct PreConn {
    guard: PollerGuard<TcpStream>,

    accepted_at: Instant,

    deadline: Instant,

    buffer: Vec<u8>,
}

struct AcceptReactor {
    poller: Arc<Poller>,

    listener: PollerGuard<TcpListener>,

    pool: Arc<HandshakePool>,

    stop: Arc<AtomicBool>,

    pre_handshake: HashMap<usize, PreConn>,

    next_key: usize,
}

impl AcceptReactor {
    fn run(&mut self) {
        let mut events = new_events(64);
        self.accept_all();
        while !self.stop.load(Ordering::Acquire) {
            self.sweep_expired(Instant::now());
            if self.listener.ensure_interest(true, false).is_err() {
                break;
            }
            self.sync_pre_interests();
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            let timeout = self.next_timeout(Instant::now());
            events.clear();
            match self.poller.wait(&mut events, timeout) {
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
            let ready_keys: Vec<usize> = events.iter().map(|ev| ev.key).collect();
            for key in ready_keys {
                if key == LISTENER_KEY {
                    self.listener.disarm();
                    self.accept_all();
                } else {
                    self.advance_pre_conn(key);
                }
            }
        }
        self.pre_handshake.clear();
    }

    fn alloc_key(&mut self) -> usize {
        alloc_unique_key(&mut self.next_key, |key| {
            self.pre_handshake.contains_key(&key)
        })
    }

    fn accept_all(&mut self) {
        while !self.stop.load(Ordering::Acquire) {
            match self.listener.accept() {
                Ok((tcp, _)) => {
                    if tcp.set_nonblocking(true).is_err() {
                        continue;
                    }
                    let _ = tcp.set_nodelay(true);
                    let accepted_at = Instant::now();
                    let deadline = accepted_at + HANDSHAKE_TIMEOUT;
                    self.stage_or_dispatch(tcp, accepted_at, deadline);
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    fn stage_or_dispatch(&mut self, mut tcp: TcpStream, accepted_at: Instant, deadline: Instant) {
        let mut buffer = Vec::new();
        match drain_header_bytes(&mut tcp, &mut buffer) {
            HeaderProgress::Ready => {
                if let Ok(stream) = DeadlineStream::with_prefetched(tcp, deadline, buffer) {
                    let _ = self.pool.submit(stream);
                }
            }
            HeaderProgress::Pending => {
                if self.pre_handshake.len() >= MAX_PRE_HANDSHAKE {
                    self.evict_oldest_pre_conn();
                }
                let key = self.alloc_key();
                if let Ok(guard) = PollerGuard::new(self.poller.clone(), tcp, key, true, false) {
                    self.pre_handshake.insert(
                        key,
                        PreConn {
                            guard,
                            accepted_at,
                            deadline,
                            buffer,
                        },
                    );
                }
            }
            HeaderProgress::Failed => {}
        }
    }

    fn advance_pre_conn(&mut self, key: usize) {
        let outcome = {
            let Some(conn) = self.pre_handshake.get_mut(&key) else {
                return;
            };
            conn.guard.disarm();
            if Instant::now() >= conn.deadline {
                HeaderProgress::Failed
            } else {
                drain_guarded_header(&mut conn.guard, &mut conn.buffer)
            }
        };
        match outcome {
            HeaderProgress::Ready => {
                if let Some(conn) = self.pre_handshake.remove(&key)
                    && let Some(tcp) = conn.guard.into_inner()
                    && let Ok(stream) =
                        DeadlineStream::with_prefetched(tcp, conn.deadline, conn.buffer)
                {
                    let _ = self.pool.submit(stream);
                }
            }
            HeaderProgress::Pending => {}
            HeaderProgress::Failed => {
                self.pre_handshake.remove(&key);
            }
        }
    }

    fn evict_oldest_pre_conn(&mut self) {
        if let Some((&oldest_key, _)) = self
            .pre_handshake
            .iter()
            .min_by_key(|(_, conn)| conn.accepted_at)
        {
            self.pre_handshake.remove(&oldest_key);
        }
    }

    fn sweep_expired(&mut self, now: Instant) {
        self.pre_handshake.retain(|_, conn| conn.deadline > now);
    }

    fn sync_pre_interests(&mut self) {
        let mut broken = Vec::new();
        for (&key, conn) in &mut self.pre_handshake {
            if conn.guard.ensure_interest(true, false).is_err() {
                broken.push(key);
            }
        }
        for key in broken {
            self.pre_handshake.remove(&key);
        }
    }

    fn next_timeout(&self, now: Instant) -> Option<Duration> {
        self.pre_handshake
            .values()
            .map(|conn| conn.deadline)
            .min()
            .map(|earliest| earliest.saturating_duration_since(now))
    }
}

enum HeaderProgress {
    Ready,

    Pending,

    Failed,
}

fn has_header_terminator(bytes: &[u8]) -> bool {
    bytes.windows(4).any(|window| window == b"\r\n\r\n")
}

fn drain_header_bytes(reader: &mut impl Read, buffer: &mut Vec<u8>) -> HeaderProgress {
    let mut chunk = [0u8; 1024];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => return HeaderProgress::Failed,
            Ok(count) => {
                if buffer.len() + count > MAX_HEADER_BYTES {
                    return HeaderProgress::Failed;
                }
                buffer.extend_from_slice(&chunk[..count]);
                if has_header_terminator(buffer) {
                    return HeaderProgress::Ready;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                return HeaderProgress::Pending;
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return HeaderProgress::Failed,
        }
    }
}

fn drain_guarded_header(
    guard: &mut PollerGuard<TcpStream>,
    buffer: &mut Vec<u8>,
) -> HeaderProgress {
    let mut chunk = [0u8; 1024];
    loop {
        match guard.read_bytes(&mut chunk) {
            Ok(0) => return HeaderProgress::Failed,
            Ok(count) => {
                if buffer.len() + count > MAX_HEADER_BYTES {
                    return HeaderProgress::Failed;
                }
                buffer.extend_from_slice(&chunk[..count]);
                if has_header_terminator(buffer) {
                    return HeaderProgress::Ready;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                return HeaderProgress::Pending;
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return HeaderProgress::Failed,
        }
    }
}
