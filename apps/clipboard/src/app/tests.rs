//! 剪贴板面板状态刷新、菜单锚点与后台缓存降级单元测试。

use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc;

use bamboo_slip::{App, Waker};
use qingjian_clipboard::{
    Capture, ClipFilter, ClipFormat, ClipKind, ClipStore, ClipboardError, FORMAT_HTML,
};

use super::cache;
use super::menu;
use super::{ClipboardApp, OpenedMenu};
use crate::system;

fn app_with_memory_store() -> ClipboardApp {
    let path = Path::new(":memory:");
    let store = ClipStore::open(path, 100).unwrap();
    ClipboardApp::new(
        store,
        path,
        system::Watch {
            path: None,
            settings: Default::default(),
            managed: false,
        },
        None,
        None,
        false,
    )
}

fn app_with_file_store(path: &Path) -> ClipboardApp {
    let store = ClipStore::open(path, 100).unwrap();
    ClipboardApp::new(
        store,
        path,
        system::Watch {
            path: None,
            settings: Default::default(),
            managed: false,
        },
        None,
        None,
        false,
    )
}

#[test]
fn delete_from_open_menu_after_refresh_keeps_the_target_and_neighbor() {
    let mut app = app_with_memory_store();
    for (time, text) in [(1, "older"), (2, "target"), (3, "other")] {
        app.store
            .add(&Capture::text(text.into(), String::new(), vec![]), time)
            .unwrap();
    }
    app.reload();
    app.selected = 1;
    app.menu = Some(OpenedMenu {
        index: 1,
        id: app.items[1].id.clone(),
        position: (1., 1.),
    });
    app.store
        .add(&Capture::text("incoming".into(), String::new(), vec![]), 4)
        .unwrap();
    app.reload();
    assert_eq!(app.items[app.selected].text, "target");
    app.pick_menu(menu::MENU_DELETE);
    app.reload();
    assert!(app.items.iter().all(|it| it.text != "target"));
    assert_eq!(app.items[app.selected].text, "older");
}

#[test]
fn copy_and_paste_can_resolve_the_selected_item_by_its_local_id() {
    let mut app = app_with_memory_store();
    let html = vec![ClipFormat::new(FORMAT_HTML, b"<b>rich</b>".to_vec())];
    app.store
        .add(
            &Capture::text("rich text".into(), "app.exe".into(), html),
            1,
        )
        .unwrap();
    app.reload();
    let payload = app.take_payload(0).expect("selected item resolves");
    assert_eq!(payload.kind, ClipKind::Rich);
    assert_eq!(payload.text, "rich text");
    assert!(
        payload
            .formats
            .iter()
            .any(|format| format.name == FORMAT_HTML)
    );
    app.reload();
    assert_eq!(app.items.len(), 1);
    assert!(app.take_payload(0).is_some());
    assert!(app.take_payload(1).is_none());
}

#[test]
fn stale_cache_results_are_discarded_by_generation() {
    let mut app = app_with_memory_store();
    app.store
        .add(&Capture::text("old".into(), String::new(), vec![]), 1)
        .unwrap();
    app.reload();
    assert_eq!(app.items.len(), 1);

    let (sender, cache) = cache::test_cache();
    app.cache = Some(cache);
    let (_signal_sender, signals) = mpsc::channel();
    app.signals = Some(signals);
    app.visible = true;
    app.query_generation = 5;
    let old_row: Arc<[qingjian_clipboard::ClipItem]> = app.items.clone();
    sender
        .send(cache::Result::Rows {
            query: cache::Query {
                text: String::new(),
                filter: ClipFilter::All,
                generation: 4,
            },
            rows: old_row,
            warm: Arc::default(),
        })
        .unwrap();
    assert!(!app.wake());
    assert_eq!(app.items.len(), 1);

    app.store
        .add(&Capture::text("new".into(), String::new(), vec![]), 2)
        .unwrap();
    let fresh: Arc<[qingjian_clipboard::ClipItem]> =
        app.store.search("", ClipFilter::All, 10).unwrap().into();
    assert_eq!(fresh.len(), 2);
    sender
        .send(cache::Result::Rows {
            query: cache::Query {
                text: String::new(),
                filter: ClipFilter::All,
                generation: 5,
            },
            rows: fresh.clone(),
            warm: fresh,
        })
        .unwrap();
    assert!(app.wake());
    assert_eq!(app.items.len(), 2);

    // 通道断开后主线程退回同步读，面板不会永久停在旧快照或空白。
    drop(sender);
    app.items = Arc::default();
    assert!(app.wake());
    assert_eq!(app.items.len(), 2);
    assert!(app.cache.is_none());
}

#[test]
fn synchronous_fallback_failure_keeps_existing_items() {
    let mut app = app_with_memory_store();
    app.store
        .add(&Capture::text("kept".into(), String::new(), vec![]), 1)
        .unwrap();
    app.reload();
    let before = Arc::clone(&app.items);
    assert!(!app.accept_search(Err(ClipboardError::BadConfig("test".into()))));
    assert!(Arc::ptr_eq(&app.items, &before));
    assert_eq!(app.items.len(), 1);
    assert_eq!(app.items[0].text, "kept");
}

#[test]
fn disconnected_cache_worker_waits_before_respawning() {
    let path = std::env::temp_dir().join(format!(
        "qingjian-clipboard-cache-{}-{}.sqlite",
        std::process::id(),
        super::now_millis()
    ));
    let mut app = app_with_file_store(&path);
    app.waker = Some(Waker::noop());
    let (sender, cache) = cache::test_cache();
    app.cache = Some(cache);
    let (_signal_sender, signals) = mpsc::channel();
    app.signals = Some(signals);
    drop(sender);

    assert!(app.wake());
    assert!(app.cache.is_none());
    assert!(
        app.cache_restart_at
            .is_some_and(|at| std::time::Instant::now() < at)
    );
    for _ in 0..8 {
        app.reload();
    }
    assert!(
        app.cache.is_none(),
        "cache worker respawned before its cooldown expired"
    );
    drop(app);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn reconnect_signal_debounces_burst_and_allows_after_two_seconds() {
    use std::time::{Duration, Instant};

    let mut app = app_with_memory_store();
    let (tx, rx) = mpsc::channel();
    app.signals = Some(rx);
    for _ in 0..4 {
        tx.send(system::Signal::Reconnect).unwrap();
    }
    assert!(app.wake());
    assert_eq!(app.reconnect_count, 1);

    let first_at = app.last_reconnect_at.unwrap();
    assert!(!app.try_reconnect_at(first_at + Duration::from_millis(1999)));
    assert!(app.try_reconnect_at(first_at + Duration::from_secs(2)));
    assert!(!app.try_reconnect_at(first_at + Duration::from_secs(2) + Duration::from_millis(50)));

    app.last_reconnect_at = Instant::now().checked_sub(Duration::from_secs(3));
    tx.send(system::Signal::Reconnect).unwrap();
    tx.send(system::Signal::Reconnect).unwrap();
    assert!(app.wake());
    assert_eq!(app.reconnect_count, 2);
}
