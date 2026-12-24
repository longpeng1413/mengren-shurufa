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

#[test]
fn voice_after_sent_ack_lost_does_not_resend_on_new_connection() {
    use super::client::handle_voice_command;

    let (client_shared, client_id, _client_dir) = shared("手机");
    let server_id = Identity::generate().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    lock(&client_shared.book)
        .add(&server_id.public, "电脑".into(), Some(address.to_string()))
        .unwrap();
    let peer = lock(&client_shared.book).peers()[0].clone();

    let accepts = Arc::new(AtomicUsize::new(0));
    let voice_frames = Arc::new(AtomicUsize::new(0));
    let accepts_bg = accepts.clone();
    let frames_bg = voice_frames.clone();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        accepts_bg.fetch_add(1, Ordering::SeqCst);
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        let mut ch = accept(stream, &server_id, |_| true).unwrap();
        let frame = ch.receive_limited(4096).unwrap();
        assert_eq!(frame[0], FRAME_VOICE_TEXT);
        assert_eq!(&frame[1..], "不要重复两遍".as_bytes());
        frames_bg.fetch_add(1, Ordering::SeqCst);
        drop(ch);

        listener.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_millis(250);
        while std::time::Instant::now() < deadline {
            if let Ok((extra, _)) = listener.accept() {
                accepts_bg.fetch_add(1, Ordering::SeqCst);
                drop(extra);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    });

    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let ch = connect_mode(stream, &client_id, |_| true, Opening::Persistent).unwrap();
    let mut existing = active(Transport::Tcp(ch));
    existing.supports_pull = true;
    let mut conn = Some(existing);

    let (reply_tx, reply_rx) = channel();
    handle_voice_command(&client_shared, &peer, &mut conn, "不要重复两遍", reply_tx);
    assert!(!reply_rx.recv_timeout(Duration::from_secs(3)).unwrap());
    assert!(conn.is_none());

    server.join().unwrap();
    assert_eq!(accepts.load(Ordering::SeqCst), 1);
    assert_eq!(voice_frames.load(Ordering::SeqCst), 1);
}

#[test]
fn voice_before_sent_failure_falls_back_to_fast_connection() {
    use super::client::handle_voice_command;

    let (client_shared, client_id, _client_dir) = shared("手机");
    let server_id = Identity::generate().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    lock(&client_shared.book)
        .add(&server_id.public, "电脑".into(), Some(address.to_string()))
        .unwrap();
    let peer = lock(&client_shared.book).peers()[0].clone();

    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_bg = accepts.clone();
    let server = thread::spawn(move || {
        let (mut first_stream, _) = listener.accept().unwrap();
        accepts_bg.fetch_add(1, Ordering::SeqCst);
        first_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(
            read_opening(&mut first_stream).unwrap(),
            Opening::Persistent
        );
        let first_ch = accept(first_stream, &server_id, |_| true).unwrap();
        drop(first_ch);

        let (mut fast_stream, _) = listener.accept().unwrap();
        accepts_bg.fetch_add(1, Ordering::SeqCst);
        fast_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut fast_stream).unwrap(), Opening::Persistent);
        let mut fast_ch = accept(fast_stream, &server_id, |_| true).unwrap();
        let frame = fast_ch.receive_limited(4096).unwrap();
        assert_eq!(frame[0], FRAME_VOICE_TEXT);
        assert_eq!(&frame[1..], "探活前断开走快连".as_bytes());
        fast_ch.send(&[FRAME_VOICE_ACK, 1]).unwrap();
    });

    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let ch = connect_mode(stream, &client_id, |_| true, Opening::Persistent).unwrap();
    let mut conn = Some(active(Transport::Tcp(ch)));
    assert!(!conn.as_ref().unwrap().supports_pull);

    let (reply_tx, reply_rx) = channel();
    handle_voice_command(
        &client_shared,
        &peer,
        &mut conn,
        "探活前断开走快连",
        reply_tx,
    );
    assert!(reply_rx.recv_timeout(Duration::from_secs(3)).unwrap());
    server.join().unwrap();
    assert_eq!(accepts.load(Ordering::SeqCst), 2);
}

#[test]
fn server_deduplicates_identical_voice_within_window_and_allows_distinct_or_expired() {
    use crate::SyncEvent;
    use crate::service::state::VOICE_DEDUP_WINDOW;

    let (directory, server_id) = (tempfile::tempdir().unwrap(), Identity::generate().unwrap());
    let client_id = Identity::generate().unwrap();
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
        .add(&client_id.public, "手机".into(), Some("127.0.0.1:1".into()))
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server_bg = server_shared.clone();
    let server = thread::spawn(move || {
        let (mut stream, addr) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        let _ = respond(stream, Some(addr), &server_bg);
    });

    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut ch = connect_mode(stream, &client_id, |_| true, Opening::Persistent).unwrap();

    let next_voice_event = |timeout: Duration| -> Option<String> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            match event_rx.recv_timeout(left) {
                Ok(SyncEvent::VoiceTextReceived { text, .. }) => return Some(text),
                Ok(_) => continue,
                Err(_) => return None,
            }
        }
    };

    ch.send(&tagged(FRAME_VOICE_TEXT, "你好世界".as_bytes()))
        .unwrap();
    assert_eq!(ch.receive_limited(32).unwrap(), vec![FRAME_VOICE_ACK, 1]);
    assert_eq!(
        next_voice_event(Duration::from_secs(2)).as_deref(),
        Some("你好世界")
    );

    ch.send(&tagged(FRAME_VOICE_TEXT, "你好世界".as_bytes()))
        .unwrap();
    assert_eq!(ch.receive_limited(32).unwrap(), vec![FRAME_VOICE_ACK, 1]);
    assert_eq!(next_voice_event(Duration::from_millis(120)), None);

    ch.send(&tagged(FRAME_VOICE_TEXT, "另一句话".as_bytes()))
        .unwrap();
    assert_eq!(ch.receive_limited(32).unwrap(), vec![FRAME_VOICE_ACK, 1]);
    assert_eq!(
        next_voice_event(Duration::from_secs(2)).as_deref(),
        Some("另一句话")
    );

    {
        let mut recent = lock(&server_shared.recent_voice);
        let expired = std::time::Instant::now()
            .checked_sub(VOICE_DEDUP_WINDOW + Duration::from_millis(50))
            .unwrap();
        for entry in recent.iter_mut() {
            entry.at = expired;
        }
    }

    ch.send(&tagged(FRAME_VOICE_TEXT, "你好世界".as_bytes()))
        .unwrap();
    assert_eq!(ch.receive_limited(32).unwrap(), vec![FRAME_VOICE_ACK, 1]);
    assert_eq!(
        next_voice_event(Duration::from_secs(2)).as_deref(),
        Some("你好世界")
    );

    drop(ch);
    server.join().unwrap();
}

#[test]
fn recent_voice_window_respects_boundary_peer_isolation_and_capacity() {
    use crate::service::state::VOICE_DEDUP_WINDOW;

    let (shared, _, _dir) = shared("台式机");
    let t0 = std::time::Instant::now();
    assert!(shared.record_voice_if_fresh_at("peer-a", "相同文本", t0));
    assert!(!shared.record_voice_if_fresh_at(
        "peer-a",
        "相同文本",
        t0 + VOICE_DEDUP_WINDOW - Duration::from_millis(1),
    ));
    assert!(shared.record_voice_if_fresh_at("peer-b", "相同文本", t0 + Duration::from_millis(100)));
    assert!(shared.record_voice_if_fresh_at("peer-a", "相同文本", t0 + VOICE_DEDUP_WINDOW));

    let t1 = t0 + Duration::from_secs(10);
    for i in 0..16 {
        assert!(shared.record_voice_if_fresh_at("peer-a", &format!("msg-{i}"), t1));
    }
    assert!(!shared.record_voice_if_fresh_at("peer-a", "msg-0", t1));
    assert!(shared.record_voice_if_fresh_at("peer-a", "msg-16", t1));
    assert!(shared.record_voice_if_fresh_at("peer-a", "msg-0", t1));
}

fn start_test_service(
    name: &str,
) -> (
    crate::SyncService,
    MemReplica,
    std::sync::mpsc::Receiver<crate::SyncEvent>,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let replica = MemReplica::default();
    let (tx, rx) = channel();
    let service = crate::SyncService::start(
        crate::SyncOptions {
            directory: dir.path().to_path_buf(),
            name: name.into(),
            model: String::new(),
            own_discovery: false,
            relay: Default::default(),
        },
        Box::new(replica.clone()),
        tx,
    )
    .unwrap();
    (service, replica, rx, dir)
}

fn wait_service_event(
    rx: &std::sync::mpsc::Receiver<crate::SyncEvent>,
    predicate: impl Fn(&crate::SyncEvent) -> bool,
) -> crate::SyncEvent {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(!left.is_zero(), "timed out waiting for SyncEvent");
        let event = rx.recv_timeout(left).unwrap();
        if predicate(&event) {
            return event;
        }
    }
}

fn pair_services(
    host: &crate::SyncService,
    host_rx: &std::sync::mpsc::Receiver<crate::SyncEvent>,
    phone: &crate::SyncService,
    phone_rx: &std::sync::mpsc::Receiver<crate::SyncEvent>,
) {
    let code = host.begin_pairing().unwrap();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], host.port()));
    phone.join_pairing(addr, code);
    wait_service_event(phone_rx, |e| matches!(e, crate::SyncEvent::Paired { .. }));
    wait_service_event(host_rx, |e| matches!(e, crate::SyncEvent::Paired { .. }));
}

#[test]
fn voice_asr_probe_and_transcribe_roundtrip_encrypted() {
    use crate::{VoiceAsrOp, VoiceAsrRequest, VoiceAsrResponse};
    use std::sync::atomic::AtomicBool;

    let (pc, pc_mem, pc_rx, _pc_dir) = start_test_service("台式电脑");
    let (phone, phone_mem, phone_rx, _phone_dir) = start_test_service("随身手机");
    pair_services(&pc, &pc_rx, &phone, &phone_rx);

    let captured_audio = Arc::new(Mutex::new(Vec::<u8>::new()));
    let captured_hotwords = Arc::new(Mutex::new(Vec::<String>::new()));
    let audio_sink = captured_audio.clone();
    let hotwords_sink = captured_hotwords.clone();
    pc.set_voice_asr_handler(Some(Arc::new(move |req: VoiceAsrRequest| {
        match req.header.op {
            VoiceAsrOp::Probe => VoiceAsrResponse {
                ok: true,
                ready: true,
                loaded: true,
                model: "paraformer-zh".into(),
                text: String::new(),
                error: None,
                timing: None,
            },
            VoiceAsrOp::Transcribe => {
                *audio_sink.lock().unwrap() = req.audio;
                *hotwords_sink.lock().unwrap() = req.header.hotwords;
                VoiceAsrResponse {
                    ok: true,
                    ready: true,
                    loaded: true,
                    model: "paraformer-zh".into(),
                    text: "加密远程语音识别成功".into(),
                    error: None,
                    timing: None,
                }
            }
        }
    })));

    let client = phone.voice_asr_client();
    assert!(client.has_paired_peer());
    let cap_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !client.has_capable_peer() && std::time::Instant::now() < cap_deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(client.has_capable_peer());

    let (peer_name, probe_resp) = client.probe().unwrap();
    assert_eq!(peer_name, "台式电脑");
    assert!(probe_resp.ok && probe_resp.ready && probe_resp.loaded);
    assert_eq!(probe_resp.model, "paraformer-zh");

    let wav_payload = b"RIFF\x24\x00\x00\x00WAVEfmt-encrypted-audio".to_vec();
    let hotwords = vec!["猛人输入法".to_owned(), "清简".to_owned()];
    let cancelled = AtomicBool::new(false);
    let text = client
        .transcribe(wav_payload.clone(), hotwords.clone(), &cancelled)
        .unwrap();
    assert_eq!(text, "加密远程语音识别成功");
    assert_eq!(*captured_audio.lock().unwrap(), wav_payload);
    assert_eq!(*captured_hotwords.lock().unwrap(), hotwords);

    assert!(pc_mem.records.lock().unwrap().is_empty());
    assert!(phone_mem.records.lock().unwrap().is_empty());
}

#[test]
fn voice_asr_legacy_peer_without_cap_fails_cleanly_without_disconnect() {
    use crate::VoiceAsrError;
    use std::sync::atomic::AtomicBool;

    let (pc, pc_mem, pc_rx, _pc_dir) = start_test_service("旧电脑");
    let (phone, phone_mem, phone_rx, _phone_dir) = start_test_service("新手机");
    pair_services(&pc, &pc_rx, &phone, &phone_rx);

    let client = phone.voice_asr_client();
    assert!(client.has_paired_peer());
    assert!(!client.has_capable_peer());

    assert_eq!(client.probe(), Err(VoiceAsrError::PeerUnsupported));
    let cancelled = AtomicBool::new(false);
    assert_eq!(
        client.transcribe(b"RIFF-test".to_vec(), Vec::new(), &cancelled),
        Err(VoiceAsrError::PeerUnsupported)
    );

    let clip = Record::text("legacy-peer-still-connected".into(), 1_700_000_010_000);
    phone_mem.records.lock().unwrap().push(clip.clone());
    phone.notify_changed();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !pc_mem
        .records
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.stamp.id == clip.stamp.id)
    {
        assert!(
            std::time::Instant::now() < deadline,
            "clipboard sync must stay alive after PeerUnsupported"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn voice_asr_rejects_oversized_audio_over_2_5mb() {
    use super::{FRAME_VOICE_ASR_REQ, FRAME_VOICE_ASR_RESP};
    use crate::service::voice_asr::{
        MAX_VOICE_ASR_AUDIO_BYTES, VoiceAsrError, VoiceAsrHeader, VoiceAsrOp, VoiceAsrRequest,
        VoiceAsrResponse, VoiceAsrTransportMeta, decode_request_body, encode_request_frame,
    };
    use std::sync::atomic::AtomicBool;

    let (pc, _pc_mem, pc_rx, _pc_dir) = start_test_service("电脑");
    let (phone, _phone_mem, phone_rx, _phone_dir) = start_test_service("手机");
    pair_services(&pc, &pc_rx, &phone, &phone_rx);
    pc.set_voice_asr_handler(Some(Arc::new(|_| VoiceAsrResponse {
        ok: true,
        ready: true,
        loaded: true,
        model: "m".into(),
        text: "should-not-run".into(),
        error: None,
        timing: None,
    })));

    let oversized = vec![0x55_u8; MAX_VOICE_ASR_AUDIO_BYTES + 1];
    let cancelled = AtomicBool::new(false);
    assert_eq!(
        phone
            .voice_asr_client()
            .transcribe(oversized.clone(), Vec::new(), &cancelled),
        Err(VoiceAsrError::AudioTooLarge)
    );
    assert_eq!(
        encode_request_frame(&VoiceAsrRequest {
            header: VoiceAsrHeader {
                op: VoiceAsrOp::Transcribe,
                encoding: "wav".into(),
                sample_rate: 16_000,
                hotwords: Vec::new(),
                trace_id: None,
                raw_bytes: None,
                audio_ms: None,
            },
            audio: oversized.clone(),
            meta: VoiceAsrTransportMeta::default(),
        }),
        Err(VoiceAsrError::AudioTooLarge)
    );

    let (server_shared, server_id, _server_dir) = shared("电脑服务端");
    let client_id = Identity::generate().unwrap();
    lock(&server_shared.book)
        .add(&client_id.public, "手机".into(), Some("127.0.0.1:1".into()))
        .unwrap();
    *lock(&server_shared.voice_asr_handler) = Some(Arc::new(|_| VoiceAsrResponse {
        ok: true,
        ready: true,
        loaded: true,
        model: "m".into(),
        text: "unreachable".into(),
        error: None,
        timing: None,
    }));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server_bg = server_shared.clone();
    let server = thread::spawn(move || {
        let (mut stream, addr) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        let _ = respond(stream, Some(addr), &server_bg);
    });

    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut ch = connect_mode(stream, &client_id, |_| true, Opening::Persistent).unwrap();
    let hdr_json = serde_json::to_vec(&VoiceAsrHeader {
        op: VoiceAsrOp::Transcribe,
        encoding: "wav".into(),
        sample_rate: 16_000,
        hotwords: Vec::new(),
        trace_id: None,
        raw_bytes: None,
        audio_ms: None,
    })
    .unwrap();
    let mut raw_body = Vec::with_capacity(4 + hdr_json.len() + oversized.len());
    raw_body.extend_from_slice(&(hdr_json.len() as u32).to_be_bytes());
    raw_body.extend_from_slice(&hdr_json);
    raw_body.extend_from_slice(&oversized);
    assert_eq!(
        decode_request_body(&raw_body),
        Err(VoiceAsrError::AudioTooLarge)
    );

    let mut raw_frame = Vec::with_capacity(1 + raw_body.len());
    raw_frame.push(FRAME_VOICE_ASR_REQ);
    raw_frame.extend_from_slice(&raw_body);
    ch.send(&raw_frame).unwrap();

    let reply = ch.receive_limited(65536).unwrap();
    assert_eq!(reply.first().copied(), Some(FRAME_VOICE_ASR_RESP));
    let resp: VoiceAsrResponse = serde_json::from_slice(&reply[1..]).unwrap();
    assert!(!resp.ok);
    assert!(resp.error.is_some());

    ch.send(&[FRAME_PING]).unwrap();
    let pong = ch.receive_limited(32).unwrap();
    assert_eq!(pong.first().copied(), Some(FRAME_PONG));

    drop(ch);
    server_shared.stop.store(true, Ordering::SeqCst);
    server.join().unwrap();
    let _ = server_id;
}

#[test]
fn voice_asr_cancellation_returns_fast_without_hanging() {
    use crate::{VoiceAsrError, VoiceAsrOp, VoiceAsrRequest, VoiceAsrResponse};
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;

    let (pc, _pc_mem, pc_rx, _pc_dir) = start_test_service("慢电脑");
    let (phone, _phone_mem, phone_rx, _phone_dir) = start_test_service("取消手机");
    pair_services(&pc, &pc_rx, &phone, &phone_rx);

    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let entered_bg = entered.clone();
    let release_bg = release.clone();
    pc.set_voice_asr_handler(Some(Arc::new(move |req: VoiceAsrRequest| {
        match req.header.op {
            VoiceAsrOp::Probe => VoiceAsrResponse {
                ok: true,
                ready: true,
                loaded: true,
                model: "slow".into(),
                text: String::new(),
                error: None,
                timing: None,
            },
            VoiceAsrOp::Transcribe => {
                entered_bg.store(true, Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(5);
                while !release_bg.load(Ordering::SeqCst) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
                VoiceAsrResponse {
                    ok: true,
                    ready: true,
                    loaded: true,
                    model: "slow".into(),
                    text: "too-late".into(),
                    error: None,
                    timing: None,
                }
            }
        }
    })));

    let client = phone.voice_asr_client();
    let (_, probe_resp) = client.probe().unwrap();
    assert!(probe_resp.ok);

    let cancelled = Arc::new(AtomicBool::new(false));
    let cancel_trigger = cancelled.clone();
    let entered_wait = entered.clone();
    let trigger_thread = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !entered_wait.load(Ordering::SeqCst) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let marked = Instant::now();
        cancel_trigger.store(true, Ordering::SeqCst);
        marked
    });

    let result = client.transcribe(b"RIFF-slow".to_vec(), Vec::new(), &cancelled);
    let cancel_at = trigger_thread.join().unwrap();
    let elapsed_after_cancel = cancel_at.elapsed();
    assert_eq!(result, Err(VoiceAsrError::Cancelled));
    assert!(
        elapsed_after_cancel < Duration::from_millis(300),
        "transcribe took {:?} after cancel",
        elapsed_after_cancel
    );

    release.store(true, Ordering::SeqCst);
}

#[test]
fn voice_asr_measured_reports_lan_route_server_meta_and_dpcm_capability() {
    use crate::{
        VoiceAsrEncoding, VoiceAsrHeader, VoiceAsrOp, VoiceAsrRequest, VoiceAsrResponse,
        VoiceAsrServerTiming, VoiceRouteKind,
    };
    use std::sync::atomic::AtomicBool;

    let (pc, _pc_mem, pc_rx, _pc_dir) = start_test_service("台式电脑");
    let (phone, _phone_mem, phone_rx, _phone_dir) = start_test_service("测试手机");
    pair_services(&pc, &pc_rx, &phone, &phone_rx);

    let client = phone.voice_asr_client();
    assert!(!client.supports_dpcm_deflate());

    let observed_route = Arc::new(Mutex::new(VoiceRouteKind::Unknown));
    let observed_encoding = Arc::new(Mutex::new(VoiceAsrEncoding::Unsupported));
    let observed_trace = Arc::new(Mutex::new(None::<String>));
    let route_sink = observed_route.clone();
    let enc_sink = observed_encoding.clone();
    let trace_sink = observed_trace.clone();

    pc.set_voice_asr_handler(Some(Arc::new(move |req: VoiceAsrRequest| {
        *route_sink.lock().unwrap() = req.meta.route;
        *enc_sink.lock().unwrap() = req.header.encoding_kind();
        *trace_sink.lock().unwrap() = req.header.trace_id.clone();
        VoiceAsrResponse {
            ok: true,
            ready: true,
            loaded: true,
            model: "qwen3-asr".into(),
            text: "测速成功".into(),
            error: None,
            timing: Some(VoiceAsrServerTiming {
                pipe_ms: Some(11),
                queue_ms: Some(2),
                decode_ms: Some(6),
                infer_ms: Some(180),
                model_loaded_before: Some(true),
            }),
        }
    })));

    let cap_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !client.supports_dpcm_deflate() && std::time::Instant::now() < cap_deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(client.has_capable_peer());
    assert!(client.supports_dpcm_deflate());

    let cancelled = AtomicBool::new(false);
    let header = VoiceAsrHeader {
        op: VoiceAsrOp::Transcribe,
        encoding: "pcm16_dpcm_deflate".into(),
        sample_rate: 16_000,
        hotwords: vec!["猛人".into()],
        trace_id: Some("trace-lan-1".into()),
        raw_bytes: Some(32_044),
        audio_ms: Some(1_000),
    };
    let first = client
        .transcribe_measured(header.clone(), b"QJA1-payload".to_vec(), &cancelled)
        .unwrap();
    assert!(first.response.ok);
    assert_eq!(first.response.text, "测速成功");
    assert_eq!(first.route, VoiceRouteKind::Lan);
    assert!(!first.retried);
    assert_eq!(first.response.timing.unwrap().infer_ms, Some(180));
    assert_eq!(*observed_route.lock().unwrap(), VoiceRouteKind::Lan);
    assert_eq!(
        *observed_encoding.lock().unwrap(),
        VoiceAsrEncoding::Pcm16DpcmDeflate
    );
    assert_eq!(
        observed_trace.lock().unwrap().as_deref(),
        Some("trace-lan-1")
    );

    let second = client
        .transcribe_measured(header, b"QJA1-payload-2".to_vec(), &cancelled)
        .unwrap();
    assert!(second.reused_conn);
    assert_eq!(second.dial_ms, 0);
    assert!(!second.retried);
    assert_eq!(second.route, VoiceRouteKind::Lan);
}

#[test]
fn voice_asr_dpcm_capability_stays_false_for_legacy_cap_2_peer() {
    use crate::service::metadata::{CAP_PHRASES_V2, CAP_VOICE_ASR, CAP_VOICE_ASR_DPCM_DEFLATE};

    let (client_shared, _client_id, _dir) = shared("新手机");
    let server_id = Identity::generate().unwrap();
    lock(&client_shared.book)
        .add(&server_id.public, "旧电脑0611".into(), None)
        .unwrap();
    let peer_id = crate::service::device_id_of(&server_id.public);
    lock(&client_shared.peer_caps).insert(peer_id.clone(), CAP_PHRASES_V2 | CAP_VOICE_ASR);

    let client = crate::service::sender::VoiceAsrClient(Arc::downgrade(&client_shared));
    assert!(client.has_capable_peer());
    assert!(!client.supports_dpcm_deflate());

    lock(&client_shared.peer_caps).insert(
        peer_id,
        CAP_PHRASES_V2 | CAP_VOICE_ASR | CAP_VOICE_ASR_DPCM_DEFLATE,
    );
    assert!(client.supports_dpcm_deflate());
}

#[test]
fn voice_asr_fast_connect_delivers_before_post_metadata_full_sync() {
    use super::client::handle_voice_asr_command;
    use super::{FRAME_VOICE_ASR_REQ, FRAME_VOICE_ASR_RESP};
    use crate::service::metadata::{CAP_PHRASES_V2, CAP_VOICE_ASR, CAP_VOICE_ASR_DPCM_DEFLATE};
    use crate::{
        VoiceAsrHeader, VoiceAsrOp, VoiceAsrRequest, VoiceAsrResponse, VoiceAsrTransportMeta,
        VoiceRouteKind,
    };

    let (client_shared, _client_id, _client_dir) = shared("手机");
    let server_id = Identity::generate().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    lock(&client_shared.book)
        .add(&server_id.public, "电脑".into(), Some(address.to_string()))
        .unwrap();
    let peer = lock(&client_shared.book).peers()[0].clone();

    let (tags_tx, tags_rx) = channel();
    let (release_tx, release_rx) = channel();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        let mut ch = accept(stream, &server_id, |_| true).unwrap();

        let first = ch.receive_limited(4096).unwrap();
        tags_tx.send(first[0]).unwrap();
        assert_eq!(first[0], FRAME_METADATA);
        let hello = serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "name": "电脑",
            "capabilities": CAP_PHRASES_V2 | CAP_VOICE_ASR | CAP_VOICE_ASR_DPCM_DEFLATE,
        }))
        .unwrap();
        ch.send(&tagged(FRAME_METADATA, &hello)).unwrap();
        ch.send(&[FRAME_ACK]).unwrap();

        let second = ch.receive_limited(4096).unwrap();
        tags_tx.send(second[0]).unwrap();
        assert_eq!(second[0], FRAME_VOICE_ASR_REQ);
        let resp = VoiceAsrResponse {
            ok: true,
            ready: true,
            loaded: true,
            model: "qwen3".into(),
            text: "极速通道直出".into(),
            error: None,
            timing: None,
        };
        ch.send(&tagged(
            FRAME_VOICE_ASR_RESP,
            &serde_json::to_vec(&resp).unwrap(),
        ))
        .unwrap();

        let third = ch.receive_limited(4096).unwrap();
        tags_tx.send(third[0]).unwrap();
        assert_eq!(third[0], FRAME_FULL_SYNC_REQ);
        let _ = release_rx.recv_timeout(Duration::from_secs(10));
    });

    let mut conn = None;
    let (reply_tx, reply_rx) = channel();
    let req = VoiceAsrRequest {
        header: VoiceAsrHeader {
            op: VoiceAsrOp::Transcribe,
            encoding: "wav".into(),
            sample_rate: 16_000,
            hotwords: Vec::new(),
            trace_id: Some("fast-1".into()),
            raw_bytes: Some(4),
            audio_ms: Some(100),
        },
        audio: b"RIFF".to_vec(),
        meta: VoiceAsrTransportMeta::default(),
    };
    let worker = thread::spawn(move || {
        handle_voice_asr_command(&client_shared, &peer, &mut conn, req, reply_tx);
    });

    let measured = reply_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert!(measured.response.ok);
    assert_eq!(measured.response.text, "极速通道直出");
    assert_eq!(measured.route, VoiceRouteKind::Lan);
    assert!(!measured.reused_conn);
    assert!(!measured.retried);

    assert_eq!(
        tags_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        FRAME_METADATA
    );
    assert_eq!(
        tags_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        FRAME_VOICE_ASR_REQ
    );
    assert_eq!(
        tags_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        FRAME_FULL_SYNC_REQ
    );

    let _ = release_tx.send(());
    worker.join().unwrap();
    server.join().unwrap();
}

#[test]
fn voice_asr_after_sent_disconnect_retries_once_and_succeeds() {
    use super::client::{handle_voice_asr_command, is_retryable_disconnect_error};
    use super::{FRAME_VOICE_ASR_REQ, FRAME_VOICE_ASR_RESP};
    use crate::service::metadata::{CAP_PHRASES_V2, CAP_VOICE_ASR, CAP_VOICE_ASR_DPCM_DEFLATE};
    use crate::{
        VoiceAsrHeader, VoiceAsrOp, VoiceAsrRequest, VoiceAsrResponse, VoiceAsrTransportMeta,
        VoiceRouteKind,
    };

    assert!(is_retryable_disconnect_error(&SyncError::Io(
        std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset")
    )));
    assert!(is_retryable_disconnect_error(&SyncError::Io(
        std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "eof")
    )));
    assert!(is_retryable_disconnect_error(&SyncError::Io(
        std::io::Error::other(tungstenite::Error::ConnectionClosed)
    )));
    assert!(!is_retryable_disconnect_error(&SyncError::Protocol(
        "bad json".into()
    )));

    let (client_shared, client_id, _client_dir) = shared("手机");
    let server_id = Identity::generate().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    lock(&client_shared.book)
        .add(&server_id.public, "电脑".into(), Some(address.to_string()))
        .unwrap();
    let peer = lock(&client_shared.book).peers()[0].clone();

    let accepts = Arc::new(AtomicUsize::new(0));
    let accepts_bg = accepts.clone();
    let server = thread::spawn(move || {
        let (mut first_stream, _) = listener.accept().unwrap();
        accepts_bg.fetch_add(1, Ordering::SeqCst);
        first_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(
            read_opening(&mut first_stream).unwrap(),
            Opening::Persistent
        );
        let mut first_ch = accept(first_stream, &server_id, |_| true).unwrap();
        let req_frame = first_ch.receive_limited(4096).unwrap();
        assert_eq!(req_frame[0], FRAME_VOICE_ASR_REQ);
        drop(first_ch);

        let (mut retry_stream, _) = listener.accept().unwrap();
        accepts_bg.fetch_add(1, Ordering::SeqCst);
        retry_stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(
            read_opening(&mut retry_stream).unwrap(),
            Opening::Persistent
        );
        let mut retry_ch = accept(retry_stream, &server_id, |_| true).unwrap();
        let meta = retry_ch.receive_limited(4096).unwrap();
        assert_eq!(meta[0], FRAME_METADATA);
        let hello = serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "name": "电脑",
            "capabilities": CAP_PHRASES_V2 | CAP_VOICE_ASR | CAP_VOICE_ASR_DPCM_DEFLATE,
        }))
        .unwrap();
        retry_ch.send(&tagged(FRAME_METADATA, &hello)).unwrap();
        retry_ch.send(&[FRAME_ACK]).unwrap();

        let retry_req = retry_ch.receive_limited(4096).unwrap();
        assert_eq!(retry_req[0], FRAME_VOICE_ASR_REQ);
        let resp = VoiceAsrResponse {
            ok: true,
            ready: true,
            loaded: true,
            model: "qwen3".into(),
            text: "断连自动重试成功".into(),
            error: None,
            timing: None,
        };
        retry_ch
            .send(&tagged(
                FRAME_VOICE_ASR_RESP,
                &serde_json::to_vec(&resp).unwrap(),
            ))
            .unwrap();
    });

    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let ch = connect_mode(stream, &client_id, |_| true, Opening::Persistent).unwrap();
    let mut existing = active(Transport::Tcp(ch));
    existing.voice_asr = true;
    let mut conn = Some(existing);

    let (reply_tx, reply_rx) = channel();
    let req = VoiceAsrRequest {
        header: VoiceAsrHeader {
            op: VoiceAsrOp::Transcribe,
            encoding: "wav".into(),
            sample_rate: 16_000,
            hotwords: Vec::new(),
            trace_id: Some("retry-1".into()),
            raw_bytes: Some(4),
            audio_ms: Some(100),
        },
        audio: b"RIFF".to_vec(),
        meta: VoiceAsrTransportMeta::default(),
    };
    handle_voice_asr_command(&client_shared, &peer, &mut conn, req, reply_tx);
    let measured = reply_rx
        .recv_timeout(Duration::from_secs(3))
        .unwrap()
        .unwrap();
    assert!(measured.response.ok);
    assert_eq!(measured.response.text, "断连自动重试成功");
    assert!(measured.retried);
    assert!(!measured.reused_conn);
    assert_eq!(measured.route, VoiceRouteKind::Lan);

    server.join().unwrap();
    assert_eq!(accepts.load(Ordering::SeqCst), 2);
}

#[test]
fn open_persistent_fast_skips_stale_last_address_when_route_is_known_relay() {
    use std::time::Instant;

    let (client_shared, _client_id, _dir) = shared("手机");
    let server_id = Identity::generate().unwrap();
    // 192.0.2.1 为 TEST-NET-1 黑洞地址，若尝试 TCP 直连会卡满 450ms LAN_CONNECT_TIMEOUT
    lock(&client_shared.book)
        .add(
            &server_id.public,
            "电脑".into(),
            Some("192.0.2.1:53319".into()),
        )
        .unwrap();
    let peer = lock(&client_shared.book).peers()[0].clone();

    let dead_relay = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = dead_relay.local_addr().unwrap().port();
    drop(dead_relay);

    lock(&client_shared.routes).insert(peer.device_id.clone(), true);
    lock(&client_shared.relay_peers).push(peer.device_id.clone());
    *lock(&client_shared.relay) = crate::relay::RelayConfig {
        enabled: true,
        url: format!("ws://127.0.0.1:{dead_port}"),
        token: "test-token".into(),
    };

    let started = Instant::now();
    let result = super::dial::open_persistent_fast(&client_shared, &peer);
    let elapsed = started.elapsed();
    assert!(result.is_err());
    assert!(
        elapsed < Duration::from_millis(350),
        "known relay route must skip 450ms stale last_address blackhole, took {:?}",
        elapsed
    );
}

#[test]
fn flick_symbols_three_node_pc_relay_and_reset_to_default() {
    use crate::{
        FLICK_SYMBOLS_FILE_NAME, FlickSymbolsSnapshot, SyncEvent, SyncOptions, SyncService,
    };
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::mpsc::Receiver;

    fn start_service(dir: PathBuf, name: &str) -> (SyncService, Receiver<SyncEvent>) {
        let (tx, rx) = channel();
        let service = SyncService::start(
            SyncOptions {
                directory: dir,
                name: name.to_owned(),
                model: String::new(),
                own_discovery: false,
                relay: Default::default(),
            },
            Box::new(MemReplica::default()),
            tx,
        )
        .unwrap();
        (service, rx)
    }

    fn wait_event(rx: &Receiver<SyncEvent>, pred: impl Fn(&SyncEvent) -> bool) -> SyncEvent {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!left.is_zero(), "timed out waiting for expected SyncEvent");
            let event = rx.recv_timeout(left).unwrap();
            if pred(&event) {
                return event;
            }
        }
    }

    fn pair(
        host: &SyncService,
        host_rx: &Receiver<SyncEvent>,
        joiner: &SyncService,
        joiner_rx: &Receiver<SyncEvent>,
    ) {
        let code = host.begin_pairing().unwrap();
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], host.port()));
        joiner.join_pairing(addr, code);
        wait_event(joiner_rx, |e| matches!(e, SyncEvent::Paired { .. }));
        wait_event(host_rx, |e| matches!(e, SyncEvent::Paired { .. }));
    }

    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let dir_c = tempfile::tempdir().unwrap();

    let (phone_a, rx_a) = start_service(dir_a.path().to_path_buf(), "手机A");
    let (pc_b, rx_b) = start_service(dir_b.path().to_path_buf(), "电脑B");
    pair(&pc_b, &rx_b, &phone_a, &rx_a);

    let now_ms = super::super::state::now_millis();
    let mut overrides = BTreeMap::new();
    overrides.insert("q".to_owned(), "！".to_owned());
    overrides.insert("w".to_owned(), "？".to_owned());
    let custom = FlickSymbolsSnapshot {
        updated_at_ms: now_ms + 100,
        overrides,
    };
    assert!(phone_a.update_flick_symbols(custom.clone()).unwrap());
    assert!(!phone_a.update_flick_symbols(custom.clone()).unwrap());

    let received_b = wait_event(
        &rx_b,
        |e| matches!(e, SyncEvent::FlickSymbolsReceived { snapshot } if snapshot == &custom),
    );
    assert_eq!(
        received_b,
        SyncEvent::FlickSymbolsReceived {
            snapshot: custom.clone()
        }
    );
    assert_eq!(pc_b.flick_symbols_snapshot(), custom);
    assert!(dir_b.path().join(FLICK_SYMBOLS_FILE_NAME).exists());

    drop(phone_a);
    drop(rx_a);

    let (phone_c, rx_c) = start_service(dir_c.path().to_path_buf(), "手机C");
    pair(&pc_b, &rx_b, &phone_c, &rx_c);

    wait_event(
        &rx_c,
        |e| matches!(e, SyncEvent::FlickSymbolsReceived { snapshot } if snapshot == &custom),
    );
    assert_eq!(phone_c.flick_symbols_snapshot(), custom);

    let reset_default = FlickSymbolsSnapshot {
        updated_at_ms: custom.updated_at_ms + 500,
        overrides: BTreeMap::new(),
    };
    assert!(phone_c.update_flick_symbols(reset_default.clone()).unwrap());
    wait_event(
        &rx_b,
        |e| matches!(e, SyncEvent::FlickSymbolsReceived { snapshot } if snapshot == &reset_default),
    );
    assert_eq!(pc_b.flick_symbols_snapshot(), reset_default);

    let (phone_a_restarted, rx_a_restarted) = start_service(dir_a.path().to_path_buf(), "手机A");
    assert_eq!(phone_a_restarted.flick_symbols_snapshot(), custom);
    let summary = phone_a_restarted.sync_flick_symbols_now();
    assert_eq!(summary.total_peers, 1);
    assert_eq!(summary.synced_peers, 1);
    assert_eq!(summary.unsupported_peers, 0);
    assert_eq!(summary.offline_peers, 0);
    assert_eq!(phone_a_restarted.flick_symbols_snapshot(), reset_default);
    wait_event(
        &rx_a_restarted,
        |e| matches!(e, SyncEvent::FlickSymbolsReceived { snapshot } if snapshot == &reset_default),
    );

    drop(phone_a_restarted);
    drop(phone_c);
    drop(pc_b);
}

#[test]
fn flick_symbols_legacy_0611_peer_never_receives_frame_21_and_stays_connected() {
    use super::{
        FRAME_FLICK_SYMBOLS_SYNC, FRAME_PHRASES_V2_DIGEST, FRAME_PHRASES_V2_WANT, FRAME_PULL_REQ,
    };
    use crate::service::metadata::CAP_PHRASES_V2;
    use crate::{FlickSymbolsSnapshot, SyncOptions, SyncService};
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicBool;

    let legacy_id = Identity::generate().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();

    let dir = tempfile::tempdir().unwrap();
    let client_id = Identity::load_or_create(&dir.path().join("identity.key")).unwrap();
    let mut book = PeerBook::open(&dir.path().join("peers.json")).unwrap();
    book.add(
        &legacy_id.public,
        "旧端0611".into(),
        Some(address.to_string()),
    )
    .unwrap();
    drop(book);

    let saw_frame_21 = Arc::new(AtomicBool::new(false));
    let saw_frame_21_bg = saw_frame_21.clone();
    let ping_count = Arc::new(AtomicUsize::new(0));
    let ping_count_bg = ping_count.clone();
    let stop_server = Arc::new(AtomicBool::new(false));
    let stop_server_bg = stop_server.clone();

    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        let mut ch = accept(stream, &legacy_id, |k| k == &client_id.public).unwrap();
        while !stop_server_bg.load(Ordering::Relaxed) {
            let Ok(frame) = ch.receive_limited(64 * 1024) else {
                break;
            };
            if frame.is_empty() {
                break;
            }
            match frame[0] {
                FRAME_METADATA => {
                    let hello = serde_json::to_vec(&serde_json::json!({
                        "version": 1,
                        "name": "旧端0611",
                        "capabilities": CAP_PHRASES_V2,
                    }))
                    .unwrap();
                    ch.send(&tagged(FRAME_METADATA, &hello)).unwrap();
                    ch.send(&[FRAME_ACK]).unwrap();
                }
                FRAME_FULL_SYNC_REQ => {
                    ch.send(&tagged(FRAME_FULL_SYNC_WANT, b"[]")).unwrap();
                }
                FRAME_PULL_REQ => {
                    ch.send(&tagged(FRAME_FULL_SYNC_WANT, b"[]")).unwrap();
                }
                FRAME_PING => {
                    ping_count_bg.fetch_add(1, Ordering::SeqCst);
                    let mut pong = Vec::with_capacity(16);
                    pong.push(FRAME_PONG);
                    pong.extend_from_slice(&i64::MIN.to_le_bytes());
                    pong.extend_from_slice(&[0u8; 7]);
                    ch.send(&pong).unwrap();
                }
                FRAME_PHRASES_V2_DIGEST => {
                    ch.send(&[FRAME_PHRASES_V2_WANT, 0]).unwrap();
                }
                FRAME_FLICK_SYMBOLS_SYNC => {
                    saw_frame_21_bg.store(true, Ordering::SeqCst);
                    break;
                }
                _ => break,
            }
        }
    });

    let (tx, _rx) = channel();
    let service = SyncService::start(
        SyncOptions {
            directory: dir.path().to_path_buf(),
            name: "新手机".into(),
            model: String::new(),
            own_discovery: false,
            relay: Default::default(),
        },
        Box::new(MemReplica::default()),
        tx,
    )
    .unwrap();

    let mut overrides = BTreeMap::new();
    overrides.insert("a".to_owned(), "@".to_owned());
    let snap = FlickSymbolsSnapshot {
        updated_at_ms: super::super::state::now_millis() + 10,
        overrides,
    };
    assert!(service.update_flick_symbols(snap).unwrap());

    let summary = service.sync_flick_symbols_now();
    assert_eq!(summary.total_peers, 1);
    assert_eq!(summary.unsupported_peers, 1);
    assert_eq!(summary.synced_peers, 0);
    assert_eq!(summary.offline_peers, 0);
    assert!(!summary.updated_local);

    let summary_again = service.sync_flick_symbols_now();
    assert_eq!(summary_again.unsupported_peers, 1);
    assert_eq!(summary_again.synced_peers, 0);
    assert!(!saw_frame_21.load(Ordering::SeqCst));
    assert!(ping_count.load(Ordering::SeqCst) >= 1);

    stop_server.store(true, Ordering::SeqCst);
    drop(service);
    server.join().unwrap();
}

#[test]
fn flick_symbols_prevents_loopback_and_skips_duplicate_digest() {
    use super::{FRAME_FLICK_SYMBOLS_ACK, FRAME_FLICK_SYMBOLS_SYNC, send_flick_symbols};
    use crate::FlickSymbolsSnapshot;
    use crate::service::flick_symbols::FlickSyncPeerOutcome;
    use crate::service::metadata::CAP_FLICK_SYMBOLS;
    use std::collections::BTreeMap;

    let (client_shared, client_id, _client_dir) = shared("手机A");
    let server_id = Identity::generate().unwrap();
    let peer_id = crate::service::device_id_of(&server_id.public);
    lock(&client_shared.book)
        .add(
            &server_id.public,
            "电脑B".into(),
            Some("127.0.0.1:1".into()),
        )
        .unwrap();

    let mut overrides = BTreeMap::new();
    overrides.insert("m".to_owned(), "￥".to_owned());
    let snap = FlickSymbolsSnapshot {
        updated_at_ms: super::super::state::now_millis(),
        overrides,
    };
    lock(&client_shared.flick_symbols).snapshot = snap.clone();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let received_sync_frames = Arc::new(AtomicUsize::new(0));
    let received_sync_frames_bg = received_sync_frames.clone();
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        let mut ch = accept(stream, &server_id, |_| true).unwrap();
        while let Ok(frame) = ch.receive_limited(8192) {
            match frame.first().copied() {
                Some(FRAME_FLICK_SYMBOLS_SYNC) => {
                    received_sync_frames_bg.fetch_add(1, Ordering::SeqCst);
                    ch.send(&[FRAME_FLICK_SYMBOLS_ACK]).unwrap();
                }
                Some(FRAME_PING) => {
                    ch.send(&[FRAME_PONG]).unwrap();
                }
                _ => break,
            }
        }
    });

    let stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let ch = connect_mode(stream, &client_id, |_| true, Opening::Persistent).unwrap();
    let mut conn = active(Transport::Tcp(ch));
    conn.apply_capabilities(CAP_FLICK_SYMBOLS);

    assert_eq!(
        send_flick_symbols(&client_shared, &peer_id, &mut conn, false).unwrap(),
        FlickSyncPeerOutcome::Synced {
            updated_local: false
        }
    );
    assert_eq!(
        send_flick_symbols(&client_shared, &peer_id, &mut conn, false).unwrap(),
        FlickSyncPeerOutcome::Synced {
            updated_local: false
        }
    );
    conn.channel.send(&[FRAME_PING]).unwrap();
    assert_eq!(conn.channel.receive_limited(16).unwrap(), vec![FRAME_PONG]);
    assert_eq!(received_sync_frames.load(Ordering::SeqCst), 1);

    assert_eq!(
        send_flick_symbols(&client_shared, &peer_id, &mut conn, true).unwrap(),
        FlickSyncPeerOutcome::Synced {
            updated_local: false
        }
    );
    assert_eq!(received_sync_frames.load(Ordering::SeqCst), 2);
    drop(conn);
    server.join().unwrap();

    // 验证 server 收到旧端未声明 CAP_FLICK_SYMBOLS 的帧 21 时拒绝，不接受更新。
    let (srv_shared, _srv_id, _srv_dir) = shared("电脑S");
    let rogue_id = Identity::generate().unwrap();
    lock(&srv_shared.book)
        .add(&rogue_id.public, "旧端".into(), None)
        .unwrap();
    let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let address2 = listener2.local_addr().unwrap();
    let srv_shared_bg = srv_shared.clone();
    let server2 = thread::spawn(move || {
        let (mut stream, _) = listener2.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
        respond(stream, None, &srv_shared_bg)
    });
    let stream2 = TcpStream::connect(address2).unwrap();
    stream2
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut ch2 = connect_mode(stream2, &rogue_id, |_| true, Opening::Persistent).unwrap();
    let old_hello = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "name": "旧端",
        "capabilities": 1,
    }))
    .unwrap();
    ch2.send(&tagged(FRAME_METADATA, &old_hello)).unwrap();
    let _ = ch2.receive_limited(2048).unwrap();
    assert_eq!(ch2.receive_limited(32).unwrap(), vec![FRAME_ACK]);
    ch2.send(&tagged(
        FRAME_FLICK_SYMBOLS_SYNC,
        &snap.encode_canonical().unwrap(),
    ))
    .unwrap();
    drop(ch2);
    assert!(matches!(server2.join().unwrap(), Err(SyncError::Handshake)));
    assert_eq!(
        lock(&srv_shared.flick_symbols).snapshot,
        FlickSymbolsSnapshot::default()
    );
}

#[test]
fn flick_symbols_server_broadcasts_except_sender_without_loopback() {
    use super::{
        FRAME_FLICK_SYMBOLS_ACK, FRAME_FLICK_SYMBOLS_SYNC, FRAME_PHRASES_V2_DIGEST,
        FRAME_PHRASES_V2_WANT, FRAME_PULL_REQ,
    };
    use crate::service::metadata::{CAP_FLICK_SYMBOLS, CAP_PHRASES_V2};
    use crate::{FlickSymbolsSnapshot, SyncOptions, SyncService};
    use std::collections::BTreeMap;
    use std::sync::atomic::AtomicBool;

    fn spawn_mock_peer(
        peer_id: Identity,
        peer_name: &'static str,
        stop: Arc<AtomicBool>,
    ) -> (
        std::net::SocketAddr,
        Arc<AtomicUsize>,
        std::sync::mpsc::Receiver<FlickSymbolsSnapshot>,
        thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let count_bg = count.clone();
        let (tx, rx) = channel();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            assert_eq!(read_opening(&mut stream).unwrap(), Opening::Persistent);
            let mut ch = accept(stream, &peer_id, |_| true).unwrap();
            while !stop.load(Ordering::Relaxed) {
                let Ok(frame) = ch.receive_limited(64 * 1024) else {
                    break;
                };
                if frame.is_empty() {
                    break;
                }
                match frame[0] {
                    FRAME_METADATA => {
                        let hello = serde_json::to_vec(&serde_json::json!({
                            "version": 1,
                            "name": peer_name,
                            "capabilities": CAP_PHRASES_V2 | CAP_FLICK_SYMBOLS,
                        }))
                        .unwrap();
                        ch.send(&tagged(FRAME_METADATA, &hello)).unwrap();
                        ch.send(&[FRAME_ACK]).unwrap();
                    }
                    FRAME_FULL_SYNC_REQ | FRAME_PULL_REQ => {
                        ch.send(&tagged(FRAME_FULL_SYNC_WANT, b"[]")).unwrap();
                    }
                    FRAME_PING => {
                        let mut pong = Vec::with_capacity(16);
                        pong.push(FRAME_PONG);
                        pong.extend_from_slice(&i64::MIN.to_le_bytes());
                        pong.extend_from_slice(&[0u8; 7]);
                        ch.send(&pong).unwrap();
                    }
                    FRAME_PHRASES_V2_DIGEST => {
                        ch.send(&[FRAME_PHRASES_V2_WANT, 0]).unwrap();
                    }
                    FRAME_FLICK_SYMBOLS_SYNC => {
                        let snap: FlickSymbolsSnapshot =
                            serde_json::from_slice(&frame[1..]).unwrap();
                        count_bg.fetch_add(1, Ordering::SeqCst);
                        let _ = tx.send(snap);
                        ch.send(&[FRAME_FLICK_SYMBOLS_ACK]).unwrap();
                    }
                    _ => break,
                }
            }
        });
        (addr, count, rx, handle)
    }

    let id_a = Identity::generate().unwrap();
    let id_c = Identity::generate().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let (addr_a, count_a, rx_a, handle_a) = spawn_mock_peer(id_a.clone(), "手机A", stop.clone());
    let (addr_c, count_c, rx_c, handle_c) = spawn_mock_peer(id_c.clone(), "手机C", stop.clone());

    let dir_b = tempfile::tempdir().unwrap();
    let _id_b = Identity::load_or_create(&dir_b.path().join("identity.key")).unwrap();
    let mut book = PeerBook::open(&dir_b.path().join("peers.json")).unwrap();
    book.add(&id_a.public, "手机A".into(), Some(addr_a.to_string()))
        .unwrap();
    book.add(&id_c.public, "手机C".into(), Some(addr_c.to_string()))
        .unwrap();
    drop(book);

    let (ev_tx, _ev_rx) = channel();
    let hub_b = SyncService::start(
        SyncOptions {
            directory: dir_b.path().to_path_buf(),
            name: "电脑B".into(),
            model: String::new(),
            own_discovery: false,
            relay: Default::default(),
        },
        Box::new(MemReplica::default()),
        ev_tx,
    )
    .unwrap();

    // 等待电脑B与A、C完成建连首同步（各收到 1 次初始空快照）。
    assert_eq!(
        rx_a.recv_timeout(Duration::from_secs(5)).unwrap(),
        FlickSymbolsSnapshot::default()
    );
    assert_eq!(
        rx_c.recv_timeout(Duration::from_secs(5)).unwrap(),
        FlickSymbolsSnapshot::default()
    );
    assert_eq!(count_a.load(Ordering::SeqCst), 1);
    assert_eq!(count_c.load(Ordering::SeqCst), 1);

    // 手机A向电脑B推送新快照：电脑B应转发给手机C，且绝不回发给手机A。
    let mut overrides = BTreeMap::new();
    overrides.insert("k".to_owned(), "—".to_owned());
    let updated = FlickSymbolsSnapshot {
        updated_at_ms: super::super::state::now_millis() + 50,
        overrides,
    };
    let stream = TcpStream::connect(("127.0.0.1", hub_b.port())).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut ch = connect_mode(stream, &id_a, |_| true, Opening::Persistent).unwrap();
    let hello_a = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "name": "手机A",
        "capabilities": CAP_PHRASES_V2 | CAP_FLICK_SYMBOLS,
    }))
    .unwrap();
    ch.send(&tagged(FRAME_METADATA, &hello_a)).unwrap();
    assert_eq!(
        ch.receive_limited(2048).unwrap().first().copied(),
        Some(FRAME_METADATA)
    );
    assert_eq!(ch.receive_limited(32).unwrap(), vec![FRAME_ACK]);
    ch.send(&tagged(
        FRAME_FLICK_SYMBOLS_SYNC,
        &updated.encode_canonical().unwrap(),
    ))
    .unwrap();
    assert_eq!(
        ch.receive_limited(32).unwrap(),
        vec![FRAME_FLICK_SYMBOLS_ACK]
    );
    drop(ch);

    assert_eq!(rx_c.recv_timeout(Duration::from_secs(5)).unwrap(), updated);
    assert_eq!(count_c.load(Ordering::SeqCst), 2);
    assert!(
        rx_a.recv_timeout(Duration::from_millis(250)).is_err(),
        "sender peer A must not receive loopback PushFlickSymbols"
    );
    assert_eq!(count_a.load(Ordering::SeqCst), 1);
    assert_eq!(hub_b.flick_symbols_snapshot(), updated);

    stop.store(true, Ordering::SeqCst);
    drop(hub_b);
    handle_a.join().unwrap();
    handle_c.join().unwrap();
}
