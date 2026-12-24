//! 面板的状态与消息：后台线程送来的复制与快捷键在 `wake` 里处理，选中一条就藏起面板、粘贴回原窗口。

mod cache;
mod devices;
mod editing;
mod items;
mod menu;
mod message;
mod phrases;
mod signal;
mod window;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bamboo_slip::tiny_skia::Pixmap;
use bamboo_slip::{Accent, FamilyId, TextEdit, Waker, WindowCommand};
use qingjian_clipboard::{ClipFilter, ClipItem, ClipSettings, ClipStore, ClipboardError, Edge};

use crate::link::{Pairing, SyncLink};
use crate::system::{self, Neon, Signal};

pub use editing::Editing;
pub use menu::{MENU_EDIT, OpenedMenu};
pub use message::Message;

/// 面板最多列多少条，再多靠搜索。
const SHOWN_ITEMS: usize = 200;

/// 后台缓存线程失败或断开后至少隔这么久再重建，数据库持续不可用时不会每次刷新都起线程。
const CACHE_RESTART_DELAY: Duration = Duration::from_secs(2);

#[cfg(windows)]
const RECONNECT_DEBOUNCE: Duration = Duration::from_secs(2);

pub struct ClipboardApp {
    pub(crate) showing_phrases: bool,
    pub(crate) phrases: Vec<qingjian_learning::Phrase>,
    store: ClipStore,
    database: PathBuf,
    cache: Option<cache::Cache>,
    /// 后台缓存线程停了的时候按它重新拉起。
    waker: Option<Waker>,
    /// 后台缓存线程失败或断开后，最早什么时候可以重建。
    cache_restart_at: Option<Instant>,
    /// 每次查询递增；后台回包按它丢弃过期的。
    query_generation: u64,
    warm_items: Arc<[ClipItem]>,

    edge: Edge,

    /// 暂停记录中，面板上写一句，免得以为坏了。
    pub(crate) paused: bool,

    /// 命令行指定了方向：配置里的不算。
    fixed_edge: bool,

    /// 交给监听线程的配置，开窗后取走。
    watch: Option<system::Watch>,

    signals: Option<Receiver<Signal>>,

    pub(crate) search: TextEdit,

    pub(crate) filter: ClipFilter,

    pub(crate) items: Arc<[ClipItem]>,

    pub(crate) selected: usize,

    pub(crate) menu: Option<OpenedMenu>,

    pub(crate) editing: Option<Editing>,

    /// 卡片上的缩略图，按条目 id。
    pub(crate) thumbnails: HashMap<String, Arc<Pixmap>>,

    /// 文件的总大小、图片的尺寸与大小（已写成给人看的样子），按条目 id；不知道的没有。
    pub(crate) size_labels: HashMap<String, String>,

    /// 来源程序的图标，按程序路径；取不到的也记下，不反复取。
    pub(crate) icons: RefCell<HashMap<String, Option<Arc<Pixmap>>>>,

    pub(crate) mono: FamilyId,

    pub(crate) icon_font: FamilyId,

    pub(crate) ui_font: FamilyId,

    pub(crate) dark: bool,

    /// 命令行指定的外观；有它就不跟系统。
    forced_dark: Option<bool>,

    pub(crate) accent: Accent,

    /// 窗口开了亚克力材质。
    pub(crate) acrylic: bool,

    /// 滚动位置按滚动区的 key 记：换一下 key，下次打开或换筛选时就回到开头。
    pub(crate) list_generation: u64,

    visible: bool,

    /// 呼出时还按着的快捷键主键。面板比手快：按键重复会直接打进搜索框，松开之前都不算打字。
    held_key: Option<u32>,

    /// 呼出面板前的前台窗口，粘贴回它。
    target: isize,

    command: Option<WindowCommand>,

    pub(crate) link: SyncLink,

    neon: Neon,

    /// 同步时亮霓虹灯。
    neon_on: bool,

    /// 上次的配置，看同步相关的键变了没有。
    settings: ClipSettings,

    /// 配置文件，改设备名时写。
    config: Option<PathBuf>,

    pub(crate) showing_devices: bool,

    pub(crate) name_edit: TextEdit,

    pub(crate) pairing: Pairing,

    /// 配对的结果，显示在设备页。
    pub(crate) pair_status: String,

    pub(crate) private_deliveries: HashMap<String, bool>,

    #[cfg(windows)]
    last_reconnect_at: Option<Instant>,

    #[cfg(all(test, windows))]
    reconnect_count: usize,
}

impl ClipboardApp {
    pub fn new(
        store: ClipStore,
        database: &Path,
        watch: system::Watch,
        forced_edge: Option<Edge>,
        forced_dark: Option<bool>,
        acrylic: bool,
    ) -> Self {
        let settings = watch.settings.clone();
        let config = watch.path.clone();
        Self {
            showing_phrases: false,
            phrases: Vec::new(),
            store,
            database: database.to_owned(),
            cache: None,
            waker: None,
            cache_restart_at: None,
            query_generation: 0,
            warm_items: Arc::default(),
            link: SyncLink::new(database, config.as_deref()),
            neon: Neon::spawn(),
            neon_on: settings.sync_neon,
            name_edit: TextEdit::new(settings.device_name.as_str()),
            settings,
            config,
            showing_devices: false,
            pairing: Pairing::Idle,
            pair_status: String::new(),
            private_deliveries: HashMap::new(),
            paused: watch.settings.paused,
            edge: forced_edge.unwrap_or(watch.settings.edge),
            fixed_edge: forced_edge.is_some(),
            watch: Some(watch),
            signals: None,
            search: TextEdit::new(""),
            filter: ClipFilter::All,
            items: Arc::default(),
            selected: 0,
            menu: None,
            editing: None,
            thumbnails: HashMap::new(),
            size_labels: HashMap::new(),
            icons: RefCell::new(HashMap::new()),
            mono: FamilyId::default(),
            icon_font: FamilyId::default(),
            ui_font: FamilyId::default(),
            dark: forced_dark.unwrap_or(false),
            forced_dark,
            accent: system_accent(),
            acrylic,
            list_generation: 0,
            visible: false,
            target: 0,
            held_key: None,
            command: None,
            #[cfg(windows)]
            last_reconnect_at: None,
            #[cfg(all(test, windows))]
            reconnect_count: 0,
        }
    }

    fn reload(&mut self) {
        self.query_generation = self.query_generation.wrapping_add(1);
        let generation = self.query_generation;
        if let Some(cache) = &self.cache
            && cache.query(self.search.text(), self.filter, generation)
        {
            return;
        }
        if self.cache.is_some() {
            tracing::warn!("Clipboard cache worker stopped; reading synchronously");
            self.cache_stopped();
        }
        let result = self
            .store
            .search(self.search.text(), self.filter, SHOWN_ITEMS);
        self.accept_search(result);
        self.respawn_cache();
    }

    /// 主线程同步查询的兜底：失败时保留现有列表，不清空面板。
    fn accept_search(
        &mut self,
        result: std::result::Result<Vec<ClipItem>, ClipboardError>,
    ) -> bool {
        match result {
            Ok(items) => {
                self.accept_items(items.into());
                true
            }
            Err(error) => {
                tracing::warn!(%error, "Clipboard synchronous search failed");
                false
            }
        }
    }

    fn cache_stopped(&mut self) {
        self.cache = None;
        self.cache_restart_at = Some(Instant::now() + CACHE_RESTART_DELAY);
    }

    /// 后台缓存线程不在时按冷却时间重建。
    fn respawn_cache(&mut self) {
        if self.database == Path::new(":memory:") {
            return;
        }
        let now = Instant::now();
        if self.cache_restart_at.is_some_and(|at| now < at) {
            return;
        }
        let Some(waker) = self.waker.clone() else {
            return;
        };
        match cache::Cache::spawn(self.database.clone(), waker) {
            Some(cache) => {
                self.cache = Some(cache);
                self.cache_restart_at = None;
            }
            None => self.cache_restart_at = Some(now + CACHE_RESTART_DELAY),
        }
    }

    fn accept_items(&mut self, items: Arc<[ClipItem]>) {
        let anchor = self.items.get(self.selected).map(|item| item.id.clone());
        self.items = items;
        self.selected = anchor
            .as_ref()
            .and_then(|id| self.items.iter().position(|item| item.id == *id))
            .unwrap_or_else(|| self.selected.min(self.items.len().saturating_sub(1)));
        if let Some(menu) = &mut self.menu {
            if let Some(index) = self.items.iter().position(|item| item.id == menu.id) {
                menu.index = index;
            } else {
                self.menu = None;
            }
        }
    }

    pub(crate) fn request_assets(&self, item: &ClipItem) {
        // macOS 的图标只能在主线程画，见视口里真正建出来的卡片按需取。
        #[cfg(target_os = "macos")]
        if !item.source.is_empty() && !self.icons.borrow().contains_key(&item.source) {
            let icon = system::load_icon(&item.source).map(Arc::new);
            self.icons.borrow_mut().insert(item.source.clone(), icon);
        }
        if let Some(cache) = &self.cache {
            cache.assets(item);
        }
    }

    fn move_selection(&mut self, forward: bool) {
        let last = self.items.len().saturating_sub(1);
        self.selected = if forward {
            (self.selected + 1).min(last)
        } else {
            self.selected.saturating_sub(1)
        };
    }

    /// 呼出用的主键还没松开；松开过一次就不再看。
    fn hotkey_still_held(&mut self) -> bool {
        let held = self.held_key.is_some_and(system::key_down);
        if !held {
            self.held_key = None;
        }
        held
    }

    pub(crate) fn horizontal(&self) -> bool {
        !cfg!(windows) && self.edge.horizontal()
    }

    fn hide(&mut self) {
        self.visible = false;
        self.menu = None;
        self.editing = None;
        self.showing_phrases = false;
        // 下次呼出回到列表；显示着的配对码也随之作废
        if self.showing_devices {
            self.close_devices();
        }
        self.command = Some(WindowCommand::Hide);
    }

    /// 主动收起：焦点还给原窗口。点到别处收起时不走这里，焦点已经在用户点的窗口上。
    fn dismiss(&mut self) {
        self.hide();
        system::refocus(self.target);
    }
}

fn system_accent() -> Accent {
    Accent::system().unwrap_or(Accent::FLUENT_BLUE)
}

pub(crate) fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

#[cfg(all(test, windows))]
mod tests;
