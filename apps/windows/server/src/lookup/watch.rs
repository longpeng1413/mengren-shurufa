//! 悬停取词的运行部分：图标线程上定时采样鼠标与按键，停住了就在工作线程里取鼠标下的词，
//! 经全局门禁校验后直接投递或拉起翻译窗口弹不抢焦点的卡片。

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use qingjian_platform::HoverMode;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VIRTUAL_KEY, VK_CONTROL, VK_LBUTTON, VK_LCONTROL, VK_LWIN, VK_MBUTTON,
    VK_MENU, VK_RBUTTON, VK_RCONTROL, VK_RWIN, VK_SHIFT, VK_XBUTTON1, VK_XBUTTON2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GA_ROOT, GetAncestor, GetClassNameW, GetCursorPos, GetForegroundWindow,
    IsWindowVisible, KillTimer, PostMessageW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, SetTimer,
    WM_APP, WM_COPYDATA,
};

use super::gate::{CancelDispatch, HoverGate, HoverTicket, InputSnapshot, is_hover_noise};
use super::hover::{Dwell, SLOP, Sample};
use super::icon::{CARD_CLASS, TRANSLATOR_CLASS, eligible_window, root_at};

/// 悬停采样定时器的编号（图标自己收起用 1）。
pub(super) const HOVER_TIMER: usize = 2;

const PERIOD: u32 = 80;

/// 与翻译窗口 `incoming::COPY_CARD` 保持一致（"MRCD"）。
const COPY_CARD: usize = 0x4D52_4344;

/// 与翻译窗口 `window::CARD_CANCEL_HOVER` 保持一致。
const CARD_CANCEL_HOVER: u32 = WM_APP + 24;

const COPY_CARD_TIMEOUT_MS: u32 = 300;

/// 正在取词：取词可能被卡住的程序拖住，同时只取一个。
static BUSY: AtomicBool = AtomicBool::new(false);

struct Busy;

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

static GATE: HoverGate = HoverGate::new();

static LAST_FOREGROUND: AtomicIsize = AtomicIsize::new(0);

/// 上一张悬停卡片的词与位置：卡片还开着时同一个词不再弹。
static LAST: Mutex<Option<(String, RECT)>> = Mutex::new(None);

fn now_ms() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    let origin = ORIGIN.get_or_init(Instant::now);
    1 + origin.elapsed().as_millis() as u64
}

pub(super) fn apply(hwnd: HWND, dwell: &mut Dwell, mode: HoverMode) {
    dwell.set_mode(mode);
    unsafe {
        if mode == HoverMode::Off {
            let _ = KillTimer(Some(hwnd), HOVER_TIMER);
        } else {
            SetTimer(Some(hwnd), HOVER_TIMER, PERIOD, None);
        }
    }
}

pub(super) fn on_key_down(vk: u32) {
    dispatch_cancel(GATE.on_key_down(vk, other_modifier_down(), now_ms()));
}

pub(super) fn on_key_up(vk: u32) {
    // WH_KEYBOARD_LL 早于 GetAsyncKeyState 更新，只查对侧 Ctrl
    let ctrl_still_down = match vk {
        0xA2 => key_down(VK_RCONTROL),
        0xA3 => key_down(VK_LCONTROL),
        _ => false,
    };
    dispatch_cancel(GATE.on_key_up(vk, ctrl_still_down));
}

pub(super) fn on_mouse_activity() {
    if super::hover_mode(super::HOVER.load(Ordering::Acquire)) == HoverMode::Off {
        return;
    }
    dispatch_cancel(GATE.on_pointer_activity(now_ms()));
}

pub(super) fn invalidate(force_close: bool) {
    dispatch_cancel(GATE.invalidate(now_ms(), force_close));
}

pub(super) fn tick(dwell: &mut Dwell) -> bool {
    let mode = super::hover_mode(super::HOVER.load(Ordering::Acquire));
    if mode == HoverMode::Off || super::is_private() {
        dwell.reset();
        return false;
    }
    let Some(snap) = sample_input() else {
        return false;
    };
    let now = now_ms();
    let previous_fg = LAST_FOREGROUND.swap(snap.foreground, Ordering::AcqRel);
    if previous_fg != 0 && previous_fg != snap.foreground {
        let force_close = !is_card_window(HWND(snap.foreground as _));
        dispatch_cancel(GATE.invalidate(now, force_close));
        dwell.reset();
        return false;
    }
    if !GATE.armed(mode, snap, now) {
        dwell.reset();
        return false;
    }
    let sample = Sample {
        x: snap.x,
        y: snap.y,
        ctrl: snap.ctrl,
        button: snap.mouse_button,
    };
    match dwell.tick(sample, Instant::now()) {
        Some(_) => start(GATE.issue_ticket(mode, snap)),
        None => false,
    }
}

fn start(ticket: HoverTicket) -> bool {
    if !eligible_window(HWND(ticket.root as _)) || BUSY.swap(true, Ordering::AcqRel) {
        return false;
    }
    let busy = Busy;
    let spawned = std::thread::Builder::new()
        .name("qingjian-hover-word".to_owned())
        .spawn(move || {
            let _busy = busy;
            let found = super::point::word_at(ticket.x, ticket.y);
            if let Some((word, rect)) = found {
                show(ticket, word, rect);
            }
        });
    spawned.is_ok()
}

fn show(ticket: HoverTicket, word: String, rect: RECT) {
    if super::is_private() || is_hover_noise(&word) {
        return;
    }
    let Some(snap) = sample_input() else {
        return;
    };
    let current_mode = super::hover_mode(super::HOVER.load(Ordering::Acquire));
    if !GATE.can_commit(ticket, current_mode, snap, now_ms(), SLOP) {
        return;
    }
    let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = (word, rect);
    if card_visible() && last.as_ref() == Some(&key) {
        return;
    }
    let (word, rect) = key.clone();
    *last = Some(key);
    drop(last);
    GATE.mark_sent(ticket.epoch);
    if GATE.epoch() != ticket.epoch {
        return;
    }
    tracing::debug!(
        chars = word.chars().count(),
        epoch = ticket.epoch,
        "hover word committed"
    );
    if send_hover_copydata(rect.left, rect.bottom, ticket.epoch, &word) {
        return;
    }
    crate::ui::launch_translator(
        &[
            "--card".to_owned(),
            format!("{},{}", rect.left, rect.bottom),
            "--hover".to_owned(),
            "--hover-epoch".to_owned(),
            ticket.epoch.to_string(),
        ],
        Some(word),
    );
}

fn send_hover_copydata(x: i32, y: i32, epoch: u32, word: &str) -> bool {
    let Ok(hwnd) = (unsafe { FindWindowW(TRANSLATOR_CLASS, None) }) else {
        return false;
    };
    let payload = format!("{x},{y},h,{epoch}\n{word}");
    let mut units: Vec<u16> = payload.encode_utf16().collect();
    let data = COPYDATASTRUCT {
        dwData: COPY_CARD,
        cbData: (units.len() * 2) as u32,
        lpData: units.as_mut_ptr().cast(),
    };
    let mut result = 0usize;
    let sent = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM((&raw const data) as isize),
            SMTO_ABORTIFHUNG,
            COPY_CARD_TIMEOUT_MS,
            Some(&mut result),
        )
    };
    sent.0 != 0 && result != 0
}

fn dispatch_cancel(cancel: Option<CancelDispatch>) {
    let Some(cancel) = cancel else {
        return;
    };
    if let Ok(hwnd) = unsafe { FindWindowW(TRANSLATOR_CLASS, None) } {
        let _ = unsafe {
            PostMessageW(
                Some(hwnd),
                CARD_CANCEL_HOVER,
                WPARAM(cancel.epoch as usize),
                LPARAM(cancel.scope as isize),
            )
        };
    }
}

fn sample_input() -> Option<InputSnapshot> {
    let mut cursor = POINT::default();
    if unsafe { GetCursorPos(&mut cursor) }.is_err() {
        return None;
    }
    let foreground = unsafe { GetAncestor(GetForegroundWindow(), GA_ROOT) }.0 as isize;
    let root = root_at(cursor.x, cursor.y).0 as isize;
    Some(InputSnapshot {
        x: cursor.x,
        y: cursor.y,
        ctrl: ctrl_down(),
        other_modifier: other_modifier_down(),
        mouse_button: mouse_button_down(),
        foreground,
        root,
    })
}

fn key_down(key: VIRTUAL_KEY) -> bool {
    unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 }
}

fn ctrl_down() -> bool {
    key_down(VK_LCONTROL) || key_down(VK_RCONTROL) || key_down(VK_CONTROL)
}

fn other_modifier_down() -> bool {
    key_down(VK_SHIFT) || key_down(VK_MENU) || key_down(VK_LWIN) || key_down(VK_RWIN)
}

fn mouse_button_down() -> bool {
    key_down(VK_LBUTTON)
        || key_down(VK_RBUTTON)
        || key_down(VK_MBUTTON)
        || key_down(VK_XBUTTON1)
        || key_down(VK_XBUTTON2)
}

fn is_card_window(hwnd: HWND) -> bool {
    if hwnd.is_invalid() {
        return false;
    }
    let mut name = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut name) }.max(0) as usize;
    String::from_utf16_lossy(&name[..len]) == "Mengren.Translator.Card"
}

fn card_visible() -> bool {
    unsafe { FindWindowW(CARD_CLASS, None) }
        .is_ok_and(|card| unsafe { IsWindowVisible(card) }.as_bool())
}

#[cfg(test)]
pub(super) fn test_gate() -> &'static HoverGate {
    &GATE
}

#[cfg(test)]
pub(super) fn test_now_ms() -> u64 {
    now_ms()
}
