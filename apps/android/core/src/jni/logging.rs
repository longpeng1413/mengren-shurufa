//! tracing 接到 logcat（标签 `qingjian`），并按天写进 `files/logs/`（留 [`KEEP_DAYS`] 天），设置里「打包日志」交的就是它；
//! panic 也记一条（安卓上 stderr 看不到）。文件缺省只记 info 及以上，开了详细日志才记 debug。
//! Kotlin 的日志与没接住的异常经 [`Java_app_qingjian_inputmethod_core_Native_log`] 写进同一份文件。
//! 非 Android 目标（本机测试）什么都不做。

use std::path::PathBuf;
use std::sync::OnceLock;

use ::jni::JNIEnv;
use ::jni::objects::{JObject, JString};
#[cfg(target_os = "android")]
use ::jni::sys::JNI_FALSE;
use ::jni::sys::{jboolean, jint};

static VOICE_BENCH_DIR: OnceLock<PathBuf> = OnceLock::new();

pub(crate) fn voice_bench_file() -> Option<PathBuf> {
    VOICE_BENCH_DIR
        .get()
        .map(|dir| dir.join(qingjian_clipboard_sync::VOICE_BENCH_FILE_NAME))
}

/// 日志文件留几天。
#[cfg(target_os = "android")]
const KEEP_DAYS: usize = 7;

/// 详细日志开着：文件也记 debug。
#[cfg(target_os = "android")]
static VERBOSE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 装上日志。只有第一次调用算数：应用一起来 Kotlin 就带着日志目录调（`initLogging`），
/// 别的出口兜底调时不带目录，只接 logcat。
#[cfg(target_os = "android")]
pub fn init(log_dir: Option<&std::path::Path>) {
    use tracing::subscriber::Interest;
    use tracing_subscriber::Layer;
    use tracing_subscriber::filter::DynFilterFn;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    static ONCE: std::sync::Once = std::sync::Once::new();
    static LOG_FILE: std::sync::OnceLock<tracing_appender::rolling::RollingFileAppender> =
        std::sync::OnceLock::new();
    ONCE.call_once(|| {
        let enabled = |metadata: &tracing::Metadata<'_>| {
            *metadata.level() <= tracing::Level::INFO
                || (*metadata.level() <= tracing::Level::DEBUG
                    && VERBOSE.load(std::sync::atomic::Ordering::Relaxed))
        };
        let logcat = tracing_android::layer("qingjian").ok().map(|layer| {
            layer.with_filter(
                DynFilterFn::new(move |metadata, _| enabled(metadata))
                    .with_callsite_filter(|_| Interest::sometimes()),
            )
        });
        let file = log_dir.and_then(|dir| {
            let appender = tracing_appender::rolling::RollingFileAppender::builder()
                .rotation(tracing_appender::rolling::Rotation::DAILY)
                .filename_prefix("ime")
                .filename_suffix("log")
                .max_log_files(KEEP_DAYS)
                .build(dir)
                .ok()?;
            LOG_FILE.set(appender).ok()?;
            let file = LOG_FILE.get()?;
            // 不经后台线程：没接住的异常记完进程就没了，要当场落盘
            Some(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(move || {
                        qingjian_core::log_secrets::MaskingWriter::new(
                            tracing_subscriber::fmt::MakeWriter::make_writer(file),
                        )
                    })
                    .with_filter(
                        DynFilterFn::new(move |metadata, _| enabled(metadata))
                            .with_callsite_filter(|_| Interest::sometimes()),
                    ),
            )
        });
        let _ = tracing_subscriber::registry()
            .with(logcat)
            .with(file)
            .try_init();
        // 不记正文、也不接回默认 hook（它会打出正文）：切片越界之类的消息会带上用户打的字
        std::panic::set_hook(Box::new(|info| {
            let location = info.location();
            tracing::error!(
                file = location.map(|location| location.file()),
                line = location.map(|location| location.line()),
                "panic; payload omitted"
            );
        }));
    });
}

#[cfg(not(target_os = "android"))]
pub fn init(_log_dir: Option<&std::path::Path>) {}

/// 应用一起来就调：日志写进 `log_dir`。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_initLogging<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    log_dir: JString<'local>,
) {
    crate::jni::jni_guard(|| {
        let Ok(log_dir) = env.get_string(&log_dir).map(String::from) else {
            return;
        };
        let _ = std::fs::create_dir_all(&log_dir);
        let _ = std::panic::catch_unwind(|| init(Some(std::path::Path::new(&log_dir))));
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_initVoiceBenchLog<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    dir: JString<'local>,
) {
    crate::jni::jni_guard(|| {
        let Ok(dir) = env.get_string(&dir).map(String::from) else {
            return;
        };
        let trimmed = dir.trim();
        if trimmed.is_empty() {
            return;
        }
        let path = PathBuf::from(trimmed);
        let _ = std::fs::create_dir_all(&path);
        let _ = VOICE_BENCH_DIR.set(path);
    })
}

/// 详细日志开关：开着文件也记 debug。
#[unsafe(no_mangle)]
#[cfg_attr(not(target_os = "android"), allow(unused_variables))]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_setVerboseLog<'local>(
    _env: JNIEnv<'local>,
    _this: JObject<'local>,
    on: jboolean,
) {
    crate::jni::jni_guard(|| {
        #[cfg(target_os = "android")]
        VERBOSE.store(on != JNI_FALSE, std::sync::atomic::Ordering::Relaxed);
    })
}

/// Kotlin 侧的一条日志：`level` 0 错误、1 警告、2 信息、其余调试。
#[unsafe(no_mangle)]
pub extern "system" fn Java_app_qingjian_inputmethod_core_Native_log<'local>(
    mut env: JNIEnv<'local>,
    _this: JObject<'local>,
    level: jint,
    message: JString<'local>,
) {
    crate::jni::jni_guard(|| {
        let Ok(message) = env.get_string(&message).map(String::from) else {
            return;
        };
        match level {
            0 => tracing::error!(target: "kotlin", "{message}"),
            1 => tracing::warn!(target: "kotlin", "{message}"),
            2 => tracing::info!(target: "kotlin", "{message}"),
            _ => tracing::debug!(target: "kotlin", "{message}"),
        }
    })
}
