//! 三个线程共用的状态。

mod nearby;
mod pending_code;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use super::event::SyncEvent;
use super::link::Link;
use super::lock;
use super::locked::LockedReplica;
use crate::identity::Identity;
use crate::peers::PeerBook;

pub use nearby::Nearby;
pub(super) use pending_code::PendingCode;

pub(crate) struct Shared {
    pub(in crate::service) phrases: Mutex<Option<super::phrases::PhraseState>>,
    pub(in crate::service) files: Mutex<super::files::Policy>,

    pub identity: Identity,

    pub name: String,

    /// 型号或电脑名。
    pub model: String,

    /// 监听端口，配对时报给对方。
    pub port: u16,

    pub book: Mutex<PeerBook>,

    pub(in crate::service) replica: LockedReplica,

    pub nearby: Mutex<HashMap<String, Nearby>>,

    pub(in crate::service) pending: Mutex<Option<PendingCode>>,

    /// 各已配对设备的连接结果，按设备 id。
    pub(in crate::service) links: Mutex<HashMap<String, Link>>,

    /// 设备页开着：对账勤一些，状态才是新的。
    pub watching: AtomicBool,

    pub scanning: AtomicBool,

    /// 上次扫描找到的设备，下次扫不到就从附近设备里拿掉。
    pub scanned: Mutex<HashSet<String>>,

    pub relay: Mutex<crate::relay::RelayConfig>,

    pub relay_peers: Mutex<Vec<String>>,

    pub relay_connected: AtomicBool,

    pub routes: Mutex<HashMap<String, bool>>,

    pub relay_active: AtomicUsize,

    pub private_receiver: AtomicBool,

    pub private_available: AtomicBool,

    pub private_running: AtomicBool,

    pub private_gate: Mutex<()>,

    pub private_generation: AtomicU64,

    pub stop: Arc<AtomicBool>,

    pub(in crate::service) sessions: super::session::SessionHub,

    pub private_vault: std::sync::Arc<crate::private::PrivateVault>,

    events: Sender<SyncEvent>,
}

impl Shared {
    pub(in crate::service) fn new(
        identity: Identity,
        name: String,
        model: String,
        port: u16,
        book: PeerBook,
        replica: LockedReplica,
        events: Sender<SyncEvent>,
    ) -> Self {
        Self {
            phrases: Mutex::new(None),
            files: Mutex::default(),
            identity,
            name,
            model,
            port,
            book: Mutex::new(book),
            replica,
            nearby: Mutex::new(HashMap::new()),
            pending: Mutex::new(None),
            links: Mutex::new(HashMap::new()),
            watching: AtomicBool::new(false),
            scanning: AtomicBool::new(false),
            scanned: Mutex::new(HashSet::new()),
            relay: Mutex::new(crate::relay::RelayConfig::default()),
            relay_peers: Mutex::new(Vec::new()),
            relay_connected: AtomicBool::new(false),
            routes: Mutex::new(HashMap::new()),
            relay_active: AtomicUsize::new(0),
            private_receiver: AtomicBool::new(false),
            private_available: AtomicBool::new(true),
            private_running: AtomicBool::new(true),
            private_gate: Mutex::new(()),
            private_generation: AtomicU64::new(0),
            stop: Arc::new(AtomicBool::new(false)),
            sessions: super::session::SessionHub::default(),
            private_vault: std::sync::Arc::new(crate::private::PrivateVault::default()),
            events,
        }
    }

    /// 记一次连接结果；状态变了告诉界面。
    pub fn record_link(&self, device_id: &str, ok: bool) {
        let now = now_millis();
        let (before, after) = {
            let mut links = lock(&self.links);
            let link = links.entry(device_id.to_owned()).or_default();
            let before = link.status(now);
            if ok {
                link.last_ok = Some(now);
            } else {
                link.last_failure = Some(now);
                link.rtt_ms = None;
                link.persistent = false;
            }
            (before, link.status(now))
        };
        if ok && let Err(error) = lock(&self.book).touch(device_id, now, None) {
            tracing::warn!(%error, "cannot save last seen");
        }
        if before != after {
            self.emit(SyncEvent::NearbyChanged);
        }
    }

    pub fn record_metrics(&self, device_id: &str, rtt_ms: Option<u32>, persistent: bool) {
        let mut links = lock(&self.links);
        let link = links.entry(device_id.to_owned()).or_default();
        let next_rtt = if !persistent {
            None
        } else if rtt_ms.is_some() {
            rtt_ms
        } else {
            link.rtt_ms
        };
        let changed = link.rtt_ms != next_rtt || link.persistent != persistent;
        link.rtt_ms = next_rtt;
        link.persistent = persistent;
        drop(links);
        if changed {
            self.emit(SyncEvent::NearbyChanged);
        }
    }

    /// 界面退出后事件没人收，丢掉就好。
    pub fn emit(&self, event: SyncEvent) {
        let _ = self.events.send(event);
    }
}

pub(super) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}
