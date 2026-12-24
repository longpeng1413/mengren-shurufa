//! [`SyncService`]：后台跑同步。打开同步时才建它，它一建就监听端口并公布自己；丢掉它就全停。
//! 线程三个：接受连接、mDNS 发现、主动同步。平台只提供 [`Replica`]，并把事件接到界面。

#[cfg(test)]
mod tests;

pub(crate) mod command;
mod event;
pub mod files;
pub mod flick_symbols;
mod hello;
mod link;
mod local_ip;
mod locked;
mod metadata;
mod options;
mod phrases;
mod private;
pub use phrases::PhraseSource;
mod received_item;
pub(crate) mod round;
mod scan;
mod sender;
mod session;
pub(crate) mod state;
pub mod voice_asr;
pub mod voice_bench;
mod worker;

pub use event::SyncEvent;
pub use flick_symbols::{
    FLICK_SYMBOLS_FILE_NAME, FlickSymbolsSnapshot, FlickSymbolsSyncSummary,
    MAX_FLICK_SYMBOLS_BYTES, reconcile_flick_symbols_file,
};
pub use link::{PeerState, PeerStatus};
pub use options::SyncOptions;
pub use received_item::ReceivedItem;
pub use sender::{PrivateSender, VoiceAsrClient, VoiceTextSender};
pub use state::Nearby;
pub use voice_asr::{
    MAX_VOICE_ASR_AUDIO_BYTES, VoiceAsrEncoding, VoiceAsrError, VoiceAsrHandler, VoiceAsrHeader,
    VoiceAsrMeasured, VoiceAsrOp, VoiceAsrRequest, VoiceAsrResponse, VoiceAsrServerTiming,
    VoiceAsrTransportMeta,
};
pub use voice_bench::{
    KEEP_BENCH_RECORDS_AFTER_TRIM, MAX_BENCH_BYTES, MAX_BENCH_RECORDS,
    TARGET_BENCH_BYTES_AFTER_TRIM, TRIM_CHECK_EVERY_WRITES, VOICE_BENCH_FILE_NAME,
    VoiceBenchRecord, VoiceRouteKind,
};

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::channel::{generate_pair_code, pair_join};
use crate::discovery::{Discovery, Found};
use crate::error::SyncError;
use crate::identity::Identity;
use crate::peers::{Peer, PeerBook, hex};
use crate::sync::Replica;
use command::Command;
use hello::PairHello;
use locked::LockedReplica;
use state::{PendingCode, Shared, now_millis};
use worker::{apply_found, spawn_accept, spawn_discovery, spawn_worker};

/// 监听端口的首选，被占了由系统分配，反正靠 mDNS 公布。
const PREFERRED_PORT: u16 = 53319;

/// 配对码多久过期。
const PAIR_CODE_LIFETIME: Duration = Duration::from_secs(120);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// 局域网建连快速超时：避免离线设备拖慢发现与回退。
pub(super) const LAN_CONNECT_TIMEOUT: Duration = Duration::from_millis(450);

/// 读写超时：连上之后对方不说话多久算断。
pub(crate) const IO_TIMEOUT: Duration = Duration::from_secs(15);

/// 常驻加密长连接读超时：配合 15 秒心跳保活检测半开断线。
pub(super) const PERSISTENT_IO_TIMEOUT: Duration = Duration::from_secs(25);

pub struct SyncService {
    shared: Arc<Shared>,

    commands: Sender<Command>,

    stop: Arc<AtomicBool>,

    threads: Vec<JoinHandle<()>>,

    port: u16,
}

impl SyncService {
    pub fn start(
        options: SyncOptions,
        replica: Box<dyn Replica + Send>,
        events: Sender<SyncEvent>,
    ) -> Result<Self, SyncError> {
        let identity = Identity::load_or_create(&options.directory.join("identity.key"))?;
        let book = PeerBook::open(&options.directory.join("peers.json"))?;
        let listener = TcpListener::bind(("0.0.0.0", PREFERRED_PORT))
            .or_else(|_| TcpListener::bind(("0.0.0.0", 0)))?;
        let port = listener.local_addr()?.port();

        let discovery = if options.own_discovery {
            Some(Discovery::start(
                &identity.device_id(),
                &options.name,
                &options.model,
                port,
            )?)
        } else {
            None
        };
        let shared = Arc::new(Shared::new(
            identity,
            options.name,
            options.model,
            port,
            book,
            LockedReplica::new(replica),
            events,
        ));
        let stop = shared.stop.clone();
        *lock(&shared.flick_symbols) = flick_symbols::load_state(&options.directory);
        *lock(&shared.files) = files::Policy::load(options.directory);
        shared.sessions.sync_peers(&shared);
        if options.relay.enabled {
            if options.relay.validate().is_ok() {
                *lock(&shared.relay) = options.relay;
            } else {
                tracing::warn!("Invalid relay configuration; LAN sync remains available");
            }
        }
        let (commands, inbox) = channel();
        // 一启动就对一轮：状态不用等，离线时攒下的也马上补
        let _ = commands.send(Command::SyncAll);
        let mut threads = vec![
            spawn_accept(listener, shared.clone(), stop.clone()),
            spawn_worker(inbox, shared.clone(), commands.clone(), stop.clone()),
        ];
        if let Some(discovery) = discovery {
            threads.push(spawn_discovery(
                discovery,
                shared.clone(),
                commands.clone(),
                stop.clone(),
            ));
        }
        if lock(&shared.relay).enabled {
            threads.push(crate::relay::client::spawn(
                shared.clone(),
                commands.clone(),
                stop.clone(),
            ));
        }
        Ok(Self {
            shared,
            commands,
            stop,
            threads,
            port,
        })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// 交进来一条发现的结果（平台自己做发现时用）。
    pub fn report(&self, found: Found) {
        apply_found(&self.shared, &self.commands, found);
    }

    /// 本机内容变了（复制、删除、清空）：马上推给在线的设备。
    pub fn notify_changed(&self) {
        self.shared
            .sessions
            .broadcast(&self.shared, || session::PeerCmd::PushClipboard);
        let _ = self.commands.send(Command::SyncAll);
    }

    /// 本机自定义短语变了：只唤醒短语通道，不顺手把剪贴板也标脏。
    pub fn notify_phrases_changed(&self) {
        self.shared
            .sessions
            .broadcast(&self.shared, || session::PeerCmd::PushPhrases);
    }

    /// 切回前台或弹出键盘时主动唤醒双向同步。
    pub fn poke(&self) {
        self.shared
            .sessions
            .broadcast(&self.shared, || session::PeerCmd::ForceResync);
        let _ = self.commands.send(Command::SyncAll);
    }

    pub fn voice_text_sender(&self) -> VoiceTextSender {
        VoiceTextSender(std::sync::Arc::downgrade(&self.shared))
    }

    pub fn set_voice_asr_handler(&self, handler: Option<VoiceAsrHandler>) {
        *lock(&self.shared.voice_asr_handler) = handler;
        self.shared
            .sessions
            .broadcast(&self.shared, || session::PeerCmd::RefreshMetadata);
    }

    pub fn voice_asr_client(&self) -> VoiceAsrClient {
        VoiceAsrClient(std::sync::Arc::downgrade(&self.shared))
    }

    /// 将本地语音识别结果直输到当前在线的已配对设备，不进入剪贴板历史；返回成功送达设备数。
    pub fn send_voice_text(&self, text: String) -> usize {
        broadcast_voice_text(&self.shared, text)
    }

    /// 这台显示配对码：生成一个新码，旧码作废。
    pub fn begin_pairing(&self) -> Result<String, SyncError> {
        let code = generate_pair_code()?;
        *lock(&self.shared.pending) = Some(PendingCode {
            code: code.clone(),
            expires: Instant::now() + PAIR_CODE_LIFETIME,
        });
        Ok(code)
    }

    pub fn cancel_pairing(&self) {
        *lock(&self.shared.pending) = None;
    }

    /// 这台输入配对码。在后台连，结果走事件。
    pub fn join_pairing(&self, address: SocketAddr, code: String) {
        let shared = self.shared.clone();
        let commands = self.commands.clone();
        thread::spawn(move || {
            let event = match join(&shared, address, &code) {
                Ok(name) => {
                    let _ = commands.send(Command::SyncAll);
                    SyncEvent::Paired { name }
                }
                Err(error) => {
                    tracing::info!(%error, "pairing failed");
                    SyncEvent::PairFailed
                }
            };
            shared.emit(event);
        });
    }

    pub fn nearby(&self) -> Vec<Nearby> {
        lock(&self.shared.nearby).values().cloned().collect()
    }

    pub fn peers(&self) -> Vec<Peer> {
        lock(&self.shared.book).peers().to_vec()
    }

    /// 已配对设备和它们现在的状态。
    pub fn peer_states(&self) -> Vec<PeerState> {
        let now = now_millis();
        let links = lock(&self.shared.links).clone();
        self.peers()
            .into_iter()
            .map(|peer| {
                let link = links.get(&peer.device_id).copied().unwrap_or_default();
                PeerState {
                    via_relay: lock(&self.shared.routes)
                        .get(&peer.device_id)
                        .copied()
                        .unwrap_or(false),
                    status: link.status(now),
                    rtt_ms: link.rtt_ms,
                    persistent: link.persistent,
                    peer,
                }
            })
            .collect()
    }

    /// 主动刷新并重连所有已配对设备，同时触发一次局域网重扫。
    pub fn reconnect_all(&self) {
        self.shared
            .sessions
            .broadcast(&self.shared, || session::PeerCmd::Reconnect);
        scan::start(self.shared.clone(), self.commands.clone());
    }

    /// 设备页开了或关了。开着时马上探一次、扫一遍，之后勤一些。
    pub fn set_watching(&self, watching: bool) {
        self.shared.watching.store(watching, Ordering::Relaxed);
        if watching {
            let _ = self.commands.send(Command::SyncAll);
            scan::start(self.shared.clone(), self.commands.clone());
        }
    }

    /// 解除配对。只影响本机名单，对方再连会被拒。
    pub fn unpair(&self, device_id: &str) -> Result<(), SyncError> {
        self.select_file_peer(device_id, false)?;
        lock(&self.shared.peer_caps).remove(device_id);
        let result = lock(&self.shared.book).remove(device_id);
        self.shared.sessions.sync_peers(&self.shared);
        self.shared.private_vault.clear();
        result
    }

    pub fn device_id(&self) -> String {
        self.shared.identity.device_id()
    }

    pub fn relay_connected(&self) -> bool {
        self.shared.relay_connected.load(Ordering::Relaxed)
    }

    pub fn relay_peers(&self) -> Vec<String> {
        lock(&self.shared.relay_peers).clone()
    }

    /// 同时接受局域网地址或 relay:<设备ID>；配对码仍只经 SPAKE2 使用。
    pub fn join_target(&self, target: &str, code: String) -> bool {
        if code.len() != 6 || !code.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        if let Some(id) = target.strip_prefix("relay:") {
            if !crate::relay::valid_id(id) || !lock(&self.shared.relay).enabled {
                return false;
            }
            let id = id.to_owned();
            let shared = self.shared.clone();
            let commands = self.commands.clone();
            thread::spawn(move || {
                let result = (|| {
                    let config = lock(&shared.relay).clone();
                    let stream =
                        crate::relay::client::dial(&config, &shared.identity.device_id(), &id)?;
                    join_stream(&shared, stream, None, &code, Some(&id))
                })();
                let event = match result {
                    Ok(name) => {
                        let _ = commands.send(Command::SyncAll);
                        SyncEvent::Paired { name }
                    }
                    Err(error) => {
                        tracing::debug!(%error, "Relay pairing failed");
                        SyncEvent::PairFailed
                    }
                };
                shared.emit(event);
            });
            true
        } else if let Ok(address) = target.parse() {
            self.join_pairing(address, code);
            true
        } else {
            false
        }
    }
}

impl Drop for SyncService {
    fn drop(&mut self) {
        lock(&self.shared.files).stop();
        self.shared.private_running.store(false, Ordering::SeqCst);
        self.shared.private_receiver.store(false, Ordering::SeqCst);
        self.shared.private_vault.suspend();
        self.stop.store(true, Ordering::SeqCst);
        self.shared.sessions.stop_all();
        // 唤醒阻塞中的 worker 和 accept()，实现 0ms 退出
        let _ = self.commands.send(Command::SyncAll);
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], self.port)),
            Duration::from_millis(200),
        );
        for handle in self.threads.drain(..) {
            let _ = handle.join();
        }
    }
}

pub(super) fn broadcast_voice_text(shared: &Arc<Shared>, text: String) -> usize {
    if text.trim().is_empty() {
        return 0;
    }
    shared.sessions.sync_peers(shared);
    let peers = lock(&shared.book).peers().to_vec();
    if peers.is_empty() {
        return 0;
    }
    std::thread::scope(|scope| {
        let tasks: Vec<_> = peers
            .iter()
            .map(|peer| {
                let id = peer.device_id.as_str();
                let body = text.clone();
                scope.spawn(move || {
                    shared
                        .sessions
                        .try_send_voice_text(shared, id, body)
                        .and_then(|rx| rx.recv_timeout(Duration::from_secs(3)).ok())
                        .unwrap_or(false)
                })
            })
            .collect();
        tasks
            .into_iter()
            .map(|t| t.join().unwrap_or(false))
            .filter(|&ok| ok)
            .count()
    })
}

fn join(shared: &Shared, address: SocketAddr, code: &str) -> Result<String, SyncError> {
    let stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)?;
    let _ = stream.set_nodelay(true);
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    join_stream(shared, stream, Some(address), code, None)
}

fn join_stream<S: std::io::Read + std::io::Write>(
    shared: &Shared,
    stream: S,
    address: Option<SocketAddr>,
    code: &str,
    expected: Option<&str>,
) -> Result<String, SyncError> {
    let mut channel = pair_join(stream, &shared.identity, code)?;
    if expected.is_some_and(|expected| device_id_of(channel.remote()) != expected) {
        return Err(SyncError::UnknownPeer);
    }
    let own = PairHello {
        name: shared.name.clone(),
        port: shared.port,
    };
    channel.send(&own.encode()?)?;
    let hello = PairHello::decode(&channel.receive()?)?;
    lock(&shared.book).add(
        channel.remote(),
        hello.name.clone(),
        address.map(|address| hello.address_from(address)),
    )?;
    shared.record_link(&device_id_of(channel.remote()), true);
    Ok(hello.name)
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn device_id_of(public: &[u8; 32]) -> String {
    hex(public)
}
