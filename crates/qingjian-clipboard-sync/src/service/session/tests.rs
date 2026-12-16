//! 元数据能力协商按连接私有，并兼容 0.6.5 只回 ACK 或 Hello 不带 capabilities 的两端。

use super::{
    ActiveConn, FRAME_ACK, FRAME_METADATA, FRAME_PING, FRAME_PONG, Transport, respond,
    send_metadata, tagged,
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
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::thread;
use std::time::Duration;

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

fn shared(name: &str) -> (Arc<Shared>, Identity, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let identity = Identity::generate().unwrap();
    let book = PeerBook::open(&directory.path().join("peers.json")).unwrap();
    let shared = Arc::new(Shared::new(
        identity.clone(),
        name.into(),
        String::new(),
        0,
        book,
        LockedReplica::new(Box::new(Empty)),
        channel().0,
    ));
    (shared, identity, directory)
}

fn active(channel: Transport) -> ActiveConn {
    ActiveConn {
        channel,
        pushed: Default::default(),
        supports_pull: false,
        last_remote_newest: None,
        phrases_v2: false,
    }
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
