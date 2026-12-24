//! 语音的出口：识别结果上屏（各种识别方式共用），识别配置与测试连接，以及 Rust 侧识别方的录音进出与取结果。
//! 配置是 [`VoiceSettings`] 的 JSON（含解好的密钥），只在内存里过一下，不进日志。离线模型的下载与管理在 [`model`]。

mod model;

use std::panic::{AssertUnwindSafe, catch_unwind};

use ::jni::JNIEnv;
use ::jni::objects::{JObject, JShortArray, JString};
use ::jni::sys::{JNI_FALSE, JNI_TRUE, jboolean, jint, jlong, jstring};

use super::{frame, with_session};
use crate::VoiceSettings;
use crate::frame::VoiceEvent;

/// 识别出的一段文字上屏，回上屏之后的一帧。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_commitVoice<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    text: JString<'local>,
) -> jstring {
    crate::jni::jni_guard(|| {
        let Ok(text) = env.get_string(&text).map(String::from) else {
            return std::ptr::null_mut();
        };
        frame(env, handle, |session| session.commit_voice(&text))
    })
}

/// 只读语音校准（不写本地输入历史、统计与自学习追踪，供远程直输电脑使用）。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_previewVoice<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    text: JString<'local>,
) -> jstring {
    crate::jni::jni_guard(|| {
        let Ok(text) = env.get_string(&text).map(String::from) else {
            return std::ptr::null_mut();
        };
        let calibrated =
            with_session(handle, |session| session.preview_voice(&text)).unwrap_or_default();
        env.new_string(calibrated)
            .map(JString::into_raw)
            .unwrap_or(std::ptr::null_mut())
    })
}

/// Rust 侧的识别方能不能用。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_voiceAvailable<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) -> jboolean {
    crate::jni::jni_guard(|| {
        if with_session(handle, |session| session.voice_available()).unwrap_or(false) {
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_voiceWarmup<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
) {
    crate::jni::jni_guard(|| {
        crate::voice::warmup_active_offline();
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_voiceTrimMemory<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    urgent: jboolean,
    min_idle_ms: jlong,
) -> jboolean {
    crate::jni::jni_guard(|| {
        let min_idle = u64::try_from(min_idle_ms).unwrap_or(0);
        if crate::voice::trim_offline_memory(urgent != JNI_FALSE, min_idle) {
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_voiceStart<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    sample_rate: jint,
) {
    crate::jni::jni_guard(|| {
        let Ok(sample_rate) = u32::try_from(sample_rate) else {
            return;
        };
        let _ = with_session(handle, |session| session.voice_start(sample_rate));
    })
}

/// 一截录音：单声道 16 位 PCM。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_voiceFeed<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    samples: JShortArray<'local>,
) {
    crate::jni::jni_guard(|| {
        let Ok(length) = env.get_array_length(&samples) else {
            return;
        };
        let mut buffer = vec![0i16; usize::try_from(length).unwrap_or(0)];
        if env
            .get_short_array_region(&samples, 0, &mut buffer)
            .is_err()
        {
            return;
        }
        let _ = with_session(handle, |session| session.voice_feed(&buffer));
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_voiceFinish<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) {
    crate::jni::jni_guard(|| {
        let _ = with_session(handle, |session| session.voice_finish());
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_voiceCancel<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) {
    crate::jni::jni_guard(|| {
        let _ = with_session(handle, |session| session.voice_cancel());
    })
}

/// 取一件识别的事（[`VoiceEvent`] 的 JSON），没有为 null。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_pollVoice<'local>(
    env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) -> jstring {
    crate::jni::jni_guard(|| {
        let Some(event) = with_session(handle, |session| session.poll_voice()).flatten() else {
            return std::ptr::null_mut();
        };
        let Ok(json) = serde_json::to_string(&VoiceEvent::from(event)) else {
            return std::ptr::null_mut();
        };
        env.new_string(json)
            .map(JString::into_raw)
            .unwrap_or(std::ptr::null_mut())
    })
}

fn settings_of(env: &mut JNIEnv<'_>, settings: &JString<'_>) -> Option<VoiceSettings> {
    if settings.is_null() {
        return None;
    }
    let json = env.get_string(settings).map(String::from).ok()?;
    let settings: VoiceSettings = serde_json::from_str(&json).ok()?;
    qingjian_core::log_secrets::register(&settings.api_key);
    qingjian_core::log_secrets::register(&settings.gemini_api_key);
    Some(settings)
}

/// 按「语音识别」设置换识别方（`settings` 为 null 是没配）。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_setVoice<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
    settings: JString<'local>,
) {
    crate::jni::jni_guard(|| {
        let settings = settings_of(&mut env, &settings);
        let _ = with_session(handle, |session| session.set_voice(settings.as_ref()));
    })
}

/// 「语音识别」页的测试连接：阻塞到有结果，Kotlin 在后台线程调。回 `{ok, message}` 的 JSON。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_voiceTest<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    settings: JString<'local>,
) -> jstring {
    crate::jni::jni_guard(|| {
        super::logging::init(None);
        let settings = settings_of(&mut env, &settings);
        let outcome = catch_unwind(AssertUnwindSafe(|| match &settings {
            Some(settings) => crate::test_voice(settings),
            None => Err("配置读不出来".to_owned()),
        }))
        .unwrap_or_else(|_| Err("测试时出错了".to_owned()));
        let (ok, message) = match outcome {
            Ok(message) => (true, message),
            Err(message) => (false, message),
        };
        let json = serde_json::json!({ "ok": ok, "message": message }).to_string();
        env.new_string(json)
            .map(JString::into_raw)
            .unwrap_or(std::ptr::null_mut())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_noteBackspace<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) {
    crate::jni::jni_guard(|| {
        let _ = with_session(handle, |session| session.note_backspace());
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_reloadVoiceLexicon<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    handle: jlong,
) {
    crate::jni::jni_guard(|| {
        let _ = with_session(handle, |session| session.reload_voice_lexicon());
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_voiceLexiconRead<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    user_dir: JString<'local>,
) -> jstring {
    crate::jni::jni_guard(|| {
        let Ok(dir) = env.get_string(&user_dir).map(String::from) else {
            return std::ptr::null_mut();
        };
        let book = qingjian_learning::PhraseBook::open(std::path::Path::new(&dir));
        let mut text = book.voice_group_text();
        if text.is_empty() {
            text = "\
# 语音词库已与「自定义短语」融合，支持与电脑端同步
# 每行写一个正确词（同音校准），或「错词 => 正词」固定替换：
"
            .to_owned();
        }
        env.new_string(text)
            .map(JString::into_raw)
            .unwrap_or(std::ptr::null_mut())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_voiceLexiconSave<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    user_dir: JString<'local>,
    content: JString<'local>,
) -> jboolean {
    crate::jni::jni_guard(|| {
        let Ok(dir) = env.get_string(&user_dir).map(String::from) else {
            return JNI_FALSE;
        };
        let Ok(text) = env.get_string(&content).map(String::from) else {
            return JNI_FALSE;
        };
        let mut book = qingjian_learning::PhraseBook::open(std::path::Path::new(&dir));
        if book.replace_voice_group(&text).is_ok() {
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_voiceLexiconSummary<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    user_dir: JString<'local>,
) -> jstring {
    crate::jni::jni_guard(|| {
        let Ok(dir) = env.get_string(&user_dir).map(String::from) else {
            return std::ptr::null_mut();
        };
        let dir = std::path::Path::new(&dir);
        let book = qingjian_learning::PhraseBook::open(dir);
        let (hotwords, replacements) =
            qingjian_learning::count_voice_phrases(&book.custom_phrases(), Some(dir));
        let store = qingjian_learning::VoiceCorrectionStore::open(dir);
        let learned: Vec<serde_json::Value> = store
            .entries()
            .iter()
            .map(|entry| {
                serde_json::json!({
                    "wrong": entry.wrong,
                    "right": entry.right,
                    "count": entry.count,
                    "active": entry.active,
                })
            })
            .collect();
        let json = serde_json::json!({
            "hotwords": hotwords,
            "replacements": replacements,
            "learned": learned,
        })
        .to_string();
        env.new_string(json)
            .map(JString::into_raw)
            .unwrap_or(std::ptr::null_mut())
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_voiceLearnedDelete<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    user_dir: JString<'local>,
    wrong: JString<'local>,
    right: JString<'local>,
) -> jboolean {
    crate::jni::jni_guard(|| {
        let (Ok(dir), Ok(wrong), Ok(right)) = (
            env.get_string(&user_dir).map(String::from),
            env.get_string(&wrong).map(String::from),
            env.get_string(&right).map(String::from),
        ) else {
            return JNI_FALSE;
        };
        let mut store = qingjian_learning::VoiceCorrectionStore::open(std::path::Path::new(&dir));
        if store.remove(&wrong, &right).unwrap_or(false) {
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_voiceLearnedPromote<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    user_dir: JString<'local>,
    wrong: JString<'local>,
    right: JString<'local>,
) -> jboolean {
    crate::jni::jni_guard(|| {
        let (Ok(dir), Ok(wrong), Ok(right)) = (
            env.get_string(&user_dir).map(String::from),
            env.get_string(&wrong).map(String::from),
            env.get_string(&right).map(String::from),
        ) else {
            return JNI_FALSE;
        };
        let dir_path = std::path::Path::new(&dir);
        let mut book = qingjian_learning::PhraseBook::open(dir_path);
        let rule = format!("{wrong} => {right}");
        if book.add_voice_rule(&rule).is_ok() {
            let mut store = qingjian_learning::VoiceCorrectionStore::open(dir_path);
            let _ = store.remove(&wrong, &right);
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_voiceLearnedClear<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    user_dir: JString<'local>,
) -> jboolean {
    crate::jni::jni_guard(|| {
        let Ok(dir) = env.get_string(&user_dir).map(String::from) else {
            return JNI_FALSE;
        };
        let mut store = qingjian_learning::VoiceCorrectionStore::open(std::path::Path::new(&dir));
        if store.clear().is_ok() {
            JNI_TRUE
        } else {
            JNI_FALSE
        }
    })
}
