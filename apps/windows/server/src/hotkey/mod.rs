//! Windows 全局语音及翻译快捷键。物理修饰键始终成对放行。
//!
//! 低级键盘 / 鼠标钩子装在专用线程上：钩子回调必须在 LowLevelHooksTimeout（约 1 秒）内返回，
//! 超时多次后系统会静默卸掉钩子，放在要画候选窗的 UI 线程上，机器一卡快捷键就永久失灵。
mod inject;

pub use self::inject::insert_voice;
#[cfg(test)]
use self::inject::{VOICE_SEND_CHUNK, deliver_chunks_with, encode_unicode_inputs};

use crate::dispatch::TranslatorKeys;
use crate::ipc::Work;
use qingjian_platform::{KeyCombo, VoiceConfig, VoiceHotkey, global_hotkey};
use std::sync::{
    Condvar, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc::Sender,
};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput,
    VIRTUAL_KEY, VK_LCONTROL, VK_MENU, VK_RCONTROL as RIGHT_CTRL,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
    MSLLHOOKSTRUCT, SetWindowsHookExW, TranslateMessage, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN,
    WM_KEYUP, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN,
};

pub static LISTENING: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<Option<State>> = Mutex::new(None);
static STATE_WAKE: Condvar = Condvar::new();
type Combo = (u32, u32);
struct SwallowedKey {
    vk: u32,
    mods: u32,
    last_seen: Instant,
    is_voice: bool,
}

struct KeyInput {
    vk: u32,
    down: bool,
    injected: bool,
    now: Instant,
    actual_modifiers: u8,
    listening: bool,
}

struct State {
    work: Sender<Work>,
    voice: VoiceHotkey,
    hold: Duration,
    speak: Option<Combo>,
    translate: Option<Combo>,
    modifiers: u8,
    modifier_pressed_at: [Option<Instant>; 8],
    pending: Option<(u32, Instant)>,
    held_voice: Option<u32>,
    swallowed: Vec<SwallowedKey>,
    /// 吞掉了带 Win / Alt 的组合主键：钩子返回后补发遮罩键，免得松开 Win 弹开始菜单、松开 Alt 激活菜单栏。
    mask: bool,
    /// 双击右 Ctrl 打开翻译窗口。
    double_ctrl: bool,
    /// 双击右 Shift 原地翻译。
    double_shift: bool,
    /// 这次单独按下的右 Ctrl / 右 Shift 及时刻；中途按了别的键就作废。
    tap_press: Option<(u32, Instant)>,
    /// 上一次「单独、快速」松开的右 Ctrl / 右 Shift 及时刻。
    last_tap: Option<(u32, Instant)>,
}

const VK_RCONTROL: u32 = 0xA3;
const VK_RSHIFT: u32 = 0xA1;
const TAP_MAX: Duration = Duration::from_millis(300);
const DOUBLE_GAP: Duration = Duration::from_millis(400);
/// `WH_KEYBOARD_LL` 早于 `GetAsyncKeyState` 更新：后台校准跳过刚按下不久的放行修饰键，避免误杀长按语音。
const RECONCILE_GRACE: Duration = Duration::from_millis(40);
/// 超过首次连发延迟上限（约 1000ms）的同键按下按丢 `WM_KEYUP` 后的新按键处理。
const SWALLOWED_REPEAT_TIMEOUT: Duration = Duration::from_millis(1500);
const SWALLOWED_STALE_TIMEOUT: Duration = Duration::from_millis(2000);
const MOD_RELEASE_KEYUP_GRACE: Duration = Duration::from_millis(200);
const fn physical_bit(vk: u32) -> u8 {
    match vk {
        0xA4 | 0xA5 => 1 << (vk - 0xA4),
        0xA2 | 0xA3 => 4 << (vk - 0xA2),
        0xA0 | 0xA1 => 16 << (vk - 0xA0),
        0x5B | 0x5C => 64 << (vk - 0x5B),
        _ => 0,
    }
}
const fn physical_index(vk: u32) -> Option<usize> {
    let bit = physical_bit(vk);
    if bit == 0 {
        None
    } else {
        Some(bit.trailing_zeros() as usize)
    }
}
fn query_vk_down(vk: u32) -> bool {
    unsafe { GetAsyncKeyState(vk as i32) < 0 }
}
fn query_actual_modifiers() -> u8 {
    [0xA4, 0xA5, 0xA2, 0xA3, 0xA0, 0xA1, 0x5B, 0x5C]
        .into_iter()
        .fold(0, |mask, vk| {
            if query_vk_down(vk) {
                mask | physical_bit(vk)
            } else {
                mask
            }
        })
}
fn combo(value: Option<KeyCombo>) -> Option<Combo> {
    let value = value?;
    let m = value.modifiers;
    let (mods, key) = global_hotkey::binding(value.key, m.control, m.shift, m.option, m.command)?;
    Some((mods.0, key))
}
impl State {
    fn configure(&mut self, voice: &VoiceConfig, translator: TranslatorKeys) {
        self.pending = None;
        self.cancel_hold();
        self.voice = voice.trigger();
        self.hold = Duration::from_millis(voice.hold_ms);
        self.speak = combo(voice.shortcut);
        self.translate = combo(translator.combo);
        self.double_ctrl = translator.double_ctrl;
        self.double_shift = translator.double_shift;
        crate::lookup::set_enabled(translator.selection);
        crate::lookup::set_hover(translator.hover);
        self.tap_press = None;
        self.last_tap = None;
    }
    fn current_mods(&self) -> u32 {
        (0..4).fold(0, |mask, i| {
            mask | (u32::from(self.modifiers & (3 << (2 * i)) != 0) << i)
        })
    }
    fn push_swallowed(&mut self, vk: u32, mods: u32, now: Instant, is_voice: bool) {
        self.swallowed.push(SwallowedKey {
            vk,
            mods,
            last_seen: now,
            is_voice,
        });
    }
    fn remove_swallowed(&mut self, index: usize) {
        self.swallowed.swap_remove(index);
    }
    fn clear_swallowed(&mut self) {
        self.swallowed.clear();
    }
    fn reconcile_modifiers(&mut self, actual: u8, active_vk: Option<u32>, now: Instant) {
        let recent = if active_vk.is_none() {
            self.modifier_pressed_at
                .iter()
                .enumerate()
                .fold(0u8, |mask, (idx, pressed)| {
                    if pressed.is_some_and(|at| now.saturating_duration_since(at) < RECONCILE_GRACE)
                    {
                        mask | (1u8 << idx)
                    } else {
                        mask
                    }
                })
        } else {
            0
        };
        let keep = actual | active_vk.map_or(0, physical_bit) | recent;
        let dropped = self.modifiers & !keep;
        self.modifiers &= keep;
        if dropped != 0 {
            for (idx, slot) in self.modifier_pressed_at.iter_mut().enumerate() {
                if dropped & (1u8 << idx) != 0 {
                    *slot = None;
                }
            }
            if self
                .pending
                .is_some_and(|(key, _)| physical_bit(key) & dropped != 0)
            {
                self.pending = None;
            }
            if let Some(held) = self.held_voice
                && physical_bit(held) & dropped != 0
            {
                self.release(held);
            }
            if self
                .tap_press
                .is_some_and(|(key, _)| physical_bit(key) & dropped != 0)
            {
                self.tap_press = None;
            }
        }
    }
    /// `WH_KEYBOARD_LL` 吞掉的键不会写入 `GetAsyncKeyState`，改按放行修饰键、`listening` 与超时回收孤儿条目。
    fn reconcile_swallowed(&mut self, now: Instant, listening: bool) {
        let current_mods = self.current_mods();
        let mut i = 0;
        while i < self.swallowed.len() {
            let entry = &self.swallowed[i];
            let age = now.saturating_duration_since(entry.last_seen);
            let mods_released = entry.mods != 0 && (current_mods & entry.mods) != entry.mods;
            let stale = if entry.is_voice {
                (!listening || mods_released) && age >= SWALLOWED_STALE_TIMEOUT
            } else if mods_released {
                age >= MOD_RELEASE_KEYUP_GRACE
            } else {
                age >= SWALLOWED_STALE_TIMEOUT
            };
            if stale {
                let vk = entry.vk;
                self.remove_swallowed(i);
                self.release(vk);
            } else {
                i += 1;
            }
        }
    }
    #[cfg(test)]
    fn key(&mut self, vk: u32, down: bool, injected: bool, now: Instant) -> bool {
        let actual_modifiers = self.modifiers;
        let listening = LISTENING.load(Ordering::Acquire);
        self.key_with_actual(KeyInput {
            vk,
            down,
            injected,
            now,
            actual_modifiers,
            listening,
        })
    }
    fn key_with_actual(&mut self, input: KeyInput) -> bool {
        if input.injected {
            return false;
        }
        let KeyInput {
            vk,
            down,
            now,
            actual_modifiers,
            listening,
            ..
        } = input;
        self.reconcile_modifiers(actual_modifiers, Some(vk), now);
        let current_mods = self.current_mods();
        if let Some(index) = self.swallowed.iter().position(|entry| entry.vk == vk) {
            if !down {
                self.remove_swallowed(index);
                self.release(vk);
                return true;
            }
            let entry = &mut self.swallowed[index];
            let age = now.saturating_duration_since(entry.last_seen);
            let voice_mods_released = entry.mods != 0 && (current_mods & entry.mods) != entry.mods;
            let still_held_repeat = if entry.is_voice {
                if voice_mods_released {
                    age <= SWALLOWED_REPEAT_TIMEOUT
                } else {
                    listening || age <= SWALLOWED_REPEAT_TIMEOUT
                }
            } else {
                (entry.mods == 0 || current_mods == entry.mods) && age <= SWALLOWED_REPEAT_TIMEOUT
            };
            if still_held_repeat {
                entry.last_seen = now;
                return true;
            }
            self.remove_swallowed(index);
            self.release(vk);
        }
        let physical = physical_bit(vk);
        if physical != 0 {
            // 吞掉按住说话时的触发键连发，避免 Electron 误判为独立 Alt 激活菜单。
            if down && self.modifiers & physical != 0 && self.held_voice == Some(vk) {
                return true;
            }
            let tap_key = matches!(vk, VK_RCONTROL | VK_RSHIFT);
            if down && self.modifiers & physical == 0 {
                self.tap_press = (tap_key && self.modifiers == 0).then_some((vk, now));
                if !tap_key {
                    self.last_tap = None;
                }
                if self.held_voice.is_some_and(|held| held != vk) {
                    self.cancel_hold();
                }
            }
            if !down && tap_key {
                self.tap_released(vk, now);
            }
            if down {
                if self.modifiers & physical == 0 && self.pending.is_some_and(|(key, _)| key != vk)
                {
                    self.pending = None;
                }
                if self.modifiers & physical == 0 {
                    if let Some(idx) = physical_index(vk) {
                        self.modifier_pressed_at[idx] = Some(now);
                    }
                    if matches!(
                        (self.voice, vk),
                        (VoiceHotkey::RightAlt, 0xA5)
                            | (VoiceHotkey::RightCtrl, 0xA3)
                            | (VoiceHotkey::Win, 0x5B | 0x5C)
                    ) {
                        self.pending = Some((vk, now));
                    }
                }
                self.modifiers |= physical;
            } else {
                self.modifiers &= !physical;
                if let Some(idx) = physical_index(vk) {
                    self.modifier_pressed_at[idx] = None;
                }
                if self.pending.is_some_and(|(key, _)| key == vk) {
                    self.pending = None;
                }
                self.release(vk);
            }
            return false;
        }
        if !down {
            return false;
        }
        self.pending = None;
        self.tap_press = None;
        self.last_tap = None;
        if self.held_voice.is_some_and(|held| held != vk) {
            self.cancel_hold();
        }
        let mods = self.current_mods();
        let pressed = Some((mods, vk));
        let (work, is_voice) = if vk == 0x1B && (listening || self.held_voice.is_some()) {
            self.held_voice = None;
            (Work::VoiceCancel, false)
        } else if self.translate == pressed {
            self.mask = mods & (MOD_ALT | MOD_WIN) != 0;
            (Work::OpenTranslator, false)
        } else if self.voice == VoiceHotkey::Shortcut && self.speak == pressed {
            self.mask = mods & (MOD_ALT | MOD_WIN) != 0;
            self.held_voice = Some(vk);
            (Work::VoiceKey { down: true }, true)
        } else {
            return false;
        };
        self.push_swallowed(vk, mods, now, is_voice);
        let _ = self.work.send(work);
        true
    }
    fn mouse(&mut self) {
        self.pending = None;
        self.tap_press = None;
        self.last_tap = None;
        if self.held_voice.is_some() {
            self.cancel_hold();
        }
    }
    fn tap_released(&mut self, vk: u32, now: Instant) {
        let voiced = self.held_voice == Some(vk);
        let tapped = self.tap_press.take().filter(|(key, start)| {
            *key == vk && !voiced && now.saturating_duration_since(*start) <= TAP_MAX
        });
        let Some((_, start)) = tapped else {
            self.last_tap = None;
            return;
        };
        let (enabled, work) = match vk {
            VK_RCONTROL => (self.double_ctrl, Work::OpenTranslator),
            _ => (self.double_shift, Work::TranslateInPlace),
        };
        if enabled
            && self.last_tap.is_some_and(|(key, previous)| {
                key == vk && start.saturating_duration_since(previous) <= DOUBLE_GAP
            })
        {
            self.last_tap = None;
            let _ = self.work.send(work);
        } else {
            self.last_tap = Some((vk, now));
        }
    }
    fn release(&mut self, vk: u32) {
        if self.held_voice == Some(vk) {
            self.held_voice = None;
            let _ = self.work.send(Work::VoiceKey { down: false });
        }
    }
    fn cancel_hold(&mut self) {
        if self.held_voice.take().is_some() {
            tracing::info!("voice hold cancelled by another key or click");
            let _ = self.work.send(Work::VoiceCancel);
        }
    }
    #[cfg(test)]
    fn tick_with_actual(&mut self, now: Instant, actual_modifiers: u8) -> bool {
        self.tick_with_actual_listening(now, actual_modifiers, LISTENING.load(Ordering::Acquire))
    }
    fn tick_with_actual_listening(
        &mut self,
        now: Instant,
        actual_modifiers: u8,
        listening: bool,
    ) -> bool {
        self.reconcile_modifiers(actual_modifiers, None, now);
        self.reconcile_swallowed(now, listening);
        self.tick(now)
    }
    #[cfg(test)]
    fn next_hold_wait(&self, now: Instant) -> Option<Duration> {
        self.next_hold_wait_with_listening(now, LISTENING.load(Ordering::Acquire))
    }
    fn next_hold_wait_with_listening(&self, now: Instant, listening: bool) -> Option<Duration> {
        let mut soonest: Option<Duration> = None;
        let mut consider = |wait: Duration| {
            soonest = Some(soonest.map_or(wait, |cur| cur.min(wait)));
        };
        if let Some((_, start)) = self.pending {
            let remaining = self
                .hold
                .saturating_sub(now.saturating_duration_since(start));
            consider(remaining.min(Duration::from_millis(25)));
        }
        if self.modifiers != 0 || self.held_voice.is_some() {
            consider(Duration::from_millis(50));
        }
        if !self.swallowed.is_empty() {
            let current_mods = self.current_mods();
            for entry in &self.swallowed {
                let age = now.saturating_duration_since(entry.last_seen);
                let mods_released = entry.mods != 0 && (current_mods & entry.mods) != entry.mods;
                let wait = if entry.is_voice {
                    if !listening || mods_released {
                        SWALLOWED_STALE_TIMEOUT.saturating_sub(age)
                    } else {
                        Duration::from_millis(50)
                    }
                } else if mods_released {
                    MOD_RELEASE_KEYUP_GRACE.saturating_sub(age)
                } else {
                    SWALLOWED_STALE_TIMEOUT.saturating_sub(age)
                };
                consider(wait);
            }
        }
        soonest
    }
    fn tick(&mut self, now: Instant) -> bool {
        if let Some((vk, start)) = self.pending
            && now.saturating_duration_since(start) >= self.hold
        {
            self.pending = None;
            self.held_voice = Some(vk);
            let _ = self.work.send(Work::VoiceKey { down: true });
            return true;
        }
        false
    }
}
/// 组合键修饰位，与 RegisterHotKey 的 MOD_* 一致（见 `global_hotkey::binding`）。
const MOD_ALT: u32 = 1;
const MOD_WIN: u32 = 8;

/// 装钩子：配置放进全局状态，钩子在专用线程上装并跑消息循环（低级钩子靠装它的线程取消息才会被调用）。
pub fn install(work: Sender<Work>, voice: &VoiceConfig, translator: TranslatorKeys) {
    let mut state = State {
        work,
        voice: VoiceHotkey::None,
        hold: Duration::ZERO,
        speak: None,
        translate: None,
        modifiers: 0,
        modifier_pressed_at: [None; 8],
        pending: None,
        held_voice: None,
        swallowed: Vec::new(),
        mask: false,
        double_ctrl: false,
        double_shift: false,
        tap_press: None,
        last_tap: None,
    };
    state.configure(voice, translator);
    tracing::info!(
        trigger = ?state.voice,
        hold_ms = state.hold.as_millis() as u64,
        translator = state.translate.is_some(),
        double_ctrl = state.double_ctrl,
        double_shift = state.double_shift,
        selection = translator.selection,
        hover = translator.hover.key(),
        "global shortcut configured"
    );
    *STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(state);
    STATE_WAKE.notify_one();
    let spawned = std::thread::Builder::new()
        .name("qingjian-hotkey".to_owned())
        .spawn(|| unsafe {
            // 钩子回调慢了所有程序的键盘都会卡，这条线程只做这件事，优先级调高
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            if let Err(error) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook), None, 0) {
                tracing::warn!(%error, "global shortcut hook unavailable");
                return;
            }
            if let Err(error) = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), None, 0) {
                tracing::warn!(%error, "mouse hook unavailable; clicks will not cancel a pending hold");
            }
            tracing::info!("global shortcut hook installed");
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "cannot spawn global shortcut thread");
    }
}
pub fn reconfigure(voice: &VoiceConfig, translator: TranslatorKeys) {
    if let Some(state) = STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
    {
        state.configure(voice, translator);
        state.clear_swallowed();
        state.reconcile_modifiers(query_actual_modifiers(), None, Instant::now());
    }
    STATE_WAKE.notify_one();
}
unsafe extern "system" fn hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    qingjian_platform::ffi::guard_with(
        || unsafe { CallNextHookEx(None, code, w, l) },
        || {
            if code == HC_ACTION as i32 && l.0 != 0 && (l.0 as *const KBDLLHOOKSTRUCT).is_aligned()
            {
                let k = unsafe { &*(l.0 as *const KBDLLHOOKSTRUCT) };
                let down = w.0 == WM_KEYDOWN as usize || w.0 == WM_SYSKEYDOWN as usize;
                let up = w.0 == WM_KEYUP as usize || w.0 == WM_SYSKEYUP as usize;
                let injected = k.flags.contains(LLKHF_INJECTED);
                if down {
                    crate::lookup::on_key_down(k.vkCode);
                } else if up {
                    crate::lookup::on_key_up(k.vkCode);
                }
                let actual_modifiers = if injected {
                    0
                } else {
                    query_actual_modifiers()
                };
                let listening = LISTENING.load(Ordering::Acquire);
                let (swallow, mask, wake_hold) = STATE
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
                    .map_or((false, false, false), |s| {
                        let now = Instant::now();
                        let before = s.next_hold_wait_with_listening(now, listening);
                        let swallow = s.key_with_actual(KeyInput {
                            vk: k.vkCode,
                            down,
                            injected,
                            now,
                            actual_modifiers,
                            listening,
                        });
                        let after = s.next_hold_wait_with_listening(now, listening);
                        (
                            swallow,
                            std::mem::take(&mut s.mask),
                            should_wake_hold(before, after),
                        )
                    });
                if wake_hold {
                    STATE_WAKE.notify_one();
                }
                // 锁放开后再注入：注入的键会再进一次本钩子
                if mask {
                    send_mask();
                }
                if swallow {
                    return LRESULT(1);
                }
            }
            unsafe { CallNextHookEx(None, code, w, l) }
        },
    )
}
unsafe extern "system" fn mouse_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    qingjian_platform::ffi::guard_with(
        || unsafe { CallNextHookEx(None, code, w, l) },
        || {
            if code == HC_ACTION as i32 && l.0 != 0 && (l.0 as *const MSLLHOOKSTRUCT).is_aligned() {
                let info = unsafe { &*(l.0 as *const MSLLHOOKSTRUCT) };
                crate::lookup::mouse(w.0 as u32, info.pt.x, info.pt.y, info.time);
            }
            if code == HC_ACTION as i32
                && matches!(
                    w.0 as u32,
                    WM_LBUTTONDOWN
                        | WM_RBUTTONDOWN
                        | WM_MBUTTONDOWN
                        | WM_XBUTTONDOWN
                        | WM_MOUSEWHEEL
                        | WM_MOUSEHWHEEL
                )
                && let Some(state) = STATE
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
            {
                state.mouse();
            }
            unsafe { CallNextHookEx(None, code, w, l) }
        },
    )
}
pub fn tick_hold() {
    let actual = query_actual_modifiers();
    let listening = LISTENING.load(Ordering::Acquire);
    let fired = STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
        .is_some_and(|s| s.tick_with_actual_listening(Instant::now(), actual, listening));
    if fired {
        send_mask();
    }
}

fn should_wake_hold(before: Option<Duration>, after: Option<Duration>) -> bool {
    match (before, after) {
        (None, Some(_)) => true,
        (Some(prev), Some(next)) => next < prev,
        _ => false,
    }
}

fn wait_until_hold_due(state: &Mutex<Option<State>>, wake: &Condvar, listening: impl Fn() -> bool) {
    let mut guard = state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut deadline: Option<Instant> = None;
    loop {
        let now = Instant::now();
        let next = guard
            .as_ref()
            .and_then(|s| s.next_hold_wait_with_listening(now, listening()));
        match next {
            None => {
                deadline = None;
                guard = wake
                    .wait(guard)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            Some(wait) => {
                let target = deadline.map_or(now + wait, |old| old.min(now + wait));
                deadline = Some(target);
                let Some(remaining) = target.checked_duration_since(now) else {
                    break;
                };
                if remaining.is_zero() {
                    break;
                }
                let (next_guard, wait_result) = wake
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard = next_guard;
                if wait_result.timed_out() || Instant::now() >= target {
                    break;
                }
            }
        }
    }
}

pub fn wait_and_tick_hold() {
    wait_until_hold_due(&STATE, &STATE_WAKE, || LISTENING.load(Ordering::Acquire));
    tick_hold();
}

/// 补发未分配键 0xE8（Alt 按住时补发对侧 Ctrl），防止松开 Win/Alt 触发开始菜单或 WinUI 访问键。
fn send_mask() {
    let held = |key: VIRTUAL_KEY| unsafe { GetAsyncKeyState(key.0.into()) } < 0;
    let mut inputs = tap(VIRTUAL_KEY(0xe8)).to_vec();
    if held(VK_MENU) {
        let ctrl = if held(VK_LCONTROL) {
            RIGHT_CTRL
        } else {
            VK_LCONTROL
        };
        inputs.extend(tap(ctrl));
    }
    unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
}

/// 按下 + 抬起一个键，带扫描码（Flutter 等按扫描码认键）；右 Ctrl 是扩展键。
fn tap(key: VIRTUAL_KEY) -> [INPUT; 2] {
    let scan = unsafe { MapVirtualKeyW(u32::from(key.0), MAPVK_VK_TO_VSC) } as u16;
    let extended = if key == RIGHT_CTRL {
        KEYEVENTF_EXTENDEDKEY
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    let input = |flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    [input(extended), input(extended | KEYEVENTF_KEYUP)]
}

#[cfg(test)]
mod tests;
