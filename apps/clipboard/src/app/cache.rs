//! 面板后台读取与素材解码。主线程只替换快照，加载素材由视口里实际构建的卡片触发。

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{self, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bamboo_slip::{Waker, tiny_skia::Pixmap};
use qingjian_clipboard::{
    ClipFilter, ClipItem, ClipKind, ClipStore, ClipboardError, FORMAT_FILE_SIZE, FORMAT_THUMBNAIL,
    format_size,
};

use super::SHOWN_ITEMS;
use crate::system;

/// 数据库忙时在后台多等一会儿：同步线程写库时面板不该空手回去。
const BUSY_ATTEMPTS: usize = 5;

#[derive(Default)]
struct Pending {
    query: Option<Query>,
    assets: Vec<ClipItem>,
}

pub(super) struct Query {
    pub(super) text: String,
    pub(super) filter: ClipFilter,
    pub(super) generation: u64,
}

pub(super) enum Result {
    Rows {
        query: Query,
        rows: Arc<[ClipItem]>,
        warm: Arc<[ClipItem]>,
    },
    Failed {
        query: Query,
    },
    Assets {
        icons: HashMap<String, Option<Arc<Pixmap>>>,
        pictures: HashMap<String, Arc<Pixmap>>,
        sizes: HashMap<String, String>,
    },
}

pub(super) struct Cache {
    pending: Arc<Mutex<Pending>>,
    notify: mpsc::SyncSender<()>,
    pub(super) results: mpsc::Receiver<Result>,
    requested_pictures: RefCell<HashSet<String>>,
    requested_icons: RefCell<HashSet<String>>,
}

/// 后台线程没有消息循环，取程序图标前也要先声明 COM 单元。
#[cfg(windows)]
struct ComApartment;

#[cfg(windows)]
impl ComApartment {
    fn enter() -> Option<Self> {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        // SAFETY: 成功的调用（含 S_FALSE）由 Drop 在同一线程配对 CoUninitialize。
        let result = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        result.ok().is_ok().then_some(Self)
    }
}

#[cfg(windows)]
impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: 与 enter 里成功的 CoInitializeEx 一一配对。
        unsafe { windows::Win32::System::Com::CoUninitialize() };
    }
}

/// SQLITE_BUSY 是别的连接正在写，退避重试；其他错误直接回去。
fn retry_busy<T>(
    mut run: impl FnMut() -> std::result::Result<T, ClipboardError>,
) -> std::result::Result<T, ClipboardError> {
    let mut delay = Duration::from_millis(10);
    let mut attempt = 0;
    loop {
        attempt += 1;
        match run() {
            Ok(value) => return Ok(value),
            Err(error) if error.is_busy() && attempt < BUSY_ATTEMPTS => {
                std::thread::sleep(delay);
                delay = (delay * 2).min(Duration::from_millis(120));
            }
            Err(error) => return Err(error),
        }
    }
}

/// 最近 200 条的共享快照；别的连接提交过才重新查。
fn refresh_warm(
    store: &ClipStore,
    warm: &mut Arc<[ClipItem]>,
    revision: &mut Option<i64>,
) -> std::result::Result<(), ClipboardError> {
    let latest = retry_busy(|| store.data_version())?;
    if *revision == Some(latest) {
        return Ok(());
    }
    let rows = retry_busy(|| store.search("", ClipFilter::All, SHOWN_ITEMS))?;
    *warm = rows.into();
    *revision = Some(latest);
    Ok(())
}

impl Cache {
    pub(super) fn spawn(database: PathBuf, waker: Waker) -> Option<Self> {
        let pending = Arc::new(Mutex::new(Pending::default()));
        let worker = pending.clone();
        let (notify, wake) = mpsc::sync_channel(1);
        let (send, results) = mpsc::channel();
        std::thread::Builder::new()
            .name("clipboard-panel-cache".into())
            .spawn(move || {
                #[cfg(windows)]
                let _com = ComApartment::enter();
                let store = match ClipStore::open_read_only(&database) {
                    Ok(store) => store,
                    Err(error) => {
                        tracing::warn!(%error, "Clipboard cache could not open its read connection");
                        drop(send);
                        waker.wake();
                        return;
                    }
                };
                let mut warm: Arc<[ClipItem]> = Arc::default();
                let mut revision = None;
                while wake.recv().is_ok() {
                    let Ok(mut request) = worker.lock() else {
                        return;
                    };
                    let batch = std::mem::take(&mut *request);
                    drop(request);
                    if let Some(query) = batch.query {
                        let rows = refresh_warm(&store, &mut warm, &mut revision).and_then(|()| {
                            if query.text.is_empty() && query.filter == ClipFilter::All {
                                Ok(Arc::clone(&warm))
                            } else {
                                retry_busy(|| store.search(&query.text, query.filter, SHOWN_ITEMS))
                                    .map(Arc::from)
                            }
                        });
                        let sent = match rows {
                            Ok(rows) => send.send(Result::Rows {
                                query,
                                rows,
                                warm: warm.clone(),
                            }),
                            Err(error) => {
                                tracing::warn!(%error, "Clipboard cache query failed");
                                send.send(Result::Failed { query })
                            }
                        };
                        if sent.is_err() {
                            return;
                        }
                        waker.wake();
                    }
                    if !batch.assets.is_empty() {
                        let result = load_assets(&store, batch.assets);
                        if send.send(result).is_err() {
                            return;
                        }
                        waker.wake();
                    }
                }
            })
            .inspect_err(|error| tracing::warn!(%error, "Clipboard cache worker could not start"))
            .ok()?;
        Some(Self {
            pending,
            notify,
            results,
            requested_icons: RefCell::default(),
            requested_pictures: RefCell::default(),
        })
    }

    /// 把查询排给后台；返回 `false` 表示后台线程已经不在了，调用方该退回同步读。
    pub(super) fn query(&self, text: &str, filter: ClipFilter, generation: u64) -> bool {
        let Ok(mut pending) = self.pending.lock() else {
            return false;
        };
        pending.query = Some(Query {
            text: text.to_owned(),
            filter,
            generation,
        });
        !matches!(self.notify.try_send(()), Err(TrySendError::Disconnected(_)))
    }

    pub(super) fn assets(&self, item: &ClipItem) {
        // macOS 的图标要在主线程取，缓存线程只负责图片与大小。
        let icon = cfg!(not(target_os = "macos"))
            && !item.source.is_empty()
            && self
                .requested_icons
                .borrow_mut()
                .insert(item.source.clone());
        let image = matches!(item.kind, ClipKind::Image | ClipKind::Files)
            && self.requested_pictures.borrow_mut().insert(item.id.clone());
        if (icon || image)
            && let Ok(mut pending) = self.pending.lock()
        {
            let request = ClipItem {
                id: item.id.clone(),
                source: if icon {
                    item.source.clone()
                } else {
                    String::new()
                },
                kind: if image { item.kind } else { ClipKind::Text },
                text: String::new(),
                updated_at: 0,
            };
            pending.assets.push(request);
            let _ = self.notify.try_send(());
        }
    }

    pub(super) fn reset_assets(&self) {
        self.requested_pictures.borrow_mut().clear();
        self.requested_icons.borrow_mut().clear();
    }
}

#[cfg(test)]
pub(super) fn test_cache() -> (mpsc::Sender<Result>, Cache) {
    let (notify, _) = mpsc::sync_channel(1);
    let (send, results) = mpsc::channel();
    (
        send,
        Cache {
            pending: Arc::new(Mutex::new(Pending::default())),
            notify,
            results,
            requested_icons: RefCell::default(),
            requested_pictures: RefCell::default(),
        },
    )
}

fn load_assets(store: &ClipStore, items: Vec<ClipItem>) -> Result {
    let mut icons = HashMap::new();
    let mut pictures = HashMap::new();
    let mut sizes = HashMap::new();
    for item in items {
        if item.kind == ClipKind::Image {
            if let Some(picture) = store
                .format(&item.id, FORMAT_THUMBNAIL)
                .ok()
                .flatten()
                .and_then(|png| Pixmap::decode_png(&png).ok())
            {
                pictures.insert(item.id.clone(), Arc::new(picture));
            }
            if let Ok(Some((w, h, bytes))) = store.image_info(&item.id) {
                sizes.insert(
                    item.id.clone(),
                    format!("{w} × {h} · {}", format_size(bytes)),
                );
            }
        }
        if item.kind == ClipKind::Files
            && let Some(bytes) = store
                .format(&item.id, FORMAT_FILE_SIZE)
                .ok()
                .flatten()
                .and_then(|text| std::str::from_utf8(&text).ok()?.parse::<u64>().ok())
        {
            sizes.insert(item.id, format_size(bytes));
        }
        if !item.source.is_empty() {
            icons.insert(
                item.source.clone(),
                system::load_icon(&item.source).map(Arc::new),
            );
        }
    }
    Result::Assets {
        icons,
        pictures,
        sizes,
    }
}
