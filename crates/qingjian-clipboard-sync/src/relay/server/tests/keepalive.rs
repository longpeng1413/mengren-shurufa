//! 0.6.5 客户端 10 秒 `Ping` 保活兼容（零时间下溢）与 `DeadlineStream` 跨次读取总截止时间截断测试。

use super::TOKEN;
use crate::Identity;
use crate::relay::{RelayConfig, server::RelayServer, socket};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};
use tungstenite::Message;

#[test]
fn legacy_065_client_10s_ping_keepalive_survives_over_16s_and_receives_instant_push() {
    let server = RelayServer::start("127.0.0.1:0".parse().unwrap(), TOKEN.into()).unwrap();
    let config = RelayConfig {
        enabled: true,
        url: format!("ws://{}/v1/clipboard", server.address()),
        token: TOKEN.into(),
    };
    let legacy_id = Identity::generate().unwrap().device_id();
    let mut legacy_ws = socket::open(&config, &format!("register/{legacy_id}")).unwrap();
    legacy_ws
        .get_ref()
        .tcp()
        .set_read_timeout(Some(Duration::from_millis(250)))
        .unwrap();

    // 严格复刻 0.6.5 客户端 `relay/client.rs` 的 10s Ping / 15s last_frame 保活循环持续 > 16s。
    let started = Instant::now();
    let mut ping_at: Option<Instant> = None;
    let mut last_frame = started;
    let mut initial_peers_seen = false;
    let mut pongs = 0usize;

    while started.elapsed() < Duration::from_millis(16_400) {
        if ping_at.is_none_or(|at| at.elapsed() >= Duration::from_secs(10)) {
            legacy_ws
                .send(Message::Ping(vec![0x36, 0x35].into()))
                .unwrap();
            ping_at = Some(Instant::now());
        }
        match legacy_ws.read() {
            Ok(Message::Text(text)) => {
                last_frame = Instant::now();
                let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(value["peers"].as_array().unwrap().len(), 0);
                assert!(
                    !initial_peers_seen,
                    "no redundant 2s peers broadcast should occur while idle"
                );
                initial_peers_seen = true;
            }
            Ok(Message::Pong(payload)) => {
                assert_eq!(payload.as_ref(), &[0x36, 0x35]);
                last_frame = Instant::now();
                pongs += 1;
            }
            Ok(Message::Ping(_)) => {
                last_frame = Instant::now();
                legacy_ws.flush().unwrap();
            }
            Err(err) if socket::timeout(&err) => {}
            other => panic!("legacy 0.6.5 client disconnected early: {other:?}"),
        }
        assert!(
            last_frame.elapsed() <= Duration::from_secs(15),
            "0.6.5 client last_frame watchdog exceeded 15s"
        );
    }

    assert!(initial_peers_seen);
    assert!(
        pongs >= 2,
        "expected at least 2 Pong replies over 16.4s, got {pongs}"
    );

    let new_id = Identity::generate().unwrap().device_id();
    let join_at = Instant::now();
    let mut new_ws = socket::open(&config, &format!("register/{new_id}")).unwrap();
    let _ = new_ws.read().unwrap();

    legacy_ws
        .get_ref()
        .tcp()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let pushed = loop {
        match legacy_ws.read().unwrap() {
            Message::Text(text) => break text,
            Message::Pong(_) => {}
            Message::Ping(_) => legacy_ws.flush().unwrap(),
            other => panic!("unexpected frame waiting for push: {other:?}"),
        }
    };
    let push_latency = join_at.elapsed();
    let parsed: serde_json::Value = serde_json::from_str(&pushed).unwrap();
    assert_eq!(parsed["peers"], serde_json::json!([new_id]));
    assert!(
        push_latency < Duration::from_millis(500),
        "peers change push took {push_latency:?}, expected < 500ms"
    );
}

#[test]
fn deadline_stream_cuts_off_slow_drip_across_multiple_reads() {
    use super::super::io_wait::DeadlineStream;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let dripper = std::thread::spawn(move || {
        let mut client = TcpStream::connect(addr).unwrap();
        let _ = client.set_nodelay(true);
        for _ in 0..5 {
            std::thread::sleep(Duration::from_millis(250));
            if client.write_all(b"x").is_err() {
                break;
            }
        }
    });

    let (server_tcp, _) = listener.accept().unwrap();
    let started = Instant::now();
    let mut stream = DeadlineStream::with_prefetched(
        server_tcp,
        started + Duration::from_millis(700),
        Vec::new(),
    )
    .unwrap();
    let mut total = vec![0u8; 16];
    let err = stream.read_exact(&mut total).unwrap_err();
    let elapsed = started.elapsed();
    assert!(
        matches!(
            err.kind(),
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
        ),
        "unexpected error kind: {err:?}"
    );
    assert!(
        (Duration::from_millis(600)..=Duration::from_millis(1100)).contains(&elapsed),
        "DeadlineStream cutoff elapsed {elapsed:?}, expected ~700ms"
    );
    dripper.join().unwrap();
}
