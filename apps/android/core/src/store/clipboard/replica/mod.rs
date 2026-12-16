//! [`HistoryReplica`]：同步看到的安卓剪贴板历史。历史文件只有文字、图片和秒级时刻，同步要的 id、毫秒和删除标记记在旁边的状态文件里。
//! 面板和监听是直接改历史文件的，所以对账以文件元数据为界；缓存命中的读请求不再重读历史或图片。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use qingjian_clipboard_sync::record::{clamp_future_time, content_id};
use qingjian_clipboard_sync::{Record, RecordKind, Replica, Stamp, SyncError};
use qingjian_core::storage::write_atomic_str;
use qingjian_learning::{
    CLIPBOARD_FILE, ClipboardEntry, ClipboardHistory, MAX_CLIPBOARD_TEXT_CHARS,
};
use serde::{Deserialize, Serialize};

use super::{GENERATION, LOCK};

const STATE_FILE: &str = "clipboard-sync-state.json";

/// 状态文件最多记多少条，再旧的不再比较。
const MAX_STATE: usize = 5000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Live,
    Deleted,
    Forgotten,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Known {
    /// 毫秒。
    at: i64,

    status: Status,

    kind: RecordKind,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct State {
    items: HashMap<String, Known>,

    /// 图片文件名到 id：id 要读整张图算，算过就记下。文件名按内容取，不会变。
    image_ids: HashMap<String, String>,
}

/// 历史与状态文件的轻量签名；只有它们变了才重新对账。
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileMark {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

fn file_mark(path: &Path) -> Option<FileMark> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|metadata| FileMark {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        #[cfg(unix)]
        dev: metadata.dev(),
        #[cfg(unix)]
        ino: metadata.ino(),
        #[cfg(unix)]
        ctime_nsec: metadata.ctime_nsec(),
    })
}

#[derive(Default)]
struct Cache {
    ready: bool,

    history_mark: Option<FileMark>,

    state_mark: Option<FileMark>,

    generation: u64,

    history: ClipboardHistory,

    state: State,

    /// 刷新时一次性建立的 `id -> history.entries() 下标` 映射，消除 `record_size` / `record` 的 O(N²) 线性扫描。
    live_index: HashMap<String, usize>,
}

pub struct HistoryReplica {
    directory: PathBuf,

    limit: usize,

    cache: Mutex<Cache>,
}

fn storage(error: impl std::fmt::Display) -> SyncError {
    SyncError::Storage(error.to_string())
}

fn now_millis() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

fn load_state(directory: &Path) -> State {
    std::fs::read(directory.join(STATE_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_state(directory: &Path, state: &State) -> Result<(), SyncError> {
    let text = serde_json::to_string(state).map_err(storage)?;
    write_atomic_str(&directory.join(STATE_FILE), &text).map_err(storage)?;
    GENERATION.fetch_add(1, Ordering::Release);
    Ok(())
}

fn entry_id(
    history: &ClipboardHistory,
    entry: &ClipboardEntry,
    state: &mut State,
) -> Option<String> {
    let Some(name) = &entry.image else {
        return Some(content_id(RecordKind::Text, entry.text.as_bytes()));
    };
    if let Some(id) = state.image_ids.get(name) {
        return Some(id.clone());
    }
    let bytes = std::fs::read(history.image_path(entry)?).ok()?;
    let id = content_id(RecordKind::Image, &bytes);
    state.image_ids.insert(name.clone(), id.clone());
    Some(id)
}

/// 用户在面板里删掉第 `index` 条之前调：这才是要传给别的设备的删除。
pub(super) fn mark_deleted(directory: &Path, index: usize) {
    let history = ClipboardHistory::open(directory);
    let mut state = load_state(directory);
    let Some(entry) = history.entries().get(index) else {
        return;
    };
    let Some(id) = entry_id(&history, entry, &mut state) else {
        return;
    };
    state.items.insert(
        id,
        Known {
            at: now_millis(),
            status: Status::Deleted,
            kind: if entry.image.is_some() {
                RecordKind::Image
            } else {
                RecordKind::Text
            },
        },
    );
    if let Err(error) = save_state(directory, &state) {
        tracing::warn!(%error, "clipboard sync state not saved");
    }
}

impl HistoryReplica {
    /// 返回已保存图片的路径，避免通过 JNI 再复制整张图片。
    pub fn image_path(&self, id: &str) -> Option<PathBuf> {
        let _guard = LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.refresh(&mut cache).ok()?;
        let index = *cache.live_index.get(id)?;
        let entry = cache.history.entries().get(index)?;
        entry
            .image
            .as_ref()
            .and_then(|_| cache.history.image_path(entry))
    }

    pub fn new(directory: &Path, limit: usize) -> Self {
        Self {
            directory: directory.to_owned(),
            limit,
            cache: Mutex::new(Cache::default()),
        }
    }

    fn open(&self) -> Result<ClipboardHistory, SyncError> {
        let mut history = ClipboardHistory::open(&self.directory);
        history.set_limit(self.limit).map_err(storage)?;
        Ok(history)
    }

    fn rebuild_live_index(cache: &mut Cache) {
        let Cache {
            history,
            state,
            live_index,
            ..
        } = cache;
        live_index.clear();
        for (index, entry) in history.entries().iter().enumerate() {
            if let Some(id) = entry_id(history, entry, state) {
                live_index.entry(id).or_insert(index);
            }
        }
    }

    /// 命中缓存时只检查两个文件的元数据和写盘代次，不解析历史或图片。
    fn refresh(&self, cache: &mut Cache) -> Result<(), SyncError> {
        let history_path = self.directory.join(CLIPBOARD_FILE);
        let state_path = self.directory.join(STATE_FILE);
        let history_mark = file_mark(&history_path);
        let state_mark = file_mark(&state_path);
        if cache.ready
            && cache.generation == GENERATION.load(Ordering::Acquire)
            && cache.history_mark == history_mark
            && cache.state_mark == state_mark
        {
            return Ok(());
        }
        let history = self.open()?;
        let mut state = load_state(&self.directory);
        let before = state.clone();
        self.reconcile(&history, &mut state);
        if state != before {
            save_state(&self.directory, &state)?;
        }
        cache.history = history;
        cache.state = state;
        Self::rebuild_live_index(cache);
        cache.history_mark = file_mark(&history_path);
        cache.state_mark = file_mark(&state_path);
        cache.generation = GENERATION.load(Ordering::Acquire);
        cache.ready = true;
        Ok(())
    }

    /// 让状态和历史文件对上。
    fn reconcile(&self, history: &ClipboardHistory, state: &mut State) {
        let mut live = HashMap::new();
        for entry in history.entries() {
            let Some(id) = entry_id(history, entry, state) else {
                continue;
            };
            let previous = state.items.get(&id);
            // 记的毫秒和历史的秒对得上才算数，对不上是本机后来又复制了一次
            let at = previous
                .filter(|known| known.at.div_euclid(1000) == entry.at)
                .map_or(entry.at * 1000, |known| known.at);
            // 面板刚删、历史还没写完的那一刻不会走到这里：删除和对账都在同一把锁里
            let kind = if entry.image.is_some() {
                RecordKind::Image
            } else {
                RecordKind::Text
            };
            live.insert(
                id,
                Known {
                    at,
                    status: Status::Live,
                    kind,
                },
            );
        }
        let now = now_millis();
        for (id, known) in &mut state.items {
            if known.status == Status::Live && !live.contains_key(id) {
                known.status = Status::Forgotten;
                known.at = now;
            }
        }
        state.items.extend(live);
        let live_images: HashSet<String> = history
            .entries()
            .iter()
            .filter_map(|entry| entry.image.clone())
            .collect();
        state.image_ids.retain(|name, _| live_images.contains(name));
        if state.items.len() > MAX_STATE {
            let mut order: Vec<_> = state
                .items
                .iter()
                .map(|(id, known)| (known.at, id.clone()))
                .collect();
            order.sort();
            for (_, id) in order.iter().take(order.len() - MAX_STATE) {
                state.items.remove(id);
            }
        }
    }

    fn set_status(&self, state: &mut State, record: &Record, status: Status) {
        state.items.insert(
            record.stamp.id.clone(),
            Known {
                at: record.stamp.at,
                status,
                kind: record.kind,
            },
        );
    }
}

impl Replica for HistoryReplica {
    fn stamps(&self) -> Result<Vec<Stamp>, SyncError> {
        let _guard = LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.refresh(&mut cache)?;
        Ok(cache
            .state
            .items
            .iter()
            .map(|(id, known)| Stamp {
                id: id.clone(),
                at: known.at,
                deleted: known.status != Status::Live,
                forgotten: known.status == Status::Forgotten,
            })
            .collect())
    }

    fn contains(&self, id: &str) -> Result<bool, SyncError> {
        self.record_size(id).map(|size| size.is_some())
    }

    fn record_size(&self, id: &str) -> Result<Option<usize>, SyncError> {
        let _guard = LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.refresh(&mut cache)?;
        let Some(known) = cache.state.items.get(id) else {
            return Ok(None);
        };
        if known.status != Status::Live {
            return Ok(Some(0));
        }
        let Some(&index) = cache.live_index.get(id) else {
            return Ok(None);
        };
        let Some(entry) = cache.history.entries().get(index) else {
            return Ok(None);
        };
        if entry.image.is_some() {
            let Some(path) = cache.history.image_path(entry) else {
                return Ok(None);
            };
            let metadata = match std::fs::metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    tracing::warn!(%id, path = %path.display(), "android clipboard image missing on disk, skipping in sync");
                    return Ok(None);
                }
                Err(error) => return Err(storage(error)),
            };
            return Ok(Some(usize::try_from(metadata.len()).unwrap_or(usize::MAX)));
        }
        Ok(Some(entry.text.len()))
    }

    fn record(&self, id: &str) -> Result<Option<Record>, SyncError> {
        let _guard = LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.refresh(&mut cache)?;
        let Some(known) = cache.state.items.get(id).cloned() else {
            return Ok(None);
        };
        if known.status != Status::Live {
            let stamp = Stamp {
                id: id.to_owned(),
                at: known.at,
                deleted: true,
                forgotten: known.status == Status::Forgotten,
            };
            return Ok(Some(Record::tombstone(stamp, known.kind)));
        }
        let Some(&index) = cache.live_index.get(id) else {
            return Ok(None);
        };
        let Some(entry) = cache.history.entries().get(index) else {
            return Ok(None);
        };
        let Some(name) = &entry.image else {
            return Ok(Some(Record::text(entry.text.clone(), known.at)));
        };
        let Some(path) = cache.history.image_path(entry) else {
            return Ok(None);
        };
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!(%id, path = %path.display(), "android clipboard image missing on disk, skipping record read");
                return Ok(None);
            }
            Err(error) => return Err(storage(error)),
        };
        let extension = name.rsplit('.').next().unwrap_or("png").to_owned();
        Ok(Some(Record::image(bytes, extension, known.at)))
    }

    fn apply(&mut self, mut record: Record) -> Result<(), SyncError> {
        let _guard = LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        self.refresh(&mut cache)?;
        cache.ready = false;
        record.stamp.at = clamp_future_time(record.stamp.at, now_millis());
        let seconds = record.stamp.at.div_euclid(1000);
        {
            let Cache { history, state, .. } = &mut *cache;
            if record.stamp.deleted {
                let position = (0..history.entries().len()).find(|index| {
                    let entry = history.entries()[*index].clone();
                    entry_id(history, &entry, state).as_deref() == Some(&record.stamp.id)
                });
                if let Some(index) = position {
                    history.remove(index).map_err(storage)?;
                    GENERATION.fetch_add(1, Ordering::Release);
                }
                self.set_status(state, &record, Status::Deleted);
            } else {
                let stored = match record.kind {
                    RecordKind::Text if record.text.chars().count() > MAX_CLIPBOARD_TEXT_CHARS => {
                        false
                    }
                    RecordKind::Text => {
                        let stored = history
                            .merge_text_at(&record.text, seconds)
                            .map_err(storage)?;
                        if stored {
                            GENERATION.fetch_add(1, Ordering::Release);
                        }
                        stored
                    }
                    RecordKind::Image => {
                        let before: HashSet<String> = history
                            .entries()
                            .iter()
                            .filter_map(|entry| entry.image.clone())
                            .collect();
                        let stored = history
                            .merge_image_at(&record.image, &record.extension, seconds)
                            .map_err(storage)?;
                        if stored {
                            GENERATION.fetch_add(1, Ordering::Release);
                            for entry in history.entries() {
                                let Some(name) = &entry.image else {
                                    continue;
                                };
                                if !before.contains(name) {
                                    state
                                        .image_ids
                                        .insert(name.clone(), record.stamp.id.clone());
                                }
                            }
                        }
                        stored
                    }
                };
                // 太长存不下的记成不要了：截断后 id 对不上，不这样每一轮都会再要一次
                let status = if stored {
                    Status::Live
                } else {
                    Status::Forgotten
                };
                self.set_status(state, &record, status);
            }
        }
        save_state(&self.directory, &cache.state)?;
        Self::rebuild_live_index(&mut cache);
        cache.history_mark = file_mark(&self.directory.join(CLIPBOARD_FILE));
        cache.state_mark = file_mark(&self.directory.join(STATE_FILE));
        cache.generation = GENERATION.load(Ordering::Acquire);
        cache.ready = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
