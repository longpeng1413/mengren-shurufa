//! 元数据能力协商按连接私有，并兼容 0.6.5 只回 ACK 或 Hello 不带 capabilities 的两端。

use super::{
    ActiveConn, FRAME_ACK, FRAME_FULL_SYNC_REQ, FRAME_FULL_SYNC_WANT, FRAME_METADATA, FRAME_PING,
    FRAME_PONG, FRAME_RECORD, FRAME_VOICE_ACK, FRAME_VOICE_TEXT, PeerCmd, Transport, respond,
    send_full_sync, send_metadata, tagged,
};
use crate::channel::{Opening, accept, connect_mode, read_opening};
use crate::error::SyncError;
use crate::identity::Identity;
use crate::peers::PeerBook;
use crate::record::{Record, Stamp};
use crate::service::lock;
use crate::service::locked::LockedReplica;
use crate::service::state::Shared;
use crate::sync::Replica;
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

#[derive(Clone, Default)]
struct MemReplica {
    records: Arc<Mutex<Vec<Record>>>,
    size_calls: Arc<AtomicUsize>,
    apply_calls: Arc<AtomicUsize>,
}

impl Replica for MemReplica {
    fn stamps(&self) -> Result<Vec<Stamp>, SyncError> {
        Ok(self
            .records
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.stamp.clone())
            .collect())
    }
    fn record(&self, id: &str) -> Result<Option<Record>, SyncError> {
        Ok(self
            .records
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.stamp.id == id)
            .cloned())
    }
    fn record_size(&self, id: &str) -> Result<Option<usize>, SyncError> {
        self.size_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .records
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.stamp.id == id)
            .map(|r| r.text.len() + r.image.len()))
    }
    fn apply(&mut self, record: Record) -> Result<(), SyncError> {
        self.apply_calls.fetch_add(1, Ordering::SeqCst);
        let mut guard = self.records.lock().unwrap();
        guard.retain(|r| r.stamp.id != record.stamp.id);
        guard.push(record);
        Ok(())
    }
}

struct Empty;

impl Replica for Empty {
    fn stamps(&self) -> Result<Vec<Stamp>, SyncError> {
        Ok(Vec::new())
    }

    fn record(&self, _: &str) -> Result<Option<Record>, SyncError> {
        Ok(None)
    }

    fn apply(&mut self, _: Record) -> Result<(), SyncError> {
        unreachable!()
    }
}

fn shared_with(
    name: &str,
    replica: Box<dyn Replica + Send>,
) -> (Arc<Shared>, Identity, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let identity = Identity::generate().unwrap();
    let book = PeerBook::open(&directory.path().join("peers.json")).unwrap();
    let shared = Arc::new(Shared::new(
        identity.clone(),
        name.into(),
        String::new(),
        0,
        book,
        LockedReplica::new(replica),
        channel().0,
    ));
    (shared, identity, directory)
}

fn shared(name: &str) -> (Arc<Shared>, Identity, tempfile::TempDir) {
    shared_with(name, Box::new(Empty))
}

fn active(channel: Transport) -> ActiveConn {
    ActiveConn::new(channel)
}

#[test]
fn new_client_accepts_legacy_server_that_only_replies_ack() {
    let (client_shared, client_id, _client_dir) = shared("新手机");
    let (_server_shared, server_id, _server_dir) = shared("旧电脑");
    lock(&client_shared.book)
        .add(
            &server_id.public,
            "旧电脑".into(),
            Some("127.0.0.1:1".into()),
        )
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        let mut channel = accept(stream, &server_id, |_| true).unwrap();
        let frame = channel.receive_limited(4096).unwrap();
        assert_eq!(frame.first().copied(), Some(FRAME_METADATA));
        channel.send(&[FRAME_ACK]).unwrap();
        let _ = channel.receive_limited(4);
    });
    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let channel = connect_mode(stream, &client_id, |_| true, Opening::Persistent).unwrap();
    let mut conn = active(Transport::Tcp(channel));
    assert_eq!(send_metadata(&client_shared, &mut conn).unwrap(), 0);
    assert!(!conn.phrases_v2);
    drop(conn);
    server.join().unwrap();
}

#[test]
fn new_client_negotiates_phrases_v2_from_server_hello() {
    let (client_shared, client_id, _client_dir) = shared("新手机");
    let (server_shared, server_id, _server_dir) = shared("新电脑");
    lock(&client_shared.book)
        .add(
            &server_id.public,
            "旧电脑".into(),
            Some("127.0.0.1:1".into()),
        )
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        let mut channel = accept(stream, &server_id, |_| true).unwrap();
        let frame = channel.receive_limited(4096).unwrap();
        assert_eq!(frame.first().copied(), Some(FRAME_METADATA));
        let hello = super::super::metadata::local_hello(&server_shared).unwrap();
        channel.send(&tagged(FRAME_METADATA, &hello)).unwrap();
        channel.send(&[FRAME_ACK]).unwrap();
        let _ = channel.receive_limited(4);
    });
    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let channel = connect_mode(stream, &client_id, |_| true, Opening::Persistent).unwrap();
    let mut conn = active(Transport::Tcp(channel));
    let capabilities = send_metadata(&client_shared, &mut conn).unwrap();
    assert_eq!(
        capabilities & crate::service::metadata::CAP_PHRASES_V2,
        crate::service::metadata::CAP_PHRASES_V2
    );
    assert_eq!(lock(&client_shared.book).peers()[0].name, "新电脑");
    drop(conn);
    server.join().unwrap();
}

#[test]
fn old_client_without_capabilities_receives_only_ack() {
    let (server_shared, _server_id, _server_dir) = shared("新电脑");
    let client_id = Identity::generate().unwrap();
    lock(&server_shared.book)
        .add(&client_id.public, "旧名".into(), Some("127.0.0.1:1".into()))
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server_shared_thread = server_shared.clone();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        let _ = respond(stream, None, &server_shared_thread);
    });
    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut channel = connect_mode(stream, &client_id, |_| true, Opening::Persistent).unwrap();
    let legacy_hello =
        serde_json::to_vec(&serde_json::json!({"version": 1, "name": "旧手机"})).unwrap();
    channel
        .send(&tagged(FRAME_METADATA, &legacy_hello))
        .unwrap();
    let ack = channel.receive_limited(64).unwrap();
    assert_eq!(ack, vec![FRAME_ACK]);
    channel.send(&[FRAME_PING]).unwrap();
    let pong = channel.receive_limited(32).unwrap();
    assert_eq!(pong.first().copied(), Some(FRAME_PONG));
    assert_eq!(lock(&server_shared.book).peers()[0].name, "旧手机");
    drop(channel);
    server.join().unwrap();
}

#[test]
fn new_server_answers_capable_client_with_hello_then_ack() {
    let (server_shared, _server_id, _server_dir) = shared("新电脑");
    let client_id = Identity::generate().unwrap();
    lock(&server_shared.book)
        .add(&client_id.public, "旧名".into(), Some("127.0.0.1:1".into()))
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server_shared_thread = server_shared.clone();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        let _ = respond(stream, None, &server_shared_thread);
    });
    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut channel = connect_mode(stream, &client_id, |_| true, Opening::Persistent).unwrap();
    let hello =
        serde_json::to_vec(&serde_json::json!({"version": 1, "name": "新手机", "capabilities": 1}))
            .unwrap();
    channel.send(&tagged(FRAME_METADATA, &hello)).unwrap();
    let reply = channel.receive_limited(2048).unwrap();
    assert_eq!(reply.first().copied(), Some(FRAME_METADATA));
    let ack = channel.receive_limited(32).unwrap();
    assert_eq!(ack, vec![FRAME_ACK]);
    assert_eq!(lock(&server_shared.book).peers()[0].name, "新手机");
    drop(channel);
    server.join().unwrap();
}

#[test]
fn voice_command_probes_unprobed_connection_and_delivers_ack() {
    use super::client::handle_voice_command;
    use crate::SyncEvent;

    let (client_shared, client_id, _client_dir) = shared("笔记本");
    let (directory, server_id) = (tempfile::tempdir().unwrap(), Identity::generate().unwrap());
    let book = PeerBook::open(&directory.path().join("peers.json")).unwrap();
    let (event_tx, event_rx) = channel();
    let server_shared = Arc::new(Shared::new(
        server_id,
        "台式机".into(),
        String::new(),
        0,
        book,
        LockedReplica::new(Box::new(Empty)),
        event_tx,
    ));
    lock(&server_shared.book)
        .add(
            &client_id.public,
            "笔记本".into(),
            Some("127.0.0.1:1".into()),
        )
        .unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    lock(&client_shared.book)
        .add(
            &server_shared.identity.public,
            "台式机".into(),
            Some(address.to_string()),
        )
        .unwrap();
    let peer = lock(&client_shared.book).peers()[0].clone();

    let server_shared_thread = server_shared.clone();
    let server = thread::spawn(move || {
        let (mut stream, addr) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        let _ = respond(stream, Some(addr), &server_shared_thread);
    });

    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let channel_conn = connect_mode(stream, &client_id, |_| true, Opening::Persistent).unwrap();
    let mut conn = Some(active(Transport::Tcp(channel_conn)));
    assert!(!conn.as_ref().unwrap().supports_pull);

    let (reply_tx, reply_rx) = channel();
    handle_voice_command(&client_shared, &peer, &mut conn, "顺带探活送达", reply_tx);
    assert!(reply_rx.recv_timeout(Duration::from_secs(3)).unwrap());
    assert!(conn.as_ref().unwrap().supports_pull);

    let received = loop {
        let event = event_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        if matches!(event, SyncEvent::VoiceTextReceived { .. }) {
            break event;
        }
    };
    assert_eq!(
        received,
        SyncEvent::VoiceTextReceived {
            peer: "笔记本".into(),
            text: "顺带探活送达".into(),
        }
    );
    drop(conn);
    server.join().unwrap();
}

#[test]
fn voice_command_fast_connects_and_delivers_before_full_sync() {
    use super::client::handle_voice_command;
    use std::time::Instant;

    let (client_shared, _client_id, _client_dir) = shared("笔记本");
    let server_id = Identity::generate().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    lock(&client_shared.book)
        .add(
            &server_id.public,
            "台式机".into(),
            Some(address.to_string()),
        )
        .unwrap();
    let peer = lock(&client_shared.book).peers()[0].clone();

    let (first_tag_tx, first_tag_rx) = channel();
    let (release_tx, release_rx) = channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        let mut channel = accept(stream, &server_id, |_| true).unwrap();
        let first = channel.receive_limited(4096).unwrap();
        first_tag_tx.send(first[0]).unwrap();
        assert_eq!(&first[1..], "远控极速直输".as_bytes());
        channel.send(&[FRAME_VOICE_ACK, 1]).unwrap();
        // 故意阻塞后续全量同步握手，验证语音回执已在送达后立刻返回
        let _ = release_rx.recv_timeout(Duration::from_secs(3));
    });

    let mut conn = None;
    let (reply_tx, reply_rx) = channel();
    let started = Instant::now();
    let worker = thread::spawn(move || {
        handle_voice_command(&client_shared, &peer, &mut conn, "远控极速直输", reply_tx);
    });

    assert_eq!(
        first_tag_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
        FRAME_VOICE_TEXT
    );
    assert!(reply_rx.recv_timeout(Duration::from_secs(1)).unwrap());
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "voice reply must not wait for post-voice full sync"
    );
    let _ = release_tx.send(());
    worker.join().unwrap();
    server.join().unwrap();
}

#[test]
fn send_full_sync_does_not_mark_missing_record_as_pushed() {
    struct MissingRecordReplica {
        present: Record,
        missing: Stamp,
    }
    impl Replica for MissingRecordReplica {
        fn stamps(&self) -> Result<Vec<Stamp>, SyncError> {
            Ok(vec![self.present.stamp.clone(), self.missing.clone()])
        }
        fn record(&self, id: &str) -> Result<Option<Record>, SyncError> {
            Ok((id == self.present.stamp.id).then(|| self.present.clone()))
        }
        fn apply(&mut self, _: Record) -> Result<(), SyncError> {
            Ok(())
        }
    }

    let present = Record::text("present".into(), 2_000);
    let missing = Record::text("missing".into(), 1_000).stamp;
    let dir = tempfile::tempdir().unwrap();
    let client_id = Identity::generate().unwrap();
    let server_id = Identity::generate().unwrap();
    let book = PeerBook::open(&dir.path().join("peers.json")).unwrap();
    let client_shared = Arc::new(Shared::new(
        client_id.clone(),
        "客户端".into(),
        String::new(),
        0,
        book,
        LockedReplica::new(Box::new(MissingRecordReplica {
            present: present.clone(),
            missing: missing.clone(),
        })),
        channel().0,
    ));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let want_ids = vec![present.stamp.id.clone(), missing.id.clone()];
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        let mut ch = accept(stream, &server_id, |_| true).unwrap();
        let req = ch.receive_limited(65536).unwrap();
        assert_eq!(req.first().copied(), Some(FRAME_FULL_SYNC_REQ));
        ch.send(&tagged(
            FRAME_FULL_SYNC_WANT,
            &serde_json::to_vec(&want_ids).unwrap(),
        ))
        .unwrap();
        let first =
            crate::sync::wire::receive_frame(&mut ch, FRAME_RECORD, &mut |_, _| {}).unwrap();
        assert!(matches!(first, crate::sync::wire::ReceivedFrame::Record(_)));
        let second =
            crate::sync::wire::receive_frame(&mut ch, FRAME_RECORD, &mut |_, _| {}).unwrap();
        assert!(matches!(
            second,
            crate::sync::wire::ReceivedFrame::Frame(ref f) if f.as_slice() == [FRAME_RECORD]
        ));
        ch.send(&[FRAME_ACK]).unwrap();
    });

    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let ch = connect_mode(stream, &client_id, |_| true, Opening::Persistent).unwrap();
    let mut conn = active(Transport::Tcp(ch));
    send_full_sync(&client_shared, &mut conn).unwrap();
    assert!(conn.pushed.contains_key(&present.stamp.id));
    assert!(!conn.pushed.contains_key(&missing.id));
    drop(conn);
    server.join().unwrap();
}

#[test]
fn pong_digest_pulls_record_even_when_remote_timestamp_is_older_than_local() {
    let local_mem = MemReplica::default();
    let remote_mem = MemReplica::default();
    // 模拟 Windows 毫秒时间戳（.500）高于 Android 秒级时间戳（.000）
    local_mem
        .records
        .lock()
        .unwrap()
        .push(Record::text("win-item".into(), 1_700_000_000_500));
    let android_record = Record::text("android-same-second".into(), 1_700_000_000_000);
    remote_mem
        .records
        .lock()
        .unwrap()
        .push(android_record.clone());

    let (client_shared, client_id, _client_dir) = shared_with("电脑", Box::new(local_mem.clone()));
    let (server_shared, server_id, _server_dir) = shared_with("手机", Box::new(remote_mem));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    lock(&client_shared.book)
        .add(&server_id.public, "手机".into(), Some(address.to_string()))
        .unwrap();
    lock(&server_shared.book)
        .add(&client_id.public, "电脑".into(), Some("127.0.0.1:1".into()))
        .unwrap();
    let peer = lock(&client_shared.book).peers()[0].clone();

    let server_shared_bg = server_shared.clone();
    let server = thread::spawn(move || {
        let (mut stream, addr) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        let _ = respond(stream, Some(addr), &server_shared_bg);
    });

    let mut conn = super::dial::try_connect_persistent(&client_shared, &peer).unwrap();
    assert!(
        local_mem
            .records
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.stamp.id == android_record.stamp.id),
        "remote record with older second-level timestamp must be pulled"
    );
    assert!(conn.last_remote_digest.is_some());

    // 再发一次 PING 核实服务端返回 16 字节（<= 旧端 receive_limited(16) 上限）
    conn.channel.send(&[FRAME_PING]).unwrap();
    let pong = conn.channel.receive_limited(16).unwrap();
    assert_eq!(pong.first().copied(), Some(FRAME_PONG));
    assert_eq!(pong.len(), 16);

    drop(conn);
    server.join().unwrap();
}

#[test]
fn backoff_wakes_immediately_on_push_clipboard_and_delivers() {
    let client_mem = MemReplica::default();
    let server_mem = MemReplica::default();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (client_shared, client_id, _client_dir) =
        shared_with("客户端", Box::new(client_mem.clone()));
    // 开启中转标志（relay_peers 为空）避免每次失败额外跑旧版短连接同步，专注验证长连接退避唤醒
    lock(&client_shared.relay).enabled = true;
    let (server_shared, server_id, _server_dir) =
        shared_with("服务端", Box::new(server_mem.clone()));
    lock(&client_shared.book)
        .add(&server_id.public, "服务端".into(), Some(addr.to_string()))
        .unwrap();
    lock(&server_shared.book)
        .add(
            &client_id.public,
            "客户端".into(),
            Some("127.0.0.1:1".into()),
        )
        .unwrap();

    let drops_done = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let drops_counter = drops_done.clone();
    let server_shared_bg = server_shared.clone();
    let server = thread::spawn(move || {
        for _ in 0..3 {
            let (stream, _) = listener.accept().unwrap();
            drop(stream);
            drops_counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        let (mut stream, peer_addr) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        let _ = respond(stream, Some(peer_addr), &server_shared_bg);
    });

    let (cmd_tx, cmd_rx) = channel();
    let peer_id = crate::service::device_id_of(&server_id.public);
    let session_shared = client_shared.clone();
    let session_thread = thread::spawn(move || {
        super::client::run_peer_session(session_shared, peer_id, cmd_rx);
    });

    let drop_deadline = std::time::Instant::now() + Duration::from_secs(6);
    while drops_done.load(std::sync::atomic::Ordering::SeqCst) < 3 {
        assert!(std::time::Instant::now() < drop_deadline);
        thread::sleep(Duration::from_millis(15));
    }
    // 稍等让客户端进入 2000ms 退避等待，再立刻发送 PushClipboard 唤醒重连
    thread::sleep(Duration::from_millis(80));
    let wake_started = std::time::Instant::now();
    let new_record = Record::text("instant-wake".into(), 1_700_000_001_000);
    client_mem.records.lock().unwrap().push(new_record.clone());
    cmd_tx.send(PeerCmd::PushClipboard).unwrap();

    let deadline = wake_started + Duration::from_millis(1500);
    while !server_mem
        .records
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.stamp.id == new_record.stamp.id)
    {
        assert!(
            std::time::Instant::now() < deadline,
            "PushClipboard must wake backoff and sync within 1.5s"
        );
        thread::sleep(Duration::from_millis(20));
    }

    let _ = cmd_tx.send(PeerCmd::Stop);
    client_shared
        .stop
        .store(true, std::sync::atomic::Ordering::SeqCst);
    server_shared
        .stop
        .store(true, std::sync::atomic::Ordering::SeqCst);
    session_thread.join().unwrap();
    server.join().unwrap();
}

#[test]
fn locked_replica_runs_apply_preparer_outside_mutex() {
    use crate::sync::{ApplyPreparer, PreparedRecord};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct SlowPrepareReplica {
        entered: Arc<AtomicBool>,
        release: Arc<AtomicBool>,
        used_prepared: Arc<AtomicBool>,
    }
    impl Replica for SlowPrepareReplica {
        fn stamps(&self) -> Result<Vec<Stamp>, SyncError> {
            Ok(Vec::new())
        }
        fn record(&self, _: &str) -> Result<Option<Record>, SyncError> {
            Ok(None)
        }
        fn apply_preparer(&self) -> Option<ApplyPreparer> {
            let entered = self.entered.clone();
            let release = self.release.clone();
            Some(Arc::new(move |_| {
                entered.store(true, Ordering::SeqCst);
                while !release.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(5));
                }
                Some(Box::new(42usize) as PreparedRecord)
            }))
        }
        fn apply(&mut self, _: Record) -> Result<(), SyncError> {
            Ok(())
        }
        fn apply_prepared(
            &mut self,
            _: Record,
            prepared: Option<PreparedRecord>,
        ) -> Result<(), SyncError> {
            if prepared
                .and_then(|v| v.downcast::<usize>().ok())
                .is_some_and(|v| *v == 42)
            {
                self.used_prepared.store(true, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let used_prepared = Arc::new(AtomicBool::new(false));
    let mut locked = LockedReplica::new(Box::new(SlowPrepareReplica {
        entered: entered.clone(),
        release: release.clone(),
        used_prepared: used_prepared.clone(),
    }));
    let reader = locked.clone();
    let writer = thread::spawn(move || {
        locked
            .apply(Record::image(vec![1, 2, 3], "png".into(), 1_000))
            .unwrap();
    });

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !entered.load(Ordering::SeqCst) {
        assert!(std::time::Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5));
    }
    // 慢解码运行期间，另一线程读取 stamps() 必须立刻返回，不能被锁死
    assert!(reader.stamps().unwrap().is_empty());
    release.store(true, Ordering::SeqCst);
    writer.join().unwrap();
    assert!(used_prepared.load(Ordering::SeqCst));
}

#[test]
fn server_handle_record_relays_updates_and_ignores_stale_echo_without_bounded_scan() {
    let hub_mem = MemReplica::default();
    for i in 0..5 {
        hub_mem
            .records
            .lock()
            .unwrap()
            .push(Record::text(format!("seed-{i}"), 1_000 + i));
    }
    let peer_c_mem = MemReplica::default();
    let sender_a_id = Identity::generate().unwrap();
    let (hub_shared, hub_b_id, _hub_dir) = shared_with("中转节点B", Box::new(hub_mem.clone()));
    let (peer_c_shared, peer_c_id, _c_dir) =
        shared_with("同网段设备C", Box::new(peer_c_mem.clone()));
    let listener_c = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_c = listener_c.local_addr().unwrap();
    lock(&hub_shared.book)
        .add(&sender_a_id.public, "A".into(), None)
        .unwrap();
    lock(&hub_shared.book)
        .add(&peer_c_id.public, "C".into(), Some(addr_c.to_string()))
        .unwrap();
    lock(&peer_c_shared.book)
        .add(&hub_b_id.public, "B".into(), None)
        .unwrap();
    let peer_c_bg = peer_c_shared.clone();
    let thread_c = thread::spawn(move || {
        let (mut s, addr) = listener_c.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(read_opening(&mut s).unwrap(), Opening::Persistent);
        let _ = respond(s, Some(addr), &peer_c_bg);
    });
    hub_shared.sessions.sync_peers(&hub_shared);
    let wait_c = std::time::Instant::now() + Duration::from_secs(3);
    while peer_c_mem.records.lock().unwrap().len() < 5 {
        assert!(std::time::Instant::now() < wait_c);
        thread::sleep(Duration::from_millis(15));
    }
    hub_mem.size_calls.store(0, Ordering::SeqCst);
    hub_mem.apply_calls.store(0, Ordering::SeqCst);
    peer_c_mem.apply_calls.store(0, Ordering::SeqCst);

    let listener_b = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr_b = listener_b.local_addr().unwrap();
    let hub_bg = hub_shared.clone();
    let thread_b = thread::spawn(move || {
        let (mut s, _) = listener_b.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert_eq!(read_opening(&mut s).unwrap(), Opening::Persistent);
        let _ = respond(s, None, &hub_bg);
    });
    let stream_a = TcpStream::connect(addr_b).unwrap();
    stream_a
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut ch_a = connect_mode(stream_a, &sender_a_id, |_| true, Opening::Persistent).unwrap();

    let fresh = Record::text("relay-msg".into(), 2_000);
    crate::sync::wire::send_record(&mut ch_a, FRAME_RECORD, &fresh).unwrap();
    assert_eq!(ch_a.receive_limited(32).unwrap(), vec![FRAME_ACK]);
    let relay_deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !peer_c_mem
        .records
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.stamp.id == fresh.stamp.id && r.stamp.at == 2_000)
    {
        assert!(std::time::Instant::now() < relay_deadline);
        thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(hub_mem.size_calls.load(Ordering::SeqCst), 0);
    assert_eq!(hub_mem.apply_calls.load(Ordering::SeqCst), 1);
    assert_eq!(peer_c_mem.apply_calls.load(Ordering::SeqCst), 1);

    // 发送更旧时间戳与同时间戳回声：不覆写 B 的 2_000、不触发 record_size 扫描、不二次广播到 C
    for echo_at in [1_500, 2_000] {
        let echo = Record::text("relay-msg".into(), echo_at);
        crate::sync::wire::send_record(&mut ch_a, FRAME_RECORD, &echo).unwrap();
        assert_eq!(ch_a.receive_limited(32).unwrap(), vec![FRAME_ACK]);
    }
    thread::sleep(Duration::from_millis(120));
    let stored_b = hub_mem.record(&fresh.stamp.id).unwrap().unwrap();
    let stored_c = peer_c_mem.record(&fresh.stamp.id).unwrap().unwrap();
    assert_eq!(stored_b.stamp.at, 2_000);
    assert_eq!(stored_c.stamp.at, 2_000);
    assert_eq!(hub_mem.size_calls.load(Ordering::SeqCst), 0);
    assert_eq!(hub_mem.apply_calls.load(Ordering::SeqCst), 1);
    assert_eq!(peer_c_mem.apply_calls.load(Ordering::SeqCst), 1);

    drop(ch_a);
    hub_shared.stop.store(true, Ordering::SeqCst);
    peer_c_shared.stop.store(true, Ordering::SeqCst);
    hub_shared.sessions.stop_all();
    thread_b.join().unwrap();
    thread_c.join().unwrap();
}
