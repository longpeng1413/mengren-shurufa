#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use crate::model::OfflineModelKind;
use crate::recognizer::{Recognizer, RecognizerModel};
use crate::{OfflineConfig, OfflineError, library};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrimUrgency {
    IdleOnly { min_idle: Duration },
    Aggressive,
}

struct Loaded<T> {
    dir: PathBuf,
    recognizer: Arc<T>,
    last_used: Instant,
}

enum State<T> {
    Idle,
    Loading {
        dir: PathBuf,
        token: u64,
        evict_on_ready: bool,
    },
    Ready(Loaded<T>),
}

struct Inner<T> {
    next_token: u64,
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
                next_token: 0,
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

    pub fn acquire_with<F>(&self, dir: PathBuf, load: F) -> Result<(Arc<T>, bool), OfflineError>
    where
        F: FnOnce() -> Result<T, OfflineError>,
    {
        let (evicted, my_token) = {
            let mut guard = self.lock();
            loop {
                match &mut guard.state {
                    State::Ready(loaded) if loaded.dir == dir => {
                        loaded.last_used = Instant::now();
                        return Ok((Arc::clone(&loaded.recognizer), false));
                    }
                    State::Loading { .. } => {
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
                        guard.next_token = guard.next_token.wrapping_add(1);
                        let my_token = guard.next_token;
                        let previous = std::mem::replace(
                            &mut guard.state,
                            State::Loading {
                                dir: dir.clone(),
                                token: my_token,
                                evict_on_ready: false,
                            },
                        );
                        let evicted = match previous {
                            State::Ready(old) => Some(old),
                            _ => None,
                        };
                        break (evicted, my_token);
                    }
                }
            }
        };

        let mut guard_raii = LoadingGuard {
            slot: self,
            token: my_token,
            active: true,
        };

        drop(evicted);

        let recognizer = Arc::new(load()?);

        let mut guard = self.lock();
        guard_raii.active = false;
        let installed = match guard.state {
            State::Loading {
                token,
                evict_on_ready,
                ..
            } if token == my_token => {
                if evict_on_ready {
                    guard.state = State::Idle;
                    false
                } else {
                    guard.state = State::Ready(Loaded {
                        dir,
                        recognizer: Arc::clone(&recognizer),
                        last_used: Instant::now(),
                    });
                    true
                }
            }
            _ => false,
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
            State::Loading {
                dir: loading_dir, ..
            } => loading_dir == dir,
            State::Idle => false,
        }
    }

    pub fn release(&self) {
        let evicted = {
            let mut guard = self.lock();
            guard.next_token = guard.next_token.wrapping_add(1);
            let previous = std::mem::replace(&mut guard.state, State::Idle);
            self.ready.notify_all();
            match previous {
                State::Ready(old) => Some(old),
                _ => None,
            }
        };
        drop(evicted);
    }

    pub fn trim(&self, urgency: TrimUrgency) -> (Option<Arc<T>>, bool) {
        let mut guard = self.lock();
        let (evicted, acted) = match urgency {
            TrimUrgency::IdleOnly { min_idle } => {
                let should_evict = match &guard.state {
                    State::Ready(loaded) => {
                        Arc::strong_count(&loaded.recognizer) == 1
                            && loaded.last_used.elapsed() >= min_idle
                    }
                    _ => false,
                };
                if should_evict {
                    match std::mem::replace(&mut guard.state, State::Idle) {
                        State::Ready(old) => (Some(old.recognizer), true),
                        _ => (None, false),
                    }
                } else {
                    (None, false)
                }
            }
            TrimUrgency::Aggressive => match &mut guard.state {
                State::Ready(_) => match std::mem::replace(&mut guard.state, State::Idle) {
                    State::Ready(old) => (Some(old.recognizer), true),
                    _ => (None, false),
                },
                State::Loading { evict_on_ready, .. } => {
                    *evict_on_ready = true;
                    (None, true)
                }
                State::Idle => (None, false),
            },
        };
        if matches!(guard.state, State::Idle) && evicted.is_some() {
            REAPER.store(false, Ordering::Relaxed);
        }
        (evicted, acted)
    }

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
    token: u64,
    active: bool,
}

impl<T> Drop for LoadingGuard<'_, T> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut guard = self.slot.lock();
        if matches!(guard.state, State::Loading { token, .. } if token == self.token) {
            guard.state = State::Idle;
        }
        drop(guard);
        self.slot.ready.notify_all();
    }
}

static SHARED: SharedSlot<Recognizer> = SharedSlot::new();

static REAPER: AtomicBool = AtomicBool::new(false);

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

pub fn touch() {
    SHARED.touch();
}

pub fn release() {
    SHARED.release();
}

pub fn loaded() -> bool {
    SHARED.loaded()
}

pub(crate) fn trim_slot_async<T: Send + Sync + 'static>(
    slot: &SharedSlot<T>,
    urgency: TrimUrgency,
) -> bool {
    let (evicted, acted) = slot.trim(urgency);
    if let Some(recognizer) = evicted {
        let spawned = std::thread::Builder::new()
            .name("mengren-voice-drop".to_owned())
            .spawn(move || drop(recognizer));
        if let Err(error) = spawned {
            tracing::warn!(%error, "failed to spawn offline speech drop thread");
        }
    }
    acted
}

pub fn trim_async(urgency: TrimUrgency) -> bool {
    let acted = trim_slot_async(&SHARED, urgency);
    if acted {
        tracing::info!(?urgency, "offline speech model trimmed");
    }
    acted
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

#[cfg(target_os = "android")]
pub const IDLE: Duration = Duration::from_secs(60);
#[cfg(not(target_os = "android"))]
pub const IDLE: Duration = Duration::from_secs(1800);

#[cfg(target_os = "android")]
const CHECK_EVERY: Duration = Duration::from_secs(10);
#[cfg(not(target_os = "android"))]
const CHECK_EVERY: Duration = Duration::from_secs(20);
