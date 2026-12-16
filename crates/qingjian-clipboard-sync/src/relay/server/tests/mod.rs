//! 回环公网中转集成测试，明确不提供 LAN 地址，保证数据实际经过中转。

mod device;
mod expansion;
mod files;
mod keepalive;
mod large;
mod memory;
mod metadata;
mod multidirectional;
mod phrases;
mod private;
mod resilience;
use crate::relay::{RelayConfig, server::RelayServer, socket};
use crate::{Identity, Record, SyncEvent};
use device::Device;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

const TOKEN: &str = "synthetic-relay-test-token-123456789";

#[track_caller]
fn until(condition: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(45);
    while !condition() {
        assert!(Instant::now() < end, "condition in time");
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub(super) struct BridgedSockets {
    pub _reg_a: WebSocket<socket::Socket>,

    pub _reg_b: WebSocket<socket::Socket>,

    pub caller: WebSocket<socket::Socket>,

    pub callee: WebSocket<socket::Socket>,
}

pub(super) fn open_bridged_pair(server: &RelayServer) -> BridgedSockets {
    let config = RelayConfig {
        enabled: true,
        url: format!("ws://{}/v1/clipboard", server.address()),
        token: TOKEN.into(),
    };
    let id_a = Identity::generate().unwrap().device_id();
    let id_b = Identity::generate().unwrap().device_id();
    let mut reg_a = socket::open(&config, &format!("register/{id_a}")).unwrap();
    let mut reg_b = socket::open(&config, &format!("register/{id_b}")).unwrap();
    let _ = reg_a.read().unwrap();
    let _ = reg_b.read().unwrap();
    until(|| server.recorder.online_count() == 2);

    let cfg_connect = config.clone();
    let route_connect = format!("connect/{id_a}/{id_b}");
    let caller_handle =
        std::thread::spawn(move || socket::open(&cfg_connect, &route_connect).unwrap());

    reg_b
        .get_ref()
        .tcp()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let session = loop {
        if let Message::Text(text) = reg_b.read().unwrap() {
            let val: serde_json::Value = serde_json::from_str(&text).unwrap();
            if let Some(s) = val["incoming"].as_str() {
                break s.to_owned();
            }
        }
    };

    let mut callee = socket::open(&config, &format!("accept/{id_b}/{session}")).unwrap();
    let mut caller = caller_handle.join().unwrap();
    assert_eq!(caller.read().unwrap(), Message::Text("ready".into()));
    assert_eq!(callee.read().unwrap(), Message::Text("ready".into()));

    BridgedSockets {
        _reg_a: reg_a,
        _reg_b: reg_b,
        caller,
        callee,
    }
}

pub(super) fn query_healthz(address: SocketAddr) -> String {
    let mut tcp = TcpStream::connect(address).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    tcp.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        assert!(header.len() < 1024);
        let mut byte = [0u8; 1];
        tcp.read_exact(&mut byte).unwrap();
        header.push(byte[0]);
    }
    let header_str = String::from_utf8(header).unwrap();
    let length: usize = header_str
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap();
    let mut body = vec![0u8; length];
    tcp.read_exact(&mut body).unwrap();
    String::from_utf8(body).unwrap()
}

#[test]
fn token_comparison_rejects_wrong_and_short_values() {
    assert!(super::token_matches(
        "Bearer example-token",
        "Bearer example-token"
    ));
    assert!(!super::token_matches(
        "Bearer example-token2",
        "Bearer example-token"
    ));
    assert!(!super::token_matches("", "Bearer example-token"));
}

#[test]
fn relay_pairs_syncs_text_images_and_recovers() {
    let mut server =
        Some(super::RelayServer::start("127.0.0.1:0".parse().unwrap(), TOKEN.into()).unwrap());
    let address = server.as_ref().unwrap().address();
    let url = format!("ws://{address}/v1/clipboard");
    let host = Device::new(&url, TOKEN);
    let phone = Device::new(&url, TOKEN);
    until(|| host.service().relay_connected() && phone.service().relay_connected());
    until(|| {
        phone
            .service()
            .relay_peers()
            .contains(&host.service().device_id())
    });
    let target = format!("relay:{}", host.service().device_id());
    let code = host.service().begin_pairing().unwrap();
    assert!(phone.service().join_target(
        &target,
        if code == "000000" { "111111" } else { "000000" }.into()
    ));
    phone.wait(|event| *event == SyncEvent::PairFailed);
    assert!(host.service().peers().is_empty());
    let code = host.service().begin_pairing().unwrap();
    assert!(phone.service().join_target(&target, code));
    phone.wait(|event| matches!(event, SyncEvent::Paired { .. }));
    host.wait(|event| matches!(event, SyncEvent::Paired { .. }));
    assert!(phone.service().peers()[0].last_address.is_none());
    let first = Record::text("手机测试 https://example.com".into(), 100);
    phone.add(first.clone());
    until(|| host.memory.0.lock().unwrap().contains_key(&first.stamp.id));
    let second = Record::text("desktop reply".into(), 200);
    host.add(second.clone());
    until(|| {
        phone
            .memory
            .0
            .lock()
            .unwrap()
            .contains_key(&second.stamp.id)
    });
    let image = Record::image(vec![7; 2 * 1024 * 1024], "png".into(), 300);
    let large = Record::text("x".repeat(2 * 1024 * 1024), 400);
    host.add(image.clone());
    host.add(large.clone());
    until(|| phone.memory.0.lock().unwrap().contains_key(&image.stamp.id));
    until(|| phone.memory.0.lock().unwrap().contains_key(&large.stamp.id));
    server.take();
    until(|| !host.service().relay_connected());
    let offline = Record::text("queued on device only".into(), 500);
    phone.add(offline.clone());
    server = Some(super::RelayServer::start(address, TOKEN.into()).unwrap());
    until(|| {
        host.memory
            .0
            .lock()
            .unwrap()
            .contains_key(&offline.stamp.id)
    });
    assert!(server.is_some());
    host.service().unpair(&phone.service().device_id()).unwrap();
    phone.service().notify_changed();
    until(|| phone.service().peers().is_empty());
}

#[test]
fn wrong_token_never_registers() {
    let server = super::RelayServer::start("127.0.0.1:0".parse().unwrap(), TOKEN.into()).unwrap();
    let config = crate::relay::RelayConfig {
        enabled: true,
        url: format!("ws://{}/v1/clipboard", server.address()),
        token: "wrong-token-with-enough-length".into(),
    };
    let id = crate::Identity::generate().unwrap().device_id();
    assert!(super::super::socket::open(&config, &format!("register/{id}")).is_err());
}

#[test]
fn plain_http_health_check_works_without_websocket_headers() {
    use std::io::{Read, Write};
    let server = super::RelayServer::start("127.0.0.1:0".parse().unwrap(), TOKEN.into()).unwrap();
    let mut tcp = std::net::TcpStream::connect(server.address()).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    tcp.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    // 按 HTTP Content-Length 读完，不把 Windows 关闭连接时的 RST 当成响应缺失。
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        assert!(header.len() < 1024);
        let mut byte = [0];
        tcp.read_exact(&mut byte).unwrap();
        header.push(byte[0]);
    }
    let header = String::from_utf8(header).unwrap();
    let length: usize = header
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .unwrap();
    assert!(length < 1024);
    let mut body = vec![0; length];
    tcp.read_exact(&mut body).unwrap();
    let response = header + &String::from_utf8(body).unwrap();
    assert!(response.starts_with("HTTP/1.1 200 OK"));
    assert!(response.ends_with("{\"ok\":true,\"online\":0}"));
}
