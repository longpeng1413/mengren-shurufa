//! 单线程后台写后持久化队列：将学习、统计与时间线落盘从打字/切焦点热路径彻底剥离。
//!
//! - 同路径快照（词频、面板常用、紧凑统计、语音纠错）原地合并去重，队列里最多只留最新一份；
//! - 追加型记录（小时统计、生词时间线、输入日志）在有界缓冲区内合并批量写入，超出有界背压阈值时
//!   统计折叠为完整快照，输入日志裁除旧缓冲，生词时间线等待队列腾出空间；
//! - [`flush_blocking`] 提供时代栅栏同步，保证进程退出、`Drop`、导出或清空前零数据丢失。

mod queue;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::SystemTime;

use qingjian_core::Language;

use self::queue::{EncounterOp, FileJob, PersistQueue, file_mtime, write_atomic_logged};

static GLOBAL_QUEUE: OnceLock<PersistQueue> = OnceLock::new();

fn queue() -> &'static PersistQueue {
    GLOBAL_QUEUE.get_or_init(PersistQueue::spawn)
}

/// 阻塞等待调用时刻之前入队的全部持久化任务落盘完成。
/// 后台队列尚未启动或当前无待写任务时直接返回，零额外开销。
pub fn flush_blocking() {
    if let Some(q) = GLOBAL_QUEUE.get() {
        q.flush_blocking();
    }
}

pub fn is_path_pending(path: &Path) -> bool {
    GLOBAL_QUEUE.get().is_some_and(|q| q.is_path_pending(path))
}

pub fn last_written_mtime(path: &Path) -> Option<SystemTime> {
    GLOBAL_QUEUE.get().and_then(|q| q.last_written_mtime(path))
}

pub(crate) fn write_atomic_tracked(path: &Path, content: &str) {
    write_atomic_logged(path, content);
    if let Some(q) = GLOBAL_QUEUE.get() {
        q.record_written(path.to_path_buf(), file_mtime(path));
    }
}

/// 投递整文件原子替换任务（`write_atomic_str`）；同路径尚未落盘的旧任务会被原地覆盖去重。
pub fn write_atomic_async(path: PathBuf, content: String) {
    queue().enqueue(path, FileJob::AtomicWrite(content));
}

/// 投递 `usage-hourly.tsv` 单行追加任务；连续追加自动合并，若积压超出有界背压上限则折叠为 `full_snapshot` 原子写。
pub(crate) fn append_usage_async(
    path: PathBuf,
    line: String,
    failed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    full_snapshot: impl FnOnce() -> String,
) {
    queue().enqueue_usage_append(path, line, failed, full_snapshot);
}

/// 投递 `vocab-log.tsv` 追加行（保序合并，带背压上限）。
pub(crate) fn append_encounters_async(path: PathBuf, lines: String) {
    if lines.is_empty() {
        return;
    }
    queue().enqueue_encounter_op(path, EncounterOp::Append(lines));
}

/// 投递 `vocab-log.tsv` 删除指定语言的操作（与前序追加严格保序）。
pub(crate) fn remove_encounter_language_async(path: PathBuf, language: Language) {
    queue().enqueue_encounter_op(path, EncounterOp::RemoveLanguage(language));
}

/// 投递 `input-log.jsonl` 追加行（合并批量写，带背压上限）。
pub(crate) fn append_input_log_async(path: PathBuf, line: String) {
    if line.is_empty() {
        return;
    }
    queue().enqueue_log_append(path, line);
}

pub(crate) fn update_panel_async(path: PathBuf, update: Box<dyn FnOnce() + Send>) {
    queue().enqueue(path, FileJob::PanelUpdates(vec![update]));
}

pub(crate) fn write_usage_async(
    path: PathBuf,
    text: String,
    failed: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    queue().enqueue(path, FileJob::UsageSnapshot(text, failed));
}

/// 投递自定义后台落盘闭包（用于 `VocabularyBook` 双边文件合并保存）；同键旧任务若尚未执行会被最新任务替代。
pub(crate) fn run_coalesced_async(key: PathBuf, task: Box<dyn FnOnce() + Send>) {
    queue().enqueue(key, FileJob::Custom(task));
}

#[cfg(test)]
pub(crate) fn enqueued_total() -> u64 {
    GLOBAL_QUEUE.get().map_or(0, PersistQueue::enqueued_total)
}

#[cfg(test)]
pub(crate) fn pause_worker_for_test() -> queue::PauseGuard<'static> {
    queue().pause_for_test()
}
