//! Relay 抗 Slowloris 慢滴、空载零忙等、`replaced` 退场、对称反压、突发残留抽干与单侧关闭零空转实证测试。

use super::device::Device;
use super::{BridgedSockets, TOKEN, open_bridged_pair, query_healthz, until};
use crate::relay::{MAX_FRAME, RelayConfig, server::RelayServer, socket};
use crate::{Identity, Record, SyncEvent};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};
use tungstenite::Message;

fn is_disconnected(stream: &mut TcpStream) -> bool {
    let mut buf = [0u8; 64];
    match stream.read(&mut buf) {
        Ok(0) => true,
        Ok(_) => false,
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) =>
        {
            false
        }
        Err(_) => true,
    }
}

#[test]
fn slowloris_twenty_dripping_connections_cut_at_five_seconds_while_sync_succeeds() {
    let server = RelayServer::start("127.0.0.1:0".parse().unwrap(), TOKEN.into()).unwrap();
    let address = server.address();
    let url = format!("ws://{address}/v1/clipboard");

    const ATTACKER_COUNT: usize = 20;
    let ready_count = Arc::new(AtomicUsize::new(0));
    let (all_ready_tx, all_ready_rx) = mpsc::channel();
    let mut attackers = Vec::with_capacity(ATTACKER_COUNT);
    for idx in 0..ATTACKER_COUNT {
        let ready = ready_count.clone();
        let ready_tx = all_ready_tx.clone();
        attackers.push(std::thread::spawn(move || {
            let started = Instant::now();
            let mut tcp = TcpStream::connect(address).unwrap();
            let _ = tcp.set_nodelay(true);
            tcp.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            let initial = if idx % 4 == 0 {
                b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nX-Drip: ".as_slice()
            } else {
                b"GET /v1/clipboard/register/00 HTTP/1.1\r\nHost: localhost\r\nX-Drip: ".as_slice()
            };
            tcp.write_all(initial).unwrap();
            tcp.flush().unwrap();
            if ready.fetch_add(1, Ordering::AcqRel) + 1 == ATTACKER_COUNT {
                let _ = ready_tx.send(());
            }
            let mut next_drip = Duration::from_millis(1200);
            while started.elapsed() < Duration::from_secs(8) {
                if is_disconnected(&mut tcp) {
                    return started.elapsed();
                }
                if started.elapsed() >= next_drip {
                    if tcp.write_all(b"a").is_err() || tcp.flush().is_err() {
                        return started.elapsed();
                    }
                    next_drip += Duration::from_millis(1200);
                }
            }
            started.elapsed()
        }));
    }

    // 屏障确认全部 20 条慢滴均已建连并发出首包在途后，再并行验证健康检查、注册、配对与双向同步。
    all_ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert_eq!(ready_count.load(Ordering::Acquire), ATTACKER_COUNT);

    let health = query_healthz(address);
    assert!(health.contains("\"ok\":true"), "healthz reply: {health}");

    let host = Device::new(&url, TOKEN);
    let phone = Device::new(&url, TOKEN);
    until(|| {
        phone
            .service()
            .relay_peers()
            .contains(&host.service().device_id())
    });
    assert_eq!(query_healthz(address), "{\"ok\":true,\"online\":2}");

    let code = host.service().begin_pairing().unwrap();
    assert!(
        phone
            .service()
            .join_target(&format!("relay:{}", host.service().device_id()), code)
    );
    phone.wait(|ev| matches!(ev, SyncEvent::Paired { .. }));
    host.wait(|ev| matches!(ev, SyncEvent::Paired { .. }));

    let p2h = Record::text("legitimate-phone-to-host-under-slowloris".into(), 1_000);
    phone.add(p2h.clone());
    until(|| host.memory.0.lock().unwrap().contains_key(&p2h.stamp.id));

    let h2p = Record::text("legitimate-host-to-phone-under-slowloris".into(), 2_000);
    host.add(h2p.clone());
    until(|| phone.memory.0.lock().unwrap().contains_key(&h2p.stamp.id));

    for (idx, handle) in attackers.into_iter().enumerate() {
        let elapsed = handle.join().unwrap();
        assert!(
            (Duration::from_millis(4700)..=Duration::from_millis(6300)).contains(&elapsed),
            "attacker {idx} disconnected at {elapsed:?}, expected ~5s..6s deadline"
        );
    }
}

#[test]
fn idle_registered_and_bridged_devices_have_zero_busy_wait_and_zero_redundant_broadcasts() {
    let server = RelayServer::start("127.0.0.1:0".parse().unwrap(), TOKEN.into()).unwrap();
    let url = format!("ws://{}/v1/clipboard", server.address());
    let host = Device::new(&url, TOKEN);
    let phone = Device::new(&url, TOKEN);
    until(|| {
        phone
            .service()
            .relay_peers()
            .contains(&host.service().device_id())
    });
    let code = host.service().begin_pairing().unwrap();
    assert!(
        phone
            .service()
            .join_target(&format!("relay:{}", host.service().device_id()), code)
    );
    phone.wait(|ev| matches!(ev, SyncEvent::Paired { .. }));
    host.wait(|ev| matches!(ev, SyncEvent::Paired { .. }));

    until(|| {
        host.service()
            .peer_states()
            .first()
            .is_some_and(|st| st.persistent)
            && phone
                .service()
                .peer_states()
                .first()
                .is_some_and(|st| st.persistent)
            && server.recorder.bridge_slots.load(Ordering::Acquire) >= 1
    });

    assert_eq!(server.recorder.online_count(), 2);
    assert!(server.recorder.bridge_slots.load(Ordering::Acquire) >= 1);
    let reg_before = server.recorder.register_wakes.load(Ordering::Acquire);
    let bridge_before = server.recorder.bridge_wakes.load(Ordering::Acquire);
    let peers_before = server.recorder.peer_broadcasts.load(Ordering::Acquire);

    let (_hold_tx, quiet_window) = mpsc::channel::<()>();
    let _ = quiet_window.recv_timeout(Duration::from_millis(1050));

    let reg_wakes = server
        .recorder
        .register_wakes
        .load(Ordering::Acquire)
        .saturating_sub(reg_before);
    let bridge_wakes = server
        .recorder
        .bridge_wakes
        .load(Ordering::Acquire)
        .saturating_sub(bridge_before);
    let peer_broadcasts = server
        .recorder
        .peer_broadcasts
        .load(Ordering::Acquire)
        .saturating_sub(peers_before);

    assert_eq!(server.recorder.online_count(), 2);
    assert!(server.recorder.bridge_slots.load(Ordering::Acquire) >= 1);
    assert!(
        reg_wakes <= 2,
        "register reactor woke {reg_wakes} times during 1s idle"
    );
    assert!(
        bridge_wakes <= 2,
        "bridge reactor woke {bridge_wakes} times during 1s idle"
    );
    assert_eq!(
        peer_broadcasts, 0,
        "expected 0 redundant peers broadcasts during 1s idle, got {peer_broadcasts}"
    );
}

#[test]
fn replaced_same_device_id_disconnects_old_connection_within_500ms() {
    let server = RelayServer::start("127.0.0.1:0".parse().unwrap(), TOKEN.into()).unwrap();
    let config = RelayConfig {
        enabled: true,
        url: format!("ws://{}/v1/clipboard", server.address()),
        token: TOKEN.into(),
    };
    let id = Identity::generate().unwrap().device_id();

    let mut old_ws = socket::open(&config, &format!("register/{id}")).unwrap();
    old_ws
        .get_ref()
        .tcp()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let first = old_ws.read().unwrap();
    assert!(matches!(first, Message::Text(ref t) if t.contains("\"peers\"")));

    let replaced_at = Instant::now();
    let mut new_ws = socket::open(&config, &format!("register/{id}")).unwrap();
    new_ws
        .get_ref()
        .tcp()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let new_first = new_ws.read().unwrap();
    assert!(matches!(new_first, Message::Text(ref t) if t.contains("\"peers\"")));

    let outcome = old_ws.read();
    let elapsed = replaced_at.elapsed();
    assert!(
        matches!(
            outcome,
            Ok(Message::Close(_))
                | Err(tungstenite::Error::ConnectionClosed)
                | Err(tungstenite::Error::Io(_))
        ),
        "unexpected old socket outcome: {outcome:?}"
    );
    assert!(
        elapsed < Duration::from_millis(500),
        "old replaced socket took {elapsed:?} to close, expected < 500ms"
    );

    new_ws.send(Message::Ping(Vec::new().into())).unwrap();
    assert!(matches!(new_ws.read().unwrap(), Message::Pong(_)));
    assert_eq!(server.recorder.online_count(), 1);
}

#[test]
fn write_buffer_full_backpressure_delivers_large_frame_sequence_losslessly() {
    let server = RelayServer::start("127.0.0.1:0".parse().unwrap(), TOKEN.into()).unwrap();
    let BridgedSockets {
        _reg_a,
        _reg_b,
        mut caller,
        mut callee,
    } = open_bridged_pair(&server);

    let _ = socket2::SockRef::from(callee.get_ref().tcp()).set_recv_buffer_size(16 * 1024);
    caller
        .get_ref()
        .tcp()
        .set_write_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    callee
        .get_ref()
        .tcp()
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();

    const FRAME_COUNT: usize = 96;
    const PAYLOAD_LEN: usize = MAX_FRAME - 64;
    let frame_for = |seq: usize| -> Vec<u8> {
        let mut buf = vec![0u8; PAYLOAD_LEN];
        buf[..8].copy_from_slice(&(seq as u64).to_be_bytes());
        for (i, byte) in buf[8..].iter_mut().enumerate() {
            *byte = ((seq.wrapping_mul(131).wrapping_add(i * 17)) & 0xff) as u8;
        }
        buf
    };

    let (started_tx, started_rx) = mpsc::channel();
    let writer = std::thread::spawn(move || {
        let _ = started_tx.send(());
        for seq in 0..FRAME_COUNT {
            caller.send(Message::Binary(frame_for(seq).into())).unwrap();
        }
        let _ = caller.close(None);
    });

    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let (_bp_tx, bp_wait) = mpsc::channel::<()>();
    let bp_deadline = Instant::now() + Duration::from_secs(3);
    while server.recorder.backpressure_hits.load(Ordering::Acquire) == 0
        && Instant::now() < bp_deadline
    {
        let _ = bp_wait.recv_timeout(Duration::from_millis(5));
    }
    assert!(
        server.recorder.backpressure_hits.load(Ordering::Acquire) > 0,
        "test must genuinely trigger bridge write backpressure"
    );

    let mut received = 0usize;
    while received < FRAME_COUNT {
        match callee.read().unwrap() {
            Message::Binary(bytes) => {
                let expected = frame_for(received);
                assert_eq!(bytes.len(), expected.len(), "frame {received} length");
                assert_eq!(bytes.as_ref(), expected.as_slice(), "frame {received} data");
                received += 1;
            }
            Message::Ping(_) => callee.flush().unwrap(),
            Message::Pong(_) => {}
            other => panic!("unexpected frame at {received}: {other:?}"),
        }
    }
    assert_eq!(received, FRAME_COUNT);
    writer.join().unwrap();
    assert!(matches!(
        callee.read(),
        Ok(Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed)
    ));
}

#[test]
fn single_burst_forty_small_frames_exceeding_batch_limit_delivered_within_one_second() {
    let server = RelayServer::start("127.0.0.1:0".parse().unwrap(), TOKEN.into()).unwrap();
    let BridgedSockets {
        _reg_a,
        _reg_b,
        mut caller,
        mut callee,
    } = open_bridged_pair(&server);

    callee
        .get_ref()
        .tcp()
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();

    const BURST_FRAMES: usize = 40;
    let started = Instant::now();
    // 先将全部 40 个小帧（超过 PUMP_BATCH_LIMIT=32）积攒于发送缓冲，再单次 flush 突发灌入内核缓冲。
    for seq in 0..BURST_FRAMES {
        let mut payload = vec![0u8; 32];
        payload[..8].copy_from_slice(&(seq as u64).to_be_bytes());
        caller.write(Message::Binary(payload.into())).unwrap();
    }
    caller.flush().unwrap();

    let mut received = 0usize;
    while received < BURST_FRAMES {
        match callee.read().unwrap() {
            Message::Binary(bytes) => {
                assert_eq!(bytes.len(), 32);
                let seq = u64::from_be_bytes(bytes[..8].try_into().unwrap()) as usize;
                assert_eq!(seq, received, "out-of-order burst frame");
                received += 1;
            }
            Message::Ping(_) => callee.flush().unwrap(),
            Message::Pong(_) => {}
            other => panic!("unexpected message while receiving burst: {other:?}"),
        }
    }
    assert_eq!(received, BURST_FRAMES);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "40-frame burst took {:?}, expected < 1s without in_buffer stall",
        started.elapsed()
    );
}

#[test]
fn one_side_close_while_peer_streams_and_buffers_closes_cleanly_without_cpu_spin() {
    let server = RelayServer::start("127.0.0.1:0".parse().unwrap(), TOKEN.into()).unwrap();
    let BridgedSockets {
        _reg_a,
        _reg_b,
        mut caller,
        mut callee,
    } = open_bridged_pair(&server);

    // 对端先压入滞留数据并在后台持续发送，同时本侧发起 Close，验证不触发 Poller 100% CPU 空转。
    for idx in 0..16u8 {
        callee
            .write(Message::Binary(vec![idx; 1024].into()))
            .unwrap();
    }
    callee.flush().unwrap();

    let peer_sender = std::thread::spawn(move || {
        let _ = callee
            .get_ref()
            .tcp()
            .set_write_timeout(Some(Duration::from_secs(2)));
        for idx in 0..16u8 {
            if callee
                .send(Message::Binary(vec![idx; 2048].into()))
                .is_err()
            {
                break;
            }
        }
        callee
    });

    let wakes_before = server.recorder.bridge_wakes.load(Ordering::Acquire);
    let close_started = Instant::now();
    let _ = caller.close(None);
    let _ = caller.flush();

    let mut callee = peer_sender.join().unwrap();
    let _ = callee
        .get_ref()
        .tcp()
        .set_read_timeout(Some(Duration::from_millis(500)));
    while let Ok(msg) = callee.read() {
        if matches!(msg, Message::Close(_)) {
            break;
        }
    }
    drop((caller, callee));

    until(|| server.recorder.bridge_slots.load(Ordering::Acquire) == 0);
    let close_elapsed = close_started.elapsed();
    let wakes_after_teardown = server.recorder.bridge_wakes.load(Ordering::Acquire);
    let (_hold_tx, settle_rx) = mpsc::channel::<()>();
    let _ = settle_rx.recv_timeout(Duration::from_millis(200));

    let wakes_total = server
        .recorder
        .bridge_wakes
        .load(Ordering::Acquire)
        .saturating_sub(wakes_before);
    let wakes_post_close = server
        .recorder
        .bridge_wakes
        .load(Ordering::Acquire)
        .saturating_sub(wakes_after_teardown);
    assert!(
        close_elapsed < Duration::from_secs(2),
        "session took {close_elapsed:?} to tear down cleanly"
    );
    assert!(
        wakes_total < 40 && wakes_post_close <= 2,
        "bridge reactor spun (total={wakes_total}, post_close={wakes_post_close}) on one-sided close"
    );
}
