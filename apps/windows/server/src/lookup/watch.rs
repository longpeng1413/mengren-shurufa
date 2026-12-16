//! 悬停取词的运行部分：图标线程上定时采样鼠标与按键，停住了就在工作线程里取鼠标下的词，
//! 请翻译窗口程序在词下方弹不抢焦点的卡片（`--card x,y --hover`）。

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use qingjian_platform::HoverMode;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VIRTUAL_KEY, VK_CONTROL, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetCursorPos, IsWindowVisible, KillTimer, PostMessageW, SetTimer, WM_CLOSE,
};
use windows::core::w;

use super::OTHER_KEY;
use super::hover::{Dwell, Sample};
use super::icon::{eligible_window, root_at};

/// 悬停采样定时器的编号（图标自己收起用 1）。
pub(super) const HOVER_TIMER: usize = 2;

/// 多久采样一次（毫秒）。
const PERIOD: u32 = 80;

/// 正在取词：取词可能被卡住的程序拖住，同时只取一个。
static BUSY: AtomicBool = AtomicBool::new(false);

struct Busy;

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

/// 这次按住 Ctrl 期间弹过悬停卡片：Ctrl 还按着又按了别的键（Ctrl+C 这类快捷键）就把卡片收起。
static CTRL_CARD: AtomicBool = AtomicBool::new(false);

/// 上一张悬停卡片的词与位置：卡片还开着时同一个词不再弹。
static LAST: Mutex<Option<(String, RECT)>> = Mutex::new(None);

/// 按新方式开关采样定时器。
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

/// 采样一次；该取词时开工作线程去取，回 `true`。
pub(super) fn tick(dwell: &mut Dwell) -> bool {
    let mut cursor = POINT::default();
    if unsafe { GetCursorPos(&mut cursor) }.is_err() {
        return false;
    }
    let down =
        |key: VIRTUAL_KEY| unsafe { GetAsyncKeyState(i32::from(key.0)) } as u16 & 0x8000 != 0;
    let ctrl = down(VK_CONTROL);
    if !ctrl {
        OTHER_KEY.store(false, Ordering::Release);
        CTRL_CARD.store(false, Ordering::Release);
    }
    let sample = Sample {
        x: cursor.x,
        y: cursor.y,
        ctrl: ctrl && !OTHER_KEY.load(Ordering::Acquire),
        button: down(VK_LBUTTON) || down(VK_RBUTTON) || down(VK_MBUTTON),
    };
    match dwell.tick(sample, Instant::now()) {
        Some((x, y)) => start(x, y),
        None => false,
    }
}

fn start(x: i32, y: i32) -> bool {
    if !eligible_window(root_at(x, y)) || BUSY.swap(true, Ordering::AcqRel) {
        return false;
    }
    let busy = Busy;
    let spawned = std::thread::Builder::new()
        .name("qingjian-hover-word".to_owned())
        .spawn(move || {
            let _busy = busy;
            let found = super::point::word_at(x, y);
            if let Some((word, rect)) = found {
                show(word, rect);
            }
        });
    spawned.is_ok()
}

fn show(word: String, rect: RECT) {
    if super::is_private() {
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
    tracing::debug!(chars = word.chars().count(), "hover word found");
    if dwell_by_ctrl() {
        CTRL_CARD.store(true, Ordering::Release);
    }
    crate::ui::launch_translator(
        &[
            "--card".to_owned(),
            format!("{},{}", rect.left, rect.bottom),
            "--hover".to_owned(),
        ],
        Some(word),
    );
}

/// 键盘钩子：Ctrl 按着时按了别的键，而这次按 Ctrl 弹过悬停卡片，说明用户是在按快捷键，把卡片收起
/// （卡片收起时翻译程序会停掉它发起的朗读）。
pub(super) fn close_ctrl_card() {
    if !CTRL_CARD.swap(false, Ordering::AcqRel) {
        return;
    }
    if let Ok(card) = unsafe { FindWindowW(w!("Mengren.Translator.Card"), None) } {
        let _ = unsafe { PostMessageW(Some(card), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        tracing::info!("hover card closed: Ctrl was part of a shortcut");
    }
}

/// 悬停取词用的是「按住 Ctrl」方式，而且 Ctrl 此刻按着。
fn dwell_by_ctrl() -> bool {
    super::hover_mode(super::HOVER.load(Ordering::Acquire)) == HoverMode::Ctrl
        && unsafe { GetAsyncKeyState(i32::from(VK_CONTROL.0)) } as u16 & 0x8000 != 0
}

fn card_visible() -> bool {
    unsafe { FindWindowW(w!("Mengren.Translator.Card"), None) }
        .is_ok_and(|card| unsafe { IsWindowVisible(card) }.as_bool())
}
