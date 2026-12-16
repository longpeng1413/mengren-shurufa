//! Reactor #3：单线程托管全部活跃 `bridge` 会话，提供对称非阻塞反压与无阻塞尾帧排空关闭。

use super::broker::{Broker, MAX_BRIDGE_PAIRS, SlotGuard, THREAD_STACK_BYTES};
use super::io_wait::{DeadlineStream, PollerGuard, alloc_unique_key, new_events, would_block};
#[cfg(test)]
use crate::service::lock;
use polling::Poller;
use std::collections::HashMap;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

const BRIDGE_IDLE_TIMEOUT: Duration = Duration::from_secs(45);
const CLOSING_GRACE: Duration = Duration::from_millis(150);
const MAX_CLOSING_SESSIONS: usize = 8;
const PUMP_BATCH_LIMIT: usize = 32;

pub(super) struct BridgePair {
    pub caller: WebSocket<DeadlineStream>,

    pub callee: WebSocket<DeadlineStream>,

    pub slot: SlotGuard,
}

#[derive(Clone)]
pub(super) struct BridgeHandle {
    sender: Sender<BridgePair>,

    poller: Arc<Poller>,
}

impl BridgeHandle {
    pub fn spawn(
        broker: Arc<Broker>,
        stop: Arc<AtomicBool>,
    ) -> std::io::Result<(Self, JoinHandle<()>)> {
        let poller = Arc::new(Poller::new()?);
        let (sender, receiver) = mpsc::channel();
        let reactor_poller = poller.clone();
        let cap = MAX_BRIDGE_PAIRS + MAX_CLOSING_SESSIONS;
        let thread = std::thread::Builder::new()
            .name("relay-bridge".into())
            .stack_size(THREAD_STACK_BYTES)
            .spawn(move || {
                BridgeReactor {
                    poller: reactor_poller,
                    receiver,
                    broker,
                    stop,
                    sessions: HashMap::with_capacity(cap),
                    by_key: HashMap::with_capacity(cap * 2),
                    pending_redrive: Vec::with_capacity(cap),
                    next_key: 1,
                    next_session_id: 1,
                }
                .run();
            })?;
        Ok((Self { sender, poller }, thread))
    }

    pub fn bridge(&self, pair: BridgePair) -> bool {
        self.sender.send(pair).is_ok() && self.poller.notify().is_ok()
    }

    pub fn wake(&self) {
        let _ = self.poller.notify();
    }
}

struct Endpoint {
    guard: PollerGuard<WebSocket<DeadlineStream>>,

    /// 目标端写缓冲满时暂存的至多 1 帧待发数据，排空前暂停读取源端。
    queued: Option<Message>,

    needs_flush: bool,

    close_sent: bool,

    read_closed: bool,

    write_closed: bool,

    eof: bool,
}

impl Endpoint {
    fn new(guard: PollerGuard<WebSocket<DeadlineStream>>) -> Self {
        Self {
            guard,
            queued: None,
            needs_flush: false,
            close_sent: false,
            read_closed: false,
            write_closed: false,
            eof: false,
        }
    }

    fn send_or_queue(&mut self, message: Message) -> Option<bool> {
        match self.guard.send_message(message) {
            Ok(()) => Some(false),
            Err(tungstenite::Error::WriteBufferFull(returned)) => {
                self.queued = Some(*returned);
                self.needs_flush = true;
                Some(true)
            }
            Err(err) if would_block(&err) => {
                self.needs_flush = true;
                Some(true)
            }
            Err(_) => {
                self.write_closed = true;
                None
            }
        }
    }

    fn out_blocked(&self) -> bool {
        !self.write_closed && (self.queued.is_some() || self.needs_flush)
    }

    fn drain_write(&mut self) -> bool {
        if self.write_closed {
            return true;
        }
        if self.needs_flush {
            match self.guard.flush_ws() {
                Ok(()) => self.needs_flush = false,
                Err(err) if would_block(&err) => return true,
                Err(_) => {
                    self.write_closed = true;
                    return false;
                }
            }
        }
        self.queued
            .take()
            .is_none_or(|msg| self.send_or_queue(msg).is_some())
    }

    fn initiate_nonblocking_close(&mut self) {
        if self.write_closed {
            return;
        }
        if !std::mem::replace(&mut self.close_sent, true) {
            let _ = self.guard.close_ws();
        }
        if let Err(err) = self.guard.flush_ws()
            && would_block(&err)
        {
            self.needs_flush = true;
            return;
        }
        self.needs_flush = false;
        self.guard.shutdown_write();
        self.write_closed = true;
    }

    fn drain_closing_tail(&mut self) {
        self.initiate_nonblocking_close();
        while !self.eof {
            match self.guard.discard_incoming() {
                Ok(n) if n > 0 => {}
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                _ => self.eof = true,
            }
        }
    }
}

struct Session {
    endpoints: [Endpoint; 2],

    active: Instant,

    closing_deadline: Option<Instant>,

    slot: Option<SlotGuard>,

    #[cfg(test)]
    recorded_opening: bool,
}

impl Session {
    fn drain_tails(&mut self) -> bool {
        self.endpoints[0].drain_closing_tail();
        self.endpoints[1].drain_closing_tail();
        self.endpoints[0].eof && self.endpoints[1].eof
    }
}

struct BridgeReactor {
    poller: Arc<Poller>,

    receiver: Receiver<BridgePair>,

    broker: Arc<Broker>,

    stop: Arc<AtomicBool>,

    sessions: HashMap<usize, Session>,

    by_key: HashMap<usize, (usize, usize)>,

    pending_redrive: Vec<usize>,

    next_key: usize,

    next_session_id: usize,
}

impl BridgeReactor {
    fn run(&mut self) {
        let mut events = new_events(64);
        while !self.stop.load(Ordering::Acquire) {
            self.drain_commands();
            self.sweep_sessions(Instant::now());
            self.sync_interests();
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            let timeout = if self.pending_redrive.is_empty() {
                self.next_timeout(Instant::now())
            } else {
                Some(Duration::ZERO)
            };
            events.clear();
            match self.poller.wait(&mut events, timeout) {
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
            #[cfg(test)]
            if !self.stop.load(Ordering::Acquire) {
                self.broker.bridge_wakes.fetch_add(1, Ordering::Relaxed);
            }
            let mut touched = Vec::with_capacity(events.len() + self.pending_redrive.len());
            let mut push_unique = |sid: usize| {
                if !touched.contains(&sid) {
                    touched.push(sid);
                }
            };
            for ev in events.iter() {
                if let Some(&(sid, side)) = self.by_key.get(&ev.key) {
                    if let Some(s) = self.sessions.get_mut(&sid) {
                        s.endpoints[side].guard.disarm();
                    }
                    push_unique(sid);
                }
            }
            for sid in std::mem::take(&mut self.pending_redrive) {
                push_unique(sid);
            }
            for sid in touched {
                self.drive_session(sid);
            }
        }
        for sid in self.sessions.keys().copied().collect::<Vec<_>>() {
            self.remove_session(sid, true);
        }
    }

    fn drain_commands(&mut self) {
        while let Ok(pair) = self.receiver.try_recv() {
            let mut closing: Vec<_> = self
                .sessions
                .iter()
                .filter_map(|(&sid, s)| s.closing_deadline.map(|at| (sid, at)))
                .collect();
            if closing.len() > MAX_CLOSING_SESSIONS {
                closing.sort_unstable_by_key(|&(_, at)| at);
                let excess = closing.len() - MAX_CLOSING_SESSIONS;
                for (sid, _) in closing.into_iter().take(excess) {
                    self.remove_session(sid, false);
                }
            }
            self.add_pair(pair);
        }
    }

    fn add_pair(&mut self, mut pair: BridgePair) {
        if pair.caller.get_mut().enter_nonblocking().is_err()
            || pair.callee.get_mut().enter_nonblocking().is_err()
        {
            return;
        }
        let k0 = alloc_unique_key(&mut self.next_key, |k| self.by_key.contains_key(&k));
        let k1 = alloc_unique_key(&mut self.next_key, |k| {
            k == k0 || self.by_key.contains_key(&k)
        });
        let (Ok(g0), Ok(g1)) = (
            PollerGuard::new(self.poller.clone(), pair.caller, k0, true, false),
            PollerGuard::new(self.poller.clone(), pair.callee, k1, true, false),
        ) else {
            return;
        };
        let (mut ep0, mut ep1) = (Endpoint::new(g0), Endpoint::new(g1));
        if ep0.send_or_queue(Message::text("ready")).is_none()
            || ep1.send_or_queue(Message::text("ready")).is_none()
        {
            ep0.initiate_nonblocking_close();
            ep1.initiate_nonblocking_close();
            return;
        }
        let sid = alloc_unique_key(&mut self.next_session_id, |k| {
            self.sessions.contains_key(&k)
        });
        self.by_key.extend([(k0, (sid, 0)), (k1, (sid, 1))]);
        self.sessions.insert(
            sid,
            Session {
                endpoints: [ep0, ep1],
                active: Instant::now(),
                closing_deadline: None,
                slot: Some(pair.slot),
                #[cfg(test)]
                recorded_opening: false,
            },
        );
        self.drive_session(sid);
    }

    fn drive_session(&mut self, sid: usize) {
        let Some(session) = self.sessions.get_mut(&sid) else {
            return;
        };
        let (done, redrive) = if session.closing_deadline.is_some() {
            (session.drain_tails(), false)
        } else {
            Self::step_active_session(session, &self.broker)
        };
        if done {
            self.remove_session(sid, false);
        } else if redrive && !self.pending_redrive.contains(&sid) {
            self.pending_redrive.push(sid);
        }
    }

    fn step_active_session(session: &mut Session, broker: &Broker) -> (bool, bool) {
        for idx in 0..2 {
            if !session.endpoints[idx].drain_write() {
                session.endpoints[1 - idx].read_closed = true;
            }
        }
        let b1_before = session.endpoints[1].out_blocked();
        let trunc_01 = Self::pump_direction(session, true, broker);
        let trunc_10 = Self::pump_direction(session, false, broker);
        for idx in 0..2 {
            if session.endpoints[idx].read_closed && !session.endpoints[1 - idx].out_blocked() {
                session.endpoints[1 - idx].initiate_nonblocking_close();
            }
        }
        let [e0, e1] = &session.endpoints;
        let both_done = (e0.write_closed && e1.write_closed)
            || (e0.read_closed && e1.read_closed && !e0.out_blocked() && !e1.out_blocked());
        if both_done {
            session.slot.take();
            if session.drain_tails() {
                return (true, false);
            }
            session.closing_deadline = Some(Instant::now() + CLOSING_GRACE);
            return (false, false);
        }
        let unblocked_01 = b1_before && !e1.out_blocked() && !e0.read_closed && !e1.write_closed;
        (false, trunc_01 || trunc_10 || unblocked_01)
    }

    fn pump_direction(session: &mut Session, zero_to_one: bool, broker: &Broker) -> bool {
        #[cfg(not(test))]
        let _ = broker;
        let (left, right) = session.endpoints.split_at_mut(1);
        let (src, dst) = if zero_to_one {
            (&mut left[0], &mut right[0])
        } else {
            (&mut right[0], &mut left[0])
        };
        if src.read_closed || dst.write_closed || dst.out_blocked() {
            return false;
        }
        let mut processed = 0usize;
        while processed < PUMP_BATCH_LIMIT && !dst.out_blocked() {
            match src.guard.read_message() {
                Ok(Message::Binary(data)) => {
                    session.active = Instant::now();
                    #[cfg(test)]
                    if !std::mem::replace(&mut session.recorded_opening, true) {
                        lock(&broker.openings).push(data.first().copied().unwrap_or(0));
                    }
                    processed += 1;
                    match dst.send_or_queue(Message::Binary(data)) {
                        Some(false) => {}
                        Some(true) => {
                            #[cfg(test)]
                            broker.backpressure_hits.fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                        None => {
                            src.read_closed = true;
                            break;
                        }
                    }
                }
                Ok(Message::Ping(_)) => {
                    session.active = Instant::now();
                    processed += 1;
                    src.needs_flush = true;
                    if !src.drain_write() {
                        (src.read_closed, src.write_closed, dst.read_closed) = (true, true, true);
                        break;
                    }
                }
                Ok(Message::Pong(_)) => {
                    session.active = Instant::now();
                    processed += 1;
                }
                Ok(Message::Close(_)) => {
                    (src.read_closed, src.close_sent, dst.read_closed) = (true, true, true);
                    src.initiate_nonblocking_close();
                    break;
                }
                Err(err) if would_block(&err) => break,
                Ok(_) | Err(_) => {
                    (src.read_closed, dst.read_closed) = (true, true);
                    break;
                }
            }
        }
        processed == PUMP_BATCH_LIMIT && !src.read_closed && !dst.write_closed && !dst.out_blocked()
    }

    fn sweep_sessions(&mut self, now: Instant) {
        let mut to_remove = Vec::new();
        for (&sid, session) in &mut self.sessions {
            if let Some(deadline) = session.closing_deadline {
                if session.drain_tails() || now >= deadline {
                    to_remove.push(sid);
                }
            } else if now.saturating_duration_since(session.active) >= BRIDGE_IDLE_TIMEOUT {
                session.slot.take();
                let _ = session.drain_tails();
                to_remove.push(sid);
            }
        }
        for sid in to_remove {
            self.remove_session(sid, false);
        }
    }

    fn sync_interests(&mut self) {
        let mut broken = Vec::new();
        for (&sid, s) in &mut self.sessions {
            let closing = s.closing_deadline.is_some();
            let (b0, b1) = (s.endpoints[0].out_blocked(), s.endpoints[1].out_blocked());
            let (w0, w1) = (s.endpoints[0].write_closed, s.endpoints[1].write_closed);
            for (side, peer_blocked, peer_closed) in [(0, b1, w1), (1, b0, w0)] {
                let ep = &mut s.endpoints[side];
                let r = (!closing && !ep.read_closed && !peer_blocked && !peer_closed)
                    || (closing && !ep.eof);
                if ep.guard.ensure_interest(r, ep.out_blocked()).is_err() {
                    broken.push(sid);
                    break;
                }
            }
        }
        for sid in broken {
            self.remove_session(sid, true);
        }
    }

    fn next_timeout(&self, now: Instant) -> Option<Duration> {
        self.sessions
            .values()
            .map(|s| s.closing_deadline.unwrap_or(s.active + BRIDGE_IDLE_TIMEOUT))
            .min()
            .map(|earliest| earliest.saturating_duration_since(now))
    }

    fn remove_session(&mut self, sid: usize, drain_tail: bool) {
        self.pending_redrive.retain(|&queued| queued != sid);
        let Some(mut session) = self.sessions.remove(&sid) else {
            return;
        };
        for ep in &mut session.endpoints {
            self.by_key.remove(&ep.guard.key());
            if drain_tail {
                ep.drain_closing_tail();
            }
        }
    }
}
