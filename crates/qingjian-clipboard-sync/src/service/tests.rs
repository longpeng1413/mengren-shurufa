mod file_failures;
mod session;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::{PeerStatus, SyncEvent, SyncOptions, SyncService};
use crate::error::SyncError;
use crate::record::{Record, Stamp};
use crate::sync::Replica;
use qingjian_learning::{Phrase, SyncedPhrases};

type Items = Arc<Mutex<BTreeMap<String, Record>>>;

struct Memory(Items);

impl Replica for Memory {
    fn stamps(&self) -> Result<Vec<Stamp>, SyncError> {
        let items = self.0.lock().unwrap();
        Ok(items.values().map(|record| record.stamp.clone()).collect())
    }

    fn record(&self, id: &str) -> Result<Option<Record>, SyncError> {
        Ok(self.0.lock().unwrap().get(id).cloned())
    }

    fn apply(&mut self, record: Record) -> Result<(), SyncError> {
        self.0
            .lock()
            .unwrap()
            .insert(record.stamp.id.clone(), record);
        Ok(())
    }
}

struct Device {
    service: SyncService,

    items: Items,

    events: Receiver<SyncEvent>,

    directory: PathBuf,
}

fn device(tag: &str, name: &str) -> Device {
    let directory =
        std::env::temp_dir().join(format!("qj-sync-svc-{tag}-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    let items = Items::default();
    let (sender, events) = channel();
    let service = SyncService::start(
        SyncOptions {
            directory: directory.clone(),
            name: name.to_owned(),
            model: String::new(),
            // 协议测试固定回环地址，避免真实 mDNS 把它换成本机虚拟网卡地址。
            own_discovery: false,
            relay: Default::default(),
        },
        Box::new(Memory(items.clone())),
        sender,
    )
    .unwrap();
    Device {
        service,
        items,
        events,
        directory,
    }
}

#[track_caller]
fn wait_for(device: &Device, wanted: impl Fn(&SyncEvent) -> bool) -> SyncEvent {
    loop {
        let event = device
            .events
            .recv_timeout(Duration::from_secs(15))
            .expect("event in time");
        if wanted(&event) {
            return event;
        }
    }
}

fn address(device: &Device) -> std::net::SocketAddr {
    ([127, 0, 0, 1], device.service.port()).into()
}

fn add(device: &Device, record: Record) {
    device
        .items
        .lock()
        .unwrap()
        .insert(record.stamp.id.clone(), record);
    device.service.notify_changed();
}

// 使用真实 TCP 与回环地址，发现机制不参与协议测试。
#[test]
fn pair_push_and_refuse_after_unpair() {
    let host = device("flow", "电脑");
    let phone = device("flow", "手机");

    // 输错一次，码就作废
    let code = host.service.begin_pairing().unwrap();
    let wrong = if code == "000000" { "111111" } else { "000000" };
    phone.service.join_pairing(address(&host), wrong.to_owned());
    wait_for(&phone, |event| *event == SyncEvent::PairFailed);
    wait_for(&host, |event| *event == SyncEvent::PairFailed);
    assert!(host.service.peers().is_empty());
    assert!(phone.service.peers().is_empty());
    phone.service.join_pairing(address(&host), code);
    wait_for(&phone, |event| *event == SyncEvent::PairFailed);

    let code = host.service.begin_pairing().unwrap();
    phone.service.join_pairing(address(&host), code);
    let paired = wait_for(&phone, |event| matches!(event, SyncEvent::Paired { .. }));
    assert_eq!(
        paired,
        SyncEvent::Paired {
            name: "电脑".to_owned()
        }
    );
    wait_for(&host, |event| matches!(event, SyncEvent::Paired { .. }));
    assert_eq!(host.service.peers()[0].name, "手机");

    // 配对完马上算已连接，不等 mDNS
    assert_eq!(phone.service.peer_states()[0].status, PeerStatus::Connected);
    assert_eq!(host.service.peer_states()[0].status, PeerStatus::Connected);

    // 不配对也能问到对方是谁
    let info = super::scan::probe(address(&host)).unwrap();
    assert_eq!(info.name, "电脑");
    assert_eq!(info.id, host.service.device_id());

    // 手机复制的传到电脑，电脑亮灯用的事件齐全
    let record = Record::text("from phone".to_owned(), 100);
    add(&phone, record.clone());
    wait_for(
        &host,
        |event| matches!(event, SyncEvent::ReceiveStarted { peer } if peer == "手机"),
    );
    let finished = wait_for(&host, |event| {
        matches!(event, SyncEvent::ReceiveFinished { .. })
    });
    let SyncEvent::ReceiveFinished { newest, .. } = finished else {
        unreachable!();
    };
    assert_eq!(newest.unwrap().id, record.stamp.id);
    assert!(host.items.lock().unwrap().contains_key(&record.stamp.id));

    // 电脑解除配对后，手机再推过不去
    // 先等排队的那几轮跑完：已经握完手的一轮不会被解除配对打断
    std::thread::sleep(Duration::from_millis(800));
    let phone_id = phone.service.device_id();
    // 只看解除之后的事件：前面几轮在机器忙时也可能有一次发送失败，与解除配对无关
    while phone.events.try_recv().is_ok() {}
    host.service.unpair(&phone_id).unwrap();
    add(&phone, Record::text("after unpair".to_owned(), 200));
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(host.items.lock().unwrap().len(), 1);

    // 手机被拒时知道是对方取消了配对：自己也删掉电脑，不当成发送失败亮红灯
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while !phone.service.peers().is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(phone.service.peers().is_empty());
    assert!(
        phone
            .events
            .try_iter()
            .all(|event| !matches!(event, SyncEvent::SendFailed { .. }))
    );

    let directories = [host.directory.clone(), phone.directory.clone()];
    drop((host, phone));
    for directory in directories {
        let _ = std::fs::remove_dir_all(directory);
    }
}

fn pair_two(a: &Device, b: &Device) {
    let code = a.service.begin_pairing().unwrap();
    b.service.join_pairing(address(a), code);
    wait_for(b, |e| matches!(e, SyncEvent::Paired { .. }));
    wait_for(a, |e| matches!(e, SyncEvent::Paired { .. }));
}

#[test]
fn persistent_push_text_and_image_low_latency() {
    let host = device("persist-push", "电脑");
    let phone = device("persist-push", "手机");
    pair_two(&host, &phone);

    // 预热长连接建连
    let warmup = Record::text("warmup".to_owned(), 100);
    add(&phone, warmup.clone());
    wait_for(
        &host,
        |e| matches!(e, SyncEvent::ReceiveFinished { newest: Some(n), .. } if n.id == warmup.stamp.id),
    );

    // 连续推送 3 条文字 + 1 条图片，均应在常驻长连接上亚秒级到达
    for i in 1..=3 {
        let t0 = std::time::Instant::now();
        let rec = Record::text(format!("fast-text-{i}"), 200 + i * 10);
        add(&phone, rec.clone());
        wait_for(
            &host,
            |e| matches!(e, SyncEvent::ReceiveFinished { newest: Some(n), .. } if n.id == rec.stamp.id),
        );
        assert!(
            t0.elapsed() < Duration::from_millis(800),
            "text push #{i} took {:?}",
            t0.elapsed()
        );
    }

    let img_rec = Record::image(vec![0x89, 0x50, 0x4E, 0x47, 1, 2, 3, 4], "png".into(), 300);
    let t_img = std::time::Instant::now();
    add(&phone, img_rec.clone());
    wait_for(
        &host,
        |e| matches!(e, SyncEvent::ReceiveFinished { newest: Some(n), .. } if n.id == img_rec.stamp.id),
    );
    assert!(
        t_img.elapsed() < Duration::from_millis(800),
        "image push took {:?}",
        t_img.elapsed()
    );

    let dirs = [host.directory.clone(), phone.directory.clone()];
    drop((host, phone));
    for d in dirs {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn persistent_private_single_rtt_and_latest_wins() {
    let host = device("persist-priv", "电脑");
    let phone = device("persist-priv", "手机");
    host.service.set_private_receiver(true);
    pair_two(&host, &phone);

    let warmup = Record::text("priv-warmup".to_owned(), 100);
    add(&phone, warmup.clone());
    wait_for(
        &host,
        |e| matches!(e, SyncEvent::ReceiveFinished { newest: Some(n), .. } if n.id == warmup.stamp.id),
    );

    // 连续快速发送两段密码，不会被旧版 private_sending 标志位静默丢弃
    assert!(
        phone
            .service
            .send_private(crate::private::Secret::new("first-pw".into()).unwrap())
    );
    assert!(
        phone
            .service
            .send_private(crate::private::Secret::new("latest-pw".into()).unwrap())
    );
    wait_for(&phone, |e| matches!(e, SyncEvent::PrivateSent { count: 1 }));
    let (_, secret) = host.service.private_vault().peek().expect("secret arrived");
    assert_eq!(secret.as_str(), "latest-pw");

    let dirs = [host.directory.clone(), phone.directory.clone()];
    drop((host, phone));
    for d in dirs {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn offline_and_self_ip_peers_do_not_block_online_peer() {
    let host = device("isolation", "电脑");
    let phone = device("isolation", "手机");
    let ghost = device("isolation", "离线笔记本");
    let self_clone = device("isolation", "自撞旧端");

    pair_two(&phone, &host);
    pair_two(&phone, &ghost);
    pair_two(&phone, &self_clone);

    let ghost_id = ghost.service.device_id();
    let self_id = self_clone.service.device_id();
    // 立即下线 ghost，并把 self_clone 的地址伪造成 phone 自己的监听端口
    let ghost_dir = ghost.directory.clone();
    let self_dir = self_clone.directory.clone();
    drop((ghost, self_clone));
    let _ = std::fs::remove_dir_all(ghost_dir);
    let _ = std::fs::remove_dir_all(self_dir);

    phone.service.report(crate::discovery::Found::Seen {
        device_id: ghost_id,
        name: "离线笔记本".into(),
        model: String::new(),
        address: "192.0.2.123:53319".parse().unwrap(),
    });
    phone.service.report(crate::discovery::Found::Seen {
        device_id: self_id,
        name: "自撞旧端".into(),
        model: String::new(),
        address: address(&phone),
    });

    let t0 = std::time::Instant::now();
    let rec = Record::text("not-blocked".to_owned(), 500);
    add(&phone, rec.clone());
    wait_for(
        &host,
        |e| matches!(e, SyncEvent::ReceiveFinished { newest: Some(n), .. } if n.id == rec.stamp.id),
    );
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "online peer blocked by offline/self peer: {:?}",
        t0.elapsed()
    );

    let dirs = [host.directory.clone(), phone.directory.clone()];
    drop((host, phone));
    for d in dirs {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn peer_states_report_persistent_channel_and_rtt() {
    let host = device("metrics", "电脑");
    let phone = device("metrics", "手机");
    pair_two(&host, &phone);

    let rec = Record::text("metrics-probe".to_owned(), 100);
    add(&phone, rec.clone());
    wait_for(
        &host,
        |e| matches!(e, SyncEvent::ReceiveFinished { newest: Some(n), .. } if n.id == rec.stamp.id),
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    let states = loop {
        let s = phone.service.peer_states();
        if s.len() == 1
            && s[0].status == PeerStatus::Connected
            && s[0].persistent
            && s[0].rtt_ms.is_some()
        {
            break s;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "metrics not ready: {s:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!states[0].via_relay);

    // 模拟对端入站重连触发 record_metrics(..., None, true) 不应擦除已测出的延迟毫秒数
    let peer_id = states[0].peer.device_id.clone();
    phone.service.shared.record_metrics(&peer_id, None, true);
    let after = phone.service.peer_states();
    assert_eq!(after[0].rtt_ms, states[0].rtt_ms);
    assert!(after[0].persistent);

    phone.service.shared.sessions.stop_all();
    phone.service.shared.record_link(&peer_id, false);
    let broken = phone.service.peer_states();
    assert!(!broken[0].persistent);
    assert!(broken[0].rtt_ms.is_none());

    phone.service.reconnect_all();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let restored = phone.service.peer_states();
        if restored[0].status == PeerStatus::Connected
            && restored[0].persistent
            && restored[0].rtt_ms.is_some()
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "reconnect did not restore persistent session: {restored:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!phone.service.peer_states()[0].via_relay);
    let after = Record::text("after-reconnect".to_owned(), 400);
    add(&phone, after.clone());
    wait_for(
        &host,
        |e| matches!(e, SyncEvent::ReceiveFinished { newest: Some(n), .. } if n.id == after.stamp.id),
    );

    let dirs = [host.directory.clone(), phone.directory.clone()];
    drop((host, phone));
    for d in dirs {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn legacy_peer_without_persistent_mode_falls_back_to_sync() {
    use std::net::TcpListener;

    let phone = device("legacy-fb", "手机");
    let legacy_dir = std::env::temp_dir().join(format!("qj-legacy-id-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&legacy_dir);
    let legacy_id =
        crate::identity::Identity::load_or_create(&legacy_dir.join("identity.key")).unwrap();
    let legacy_listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let legacy_addr = legacy_listener.local_addr().unwrap();

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let legacy_items = Items::default();
    let legacy_items_clone = legacy_items.clone();
    let code = "246810".to_owned();
    let code_clone = code.clone();

    let server = std::thread::spawn(move || {
        let mut replica = Memory(legacy_items_clone.clone());
        let mut sync_rounds = 0;
        for stream in legacy_listener.incoming().flatten() {
            let _ = stream.set_nodelay(true);
            let mut stream = stream;
            let Ok(opening) = crate::channel::read_opening(&mut stream) else {
                continue;
            };
            match opening {
                crate::channel::Opening::Pair => {
                    let mut ch =
                        crate::channel::pair_host(stream, &legacy_id, &code_clone).unwrap();
                    let _ = super::hello::PairHello::decode(&ch.receive().unwrap()).unwrap();
                    let own = super::hello::PairHello {
                        name: "旧版电脑".into(),
                        port: legacy_addr.port(),
                    };
                    ch.send(&own.encode().unwrap()).unwrap();
                    let _ = ch.receive();
                }
                crate::channel::Opening::Persistent => {
                    // 模拟旧端不认识 Opening::Persistent，直接断开
                    drop(stream);
                }
                crate::channel::Opening::Sync => {
                    let mut ch = crate::channel::accept(stream, &legacy_id, |_| true).unwrap();
                    let _ = crate::sync::run_responder(&mut ch, &mut replica, &mut |_| {});
                    sync_rounds += 1;
                    if sync_rounds >= 1 && !legacy_items_clone.lock().unwrap().is_empty() {
                        let _ = done_tx.send(());
                        break;
                    }
                }
                _ => {
                    drop(stream);
                }
            }
        }
    });

    phone.service.join_pairing(legacy_addr, code);
    wait_for(&phone, |e| matches!(e, SyncEvent::Paired { .. }));
    let rec = Record::text("legacy-ok".to_owned(), 999);
    add(&phone, rec.clone());
    done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("legacy sync fallback delivered record");
    assert!(legacy_items.lock().unwrap().contains_key(&rec.stamp.id));

    let pdir = phone.directory.clone();
    drop(phone);
    let _ = std::net::TcpStream::connect(legacy_addr);
    let _ = server.join();
    let _ = std::fs::remove_dir_all(pdir);
    let _ = std::fs::remove_dir_all(legacy_dir);
}

#[test]
fn poke_pulls_older_timestamp_item_onto_clipboard() {
    let host = device("clock-skew", "电脑");
    let phone = device("clock-skew", "手机");
    pair_two(&host, &phone);

    // 模拟电脑本地已有较新时间戳(2000)的记录，随后手机写入时间戳较旧(1000)的新记录并触发 poke
    let host_rec = Record::text("host-newer".to_owned(), 2000);
    add(&host, host_rec.clone());
    wait_for(
        &phone,
        |e| matches!(e, SyncEvent::ReceiveFinished { newest: Some(n), .. } if n.id == host_rec.stamp.id),
    );

    let phone_rec = Record::text("phone-older-clock".to_owned(), 1000);
    {
        let mut r = phone.service.shared.replica.clone();
        r.apply(phone_rec.clone()).unwrap();
    }
    host.service.poke();
    wait_for(
        &host,
        |e| matches!(e, SyncEvent::ReceiveFinished { newest: Some(n), .. } if n.id == phone_rec.stamp.id),
    );

    let dirs = [host.directory.clone(), phone.directory.clone()];
    drop((host, phone));
    for d in dirs {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn persistent_voice_text_delivers_without_touching_history() {
    let host = device("voice-cast", "台式机");
    let phone = device("voice-cast", "笔记本");
    pair_two(&host, &phone);

    // 等待长连接握手（含 supports_pull 探测）稳定
    let warmup = Record::text("warmup".to_owned(), 100);
    add(&phone, warmup.clone());
    wait_for(
        &host,
        |e| matches!(e, SyncEvent::ReceiveFinished { newest: Some(n), .. } if n.id == warmup.stamp.id),
    );

    let delivered = phone
        .service
        .send_voice_text("币安和OKX的BTC合约".to_owned());
    assert_eq!(delivered, 1);
    wait_for(
        &host,
        |e| matches!(e, SyncEvent::VoiceTextReceived { text, .. } if text == "币安和OKX的BTC合约"),
    );
    assert_eq!(host.service.shared.replica.stamps().unwrap().len(), 1);

    let dirs = [host.directory.clone(), phone.directory.clone()];
    drop((host, phone));
    for d in dirs {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn persistent_v2_phrases_propagate_add_and_delete_tombstone() {
    let host = device("phrases-v2", "电脑");
    let phone = device("phrases-v2", "手机");
    let phrase = Phrase {
        text: "V2 短语".into(),
        group: "工作".into(),
        code: "vv".into(),
        weight: 42,
        enabled: true,
    };
    let host_source = Arc::new(Mutex::new(vec![phrase.clone()]));
    let phone_source = Arc::new(Mutex::new(Vec::new()));
    {
        let source = host_source.clone();
        host.service.set_phrase_source(
            &host.directory,
            Box::new(move || Ok(source.lock().unwrap().clone())),
        );
    }
    {
        let source = phone_source.clone();
        phone.service.set_phrase_source(
            &phone.directory,
            Box::new(move || Ok(source.lock().unwrap().clone())),
        );
    }
    pair_two(&host, &phone);
    wait_for(&phone, |event| {
        matches!(event, SyncEvent::PhrasesReceived { .. })
    });
    let received = SyncedPhrases::new(&phone.directory).merged(&[]).unwrap();
    assert!(received.iter().any(|item| item.text == phrase.text));

    SyncedPhrases::new(&host.directory)
        .hide(std::slice::from_ref(&phrase), &[])
        .unwrap();
    host_source.lock().unwrap().clear();
    host.service.notify_phrases_changed();
    wait_for(&phone, |event| {
        matches!(event, SyncEvent::PhrasesReceived { .. })
    });
    assert!(
        SyncedPhrases::new(&phone.directory)
            .merged(&[])
            .unwrap()
            .iter()
            .all(|item| item.text != phrase.text)
    );

    let dirs = [host.directory.clone(), phone.directory.clone()];
    drop((host, phone));
    for dir in dirs {
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn broadcast_voice_text_wakes_backoff_and_delivers_without_touching_clipboard_history() {
    use super::lock;
    use super::state::Nearby;

    let laptop = device("voice-backoff", "笔记本");
    let desktop = device("voice-backoff", "台式机");
    pair_two(&laptop, &desktop);

    let desktop_addr = address(&desktop);
    let desktop_id = desktop.service.device_id();

    // 占一个刚释放的死端口，将台式机地址改成不可达，并触发重连迫使会话断线进入退避等待
    let dead_port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    lock(&laptop.service.shared.nearby).insert(
        desktop_id.clone(),
        Nearby {
            device_id: desktop_id.clone(),
            name: "台式机".into(),
            model: String::new(),
            address: dead_port,
        },
    );
    // 先把已建立的长连接主动关闭并进入退避：让一次重连撞上死端口进入 BACKOFF_MS 等待
    laptop.service.shared.sessions.reset_all();
    laptop
        .service
        .shared
        .sessions
        .sync_peers(&laptop.service.shared);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while laptop.service.peer_states()[0].status == PeerStatus::Connected
        && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(20));
    }

    // 悄悄恢复内存地址表（不调用 reconnect_all），此时会话线程正睡在 BACKOFF_MS 退避窗口中
    lock(&laptop.service.shared.nearby).insert(
        desktop_id.clone(),
        Nearby {
            device_id: desktop_id,
            name: "台式机".into(),
            model: String::new(),
            address: desktop_addr,
        },
    );

    // 直接发送远程语音：不得在退避分支 reply.send(false) 丢弃，必须当场建连送达！
    let delivered = laptop
        .service
        .send_voice_text("远程语音破退避直达".to_owned());
    assert_eq!(delivered, 1, "voice text must wake backoff and deliver");

    let event = wait_for(&desktop, |e| {
        matches!(e, SyncEvent::VoiceTextReceived { .. })
    });
    assert_eq!(
        event,
        SyncEvent::VoiceTextReceived {
            peer: "笔记本".to_owned(),
            text: "远程语音破退避直达".to_owned(),
        }
    );
    assert!(laptop.items.lock().unwrap().is_empty());
    assert!(desktop.items.lock().unwrap().is_empty());

    let dirs = [laptop.directory.clone(), desktop.directory.clone()];
    drop((laptop, desktop));
    for dir in dirs {
        let _ = std::fs::remove_dir_all(dir);
    }
}
