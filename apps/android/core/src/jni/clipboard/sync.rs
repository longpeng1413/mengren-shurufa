//! 剪贴板同步的出口。服务进程里只有一份；事件由 Kotlin 的后台线程用 `clipboardSyncPoll` 取，取到的是 JSON。

use std::panic::catch_unwind;
use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ::jni::JNIEnv;
use ::jni::objects::{JObject, JString};
use ::jni::sys::{JNI_FALSE, JNI_TRUE, jboolean, jint, jlong, jstring};
use qingjian_clipboard_sync::default_name::default_device_name;
use qingjian_clipboard_sync::discovery::Found;
use qingjian_clipboard_sync::{
    FlickSymbolsSnapshot, Identity, PeerStatus, RecordKind, Replica, SyncEvent, SyncOptions,
    SyncService, reconcile_flick_symbols_file,
};
use serde_json::json;

use crate::HistoryReplica;

pub(super) struct Running {
    pub(super) service: SyncService,

    /// 单独一份，事件和历史都从这里读：同步服务里的那份已交给服务。
    reader: HistoryReplica,

    events: Arc<Mutex<Receiver<SyncEvent>>>,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncPrivatePending<
    'local,
>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
) -> jboolean {
    crate::jni::jni_guard(|| {
        if catch_unwind(|| {
            running()
                .as_ref()
                .is_some_and(|running| running.service.private_vault().pending())
        })
        .unwrap_or(false)
        {
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    })
}

/// 接收权限与屏幕状态分别控制；灭屏会撤销保险箱，迟到包也不能重新填充。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncPrivateState<
    'local,
>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    enabled: jboolean,
    available: jboolean,
) {
    crate::jni::jni_guard(|| {
        let _ = catch_unwind(|| {
            if let Some(running) = running().as_ref() {
                running
                    .service
                    .set_private_available(available != JNI_FALSE);
                running.service.set_private_receiver(enabled != JNI_FALSE);
            }
        });
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncPrivateClear<
    'local,
>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
) {
    crate::jni::jni_guard(|| {
        let _ = catch_unwind(|| {
            if let Some(running) = running().as_ref() {
                running.service.private_vault().clear();
            }
        });
    })
}

/// 仅用户点击私密输入时取出，不经 JSON 事件，不放系统剪贴板。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncPrivateTake<
    'local,
>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
) -> jstring {
    crate::jni::jni_guard(|| {
        let secret = catch_unwind(|| running().as_ref()?.service.private_vault().take());
        match secret {
            Ok(Some(secret)) => to_java(&env, secret.as_str()),
            _ => std::ptr::null_mut(),
        }
    })
}

/// 读取当前私密槽位但不消费；Kotlin 填入失败时保留它，成功后再按 id 消费。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncPrivatePeek<
    'local,
>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
) -> jstring {
    crate::jni::jni_guard(|| {
        let peeked = catch_unwind(|| {
            let (id, secret) = running().as_ref()?.service.private_vault().peek()?;
            Some(json!({"id": id, "text": secret.as_str()}).to_string())
        });
        match peeked {
            Ok(Some(json)) => to_java(&env, &json),
            _ => std::ptr::null_mut(),
        }
    })
}

/// 仅当槽位仍是 Kotlin 刚填入的那一个时消费，避免删掉期间新到的私密内容。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncPrivateConsume<
    'local,
>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    id: jlong,
) -> jboolean {
    crate::jni::jni_guard(|| {
        let consumed = catch_unwind(|| {
            let Ok(id) = u64::try_from(id) else {
                return false;
            };
            running()
                .as_ref()
                .is_some_and(|running| running.service.private_vault().consume(id))
        })
        .unwrap_or(false);
        if consumed { JNI_TRUE } else { JNI_FALSE }
    })
}

/// 私密内容不进入历史，JNI 参数只在本次发送的内存对象里停留。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncPrivateSend<
    'local,
>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    text: JString<'local>,
) -> jboolean {
    crate::jni::jni_guard(|| {
        let Ok(text) = env.get_string(&text).map(String::from) else {
            return JNI_FALSE;
        };
        let Some(secret) = qingjian_clipboard_sync::private::Secret::new(text) else {
            return JNI_FALSE;
        };
        if running()
            .as_ref()
            .is_some_and(|running| running.service.send_private(secret))
        {
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    })
}

pub(super) fn running() -> MutexGuard<'static, Option<Running>> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn voice_asr_client() -> Option<qingjian_clipboard_sync::VoiceAsrClient> {
    running()
        .as_ref()
        .map(|running| running.service.voice_asr_client())
}

fn to_java(env: &JNIEnv, text: &str) -> jstring {
    env.new_string(text)
        .map(JString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}

fn identity_path(user_dir: &str) -> std::path::PathBuf {
    Path::new(user_dir)
        .join("clipboard-sync")
        .join("identity.key")
}

/// 没起名时显示的默认名。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncDefaultName<
    'local,
>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    user_dir: JString<'local>,
    chinese: jboolean,
) -> jstring {
    crate::jni::jni_guard(|| {
        let Ok(user_dir) = env.get_string(&user_dir).map(String::from) else {
            return std::ptr::null_mut();
        };
        match Identity::load_or_create(&identity_path(&user_dir)) {
            Ok(identity) => to_java(
                &env,
                &default_device_name(&identity.public, chinese != JNI_FALSE),
            ),
            Err(error) => {
                tracing::warn!(%error, "clipboard sync identity failed");
                std::ptr::null_mut()
            }
        }
    })
}

/// 开始同步（已经开着就先停掉重开），成功回真。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncStart<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    user_dir: JString<'local>,
    name: JString<'local>,
    model: JString<'local>,
    limit: jint,
    relay: JString<'local>,
) -> jboolean {
    crate::jni::jni_guard(|| {
        let (Ok(user_dir), Ok(name), Ok(model)) = (
            env.get_string(&user_dir).map(String::from),
            env.get_string(&name).map(String::from),
            env.get_string(&model).map(String::from),
        ) else {
            return JNI_FALSE;
        };
        let relay = env
            .get_string(&relay)
            .map(String::from)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or_default();
        let relay = qingjian_clipboard_sync::relay::RelayConfig {
            enabled: relay["enabled"].as_bool().unwrap_or(false),
            url: relay["url"].as_str().unwrap_or_default().to_owned(),
            token: relay["token"].as_str().unwrap_or_default().to_owned(),
        };
        let started = catch_unwind(|| {
            *running() = None;
            let directory = Path::new(&user_dir);
            let limit = usize::try_from(limit).unwrap_or(1).max(1);
            let (sender, events) = channel();
            let service = SyncService::start(
                SyncOptions {
                    directory: directory.join("clipboard-sync"),
                    name,
                    model,
                    own_discovery: false,
                    relay,
                },
                Box::new(HistoryReplica::new(directory, limit)),
                sender,
            )?;
            let source = directory.to_owned();
            service.set_phrase_source(
                directory,
                Box::new(move || {
                    Ok(qingjian_learning::PhraseBook::open(&source)
                        .phrases()
                        .to_vec())
                }),
            );
            *running() = Some(Running {
                service,
                reader: HistoryReplica::new(directory, limit),
                events: Arc::new(Mutex::new(events)),
            });
            Ok::<(), qingjian_clipboard_sync::SyncError>(())
        });
        match started {
            Ok(Ok(())) => JNI_TRUE,
            Ok(Err(error)) => {
                tracing::warn!(%error, "clipboard sync did not start");
                JNI_FALSE
            }
            Err(_) => JNI_FALSE,
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncStop<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
) {
    crate::jni::jni_guard(|| {
        let _ = catch_unwind(|| *running() = None);
    })
}

/// 壳注册 NSD 要用的：设备 id 和监听端口（JSON）。没在同步时回 null。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncInfo<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
) -> jstring {
    crate::jni::jni_guard(|| {
        let info = catch_unwind(|| {
            let guard = running();
            let service = &guard.as_ref()?.service;
            Some(json!({"id": service.device_id(), "port": service.port()}).to_string())
        });
        match info {
            Ok(Some(json)) => to_java(&env, &json),
            _ => std::ptr::null_mut(),
        }
    })
}

/// NSD 发现了一台设备。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncFound<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    device_id: JString<'local>,
    name: JString<'local>,
    model: JString<'local>,
    address: JString<'local>,
) {
    crate::jni::jni_guard(|| {
        let (Ok(device_id), Ok(name), Ok(model), Ok(address)) = (
            env.get_string(&device_id).map(String::from),
            env.get_string(&name).map(String::from),
            env.get_string(&model).map(String::from),
            env.get_string(&address).map(String::from),
        ) else {
            return;
        };
        let Ok(address) = address.parse() else {
            return;
        };
        let _ = catch_unwind(|| {
            if let Some(running) = running().as_ref() {
                running.service.report(Found::Seen {
                    device_id,
                    name,
                    model,
                    address,
                });
            }
        });
    })
}

/// NSD 说一台设备下线了。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncGone<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    device_id: JString<'local>,
) {
    crate::jni::jni_guard(|| {
        let Ok(device_id) = env.get_string(&device_id).map(String::from) else {
            return;
        };
        let _ = catch_unwind(|| {
            if let Some(running) = running().as_ref() {
                running.service.report(Found::Gone { device_id });
            }
        });
    })
}

/// 本机内容变了。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncChanged<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
) {
    crate::jni::jni_guard(|| {
        let _ = catch_unwind(|| {
            if let Some(running) = running().as_ref() {
                running.service.notify_changed();
            }
        });
    })
}

/// 本机自定义短语变了，只唤醒短语通道。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncPhrasesChanged<
    'local,
>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
) {
    crate::jni::jni_guard(|| {
        let _ = catch_unwind(|| {
            if let Some(running) = running().as_ref() {
                running.service.notify_phrases_changed();
            }
        });
    })
}

/// 切回前台或弹出键盘时主动唤醒双向同步。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncPoke<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
) {
    crate::jni::jni_guard(|| {
        let _ = catch_unwind(|| {
            if let Some(running) = running().as_ref() {
                running.service.poke();
            }
        });
    })
}

/// 网络切换后主动探活并重建可能半死的常驻连接。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncReconnect<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
) {
    crate::jni::jni_guard(|| {
        let _ = catch_unwind(|| {
            if let Some(running) = running().as_ref() {
                running.service.reconnect_all();
            }
        });
    })
}

/// 将本机语音识别文字直输到当前在线的已配对设备（不写入剪贴板历史）。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncVoiceSend<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    text: JString<'local>,
) -> jint {
    crate::jni::jni_guard(|| {
        let Ok(text) = env.get_string(&text).map(String::from) else {
            return 0;
        };
        catch_unwind(|| {
            running()
                .as_ref()
                .map_or(0, |running| running.service.send_voice_text(text) as jint)
        })
        .unwrap_or(0)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncSeedFlickSymbols<
    'local,
>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    user_dir: JString<'local>,
    snapshot_json: JString<'local>,
) -> jstring {
    crate::jni::jni_guard(|| {
        let (Ok(user_dir), Ok(snapshot_json)) = (
            env.get_string(&user_dir).map(String::from),
            env.get_string(&snapshot_json).map(String::from),
        ) else {
            return std::ptr::null_mut();
        };
        let result = catch_unwind(|| {
            let local: FlickSymbolsSnapshot = serde_json::from_str(&snapshot_json).ok()?;
            let sync_dir = Path::new(&user_dir).join("clipboard-sync");
            match reconcile_flick_symbols_file(&sync_dir, &local) {
                Ok(reconciled) if reconciled.updated_at_ms > local.updated_at_ms => {
                    serde_json::to_string(&reconciled).ok()
                }
                Ok(_) => None,
                Err(error) => {
                    tracing::warn!(%error, "cannot seed flick symbols");
                    None
                }
            }
        });
        match result {
            Ok(Some(json)) => to_java(&env, &json),
            _ => std::ptr::null_mut(),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncUpdateFlickSymbols<
    'local,
>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    user_dir: JString<'local>,
    snapshot_json: JString<'local>,
) -> jboolean {
    crate::jni::jni_guard(|| {
        let (Ok(user_dir), Ok(snapshot_json)) = (
            env.get_string(&user_dir).map(String::from),
            env.get_string(&snapshot_json).map(String::from),
        ) else {
            return JNI_FALSE;
        };
        let updated = catch_unwind(|| {
            let Ok(snapshot) = serde_json::from_str::<FlickSymbolsSnapshot>(&snapshot_json) else {
                return false;
            };
            let guard = running();
            if let Some(running) = guard.as_ref() {
                match running.service.update_flick_symbols(snapshot) {
                    Ok(changed) => changed,
                    Err(error) => {
                        tracing::warn!(%error, "cannot update flick symbols");
                        false
                    }
                }
            } else {
                let sync_dir = Path::new(&user_dir).join("clipboard-sync");
                match reconcile_flick_symbols_file(&sync_dir, &snapshot) {
                    Ok(reconciled) => reconciled.updated_at_ms == snapshot.updated_at_ms,
                    Err(error) => {
                        tracing::warn!(%error, "cannot persist offline flick symbols");
                        false
                    }
                }
            }
        })
        .unwrap_or(false);
        if updated { JNI_TRUE } else { JNI_FALSE }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncSyncFlickSymbolsNow<
    'local,
>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
) -> jstring {
    crate::jni::jni_guard(|| {
        let result = catch_unwind(|| {
            let guard = running();
            let service = &guard.as_ref()?.service;
            let summary = service.sync_flick_symbols_now();
            let snapshot = service.flick_symbols_snapshot();
            Some(
                json!({
                    "total_peers": summary.total_peers,
                    "synced_peers": summary.synced_peers,
                    "unsupported_peers": summary.unsupported_peers,
                    "offline_peers": summary.offline_peers,
                    "updated_local": summary.updated_local,
                    "snapshot": {
                        "updated_at_ms": snapshot.updated_at_ms,
                        "overrides": snapshot.overrides,
                    },
                })
                .to_string(),
            )
        });
        match result {
            Ok(Some(json)) => to_java(&env, &json),
            _ => std::ptr::null_mut(),
        }
    })
}

fn event_json(event: SyncEvent, reader: Option<&HistoryReplica>) -> serde_json::Value {
    match event {
        SyncEvent::PhrasesReceived { count } => json!({"type":"phrases", "count":count}),
        SyncEvent::FlickSymbolsReceived { snapshot } => {
            json!({
                "type": "flick_symbols",
                "updated_at_ms": snapshot.updated_at_ms,
                "overrides": snapshot.overrides,
            })
        }
        SyncEvent::VoiceTextReceived { text, .. } => json!({"type":"voice_text", "text": text}),
        SyncEvent::FileReceived {
            path,
            clipboard_stamp,
        } => json!({"type":"lan_file","path":path,"stamp":clipboard_stamp}),
        SyncEvent::FileStatus(status) => json!({"type":"file_status","status":status}),
        SyncEvent::PrivateSendStarted => json!({"type":"private_started"}),
        SyncEvent::PrivateReceived => json!({"type":"private_received"}),
        SyncEvent::PrivateSent { count } => json!({"type":"private_sent", "count":count}),
        SyncEvent::PrivateFailed => json!({"type":"private_failed"}),
        SyncEvent::PrivateDelivery { peer, confirmed } => {
            json!({"type":"private_delivery", "peer":peer, "confirmed":confirmed})
        }
        SyncEvent::NearbyChanged => json!({"type": "nearby"}),
        SyncEvent::Paired { name } => json!({"type": "paired", "name": name}),
        SyncEvent::PairFailed => json!({"type": "pair_failed"}),
        SyncEvent::ReceiveStarted { .. } => json!({"type": "started"}),
        SyncEvent::ReceiveProgress {
            bytes_per_second, ..
        } => json!({"type": "progress", "speed": bytes_per_second}),
        SyncEvent::ReceiveFinished { newest, .. } => {
            let text = newest
                .as_ref()
                .filter(|item| item.kind == RecordKind::Text)
                .and_then(|item| reader?.record(&item.id).ok()?)
                .map(|record| record.text);
            let image = newest
                .as_ref()
                .filter(|item| item.kind == RecordKind::Image)
                .and_then(|item| reader?.image_path(&item.id));
            json!({"type": "finished", "text": text, "image": image})
        }
        SyncEvent::ReceiveFailed { .. } | SyncEvent::SendFailed { .. } => {
            json!({"type": "failed"})
        }
    }
}

/// 等下一个事件，超时或没在同步时回 null。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncPoll<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
    timeout_millis: jint,
) -> jstring {
    crate::jni::jni_guard(|| {
        let wait = Duration::from_millis(u64::try_from(timeout_millis).unwrap_or(0));
        let polled = catch_unwind(|| {
            // 等的时候不占着总锁，别的出口才进得来
            let events = running().as_ref().map(|running| running.events.clone())?;
            let event = events
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .recv_timeout(wait);
            match event {
                Ok(event) => {
                    let guard = running();
                    let reader = guard.as_ref().map(|running| &running.reader);
                    Some(event_json(event, reader).to_string())
                }
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => None,
            }
        });
        match polled {
            Ok(Some(json)) => to_java(&env, &json),
            _ => std::ptr::null_mut(),
        }
    })
}

/// 设备页要显示的：已配对和附近的设备。没在同步时回 null。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncDevices<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
) -> jstring {
    crate::jni::jni_guard(|| {
        let devices = catch_unwind(|| {
            let guard = running();
            let service = &guard.as_ref()?.service;
            let nearby = service.nearby();
            let peers: Vec<_> = service
                .peer_states()
                .into_iter()
                .map(|state| {
                    let status = match state.status {
                        PeerStatus::Connected => "connected",
                        PeerStatus::Connecting => "connecting",
                        PeerStatus::Unreachable => "unreachable",
                    };
                    json!({
                        "id": state.peer.device_id,
                        "name": state.peer.name,
                        "status": status,
                        "relay": state.via_relay,
                        "persistent": state.persistent,
                        "rtt_ms": state.rtt_ms,
                        "file_selected": service.file_peer_selected(&state.peer.device_id),
                        "last_seen": state.peer.last_seen,
                    })
                })
                .collect();
            let nearby: Vec<_> = nearby
                .iter()
                .map(|device| {
                    json!({
                        "id": device.device_id,
                        "name": device.name,
                        "model": device.model,
                        "address": device.address.to_string(),
                    })
                })
                .collect();
            Some(json!({"peers": peers, "nearby": nearby, "relay_connected":service.relay_connected(), "relay_peers": service.relay_peers()}).to_string())
        });
        match devices {
            Ok(Some(json)) => to_java(&env, &json),
            _ => std::ptr::null_mut(),
        }
    })
}

/// 设备页开了或关了：开着时状态刷新勤一些，并扫一遍同网段。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncWatch<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    watching: jboolean,
) {
    crate::jni::jni_guard(|| {
        let _ = catch_unwind(|| {
            if let Some(running) = running().as_ref() {
                running.service.set_watching(watching != JNI_FALSE);
            }
        });
    })
}

/// 这台显示配对码。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncBeginPairing<
    'local,
>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
) -> jstring {
    crate::jni::jni_guard(|| {
        let code = catch_unwind(|| running().as_ref()?.service.begin_pairing().ok());
        match code {
            Ok(Some(code)) => to_java(&env, &code),
            _ => std::ptr::null_mut(),
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncCancelPairing<
    'local,
>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
) {
    crate::jni::jni_guard(|| {
        let _ = catch_unwind(|| {
            if let Some(running) = running().as_ref() {
                running.service.cancel_pairing();
            }
        });
    })
}

/// 这台输入配对码，结果走事件。地址写错回假。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncJoin<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    address: JString<'local>,
    code: JString<'local>,
) -> jboolean {
    crate::jni::jni_guard(|| {
        let (Ok(address), Ok(code)) = (
            env.get_string(&address).map(String::from),
            env.get_string(&code).map(String::from),
        ) else {
            return JNI_FALSE;
        };
        let joined = catch_unwind(|| {
            let guard = running();
            let running = guard.as_ref()?;
            running
                .service
                .join_target(address.trim(), code)
                .then_some(())
        });
        if matches!(joined, Ok(Some(()))) {
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_clipboardSyncUnpair<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    device_id: JString<'local>,
) {
    crate::jni::jni_guard(|| {
        let Ok(device_id) = env.get_string(&device_id).map(String::from) else {
            return;
        };
        let _ = catch_unwind(|| {
            if let Some(running) = running().as_ref()
                && let Err(error) = running.service.unpair(&device_id)
            {
                tracing::warn!(%error, "cannot unpair");
            }
        });
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::event_json;
    use qingjian_clipboard_sync::{FlickSymbolsSnapshot, SyncEvent};

    #[test]
    fn voice_text_received_event_json_includes_text_payload() {
        let payload = event_json(
            SyncEvent::VoiceTextReceived {
                peer: "台式机".to_owned(),
                text: "电脑直输手机文字".to_owned(),
            },
            None,
        );
        assert_eq!(payload["type"], "voice_text");
        assert_eq!(payload["text"], "电脑直输手机文字");
    }

    #[test]
    fn flick_symbols_received_event_json_includes_snapshot_payload() {
        let mut overrides = BTreeMap::new();
        overrides.insert("a".to_owned(), "@".to_owned());
        overrides.insert("q".to_owned(), "💡".to_owned());
        let payload = event_json(
            SyncEvent::FlickSymbolsReceived {
                snapshot: FlickSymbolsSnapshot {
                    updated_at_ms: 1_700_000_000_000,
                    overrides,
                },
            },
            None,
        );
        assert_eq!(payload["type"], "flick_symbols");
        assert_eq!(payload["updated_at_ms"], 1_700_000_000_000i64);
        assert_eq!(payload["overrides"]["a"], "@");
        assert_eq!(payload["overrides"]["q"], "💡");
    }
}
