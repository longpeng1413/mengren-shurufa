//! 悬停取词的全局原子门禁：记录代次、按键污染、冷却窗口与已发/已撤水位，供钩子线程与取词工作线程无锁共享。

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use qingjian_platform::HoverMode;

/// 键盘活动（含注入快捷键）后暂停悬停取词的冷却时长（毫秒）。
pub(super) const KEY_COOLDOWN_MS: u64 = 1000;

/// 鼠标按键、滚轮或前台切窗后暂停悬停取词的冷却时长（毫秒）。
pub(super) const POINTER_OR_FOCUS_COOLDOWN_MS: u64 = 800;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct InputSnapshot {
    pub(super) x: i32,

    pub(super) y: i32,

    pub(super) ctrl: bool,

    pub(super) other_modifier: bool,

    pub(super) mouse_button: bool,

    pub(super) foreground: isize,

    pub(super) root: isize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct HoverTicket {
    pub(super) epoch: u32,

    pub(super) mode: HoverMode,

    pub(super) x: i32,

    pub(super) y: i32,

    pub(super) foreground: isize,

    pub(super) root: isize,
}

#[repr(usize)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CancelScope {
    AllHover = 0,
    PendingOnly = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CancelDispatch {
    pub(super) epoch: u32,

    pub(super) scope: CancelScope,
}

pub(super) fn is_ctrl_vk(vk: u32) -> bool {
    matches!(vk, 0x11 | 0xA2 | 0xA3)
}

pub(super) fn is_hover_noise(word: &str) -> bool {
    let trimmed = word.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.chars().all(|ch| ch.is_ascii_digit()) {
        return true;
    }
    let mut chars = trimmed.chars();
    if let (Some(first), None) = (chars.next(), chars.next()) {
        return first.is_ascii();
    }
    if trimmed
        .chars()
        .all(|ch| ch.is_ascii_punctuation() || ch.is_ascii_digit() || ch.is_ascii_whitespace())
    {
        return true;
    }
    false
}

pub(super) struct HoverGate {
    epoch: AtomicU32,

    ctrl_tainted: AtomicBool,

    suppress_until_ms: AtomicU64,

    last_sent_epoch: AtomicU32,

    last_cancelled_epoch: AtomicU32,

    last_pending_cancelled_epoch: AtomicU32,
}

impl HoverGate {
    pub(super) const fn new() -> Self {
        Self {
            epoch: AtomicU32::new(1),
            ctrl_tainted: AtomicBool::new(false),
            suppress_until_ms: AtomicU64::new(0),
            last_sent_epoch: AtomicU32::new(0),
            last_cancelled_epoch: AtomicU32::new(0),
            last_pending_cancelled_epoch: AtomicU32::new(0),
        }
    }

    pub(super) fn epoch(&self) -> u32 {
        self.epoch.load(Ordering::SeqCst)
    }

    pub(super) fn on_key_down(
        &self,
        vk: u32,
        other_modifier_down: bool,
        now_ms: u64,
    ) -> Option<CancelDispatch> {
        if is_ctrl_vk(vk) && !other_modifier_down {
            return None;
        }
        self.ctrl_tainted.store(true, Ordering::Release);
        self.extend_cooldown(now_ms, KEY_COOLDOWN_MS);
        self.advance_epoch();
        self.dispatch_cancel(CancelScope::AllHover)
    }

    pub(super) fn on_key_up(&self, vk: u32, ctrl_still_down: bool) -> Option<CancelDispatch> {
        if !is_ctrl_vk(vk) || ctrl_still_down {
            return None;
        }
        self.ctrl_tainted.store(false, Ordering::Release);
        self.advance_epoch();
        self.dispatch_cancel(CancelScope::PendingOnly)
    }

    pub(super) fn on_pointer_activity(&self, now_ms: u64) -> Option<CancelDispatch> {
        self.extend_cooldown(now_ms, POINTER_OR_FOCUS_COOLDOWN_MS);
        self.advance_epoch();
        self.dispatch_cancel(CancelScope::PendingOnly)
    }

    pub(super) fn invalidate(&self, now_ms: u64, force_close: bool) -> Option<CancelDispatch> {
        self.extend_cooldown(now_ms, POINTER_OR_FOCUS_COOLDOWN_MS);
        self.advance_epoch();
        let scope = if force_close {
            CancelScope::AllHover
        } else {
            CancelScope::PendingOnly
        };
        self.dispatch_cancel(scope)
    }

    pub(super) fn armed(&self, mode: HoverMode, snap: InputSnapshot, now_ms: u64) -> bool {
        if !snap.ctrl {
            self.ctrl_tainted.store(false, Ordering::Release);
        }
        if now_ms < self.suppress_until_ms.load(Ordering::Acquire) {
            return false;
        }
        if snap.mouse_button || snap.other_modifier {
            return false;
        }
        match mode {
            HoverMode::Off => false,
            HoverMode::Ctrl => snap.ctrl && !self.ctrl_tainted.load(Ordering::Acquire),
            HoverMode::Always => !snap.ctrl,
        }
    }

    pub(super) fn issue_ticket(&self, mode: HoverMode, snap: InputSnapshot) -> HoverTicket {
        HoverTicket {
            epoch: self.epoch(),
            mode,
            x: snap.x,
            y: snap.y,
            foreground: snap.foreground,
            root: snap.root,
        }
    }

    pub(super) fn can_commit(
        &self,
        ticket: HoverTicket,
        current_mode: HoverMode,
        snap: InputSnapshot,
        now_ms: u64,
        slop: i32,
    ) -> bool {
        ticket.mode != HoverMode::Off
            && current_mode == ticket.mode
            && self.epoch() == ticket.epoch
            && self.armed(current_mode, snap, now_ms)
            && snap.foreground == ticket.foreground
            && snap.root == ticket.root
            && (snap.x - ticket.x).abs() <= slop
            && (snap.y - ticket.y).abs() <= slop
    }

    pub(super) fn mark_sent(&self, epoch: u32) {
        self.last_sent_epoch.fetch_max(epoch, Ordering::SeqCst);
    }

    fn advance_epoch(&self) -> u32 {
        let mut current = self.epoch.load(Ordering::SeqCst);
        loop {
            let next = if current == u32::MAX { 1 } else { current + 1 };
            match self.epoch.compare_exchange_weak(
                current,
                next,
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return next,
                Err(actual) => current = actual,
            }
        }
    }

    fn extend_cooldown(&self, now_ms: u64, duration_ms: u64) {
        self.suppress_until_ms
            .fetch_max(now_ms.saturating_add(duration_ms), Ordering::AcqRel);
    }

    fn dispatch_cancel(&self, scope: CancelScope) -> Option<CancelDispatch> {
        let sent = self.last_sent_epoch.load(Ordering::SeqCst);
        if sent == 0 {
            return None;
        }
        match scope {
            CancelScope::AllHover => {
                if advance_watermark(&self.last_cancelled_epoch, sent) {
                    self.last_pending_cancelled_epoch
                        .fetch_max(sent, Ordering::AcqRel);
                    Some(CancelDispatch { epoch: sent, scope })
                } else {
                    None
                }
            }
            CancelScope::PendingOnly => {
                if self.last_cancelled_epoch.load(Ordering::Acquire) >= sent {
                    return None;
                }
                if advance_watermark(&self.last_pending_cancelled_epoch, sent) {
                    Some(CancelDispatch { epoch: sent, scope })
                } else {
                    None
                }
            }
        }
    }
}

fn advance_watermark(target: &AtomicU32, watermark: u32) -> bool {
    let mut current = target.load(Ordering::Acquire);
    loop {
        if current >= watermark {
            return false;
        }
        match target.compare_exchange_weak(current, watermark, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => return true,
            Err(actual) => current = actual,
        }
    }
}
