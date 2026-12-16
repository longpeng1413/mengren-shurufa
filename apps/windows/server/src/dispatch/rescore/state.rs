//! 本地整句模型的两个节拍：停键后的防抖（到点才把整句路径送去后台打分）与结果轮询。
//! Server 没有定时器，工人循环按 [`RescoreState::next_deadline`] 给的时长等消息，超时就来一次 `tick`；
//! 轮询间隔与 macOS 壳的 `RescoreMonitor` 相同；防抖比它短，结果到了后台线程还会直接叫醒工人循环（[`crate::ipc::Work::Wake`]）。

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 可注入时钟：生产环境使用 [`Instant::now`]，单测可注入确定性虚拟时钟。
pub type RescoreClock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// 停键多久才请求重排：要短到停键后很快换好首选，又要让连着敲（键间隔百来毫秒）时出字、打分两轮在下一键前算完、不排队。
/// 各段耗时与取值见 `docs/notes/crate-notes.md`（Windows Server 一节）。
/// 后台线程排队时只算最新一条，敲得再快也不会越积越多。
pub(super) const DEBOUNCE: Duration = Duration::from_millis(30);

/// 轮询间隔：模型一次几十毫秒。
pub(super) const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// 最长等多久；后台线程卡住时兜底。
pub(super) const MAX_WAIT: Duration = Duration::from_secs(2);

/// 人类视觉确认保护窗（120ms）：当前首选展示未超 120ms（30ms~120ms 快速重排）允许直接替换第 1 候选；
/// 展示超过 120ms 后用户眼睛已锁定第 1 候选并准备按空格，此时迟到的异步重排必须冻结第 1 候选、仅更新后续候选。
pub const VISUAL_FREEZE_WINDOW: Duration = Duration::from_millis(120);

/// 重排的进行态。
pub(crate) struct RescoreState {
    /// 最近一次缓冲变化的时间；有它表示在等防抖到点。
    wanted_since: Option<Instant>,

    /// 本轮请求发出的时间；有它表示在等后台结果。
    polling_since: Option<Instant>,

    /// 当前屏幕上第 1 候选开始展示的时间；用于判定是否已进入 120ms 视觉冻结保护窗。
    first_shown_at: Option<Instant>,

    /// 时钟源。
    clock: RescoreClock,
}

impl Default for RescoreState {
    fn default() -> Self {
        Self {
            wanted_since: None,
            polling_since: None,
            first_shown_at: None,
            clock: Arc::new(Instant::now),
        }
    }
}

impl fmt::Debug for RescoreState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RescoreState")
            .field("wanted_since", &self.wanted_since)
            .field("polling_since", &self.polling_since)
            .field("first_shown_at", &self.first_shown_at)
            .finish()
    }
}

impl RescoreState {
    pub(crate) fn set_clock(&mut self, clock: RescoreClock) {
        self.clock = clock;
    }

    fn now(&self) -> Instant {
        (self.clock)()
    }

    /// 用户编辑刷新候选时记录展示起点，后台结果沿用此时刻。
    pub(crate) fn note_composition_shown(&mut self) {
        self.first_shown_at = Some(self.now());
    }

    /// 退出候选态（清空、上屏、原样缓冲）：清掉第 1 候选展示时间戳。
    pub(crate) fn clear_composition_shown(&mut self) {
        self.first_shown_at = None;
    }

    /// 当前第 1 候选展示时长是否已超过 [`VISUAL_FREEZE_WINDOW`]（120ms）。
    pub(super) fn first_frozen(&self) -> bool {
        let now = self.now();
        self.first_shown_at
            .is_some_and(|shown_at| now.saturating_duration_since(shown_at) > VISUAL_FREEZE_WINDOW)
    }

    /// 又敲了一键（或前文到达）：重新起防抖计时。
    pub(super) fn schedule(&mut self) {
        self.wanted_since = Some(self.now());
    }

    /// 防抖到点了没。
    pub(super) fn debounce_elapsed(&self) -> bool {
        let now = self.now();
        self.wanted_since
            .is_some_and(|since| now.saturating_duration_since(since) >= DEBOUNCE)
    }

    /// 请求已发出：开始等结果。
    pub(super) fn start_polling(&mut self) {
        self.wanted_since = None;
        self.polling_since = Some(self.now());
    }

    pub(super) fn polling(&self) -> bool {
        self.polling_since.is_some()
    }

    /// 等结果等太久了。
    pub(super) fn expired(&self) -> bool {
        let now = self.now();
        self.polling_since
            .is_some_and(|since| now.saturating_duration_since(since) > MAX_WAIT)
    }

    /// 停止防抖与轮询（保留 `first_shown_at` 供同一组句后续轮次判定冻结窗）。
    pub(super) fn stop(&mut self) {
        self.wanted_since = None;
        self.polling_since = None;
    }

    /// 下一次该来 `tick` 的时长；什么都不等为 `None`。
    pub(super) fn next_deadline(&self) -> Option<Duration> {
        if self.polling_since.is_some() {
            return Some(POLL_INTERVAL);
        }
        let now = self.now();
        self.wanted_since
            .map(|since| DEBOUNCE.saturating_sub(now.saturating_duration_since(since)))
    }
}

#[cfg(test)]
#[test]
fn background_rounds_share_the_edit_freeze_deadline() {
    use std::sync::atomic::{AtomicU64, Ordering};
    let offset = Arc::new(AtomicU64::new(0));
    let base = Instant::now();
    let clock_offset = Arc::clone(&offset);
    let mut state = RescoreState::default();
    state.set_clock(Arc::new(move || {
        base + Duration::from_millis(clock_offset.load(Ordering::Relaxed))
    }));
    state.note_composition_shown();
    offset.store(90, Ordering::Relaxed);
    assert!(!state.first_frozen());
    state.start_polling();
    offset.store(150, Ordering::Relaxed);
    assert!(state.first_frozen());
}
