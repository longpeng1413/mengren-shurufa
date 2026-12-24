//! 后台持久化队列的状态机、任务合并、有界背压与单线程工人循环。

use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::SystemTime;

use qingjian_core::Language;
use qingjian_core::storage::write_atomic_str;

use crate::encounter_log;
use crate::usage_stats;

/// 单路径待写文本的合并上限。统计折叠为快照，输入日志裁掉最旧行，生词时间线等待上一批落盘。
const MAX_PENDING_APPEND_BYTES: usize = 256 * 1024;

/// 队列中不同路径槽位的软上限；快照天然按路径 O(1) 去重，此上限防止极端随机路径撑爆内存。
const MAX_DISTINCT_PATHS: usize = 512;

pub(super) enum EncounterOp {
    Append(String),
    RemoveLanguage(Language),
}

pub(super) enum FileJob {
    /// 原子覆盖写整个文件。
    AtomicWrite(String),

    /// 按小时统计追加写。
    UsageAppend(String, Arc<std::sync::atomic::AtomicBool>),

    UsageSnapshot(String, Arc<std::sync::atomic::AtomicBool>),

    PanelUpdates(Vec<Box<dyn FnOnce() + Send>>),

    /// 生词本时间线的追加或按语言清理序列。
    EncounterOps(Vec<EncounterOp>),

    /// 输入日志 jsonl 追加写。
    LogAppend(String),

    /// 自定义合并落盘任务（同路径保留最新触发）。
    Custom(Box<dyn FnOnce() + Send>),
}

struct State {
    order: VecDeque<PathBuf>,

    jobs: HashMap<PathBuf, (FileJob, u64, u64)>,

    next_seq: u64,

    in_flight_seq: Option<u64>,

    in_flight_path: Option<PathBuf>,

    last_written: HashMap<PathBuf, Option<SystemTime>>,

    worker_dead: bool,

    #[cfg(test)]
    paused: usize,
}

pub(super) struct PersistQueue {
    inner: Arc<Shared>,

    enqueued: AtomicU64,
}

struct Shared {
    state: Mutex<State>,

    work_cv: Condvar,

    done_cv: Condvar,
}

impl PersistQueue {
    pub(super) fn spawn() -> Self {
        let inner = Arc::new(Shared {
            state: Mutex::new(State {
                order: VecDeque::new(),
                jobs: HashMap::new(),
                next_seq: 0,
                in_flight_seq: None,
                in_flight_path: None,
                last_written: HashMap::new(),
                worker_dead: false,
                #[cfg(test)]
                paused: 0,
            }),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
        });
        let worker_shared = Arc::clone(&inner);
        let spawned = thread::Builder::new()
            .name("qingjian-learning-persist".to_owned())
            .spawn(move || worker_loop(&worker_shared));
        if let Err(error) = spawned {
            inner
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .worker_dead = true;
            tracing::error!(%error, "Failed to spawn learning persistence worker thread");
        }
        Self {
            inner,
            enqueued: AtomicU64::new(0),
        }
    }

    pub(super) fn enqueue(&self, path: PathBuf, job: FileJob) {
        self.submit(path, job, || unreachable!("usage snapshot required"));
    }

    pub(super) fn enqueue_usage_append(
        &self,
        path: PathBuf,
        line: String,
        failed: Arc<std::sync::atomic::AtomicBool>,
        full_snapshot: impl FnOnce() -> String,
    ) {
        self.submit(path, FileJob::UsageAppend(line, failed), full_snapshot);
    }

    pub(super) fn enqueue_encounter_op(&self, path: PathBuf, op: EncounterOp) {
        self.enqueue(path, FileJob::EncounterOps(vec![op]));
    }

    pub(super) fn enqueue_log_append(&self, path: PathBuf, line: String) {
        let mut bounded = String::new();
        append_bounded(&mut bounded, &line, "input log");
        self.enqueue(path, FileJob::LogAppend(bounded));
    }

    fn submit(&self, path: PathBuf, job: FileJob, snapshot: impl FnOnce() -> String) {
        let shared = &self.inner;
        let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        // 同路径不兼容的操作等前一槽离队，不能以新任务覆盖旧操作。
        let mut encounter_fence = None;
        loop {
            let blocked = if state.worker_dead {
                state.in_flight_seq.is_some()
            } else if let Some((prior, first, _)) = state.jobs.get(&path) {
                let incompatible = !can_merge(prior, &job);
                if incompatible
                    && matches!(
                        (prior, &job),
                        (FileJob::EncounterOps(_), FileJob::EncounterOps(_))
                    )
                {
                    encounter_fence = Some(*first);
                }
                incompatible
            } else {
                state.jobs.len() >= MAX_DISTINCT_PATHS
            };
            if !blocked && encounter_fence.is_none_or(|seq| state.in_flight_seq != Some(seq)) {
                break;
            }
            state = shared
                .done_cv
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        state.next_seq += 1;
        let seq = state.next_seq;
        self.enqueued.fetch_add(1, Ordering::Relaxed);
        if state.worker_dead {
            state.in_flight_seq = Some(
                state
                    .jobs
                    .values()
                    .map(|(_, first, _)| *first)
                    .min()
                    .unwrap_or(seq),
            );
            state.in_flight_path = Some(path.clone());
            let pending = std::mem::take(&mut state.order);
            let mut jobs = std::mem::take(&mut state.jobs);
            drop(state);
            let mut written = Vec::with_capacity(pending.len() + 1);
            for pending_path in pending {
                if let Some((pending_job, _, _)) = jobs.remove(&pending_path) {
                    execute_caught(&pending_path, pending_job);
                    let mtime = file_mtime(&pending_path);
                    written.push((pending_path, mtime));
                }
            }
            execute_caught(&path, job);
            let mtime = file_mtime(&path);
            written.push((path, mtime));
            complete_batch(shared, written);
        } else if let Some((prior, _, last_seq)) = state.jobs.get_mut(&path) {
            merge(prior, job, snapshot);
            *last_seq = seq;
        } else {
            state.order.push_back(path.clone());
            state.jobs.insert(path, (job, seq, seq));
            shared.work_cv.notify_one();
        }
    }

    pub(super) fn flush_blocking(&self) {
        let shared = &self.inner;
        let state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
        let target = state.next_seq;
        self.wait_through(state, target);
    }

    pub(super) fn is_path_pending(&self, path: &Path) -> bool {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.jobs.contains_key(path) || state.in_flight_path.as_deref() == Some(path)
    }

    pub(super) fn last_written_mtime(&self, path: &Path) -> Option<SystemTime> {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.last_written.get(path).copied().flatten()
    }

    pub(super) fn record_written(&self, path: PathBuf, mtime: Option<SystemTime>) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.last_written.insert(path, mtime);
    }

    fn wait_through(&self, mut state: std::sync::MutexGuard<'_, State>, target: u64) {
        let shared = &self.inner;
        while !state.worker_dead
            && state
                .in_flight_seq
                .into_iter()
                .chain(state.jobs.values().map(|(_, first, _)| *first))
                .min()
                .is_some_and(|first| first <= target)
        {
            state = shared
                .done_cv
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        // spawn 失败时调用者同步执行，读回也要等该写入完成。
        while state.worker_dead && state.in_flight_seq.is_some_and(|first| first <= target) {
            state = shared
                .done_cv
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    #[cfg(test)]
    pub(super) fn enqueued_total(&self) -> u64 {
        self.enqueued.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn pause_for_test(&self) -> PauseGuard<'_> {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.paused += 1;
        PauseGuard { queue: self }
    }
}

#[cfg(test)]
pub(crate) struct PauseGuard<'a> {
    queue: &'a PersistQueue,
}

#[cfg(test)]
impl Drop for PauseGuard<'_> {
    fn drop(&mut self) {
        let mut state = self
            .queue
            .inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        state.paused = state.paused.saturating_sub(1);
        if state.paused == 0 {
            self.queue.inner.work_cv.notify_one();
        }
    }
}

fn append_bounded(buf: &mut String, incoming: &str, kind: &'static str) {
    if buf.len().saturating_add(incoming.len()) <= MAX_PENDING_APPEND_BYTES {
        buf.push_str(incoming);
        return;
    }
    tracing::warn!(
        kind,
        cap = MAX_PENDING_APPEND_BYTES,
        "Learning persistence append buffer saturated; trimming oldest lines"
    );
    if incoming.len() >= MAX_PENDING_APPEND_BYTES {
        buf.clear();
        if let Some(pos) = incoming.as_bytes()[incoming.len() - MAX_PENDING_APPEND_BYTES..]
            .iter()
            .position(|&byte| byte == b'\n')
        {
            buf.push_str(&incoming[incoming.len() - MAX_PENDING_APPEND_BYTES + pos + 1..]);
        }
        return;
    }
    let keep = MAX_PENDING_APPEND_BYTES - incoming.len();
    let drop_from = buf.len().saturating_sub(keep);
    if let Some(rel) = buf.as_bytes()[drop_from..]
        .iter()
        .position(|&byte| byte == b'\n')
    {
        buf.drain(..drop_from + rel + 1);
    } else {
        buf.clear();
    }
    buf.push_str(incoming);
}

fn encounter_size(ops: &[EncounterOp]) -> usize {
    ops.iter()
        .map(|op| match op {
            EncounterOp::Append(text) => text.len(),
            EncounterOp::RemoveLanguage(_) => 1,
        })
        .sum()
}

fn can_merge(prior: &FileJob, next: &FileJob) -> bool {
    match (prior, next) {
        (FileJob::PanelUpdates(a), FileJob::PanelUpdates(b)) => {
            a.len() + b.len() <= MAX_DISTINCT_PATHS
        }
        (FileJob::EncounterOps(a), FileJob::EncounterOps(b)) => {
            encounter_size(a).saturating_add(encounter_size(b)) <= MAX_PENDING_APPEND_BYTES
        }
        (
            FileJob::UsageSnapshot(..) | FileJob::UsageAppend(..),
            FileJob::UsageAppend(..) | FileJob::UsageSnapshot(..),
        )
        | (FileJob::AtomicWrite(_), FileJob::AtomicWrite(_))
        | (FileJob::LogAppend(_), FileJob::LogAppend(_))
        | (FileJob::Custom(_), FileJob::Custom(_)) => true,
        _ => false,
    }
}

fn merge(prior: &mut FileJob, job: FileJob, snapshot: impl FnOnce() -> String) {
    match (prior, job) {
        (slot @ FileJob::UsageSnapshot(..), FileJob::UsageAppend(_, failed)) => {
            *slot = FileJob::UsageSnapshot(snapshot(), failed);
        }
        (slot @ FileJob::UsageAppend(..), FileJob::UsageAppend(text, failed)) => {
            if let FileJob::UsageAppend(buf, _) = slot
                && buf.len().saturating_add(text.len()) <= MAX_PENDING_APPEND_BYTES
            {
                buf.push_str(&text);
            } else {
                *slot = FileJob::UsageSnapshot(snapshot(), failed);
            }
        }
        (FileJob::PanelUpdates(tasks), FileJob::PanelUpdates(more)) => tasks.extend(more),
        (FileJob::EncounterOps(ops), FileJob::EncounterOps(more)) => {
            for op in more {
                match (ops.last_mut(), op) {
                    (Some(EncounterOp::Append(text)), EncounterOp::Append(extra)) => {
                        text.push_str(&extra)
                    }
                    (_, op) => ops.push(op),
                }
            }
        }
        (FileJob::LogAppend(buf), FileJob::LogAppend(text)) => {
            append_bounded(buf, &text, "input log")
        }
        (prior, job) => *prior = job,
    }
}

struct WorkerExit<'a>(&'a Shared);

impl Drop for WorkerExit<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.worker_dead = true;
        state.in_flight_seq = None;
        state.in_flight_path = None;
        self.0.done_cv.notify_all();
    }
}

pub(super) fn file_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
}

pub(super) fn write_atomic_logged(path: &Path, content: &str) {
    if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty())
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        tracing::warn!(path = %path.display(), %error, "Failed to create directory for atomic persistence");
        return;
    }
    if let Err(error) = write_atomic_str(path, content) {
        tracing::warn!(path = %path.display(), %error, "Background atomic persistence failed");
    }
}

fn complete(shared: &Shared, path: PathBuf, mtime: Option<SystemTime>) {
    let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
    state.last_written.insert(path, mtime);
    state.in_flight_seq = None;
    state.in_flight_path = None;
    shared.done_cv.notify_all();
}

fn complete_batch(shared: &Shared, written: Vec<(PathBuf, Option<SystemTime>)>) {
    let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
    for (path, mtime) in written {
        state.last_written.insert(path, mtime);
    }
    state.in_flight_seq = None;
    state.in_flight_path = None;
    shared.done_cv.notify_all();
}

fn execute_caught(path: &Path, job: FileJob) {
    if let Err(payload) =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute_job(path, job)))
    {
        std::mem::forget(payload);
        tracing::error!("Learning persistence task panicked");
    }
}

fn worker_loop(shared: &Shared) {
    let _exit = WorkerExit(shared);
    loop {
        let (path, job) = {
            let mut state = shared.state.lock().unwrap_or_else(PoisonError::into_inner);
            loop {
                #[cfg(test)]
                if state.paused > 0 {
                    state = shared
                        .work_cv
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner);
                    continue;
                }
                if let Some(path) = state.order.pop_front()
                    && let Some((job, first_seq, _)) = state.jobs.remove(&path)
                {
                    state.in_flight_seq = Some(first_seq);
                    state.in_flight_path = Some(path.clone());
                    shared.done_cv.notify_all();
                    break (path, job);
                }
                state = shared
                    .work_cv
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        execute_caught(&path, job);
        let mtime = file_mtime(&path);
        complete(shared, path, mtime);
    }
}

fn execute_job(path: &Path, job: FileJob) {
    match job {
        FileJob::AtomicWrite(content) => {
            write_atomic_logged(path, &content);
        }
        FileJob::UsageAppend(lines, failed) => {
            if let Err(error) = usage_stats::append_raw(path, &lines) {
                failed.store(true, Ordering::Release);
                tracing::warn!(kind = ?error.kind(), "Background usage stats append failed");
            }
        }
        FileJob::UsageSnapshot(text, failed) => {
            if let Err(error) = write_atomic_str(path, &text) {
                failed.store(true, Ordering::Release);
                tracing::warn!(kind = ?error.kind(), "Background usage stats snapshot failed");
            }
        }
        FileJob::PanelUpdates(tasks) => {
            for task in tasks {
                execute_caught(path, FileJob::Custom(task));
            }
        }
        FileJob::EncounterOps(ops) => {
            for op in ops {
                match op {
                    EncounterOp::Append(lines) => {
                        if let Err(error) = encounter_log::append_raw(path, &lines) {
                            tracing::warn!(path = %path.display(), %error, "Background encounter log append failed");
                        }
                    }
                    EncounterOp::RemoveLanguage(language) => {
                        if let Err(error) = encounter_log::remove_language_sync(path, language) {
                            tracing::warn!(path = %path.display(), %error, "Background encounter log prune failed");
                        }
                    }
                }
            }
        }
        FileJob::LogAppend(lines) => {
            if let Err(error) = append_text_file(path, &lines) {
                tracing::warn!(path = %path.display(), %error, "Background input log append failed");
            }
        }
        FileJob::Custom(task) => task(),
    }
}

fn append_text_file(path: &Path, lines: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(lines.as_bytes())
}

#[cfg(test)]
#[path = "tests/queue.rs"]
mod tests;
