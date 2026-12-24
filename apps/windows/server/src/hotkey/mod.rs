//! Windows 全局语音及翻译快捷键。物理修饰键始终成对放行。
//!
//! 低级键盘 / 鼠标钩子装在专用线程上：钩子回调必须在 LowLevelHooksTimeout（约 1 秒）内返回，
//! 超时多次后系统会静默卸掉钩子，放在要画候选窗的 UI 线程上，机器一卡快捷键就永久失灵。
use crate::dispatch::{TranslatorKeys, VoiceInsertResult};
use crate::ipc::Work;
use qingjian_platform::foreground::InputFocus;
use qingjian_platform::{KeyCombo, VoiceConfig, VoiceHotkey, global_hotkey};
use std::sync::{
    Mutex, OnceLock,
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
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MAPVK_VK_TO_VSC, MapVirtualKeyW,
    SendInput, VIRTUAL_KEY, VK_CONTROL, VK_LCONTROL, VK_LWIN, VK_MENU, VK_RCONTROL as RIGHT_CTRL,
    VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
    MSLLHOOKSTRUCT, SetWindowsHookExW, TranslateMessage, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_KEYDOWN,
    WM_KEYUP, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WM_RBUTTONDOWN,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN,
};

pub static LISTENING: AtomicBool = AtomicBool::new(false);
static STATE: Mutex<Option<State>> = Mutex::new(None);
type Combo = (u32, u32);
struct State {
    work: Sender<Work>,
    voice: VoiceHotkey,
    hold: Duration,
    speak: Option<Combo>,
    translate: Option<Combo>,
    modifiers: u8,
    pending: Option<(u32, Instant)>,
    held_voice: Option<u32>,
    swallowed: Vec<u32>,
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
const fn physical_bit(vk: u32) -> u8 {
    match vk {
        0xA4 | 0xA5 => 1 << (vk - 0xA4),
        0xA2 | 0xA3 => 4 << (vk - 0xA2),
        0xA0 | 0xA1 => 16 << (vk - 0xA0),
        0x5B | 0x5C => 64 << (vk - 0x5B),
        _ => 0,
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
    fn reconcile_modifiers(&mut self, actual: u8, active_vk: Option<u32>) {
        // WH_KEYBOARD_LL 早于 GetAsyncKeyState 更新，保留当前键位
        let keep = actual | active_vk.map_or(0, physical_bit);
        let dropped = self.modifiers & !keep;
        self.modifiers &= keep;
        if dropped != 0 {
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
    #[cfg(test)]
    fn key(&mut self, vk: u32, down: bool, injected: bool, now: Instant) -> bool {
        let actual = self.modifiers;
        let vk_was_down = self.swallowed.contains(&vk);
        self.key_with_actual(vk, down, injected, now, actual, vk_was_down)
    }
    fn key_with_actual(
        &mut self,
        vk: u32,
        down: bool,
        injected: bool,
        now: Instant,
        actual_modifiers: u8,
        vk_was_down: bool,
    ) -> bool {
        if injected {
            return false;
        }
        self.reconcile_modifiers(actual_modifiers, Some(vk));
        if let Some(index) = self.swallowed.iter().position(|k| *k == vk) {
            if !down {
                self.swallowed.swap_remove(index);
                self.release(vk);
                return true;
            }
            if vk_was_down {
                return true;
            }
            self.swallowed.swap_remove(index);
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
                if self.modifiers & physical == 0
                    && matches!(
                        (self.voice, vk),
                        (VoiceHotkey::RightAlt, 0xA5)
                            | (VoiceHotkey::RightCtrl, 0xA3)
                            | (VoiceHotkey::Win, 0x5B | 0x5C)
                    )
                {
                    self.pending = Some((vk, now));
                }
                self.modifiers |= physical;
            } else {
                self.modifiers &= !physical;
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
        let mods = (0..4).fold(0, |mask, i| {
            mask | (u32::from(self.modifiers & (3 << (2 * i)) != 0) << i)
        });
        let pressed = Some((mods, vk));
        let work = if vk == 0x1B && (LISTENING.load(Ordering::Acquire) || self.held_voice.is_some())
        {
            self.held_voice = None;
            Work::VoiceCancel
        } else if self.translate == pressed {
            self.mask = mods & (MOD_ALT | MOD_WIN) != 0;
            Work::OpenTranslator
        } else if self.voice == VoiceHotkey::Shortcut && self.speak == pressed {
            self.mask = mods & (MOD_ALT | MOD_WIN) != 0;
            self.held_voice = Some(vk);
            Work::VoiceKey { down: true }
        } else {
            return false;
        };
        self.swallowed.push(vk);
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
    fn tick_with_actual(&mut self, now: Instant, actual_modifiers: u8) -> bool {
        self.reconcile_modifiers(actual_modifiers, None);
        self.tick(now)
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
        state.swallowed.clear();
        state.reconcile_modifiers(query_actual_modifiers(), None);
    }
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
                let (actual_modifiers, vk_was_down) = if injected {
                    (0, false)
                } else {
                    (query_actual_modifiers(), query_vk_down(k.vkCode))
                };
                let (swallow, mask) = STATE
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
                    .map_or((false, false), |s| {
                        let swallow = s.key_with_actual(
                            k.vkCode,
                            down,
                            injected,
                            Instant::now(),
                            actual_modifiers,
                            vk_was_down,
                        );
                        (swallow, std::mem::take(&mut s.mask))
                    });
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
    let fired = STATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_mut()
        .is_some_and(|s| s.tick_with_actual(Instant::now(), actual));
    if fired {
        send_mask();
    }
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

const VOICE_SEND_CHUNK: usize = 64;
const VOICE_CHUNK_GAP: Duration = Duration::from_millis(1);

fn encode_unicode_inputs(text: &str) -> Vec<INPUT> {
    text.encode_utf16()
        .flat_map(|unit| {
            [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP].map(|flags| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: unit,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            })
        })
        .collect()
}

fn voice_sender() -> &'static Sender<(InputFocus, Vec<INPUT>)> {
    static SENDER: OnceLock<Sender<(InputFocus, Vec<INPUT>)>> = OnceLock::new();
    SENDER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(InputFocus, Vec<INPUT>)>();
        if let Err(error) = std::thread::Builder::new()
            .name("qingjian-voice-send".to_owned())
            .spawn(move || {
                for (target, keys) in rx {
                    send_chunked(target, &keys);
                }
            })
        {
            tracing::warn!(%error, "cannot spawn voice send worker");
        }
        tx
    })
}

fn send_chunked(target: InputFocus, keys: &[INPUT]) {
    deliver_chunks_with(
        keys,
        || InputFocus::current() == Some(target),
        |chunk| {
            let written = unsafe { SendInput(chunk, size_of::<INPUT>() as i32) };
            if written as usize != chunk.len() {
                tracing::warn!(
                    written,
                    expected = chunk.len(),
                    "Unicode input chunk delivery failed"
                );
                return false;
            }
            true
        },
        || std::thread::sleep(VOICE_CHUNK_GAP),
    );
}

fn deliver_chunks_with(
    keys: &[INPUT],
    mut focus_matches: impl FnMut() -> bool,
    mut send_batch: impl FnMut(&[INPUT]) -> bool,
    mut pause: impl FnMut(),
) -> bool {
    let mut chunks = keys.chunks(VOICE_SEND_CHUNK).peekable();
    while let Some(chunk) = chunks.next() {
        if !focus_matches() {
            return false;
        }
        if !send_batch(chunk) {
            return false;
        }
        if chunks.peek().is_some() {
            pause();
        }
    }
    true
}

pub fn insert_voice(target: InputFocus, text: &str) -> VoiceInsertResult {
    if [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
        .iter()
        .any(|key| unsafe { GetAsyncKeyState(key.0.into()) } < 0)
    {
        return VoiceInsertResult::Busy;
    }
    let keys = encode_unicode_inputs(text);
    if InputFocus::current() != Some(target) {
        return VoiceInsertResult::Failed;
    }
    if keys.len() <= VOICE_SEND_CHUNK {
        let written = unsafe { SendInput(&keys, size_of::<INPUT>() as i32) };
        if written as usize == keys.len() {
            VoiceInsertResult::Sent
        } else {
            tracing::warn!(
                written,
                expected = keys.len(),
                "Unicode input delivery failed"
            );
            VoiceInsertResult::Failed
        }
    } else if voice_sender().send((target, keys)).is_ok() {
        VoiceInsertResult::Sent
    } else {
        VoiceInsertResult::Failed
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod chunk_tests {
    use super::{VOICE_SEND_CHUNK, deliver_chunks_with, encode_unicode_inputs};

    #[test]
    fn long_text_splits_into_64_event_chunks_and_aborts_on_focus_loss() {
        let keys = encode_unicode_inputs(&"中".repeat(70));
        assert_eq!(keys.len(), 140);

        let mut sizes = Vec::new();
        let mut pauses = 0usize;
        let ok = deliver_chunks_with(
            &keys,
            || true,
            |chunk| {
                sizes.push(chunk.len());
                true
            },
            || pauses += 1,
        );
        assert!(ok);
        assert_eq!(sizes, vec![VOICE_SEND_CHUNK, VOICE_SEND_CHUNK, 12]);
        assert_eq!(pauses, 2);

        let mut checks = 0usize;
        let mut sent_before_abort = 0usize;
        let aborted = deliver_chunks_with(
            &keys,
            || {
                checks += 1;
                checks <= 2
            },
            |_| {
                sent_before_abort += 1;
                true
            },
            || {},
        );
        assert!(!aborted);
        assert_eq!(sent_before_abort, 2);
    }
}
