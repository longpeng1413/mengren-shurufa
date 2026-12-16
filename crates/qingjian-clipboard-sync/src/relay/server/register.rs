//! Reactor #2：单线程托管全部在线 `register` 连接、按需变更广播与 8 秒 `pending` 超时清理。

use super::broker::{Broker, MAX_ONLINE, THREAD_STACK_BYTES};
use super::io_wait::{DeadlineStream, PollerGuard, alloc_unique_key, new_events, would_block};
use crate::service::lock;
use polling::Poller;
use std::collections::{HashMap, VecDeque};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

const REGISTER_IDLE_TIMEOUT: Duration = Duration::from_secs(40);
const MAX_OUTBOX: usize = 17;

pub(super) enum RegisterCmd {
    Add {
        id: String,

        socket: Box<WebSocket<DeadlineStream>>,
    },

    Incoming {
        target: String,

        session: String,
    },
}

#[derive(Clone)]
pub(super) struct RegisterHandle {
    sender: Sender<RegisterCmd>,

    poller: Arc<Poller>,
}

impl RegisterHandle {
    pub fn spawn(
        broker: Arc<Broker>,
        stop: Arc<AtomicBool>,
    ) -> std::io::Result<(Self, JoinHandle<()>)> {
        let poller = Arc::new(Poller::new()?);
        let (sender, receiver) = mpsc::channel();
        let reactor_poller = poller.clone();
        let thread = std::thread::Builder::new()
            .name("relay-register".into())
            .stack_size(THREAD_STACK_BYTES)
            .spawn(move || {
                let mut reactor = RegisterReactor {
                    poller: reactor_poller,
                    receiver,
                    broker,
                    stop,
                    clients: HashMap::with_capacity(MAX_ONLINE),
                    by_key: HashMap::with_capacity(MAX_ONLINE),
                    next_key: 1,
                };
                reactor.run();
            })?;
        Ok((Self { sender, poller }, thread))
    }

    pub fn register(&self, id: String, socket: WebSocket<DeadlineStream>) -> bool {
        self.sender
            .send(RegisterCmd::Add {
                id,
                socket: Box::new(socket),
            })
            .is_ok()
            && self.poller.notify().is_ok()
    }

    pub fn notify_incoming(&self, target: String, session: String) -> bool {
        self.sender
            .send(RegisterCmd::Incoming { target, session })
            .is_ok()
            && self.poller.notify().is_ok()
    }

    pub fn wake(&self) {
        let _ = self.poller.notify();
    }
}

enum OutMsg {
    Peers(String),

    Incoming(String),
}

impl OutMsg {
    fn as_str(&self) -> &str {
        match self {
            Self::Peers(text) | Self::Incoming(text) => text,
        }
    }
}

struct ClientEntry {
    guard: PollerGuard<WebSocket<DeadlineStream>>,

    alive: Instant,

    outbox: VecDeque<OutMsg>,

    needs_flush: bool,
}

impl ClientEntry {
    fn enqueue_peers(&mut self, payload: String) {
        for item in &mut self.outbox {
            if let OutMsg::Peers(existing) = item {
                *existing = payload;
                return;
            }
        }
        if self.outbox.len() < MAX_OUTBOX {
            self.outbox.push_back(OutMsg::Peers(payload));
        }
    }

    fn enqueue_incoming(&mut self, payload: String) {
        if self.outbox.len() < MAX_OUTBOX {
            self.outbox.push_back(OutMsg::Incoming(payload));
        }
    }

    fn close_immediately(mut self) {
        let _ = self.guard.close_ws();
        let _ = self.guard.flush_ws();
        self.guard.shutdown_write();
    }
}

struct RegisterReactor {
    poller: Arc<Poller>,

    receiver: Receiver<RegisterCmd>,

    broker: Arc<Broker>,

    stop: Arc<AtomicBool>,

    clients: HashMap<String, ClientEntry>,

    by_key: HashMap<usize, String>,

    next_key: usize,
}

impl RegisterReactor {
    fn run(&mut self) {
        let mut events = new_events(32);
        while !self.stop.load(Ordering::Acquire) {
            self.drain_commands();
            let now = Instant::now();
            self.broker.sweep_expired_pending(now);
            self.sweep_idle_clients(now);
            self.sync_interests();
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            let timeout = self.next_timeout(now);
            events.clear();
            match self.poller.wait(&mut events, timeout) {
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
            #[cfg(test)]
            if !self.stop.load(Ordering::Acquire) {
                self.broker.register_wakes.fetch_add(1, Ordering::Relaxed);
            }
            let ready_keys: Vec<usize> = events.iter().map(|ev| ev.key).collect();
            for key in ready_keys {
                self.handle_ready(key);
            }
        }
        let drained: Vec<_> = self.clients.drain().map(|(_, entry)| entry).collect();
        self.by_key.clear();
        lock(&self.broker.online_ids).clear();
        for entry in drained {
            entry.close_immediately();
        }
    }

    fn alloc_key(&mut self) -> usize {
        alloc_unique_key(&mut self.next_key, |key| self.by_key.contains_key(&key))
    }

    fn drain_commands(&mut self) {
        while let Ok(cmd) = self.receiver.try_recv() {
            match cmd {
                RegisterCmd::Add { id, socket } => self.add_client(id, *socket),
                RegisterCmd::Incoming { target, session } => self.push_incoming(&target, &session),
            }
        }
    }

    fn add_client(&mut self, id: String, mut socket: WebSocket<DeadlineStream>) {
        if socket.get_mut().enter_nonblocking().is_err() {
            return;
        }
        if !self.clients.contains_key(&id) && self.clients.len() >= MAX_ONLINE {
            let _ = socket.close(None);
            let _ = socket.flush();
            socket.get_ref().shutdown_write();
            return;
        }
        let key = self.alloc_key();
        let Ok(guard) = PollerGuard::new(self.poller.clone(), socket, key, true, false) else {
            return;
        };
        let replaced = if let Some(old) = self.clients.remove(&id) {
            self.by_key.remove(&old.guard.key());
            old.close_immediately();
            true
        } else {
            false
        };
        self.by_key.insert(key, id.clone());
        self.clients.insert(
            id.clone(),
            ClientEntry {
                guard,
                alive: Instant::now(),
                outbox: VecDeque::new(),
                needs_flush: false,
            },
        );
        if !replaced {
            lock(&self.broker.online_ids).insert(id.clone());
            self.broadcast_peers_to_all();
        } else {
            self.send_peers_to_one(&id);
        }
        let keep = self.clients.get_mut(&id).is_none_or(Self::drive_client);
        if !keep {
            self.remove_client_and_broadcast(&id);
        }
    }

    fn push_incoming(&mut self, target: &str, session: &str) {
        let payload = serde_json::json!({ "incoming": session }).to_string();
        let failed = if let Some(entry) = self.clients.get_mut(target) {
            entry.enqueue_incoming(payload);
            !Self::flush_entry(entry)
        } else {
            false
        };
        if failed {
            self.remove_client_and_broadcast(target);
        }
    }

    fn peers_payload_for(&self, own_id: &str) -> String {
        let mut peers: Vec<&str> = self
            .clients
            .keys()
            .map(String::as_str)
            .filter(|peer| *peer != own_id)
            .collect();
        peers.sort_unstable();
        serde_json::json!({ "peers": peers }).to_string()
    }

    fn send_peers_to_one(&mut self, target_id: &str) {
        let payload = self.peers_payload_for(target_id);
        let failed = if let Some(entry) = self.clients.get_mut(target_id) {
            #[cfg(test)]
            self.broker.peer_broadcasts.fetch_add(1, Ordering::Relaxed);
            entry.enqueue_peers(payload);
            !Self::flush_entry(entry)
        } else {
            false
        };
        if failed {
            self.remove_client_and_broadcast(target_id);
        }
    }

    fn broadcast_peers_to_all(&mut self) {
        let ids: Vec<String> = self.clients.keys().cloned().collect();
        let mut dead = Vec::new();
        for id in ids {
            let payload = self.peers_payload_for(&id);
            if let Some(entry) = self.clients.get_mut(&id) {
                #[cfg(test)]
                self.broker.peer_broadcasts.fetch_add(1, Ordering::Relaxed);
                entry.enqueue_peers(payload);
                if !Self::flush_entry(entry) {
                    dead.push(id);
                }
            }
        }
        if !dead.is_empty() {
            for id in dead {
                self.drop_client_only(&id);
            }
            self.broadcast_peers_to_all();
        }
    }

    fn flush_entry(entry: &mut ClientEntry) -> bool {
        if entry.needs_flush {
            match entry.guard.flush_ws() {
                Ok(()) => entry.needs_flush = false,
                Err(err) if would_block(&err) => return true,
                Err(_) => return false,
            }
        }
        while let Some(front) = entry.outbox.pop_front() {
            let message = Message::text(front.as_str().to_owned());
            match entry.guard.send_message(message) {
                Ok(()) => {}
                Err(tungstenite::Error::WriteBufferFull(_)) => {
                    entry.outbox.push_front(front);
                    entry.needs_flush = true;
                    return true;
                }
                Err(err) if would_block(&err) => {
                    entry.needs_flush = true;
                    return true;
                }
                Err(_) => return false,
            }
        }
        true
    }

    fn handle_ready(&mut self, key: usize) {
        let Some(id) = self.by_key.get(&key).cloned() else {
            return;
        };
        let keep = if let Some(entry) = self.clients.get_mut(&id) {
            entry.guard.disarm();
            Self::drive_client(entry)
        } else {
            true
        };
        if !keep {
            self.remove_client_and_broadcast(&id);
        }
    }

    fn drive_client(entry: &mut ClientEntry) -> bool {
        if !Self::flush_entry(entry) {
            return false;
        }
        loop {
            match entry.guard.read_message() {
                Ok(Message::Ping(_) | Message::Pong(_)) => {
                    entry.alive = Instant::now();
                    match entry.guard.flush_ws() {
                        Ok(()) => {}
                        Err(err) if would_block(&err) => entry.needs_flush = true,
                        Err(_) => return false,
                    }
                }
                Ok(Message::Close(_)) => return false,
                Ok(_) => return false,
                Err(err) if would_block(&err) => break,
                Err(_) => return false,
            }
        }
        Self::flush_entry(entry)
    }

    fn drop_client_only(&mut self, id: &str) -> bool {
        if let Some(entry) = self.clients.remove(id) {
            self.by_key.remove(&entry.guard.key());
            lock(&self.broker.online_ids).remove(id);
            entry.close_immediately();
            true
        } else {
            false
        }
    }

    fn remove_client_and_broadcast(&mut self, id: &str) {
        if self.drop_client_only(id) {
            self.broadcast_peers_to_all();
        }
    }

    fn sweep_idle_clients(&mut self, now: Instant) {
        let expired: Vec<String> = self
            .clients
            .iter()
            .filter(|(_, entry)| {
                now.saturating_duration_since(entry.alive) >= REGISTER_IDLE_TIMEOUT
            })
            .map(|(id, _)| id.clone())
            .collect();
        if !expired.is_empty() {
            for id in expired {
                self.drop_client_only(&id);
            }
            self.broadcast_peers_to_all();
        }
    }

    fn sync_interests(&mut self) {
        let mut failed = Vec::new();
        for (id, entry) in &mut self.clients {
            let writable = entry.needs_flush || !entry.outbox.is_empty();
            if entry.guard.ensure_interest(true, writable).is_err() {
                failed.push(id.clone());
            }
        }
        if !failed.is_empty() {
            for id in failed {
                self.drop_client_only(&id);
            }
            self.broadcast_peers_to_all();
        }
    }

    fn next_timeout(&self, now: Instant) -> Option<Duration> {
        let client_deadline = self
            .clients
            .values()
            .map(|entry| entry.alive + REGISTER_IDLE_TIMEOUT)
            .min();
        let pending_deadline = self.broker.next_pending_expiry();
        let earliest = match (client_deadline, pending_deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        earliest.map(|at| at.saturating_duration_since(now))
    }
}
