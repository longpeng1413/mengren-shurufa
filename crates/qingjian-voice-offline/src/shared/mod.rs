//! 进程里共用一个加载好的识别器：状态机锁内只做纳秒级指针/状态切换，838MB 模型加载与 C++ 析构全部在锁外完成。
//! 空闲 [`IDLE`] 后由后台线程释放，免得输入法进程一直占着内存。

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::model::OfflineModelKind;
use crate::recognizer::{Recognizer, RecognizerModel};
use crate::{OfflineConfig, OfflineError, library};

struct Loaded<T> {
    dir: PathBuf,
    recognizer: Arc<T>,
    last_used: Instant,
}

enum State<T> {
    Idle,
    Loading(PathBuf),
    Ready(Loaded<T>),
}

struct Inner<T> {
    generation: u64,
    state: State<T>,
}

pub(crate) struct SharedSlot<T> {
    inner: Mutex<Inner<T>>,
    ready: Condvar,
    #[cfg(test)]
    waiters: std::sync::atomic::AtomicUsize,
}

impl<T> SharedSlot<T> {
    pub const fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                generation: 0,
                state: State::Idle,
            }),
            ready: Condvar::new(),
            #[cfg(test)]
            waiters: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner<T>> {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// 获取或加载识别器；同目录并发请求通过 `Condvar` 单飞合并，加载与旧对象析构均在锁外执行。
    pub fn acquire_with<F>(&self, dir: PathBuf, load: F) -> Result<(Arc<T>, bool), OfflineError>
    where
        F: FnOnce() -> Result<T, OfflineError>,
    {
        let (evicted, my_gen) = {
            let mut guard = self.lock();
            loop {
                match &mut guard.state {
                    State::Ready(loaded) if loaded.dir == dir => {
                        loaded.last_used = Instant::now();
                        return Ok((Arc::clone(&loaded.recognizer), false));
                    }
                    State::Loading(_) => {
                        #[cfg(test)]
                        self.waiters.fetch_add(1, Ordering::SeqCst);
                        let waited = self
                            .ready
                            .wait(guard)
                            .unwrap_or_else(|poison| poison.into_inner());
                        #[cfg(test)]
                        self.waiters.fetch_sub(1, Ordering::SeqCst);
                        guard = waited;
                    }
                    State::Idle | State::Ready(_) => {
                        let previous =
                            std::mem::replace(&mut guard.state, State::Loading(dir.clone()));
                        let evicted = match previous {
                            State::Ready(old) => Some(old),
                            _ => None,
                        };
                        let my_gen = guard.generation;
                        break (evicted, my_gen);
                    }
                }
            }
        };

        let mut guard_raii = LoadingGuard {
            slot: self,
            generation: my_gen,
            active: true,
        };

        // 在锁外析构旧模型，避免阻塞 ui / touch / loaded 查询；若析构异常亦由 LoadingGuard 复位。
        drop(evicted);

        let recognizer = Arc::new(load()?);

        let mut guard = self.lock();
        guard_raii.active = false;
        let installed = if guard.generation == my_gen {
            guard.state = State::Ready(Loaded {
                dir,
                recognizer: Arc::clone(&recognizer),
                last_used: Instant::now(),
            });
            true
        } else {
            false
        };
        drop(guard);
        self.ready.notify_all();
        Ok((recognizer, installed))
    }

    pub fn touch(&self) {
        let mut guard = self.lock();
        if let State::Ready(loaded) = &mut guard.state {
            loaded.last_used = Instant::now();
        }
    }

    pub fn loaded(&self) -> bool {
        matches!(self.lock().state, State::Ready(_))
    }

    pub fn is_ready_or_loading(&self, dir: &Path) -> bool {
        match &self.lock().state {
            State::Ready(loaded) => loaded.dir == dir,
            State::Loading(loading_dir) => loading_dir == dir,
            State::Idle => false,
        }
    }

    pub fn release(&self) {
        let evicted = {
            let mut guard = self.lock();
            guard.generation = guard.generation.wrapping_add(1);
            let previous = std::mem::replace(&mut guard.state, State::Idle);
            self.ready.notify_all();
            match previous {
                State::Ready(old) => Some(old),
                _ => None,
            }
        };
        drop(evicted);
    }

    /// 锁内摘除空闲超时的模型并返回给调用方在锁外析构；第二个返回值表示当前是否已处于 `Idle`（可退出 reaper）。
    pub fn reap_if_idle(&self, idle_limit: Duration) -> (Option<Arc<T>>, bool) {
        let mut guard = self.lock();
        let should_evict = match &guard.state {
            State::Ready(loaded) => {
                Arc::strong_count(&loaded.recognizer) == 1
                    && loaded.last_used.elapsed() >= idle_limit
            }
            _ => false,
        };
        let evicted = if should_evict {
            match std::mem::replace(&mut guard.state, State::Idle) {
                State::Ready(old) => Some(old.recognizer),
                _ => None,
            }
        } else {
            None
        };
        let idle = matches!(guard.state, State::Idle);
        if idle {
            REAPER.store(false, Ordering::Relaxed);
        }
        (evicted, idle)
    }

    #[cfg(test)]
    pub(super) fn waiting_count(&self) -> usize {
        self.waiters.load(Ordering::SeqCst)
    }
}

struct LoadingGuard<'a, T> {
    slot: &'a SharedSlot<T>,
    generation: u64,
    active: bool,
}

impl<T> Drop for LoadingGuard<'_, T> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut guard = self.slot.lock();
        if guard.generation == self.generation && matches!(guard.state, State::Loading(_)) {
            guard.state = State::Idle;
        }
        drop(guard);
        self.slot.ready.notify_all();
    }
}

static SHARED: SharedSlot<Recognizer> = SharedSlot::new();

static REAPER: AtomicBool = AtomicBool::new(false);

/// 拿到识别器，没加载就加载（在锁外加载，同目录并发单飞等待）。
pub fn acquire(config: &OfflineConfig) -> Result<Arc<Recognizer>, OfflineError> {
    if !config.model.installed() {
        return Err(OfflineError::ModelMissing);
    }
    let api = library::api(config.library_dir.as_deref())?;
    let dir = config.model.dir();
    let started = Instant::now();
    let (recognizer, installed) = SHARED.acquire_with(dir, || {
        let model = &config.model;
        let rec = match model.kind() {
            OfflineModelKind::SenseVoice => {
                let m = model.model_path();
                let t = model.tokens_path();
                Recognizer::from_model(
                    api,
                    RecognizerModel::SenseVoice {
                        model: &m,
                        tokens: &t,
                    },
                    config.threads,
                )?
            }
            OfflineModelKind::Qwen3Asr0_6B => {
                let conv_frontend = model.conv_frontend_path();
                let encoder = model.encoder_path();
                let decoder = model.decoder_path();
                let tokenizer = model.tokenizer_dir();
                Recognizer::from_model(
                    api,
                    RecognizerModel::Qwen3Asr {
                        conv_frontend: &conv_frontend,
                        encoder: &encoder,
                        decoder: &decoder,
                        tokenizer: &tokenizer,
                    },
                    config.threads,
                )?
            }
        };
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis() as u64,
            threads = config.threads,
            model = model.kind().id(),
            "offline speech model loaded"
        );
        Ok(rec)
    })?;
    if installed {
        spawn_reaper();
    }
    Ok(recognizer)
}

/// 一段识别结束：从现在起重新计空闲时间。
pub fn touch() {
    SHARED.touch();
}

/// 立刻放掉（删除模型前调）；还有正在识别的那段等它结束时才真正释放。
pub fn release() {
    SHARED.release();
}

/// 现在有没有加载着（测试与诊断用）。
pub fn loaded() -> bool {
    SHARED.loaded()
}

fn spawn_reaper() {
    if REAPER.swap(true, Ordering::Relaxed) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("mengren-voice-reaper".to_owned())
        .spawn(|| {
            loop {
                std::thread::sleep(CHECK_EVERY);
                let (evicted, idle) = SHARED.reap_if_idle(IDLE);
                if let Some(recognizer) = evicted {
                    drop(recognizer);
                    tracing::info!("offline speech model released after idle");
                }
                if idle {
                    break;
                }
            }
        });
    if spawned.is_err() {
        REAPER.store(false, Ordering::Relaxed);
    }
}

/// 启动时在后台提前加载离线模型（已加载、正在加载或未安装则直接跳过），消除首次长按说话冷启动等待。
pub fn warmup(config: OfflineConfig) {
    if !config.model.installed() || SHARED.is_ready_or_loading(&config.model.dir()) {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("mengren-voice-warmup".to_owned())
        .spawn(move || {
            if let Err(error) = acquire(&config) {
                tracing::debug!(%error, "offline speech model warmup skipped");
            }
        });
}

/// 空闲这么久释放模型（手机 5 分钟防后台杀内存，桌面端 30 分钟秒唤醒）。
#[cfg(target_os = "android")]
pub const IDLE: Duration = Duration::from_secs(300);
#[cfg(not(target_os = "android"))]
pub const IDLE: Duration = Duration::from_secs(1800);

const CHECK_EVERY: Duration = Duration::from_secs(20);
