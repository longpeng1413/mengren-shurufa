use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

use qingjian_render::ThemeLibrary;

use super::DataDirs;

pub(super) type FileSnapshot = Vec<(PathBuf, Option<SystemTime>, u64)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReloadStamps {
    pub(super) dictionary_files: FileSnapshot,
    pub(super) themes_stamp: Option<u64>,
    pub(super) voice_lexicon_mtime: Option<SystemTime>,
    pub(super) voice_learned_mtime: Option<SystemTime>,
    pub(super) config_mtime: Option<SystemTime>,
    pub(super) phrase_mtimes: [Option<SystemTime>; 3],
    pub(super) code_files: FileSnapshot,
    pub(super) code_word_files: FileSnapshot,
}

impl ReloadStamps {
    pub(super) fn scan(config_path: &Path, dirs: &DataDirs, themes_dir: Option<&Path>) -> Self {
        let user_root = dirs.user_root.as_deref();
        Self {
            dictionary_files: dirs.dict_snapshot(),
            themes_stamp: themes_dir.map(ThemeLibrary::stamp),
            voice_lexicon_mtime: user_root
                .and_then(|dir| mtime(&qingjian_learning::voice_lexicon_path(dir))),
            voice_learned_mtime: user_root
                .and_then(|dir| mtime(&qingjian_learning::voice_learned_path(dir))),
            config_mtime: mtime(config_path),
            phrase_mtimes: user_root
                .map(|dir| {
                    [
                        mtime(&dir.join("phrase-sync.json")),
                        mtime(&dir.join("phrase-sync-hidden.json")),
                        mtime(&dir.join("phrase-sync-v2.json")),
                    ]
                })
                .unwrap_or_default(),
            code_files: dirs.code_snapshot(),
            code_word_files: dirs.code_word_snapshot(),
        }
    }
}

pub(super) fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
}

pub(super) struct BackgroundWatch {
    stop: Arc<(Mutex<bool>, Condvar)>,
    updates: Receiver<ReloadStamps>,
    worker: Option<JoinHandle<()>>,
}

impl BackgroundWatch {
    pub(super) fn spawn(
        config_path: PathBuf,
        dirs: DataDirs,
        themes_dir: Option<PathBuf>,
        initial: ReloadStamps,
        interval: Duration,
        wake: Box<dyn Fn() + Send>,
    ) -> Option<Self> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_flag = Arc::clone(&stop);
        let (tx, rx) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("qingjian-config-watch".to_owned())
            .spawn(move || {
                let mut last = initial;
                let (lock, condvar) = &*stop_flag;
                loop {
                    let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
                    if *guard {
                        break;
                    }
                    let (guard, _) = condvar
                        .wait_timeout(guard, interval)
                        .unwrap_or_else(PoisonError::into_inner);
                    if *guard {
                        break;
                    }
                    drop(guard);

                    let next = ReloadStamps::scan(&config_path, &dirs, themes_dir.as_deref());
                    if next != last {
                        last = next.clone();
                        if tx.send(next).is_err() {
                            break;
                        }
                        wake();
                    }
                }
            })
            .ok()?;
        Some(Self {
            stop,
            updates: rx,
            worker: Some(worker),
        })
    }

    pub(super) fn take_latest(&self) -> Option<ReloadStamps> {
        let mut latest = None;
        while let Ok(stamps) = self.updates.try_recv() {
            latest = Some(stamps);
        }
        latest
    }
}

impl Drop for BackgroundWatch {
    fn drop(&mut self) {
        let (lock, condvar) = &*self.stop;
        *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
        condvar.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SideEffect {
    ClipboardSync(bool),
    #[cfg(any(windows, test))]
    DefaultIme(bool),
}

type EffectRunner = Arc<Mutex<Box<dyn FnMut(SideEffect) + Send>>>;

pub(super) struct SideEffectQueue {
    tx: Option<mpsc::Sender<SideEffect>>,
    worker: Option<JoinHandle<()>>,
    runner: EffectRunner,
}

impl SideEffectQueue {
    pub(super) fn new() -> Self {
        Self::with_runner(Box::new(run_production_side_effect))
    }

    pub(super) fn with_runner(runner: Box<dyn FnMut(SideEffect) + Send>) -> Self {
        Self {
            tx: None,
            worker: None,
            runner: Arc::new(Mutex::new(runner)),
        }
    }

    pub(super) fn enqueue(&mut self, effect: SideEffect) {
        self.enqueue_with(effect, |task| {
            thread::Builder::new()
                .name("qingjian-reload-effects".to_owned())
                .spawn(task)
        });
    }

    fn enqueue_with(
        &mut self,
        effect: SideEffect,
        mut spawn: impl FnMut(Box<dyn FnOnce() + Send>) -> std::io::Result<JoinHandle<()>>,
    ) {
        if self.tx.is_none() {
            self.spawn_worker(&mut spawn);
        }
        let Some(tx) = &self.tx else {
            return;
        };
        if tx.send(effect).is_err() {
            tracing::warn!(
                ?effect,
                "reload side-effect worker exited unexpectedly; respawning"
            );
            self.tx = None;
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
            self.spawn_worker(&mut spawn);
            if let Some(tx) = &self.tx
                && tx.send(effect).is_err()
            {
                tracing::warn!(?effect, "reload side-effect worker failed after respawn");
                self.tx = None;
            }
        }
    }

    fn spawn_worker(
        &mut self,
        spawn: &mut impl FnMut(Box<dyn FnOnce() + Send>) -> std::io::Result<JoinHandle<()>>,
    ) {
        let (tx, rx) = mpsc::channel::<SideEffect>();
        let runner = Arc::clone(&self.runner);
        let task: Box<dyn FnOnce() + Send> = Box::new(move || {
            for item in rx {
                let mut guard = runner.lock().unwrap_or_else(PoisonError::into_inner);
                (guard)(item);
            }
        });
        match spawn(task) {
            Ok(worker) => {
                self.tx = Some(tx);
                self.worker = Some(worker);
            }
            Err(error) => {
                tracing::warn!(%error, "cannot spawn reload side-effect worker");
            }
        }
    }

    #[cfg(test)]
    pub(super) fn enqueue_with_spawner(
        &mut self,
        effect: SideEffect,
        spawn: impl FnMut(Box<dyn FnOnce() + Send>) -> std::io::Result<JoinHandle<()>>,
    ) {
        self.enqueue_with(effect, spawn);
    }

    #[cfg(test)]
    pub(super) fn has_sender(&self) -> bool {
        self.tx.is_some()
    }
}

impl Drop for SideEffectQueue {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(not(test))]
fn run_production_side_effect(effect: SideEffect) {
    match effect {
        SideEffect::ClipboardSync(enabled) => crate::clipboard_process::sync(enabled),
        #[cfg(windows)]
        SideEffect::DefaultIme(enabled) => crate::default_ime::apply(enabled),
    }
}

#[cfg(test)]
fn run_production_side_effect(_effect: SideEffect) {}
