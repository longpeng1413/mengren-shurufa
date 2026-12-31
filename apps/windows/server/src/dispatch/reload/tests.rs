//! 词库文件变化在配置不变时仍应进入正在运行的引擎。

use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use qingjian_core::Engine;
use qingjian_dictionary::{Dictionary, import};
use qingjian_platform::{Config, NumpadDigit};

use super::{CONFIG_POLL_INTERVAL, mtime};
use crate::dispatch::{DataDirs, Router, RouterConfig};

fn poll(router: &mut Router) {
    router.reload.as_mut().unwrap().last_check = Instant::now() - CONFIG_POLL_INTERVAL;
    router.poll_config_reload();
}

fn modified_at(path: &Path, seconds: u64) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
}

#[test]
fn numpad_setting_reloads_and_invalid_value_preserves_previous_config() {
    let dir = std::env::temp_dir().join(format!("qingjian-numpad-reload-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "").unwrap();
    modified_at(&path, 100);
    let config = Config::load(&path).unwrap();
    let mut router = Router::new(
        Engine::new(Dictionary::default()),
        RouterConfig::from(&config),
    );
    router.watch_config(&config, path.clone(), dir.clone(), DataDirs::default());
    Config::set_value(&path, "general", "numpad_digit", "direct").unwrap();
    modified_at(&path, 200);
    poll(&mut router);
    assert_eq!(router.config.numpad_digit, NumpadDigit::Direct);
    Config::set_value(&path, "general", "numpad_digit", "invalid").unwrap();
    modified_at(&path, 300);
    poll(&mut router);
    assert_eq!(router.config.numpad_digit, NumpadDigit::Direct);
    Config::set_value(&path, "general", "numpad_digit", "select").unwrap();
    modified_at(&path, 400);
    poll(&mut router);
    assert_eq!(router.config.numpad_digit, NumpadDigit::Select);
    drop(router);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn import_replace_and_remove_without_config_changes() {
    let dir = std::env::temp_dir().join(format!("qingjian-reload-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("config.toml");
    std::fs::write(&config_path, "").unwrap();
    let config = Config::load(&config_path).unwrap();
    let original_config = std::fs::read(&config_path).unwrap();
    let mut router = Router::new(Engine::new(Dictionary::default()), RouterConfig::default());
    router.watch_config(
        &config,
        config_path.clone(),
        dir.clone(),
        DataDirs {
            user_root: Some(dir.clone()),
            user_dicts: Some(dir.join("dicts")),
            ..DataDirs::default()
        },
    );

    let source = dir.join("law.dict.yaml");
    std::fs::write(&source, "---\nname: law\n...\n合同法\the tong fa\t120\n").unwrap();
    let imported = import::import(&source, &dir.join("dicts")).unwrap();
    modified_at(&imported.path, 100);
    poll(&mut router);
    let dictionaries = router.engine.extra_dictionaries();
    assert_eq!(dictionaries.len(), 1);
    assert_eq!(
        dictionaries[0].lookup(&["he", "tong", "fa"], false)[0].text,
        "合同法"
    );

    // 只改词频，输出长度保持不变，必须靠 mtime 发现更新。
    let original_len = std::fs::metadata(&imported.path).unwrap().len();
    std::fs::write(&source, "---\nname: law\n...\n合同法\the tong fa\t121\n").unwrap();
    import::import(&source, &dir.join("dicts")).unwrap();
    modified_at(&imported.path, 200);
    assert_eq!(
        std::fs::metadata(&imported.path).unwrap().len(),
        original_len
    );
    poll(&mut router);
    assert_eq!(
        router.engine.extra_dictionaries()[0].lookup(&["he", "tong", "fa"], false)[0].frequency,
        121
    );

    // 保持旧词库映射打开，模拟运行中的 Server 收到同名替换。
    std::fs::write(
        &source,
        "---\nname: law\n...\n民法典\tmin fa dian\t100\n法律\tfa lv\t30\n",
    )
    .unwrap();
    import::import(&source, &dir.join("dicts")).unwrap();
    poll(&mut router);
    let dictionary = &router.engine.extra_dictionaries()[0];
    assert!(dictionary.lookup(&["he", "tong", "fa"], false).is_empty());
    assert_eq!(
        dictionary.lookup(&["min", "fa", "dian"], false)[0].text,
        "民法典"
    );

    // YAML 头中只有引用、没有本文件词条时，失败不能覆盖已有词库。
    std::fs::write(&source, "---\nname: law\nimport_tables:\n  - other\n...\n").unwrap();
    assert!(import::import(&source, &dir.join("dicts")).is_err());
    assert_eq!(Dictionary::from_path(&imported.path).unwrap().len(), 2);

    let removed = dir.join("dicts/removed");
    std::fs::create_dir_all(&removed).unwrap();
    std::fs::rename(&imported.path, removed.join("law.qj")).unwrap();
    poll(&mut router);
    assert!(router.engine.extra_dictionaries().is_empty());
    assert_eq!(std::fs::read(&config_path).unwrap(), original_config);
    drop(router);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn dictionary_changes_do_not_retry_broken_config() {
    let dir = std::env::temp_dir().join(format!("qingjian-reload-broken-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("config.toml");
    std::fs::write(&config_path, "[general]\npage_size = 5\n").unwrap();
    modified_at(&config_path, 100);
    let config = Config::load(&config_path).unwrap();
    let mut router = Router::new(
        Engine::new(Dictionary::default()),
        RouterConfig::from(&config),
    );
    router.watch_config(
        &config,
        config_path.clone(),
        dir.clone(),
        DataDirs {
            user_root: Some(dir.clone()),
            user_dicts: Some(dir.join("dicts")),
            ..DataDirs::default()
        },
    );

    std::fs::write(&config_path, "[broken").unwrap();
    modified_at(&config_path, 200);
    poll(&mut router);
    let source = dir.join("law.dict.yaml");
    std::fs::write(&source, "---\nname: law\n...\n合同法\the tong fa\t120\n").unwrap();
    let imported = import::import(&source, &dir.join("dicts")).unwrap();
    poll(&mut router);
    assert_eq!(router.config.page_size, 5);
    assert_eq!(router.engine.extra_dictionaries().len(), 1);

    // 保持坏配置的 mtime，以可观察的配置值确认后续轮询不会重新读它。
    std::fs::write(&config_path, "[general]\npage_size = 9\n").unwrap();
    modified_at(&config_path, 200);
    poll(&mut router);
    assert_eq!(router.config.page_size, 5);
    let removed = dir.join("dicts/removed");
    std::fs::create_dir_all(&removed).unwrap();
    std::fs::rename(&imported.path, removed.join("law.qj")).unwrap();
    poll(&mut router);
    assert_eq!(router.config.page_size, 5);
    assert!(router.engine.extra_dictionaries().is_empty());

    modified_at(&config_path, 300);
    poll(&mut router);
    assert_eq!(router.config.page_size, 9);
    drop(router);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn phrase_v2_file_updates_the_watched_snapshot() {
    let dir = std::env::temp_dir().join(format!("qingjian-reload-v2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("config.toml");
    std::fs::write(&config_path, "").unwrap();
    let config = Config::load(&config_path).unwrap();
    let mut router = Router::new(
        Engine::new(Dictionary::default()),
        RouterConfig::from(&config),
    );
    router.watch_config(
        &config,
        config_path,
        dir.clone(),
        DataDirs {
            user_root: Some(dir.clone()),
            ..DataDirs::default()
        },
    );
    let path = dir.join("phrase-sync-v2.json");
    assert_eq!(router.reload.as_ref().unwrap().phrase_mtimes[2], None);

    std::fs::write(&path, "[]").unwrap();
    modified_at(&path, 100);
    poll(&mut router);
    let first = router.reload.as_ref().unwrap().phrase_mtimes[2];
    assert_eq!(first, mtime(&path));

    std::fs::write(&path, "[]").unwrap();
    modified_at(&path, 200);
    poll(&mut router);
    let second = router.reload.as_ref().unwrap().phrase_mtimes[2];
    assert_eq!(second, mtime(&path));
    assert_ne!(first, second);
    drop(router);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn voice_learned_self_write_is_skipped_and_external_edit_reloads_without_flush() {
    use qingjian_core::VoiceLearner;

    struct SentinelLearner;
    impl VoiceLearner for SentinelLearner {
        fn record_correction(&mut self, _: &str, _: &str) -> u32 {
            2
        }
        fn active_rules(&self) -> Vec<(String, String)> {
            vec![("测试甲".to_owned(), "测试乙".to_owned())]
        }
    }

    let dir = std::env::temp_dir().join(format!("qingjian-voice-reload-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("config.toml");
    std::fs::write(&config_path, "").unwrap();
    let config = Config::load(&config_path).unwrap();
    let dict = Dictionary::parse(
        "测\tce\t100\n试\tshi\t100\n甲\tjia\t100\n乙\tyi\t100\n反\tfan\t100\n攻\tgong\t100\n返\tfan\t100\n工\tgong\t100\n",
    )
    .unwrap();
    let mut engine = Engine::new(dict);
    engine.set_voice_learner(Box::new(SentinelLearner));
    let mut router = Router::new(engine, RouterConfig::from(&config));
    router.watch_config(
        &config,
        config_path,
        dir.clone(),
        DataDirs {
            user_root: Some(dir.clone()),
            ..DataDirs::default()
        },
    );

    let learned_path = qingjian_learning::voice_learned_path(&dir);
    qingjian_learning::write_atomic_async(learned_path.clone(), "反攻\t返工\t2\n".to_owned());
    qingjian_learning::flush_blocking();
    let self_mtime = mtime(&learned_path);
    assert!(self_mtime.is_some());
    assert_eq!(
        qingjian_learning::last_written_mtime(&learned_path),
        self_mtime
    );

    poll(&mut router);
    assert_eq!(
        router.reload.as_ref().unwrap().voice_learned_mtime,
        self_mtime
    );
    assert_eq!(router.engine.preview_voice("测试甲"), "测试乙");
    assert_eq!(router.engine.preview_voice("反攻"), "反攻");

    let lexicon_path = qingjian_learning::voice_lexicon_path(&dir);
    std::fs::write(&lexicon_path, "梦人 => 猛人\n").unwrap();
    modified_at(&lexicon_path, 500);
    poll(&mut router);
    assert_eq!(router.engine.preview_voice("测试甲"), "测试乙");
    assert_eq!(router.engine.preview_voice("梦人"), "猛人");

    std::fs::write(&learned_path, "反攻\t返工\t2\n").unwrap();
    modified_at(&learned_path, 900);
    poll(&mut router);
    assert_eq!(
        router.reload.as_ref().unwrap().voice_learned_mtime,
        mtime(&learned_path)
    );
    assert_eq!(router.engine.preview_voice("测试甲"), "测试甲");
    assert_eq!(router.engine.preview_voice("反攻"), "返工");

    drop(router);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn background_config_watch_detects_change_off_router_thread_and_wakes() {
    use std::sync::mpsc;

    let dir = std::env::temp_dir().join(format!(
        "qingjian-bg-reload-watch-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "").unwrap();
    modified_at(&path, 100);
    let config = Config::load(&path).unwrap();
    let mut router = Router::new(
        Engine::new(Dictionary::default()),
        RouterConfig::from(&config),
    );
    router.watch_config(&config, path.clone(), dir.clone(), DataDirs::default());

    let (wake_tx, wake_rx) = mpsc::channel();
    router.enable_background_config_watch_with_interval(
        Duration::from_millis(20),
        Box::new(move || {
            let _ = wake_tx.send(());
        }),
    );

    router.poll_config_reload();
    assert_eq!(router.config.numpad_digit, NumpadDigit::Select);
    assert!(wake_rx.try_recv().is_err());

    Config::set_value(&path, "general", "numpad_digit", "direct").unwrap();
    modified_at(&path, 200);
    wake_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("background watch wakes router on file change");
    router.poll_config_reload();
    assert_eq!(router.config.numpad_digit, NumpadDigit::Direct);

    drop(router);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn reload_side_effects_dispatch_only_on_change_and_preserve_fifo_order() {
    use std::sync::{Arc, Mutex};

    use super::watch::{SideEffect, SideEffectQueue};

    let dir = std::env::temp_dir().join(format!(
        "qingjian-reload-effects-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "").unwrap();
    modified_at(&path, 100);
    let config = Config::load(&path).unwrap();
    let mut router = Router::new(
        Engine::new(Dictionary::default()),
        RouterConfig::from(&config),
    );
    router.watch_config(&config, path.clone(), dir.clone(), DataDirs::default());

    let log = Arc::new(Mutex::new(Vec::<SideEffect>::new()));
    let log_worker = Arc::clone(&log);
    router.reload.as_mut().unwrap().side_effects =
        SideEffectQueue::with_runner(Box::new(move |effect| {
            if matches!(effect, SideEffect::DefaultIme(true)) {
                std::thread::sleep(Duration::from_millis(25));
            }
            log_worker.lock().unwrap().push(effect);
        }));

    Config::set_value(&path, "general", "numpad_digit", "direct").unwrap();
    modified_at(&path, 200);
    poll(&mut router);

    let initial_ime = config.general.default_input_method;
    let toggled_ime = !initial_ime;
    Config::set_value(&path, "general", "default_input_method", toggled_ime).unwrap();
    modified_at(&path, 300);
    poll(&mut router);

    Config::set_value(&path, "general", "default_input_method", initial_ime).unwrap();
    modified_at(&path, 400);
    poll(&mut router);

    let initial_clip = config.clipboard.enabled;
    Config::set_value(&path, "clipboard", "enabled", !initial_clip).unwrap();
    modified_at(&path, 500);
    poll(&mut router);

    drop(router);
    let recorded = log.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            SideEffect::DefaultIme(toggled_ime),
            SideEffect::DefaultIme(initial_ime),
            SideEffect::ClipboardSync(!initial_clip),
        ]
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn background_watch_retries_deferred_voice_learned_after_pending_write_finishes() {
    use std::sync::mpsc;

    let dir = std::env::temp_dir().join(format!(
        "qingjian-bg-voice-deferred-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("config.toml");
    std::fs::write(&config_path, "").unwrap();
    let config = Config::load(&config_path).unwrap();
    let dict =
        Dictionary::parse("反\tfan\t100\n攻\tgong\t100\n返\tfan\t100\n工\tgong\t100\n").unwrap();
    let mut router = Router::new(Engine::new(dict), RouterConfig::from(&config));
    router.watch_config(
        &config,
        config_path,
        dir.clone(),
        DataDirs {
            user_root: Some(dir.clone()),
            ..DataDirs::default()
        },
    );

    let (wake_tx, wake_rx) = mpsc::channel();
    router.enable_background_config_watch_with_interval(
        Duration::from_millis(20),
        Box::new(move || {
            let _ = wake_tx.send(());
        }),
    );

    let learned_path = qingjian_learning::voice_learned_path(&dir);
    std::fs::write(&learned_path, "反攻\t返工\t2\n").unwrap();
    modified_at(&learned_path, 900);
    wake_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("background watch detects voice-learned.tsv");
    let _ = router
        .reload
        .as_ref()
        .unwrap()
        .background_watch
        .as_ref()
        .unwrap()
        .take_latest();
    router.reload.as_mut().unwrap().deferred_voice_learned = true;
    assert_eq!(router.engine.preview_voice("反攻"), "反攻");

    poll(&mut router);
    assert!(!router.reload.as_ref().unwrap().deferred_voice_learned);
    assert_eq!(router.engine.preview_voice("反攻"), "返工");

    drop(router);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn apply_config_reads_synced_phrases_from_data_dirs_user_root_without_host_leak() {
    use qingjian_learning::{Phrase, SyncedPhrase};

    let dir = std::env::temp_dir().join(format!(
        "qingjian-reload-phrases-isolated-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("config.toml");
    std::fs::write(
        &config_path,
        "[[custom_phrases]]\ncode = \"zzcfg\"\ntext = \"配置本地短语\"\nposition = 1\nenabled = true\n",
    )
    .unwrap();
    modified_at(&config_path, 100);
    let config = Config::load(&config_path).unwrap();

    let mut isolated = Router::new(
        Engine::new(Dictionary::default()),
        RouterConfig::from(&config),
    );
    isolated.watch_config(
        &config,
        config_path.clone(),
        dir.clone(),
        DataDirs {
            user_root: Some(dir.clone()),
            ..DataDirs::default()
        },
    );
    let synced = vec![SyncedPhrase::live(
        &Phrase {
            text: "隔离目录同步短语".to_owned(),
            group: String::new(),
            code: "zziso".to_owned(),
            weight: 1,
            enabled: true,
        },
        1_700_000_000_000,
    )];
    let v2_path = dir.join("phrase-sync-v2.json");
    std::fs::write(&v2_path, serde_json::to_string(&synced).unwrap()).unwrap();
    modified_at(&v2_path, 200);
    poll(&mut isolated);

    isolated.engine.set_input("zziso");
    let query = isolated.engine.query().unwrap();
    assert!(
        query
            .candidates
            .items
            .iter()
            .any(|item| item.text == "隔离目录同步短语"),
        "expected synced phrase from DataDirs.user_root, got {:?}",
        query.candidates.items
    );
    assert!(
        isolated
            .configured_phrases()
            .iter()
            .any(|phrase| phrase.code == "zziso" && phrase.text == "隔离目录同步短语")
    );

    let mut no_user_root = Router::new(
        Engine::new(Dictionary::default()),
        RouterConfig::from(&config),
    );
    no_user_root.watch_config(
        &config,
        config_path.clone(),
        dir.clone(),
        DataDirs::default(),
    );
    modified_at(&config_path, 300);
    poll(&mut no_user_root);

    let configured = no_user_root.configured_phrases();
    assert_eq!(configured.len(), 1);
    assert_eq!(configured[0].code, "zzcfg");
    assert_eq!(configured[0].text, "配置本地短语");
    no_user_root.engine.set_input("zzcfg");
    let cfg_query = no_user_root.engine.query().unwrap();
    assert!(
        cfg_query
            .candidates
            .items
            .iter()
            .any(|item| item.text == "配置本地短语")
    );
    if let Some(host_dir) = qingjian_platform::dirs::user_dir() {
        for host_phrase in qingjian_learning::merged_custom_phrases(&host_dir, &[]) {
            if host_phrase.code.is_empty() || host_phrase.code == "zzcfg" {
                continue;
            }
            no_user_root.engine.set_input(&host_phrase.code);
            let leak_query = no_user_root.engine.query().unwrap();
            assert!(
                !leak_query
                    .candidates
                    .items
                    .iter()
                    .any(|item| item.text == host_phrase.text),
                "host phrase leaked into isolated router without user_root: code={}",
                host_phrase.code
            );
            break;
        }
    }

    drop(isolated);
    drop(no_user_root);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn voice_reload_and_remote_status_respect_isolated_data_dirs_user_root() {
    use qingjian_platform::protocol::ServerMessage;

    let dir = std::env::temp_dir().join(format!(
        "qingjian-reload-voice-isolated-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("config.toml");
    std::fs::write(&config_path, "[voice]\nprovider = \"offline\"\n").unwrap();
    let config = Config::load(&config_path).unwrap();

    let mut isolated = Router::new(
        Engine::new(Dictionary::default()),
        RouterConfig::from(&config),
    );
    isolated.watch_config(
        &config,
        config_path.clone(),
        dir.clone(),
        DataDirs {
            user_root: Some(dir.clone()),
            ..DataDirs::default()
        },
    );
    match isolated.remote_voice_status() {
        ServerMessage::RemoteVoiceStatusResult(info) => {
            assert!(
                !info.ready && info.model.is_empty(),
                "isolated empty user_root must not see host voice model: {info:?}"
            );
        }
        other => panic!("expected RemoteVoiceStatusResult, got {other:?}"),
    }

    assert_eq!(isolated.local_data_dir_or_global(), None);
    assert!(!isolated.remote_voice_cast_ready());

    let mut no_root = Router::new(
        Engine::new(Dictionary::default()),
        RouterConfig::from(&config),
    );
    no_root.watch_config(&config, config_path, dir.clone(), DataDirs::default());
    assert_eq!(no_root.local_data_dir_or_global(), None);
    assert!(!no_root.remote_voice_cast_ready());
    match no_root.remote_voice_status() {
        ServerMessage::RemoteVoiceStatusResult(info) => {
            assert!(
                !info.ready && info.model.is_empty(),
                "user_root=None must not leak host voice model: {info:?}"
            );
        }
        other => panic!("expected RemoteVoiceStatusResult, got {other:?}"),
    }

    drop(isolated);
    drop(no_root);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn side_effect_queue_recovers_from_spawn_error_and_worker_panic() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use super::watch::{SideEffect, SideEffectQueue};

    let ran = Arc::new(Mutex::new(Vec::<SideEffect>::new()));
    let ran_worker = Arc::clone(&ran);
    let mut queue = SideEffectQueue::with_runner(Box::new(move |effect| {
        ran_worker.lock().unwrap().push(effect);
    }));

    queue.enqueue_with_spawner(SideEffect::ClipboardSync(true), |_| {
        Err(std::io::Error::other("simulated thread spawn failure"))
    });
    assert!(!queue.has_sender());

    queue.enqueue(SideEffect::DefaultIme(true));
    assert!(queue.has_sender());
    drop(queue);
    assert_eq!(
        ran.lock().unwrap().as_slice(),
        &[SideEffect::DefaultIme(true)]
    );

    let panic_once = Arc::new(AtomicBool::new(true));
    let recovered = Arc::new(Mutex::new(Vec::<SideEffect>::new()));
    let (panicked_tx, panicked_rx) = std::sync::mpsc::channel::<()>();
    let (recovered_tx, recovered_rx) = std::sync::mpsc::channel::<()>();
    let panic_once_w = Arc::clone(&panic_once);
    let recovered_w = Arc::clone(&recovered);
    let mut queue = SideEffectQueue::with_runner(Box::new(move |effect| {
        if panic_once_w.swap(false, Ordering::SeqCst) {
            let _ = panicked_tx.send(());
            panic!("simulated worker panic");
        }
        recovered_w.lock().unwrap().push(effect);
        let _ = recovered_tx.send(());
    }));
    queue.enqueue(SideEffect::ClipboardSync(false));
    panicked_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("worker entered first panic task");
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        queue.enqueue(SideEffect::DefaultIme(false));
        if recovered_rx
            .recv_timeout(Duration::from_millis(100))
            .is_ok()
        {
            break;
        }
    }
    drop(queue);
    assert!(
        recovered
            .lock()
            .unwrap()
            .contains(&SideEffect::DefaultIme(false)),
        "expected respawned worker to execute follow-up side effect"
    );
}
