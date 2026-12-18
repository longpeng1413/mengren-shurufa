//! Windows 剪贴板兜底低级键盘钩子（`WH_KEYBOARD_LL`）：
//! 仅在存在系统调试器保留的裸 `F12` 等无法通过 `RegisterHotKey` 注册的热键时按需启动独立高优先级专责消息线程，
//! 与剪贴板同步读图/截图编码彻底隔离，防止超时卡死键盘与 Windows 静默摘钩；无槽位或进程退出时自动停线程卸钩。

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT,
    LLKHF_INJECTED, MSG, PM_NOREMOVE, PeekMessageW, PostMessageW, PostThreadMessageW,
    SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_QUIT,
    WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// 钩子命中热键后异步投递回监听窗口的消息号（避开 `tray::CALLBACK = WM_APP + 1`）。
pub(crate) const WM_APP_HOOK_HOTKEY: u32 = WM_APP + 2;

/// 热路径无锁预筛容量（剪贴板最多 3 个全局热键槽位，预留 4 槽；超出自动退回锁内精确查表）。
const WATCHED_CAPACITY: usize = 4;

static WATCHED_VKS: [AtomicU32; WATCHED_CAPACITY] = [const { AtomicU32::new(0) }; WATCHED_CAPACITY];
static WATCHED_OVERFLOW: AtomicBool = AtomicBool::new(false);

/// 供监听线程与独立高优先级钩子线程共享的纯状态（绝不持锁调用阻塞 API）。
static SHARED: Mutex<Shared> = Mutex::new(Shared::new());

/// 仅由监听线程持有，管理专责钩子线程的按需启停；钩子回调永不碰此锁，避免任何锁顺序交叉。
static CONTROLLER: Mutex<Controller<HookWorker>> = Mutex::new(Controller::new());

/// 一个交给低级键盘钩子监听的热键槽位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HookSlot {
    pub id: i32,

    /// 与 `RegisterHotKey` 一致的修饰键位掩码（裸功能键为 0）。
    pub modifiers: u32,

    /// Win32 虚拟键码（如 `VK_F12 = 0x7B`）。
    pub vk: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyPhase {
    Down,
    Up,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Decision {
    Pass,
    SwallowOnly,
    FireAndSwallow(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SlotEntry {
    slot: HookSlot,

    pressed: bool,
}

/// 纯 Rust 钩子状态机：热路径先按目标 `vk` 过滤再惰性读修饰键，支持防注入循环、防连发与锁屏复位。
#[derive(Default)]
pub(super) struct HookState {
    slots: Vec<SlotEntry>,
}

impl HookState {
    pub(super) const fn new() -> Self {
        Self { slots: Vec::new() }
    }

    pub(super) fn reconfigure(&mut self, next: &[HookSlot]) {
        let previous = std::mem::take(&mut self.slots);
        self.slots = next
            .iter()
            .copied()
            .map(|slot| {
                let pressed = previous
                    .iter()
                    .any(|entry| entry.slot.vk == slot.vk && entry.pressed);
                SlotEntry { slot, pressed }
            })
            .collect();
    }

    pub(super) fn clear(&mut self) {
        self.slots.clear();
    }

    /// 锁屏、会话断开或系统休眠时清空 `pressed`，防止漏收 `WM_KEYUP` 导致回桌面后首按被误吞。
    pub(super) fn reset_pressed(&mut self) {
        for entry in &mut self.slots {
            entry.pressed = false;
        }
    }

    pub(super) fn handle_lazy(
        &mut self,
        vk: u32,
        phase: KeyPhase,
        injected: bool,
        read_modifiers: impl FnOnce() -> u32,
    ) -> Decision {
        if injected || !self.slots.iter().any(|entry| entry.slot.vk == vk) {
            return Decision::Pass;
        }
        match phase {
            KeyPhase::Up => {
                let mut swallowed = false;
                for entry in &mut self.slots {
                    if entry.slot.vk == vk && entry.pressed {
                        entry.pressed = false;
                        swallowed = true;
                    }
                }
                if swallowed {
                    Decision::SwallowOnly
                } else {
                    Decision::Pass
                }
            }
            KeyPhase::Down => {
                if self
                    .slots
                    .iter()
                    .any(|entry| entry.slot.vk == vk && entry.pressed)
                {
                    return Decision::SwallowOnly;
                }
                let held_modifiers = read_modifiers();
                if let Some(entry) = self
                    .slots
                    .iter_mut()
                    .find(|entry| entry.slot.vk == vk && entry.slot.modifiers == held_modifiers)
                {
                    entry.pressed = true;
                    return Decision::FireAndSwallow(entry.slot.id);
                }
                Decision::Pass
            }
        }
    }
}

struct Shared {
    target: isize,

    state: HookState,
}

impl Shared {
    const fn new() -> Self {
        Self {
            target: 0,
            state: HookState::new(),
        }
    }
}

pub(super) struct Controller<W> {
    worker: Option<W>,
}

impl<W> Controller<W> {
    pub(super) const fn new() -> Self {
        Self { worker: None }
    }

    #[cfg(test)]
    pub(super) fn has_worker(&self) -> bool {
        self.worker.is_some()
    }

    pub(super) fn sync_with<E>(
        &mut self,
        non_empty: bool,
        start: impl FnOnce() -> Result<W, E>,
        stop: impl FnOnce(W),
    ) -> Result<(), E> {
        if !non_empty {
            self.release_with(stop);
            return Ok(());
        }
        if self.worker.is_none() {
            self.worker = Some(start()?);
        }
        Ok(())
    }

    pub(super) fn release_with(&mut self, stop: impl FnOnce(W)) {
        if let Some(worker) = self.worker.take() {
            stop(worker);
        }
    }
}

pub(super) struct HookWorker {
    thread_id: u32,

    join: JoinHandle<()>,
}

struct LocalHook(HHOOK);

impl Drop for LocalHook {
    fn drop(&mut self) {
        if let Err(error) = unsafe { UnhookWindowsHookEx(self.0) } {
            tracing::warn!(%error, "unhook clipboard fallback keyboard hook failed");
        } else {
            tracing::info!("clipboard fallback keyboard hook uninstalled");
        }
    }
}

/// 监听线程退出时的 RAII 清理守卫，确保必然停止专用钩子线程并卸钩。
pub(crate) struct HookGuard;

impl Drop for HookGuard {
    fn drop(&mut self) {
        uninstall();
    }
}

fn update_watched_vks(slots: &[HookSlot]) {
    let mut unique = [0u32; WATCHED_CAPACITY];
    let mut count = 0usize;
    let mut overflow = false;
    for slot in slots {
        if slot.vk == 0 || unique[..count].contains(&slot.vk) {
            continue;
        }
        if count < WATCHED_CAPACITY {
            unique[count] = slot.vk;
            count += 1;
        } else {
            overflow = true;
            break;
        }
    }
    for (cell, vk) in WATCHED_VKS.iter().zip(unique) {
        cell.store(vk, Ordering::Release);
    }
    WATCHED_OVERFLOW.store(overflow, Ordering::Release);
}

fn may_watch_vk(vk: u32) -> bool {
    if vk == 0 {
        return false;
    }
    if WATCHED_OVERFLOW.load(Ordering::Acquire) {
        return true;
    }
    WATCHED_VKS
        .iter()
        .any(|cell| cell.load(Ordering::Acquire) == vk)
}

fn clear_shared() {
    update_watched_vks(&[]);
    let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
    shared.target = 0;
    shared.state.clear();
}

/// 同步兜底钩子槽位并按需启停独立高优先级钩子线程；槽位为空时立即停线程卸钩。
pub(crate) fn sync(window: HWND, slots: &[HookSlot]) -> bool {
    let mut controller = CONTROLLER.lock().unwrap_or_else(PoisonError::into_inner);
    if slots.is_empty() {
        clear_shared();
        controller.release_with(stop_worker);
        return true;
    }
    {
        let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
        shared.target = window.0 as isize;
        shared.state.reconfigure(slots);
    }
    update_watched_vks(slots);
    match controller.sync_with(true, start_worker, stop_worker) {
        Ok(()) => true,
        Err(error) => {
            clear_shared();
            tracing::warn!(%error, "clipboard fallback keyboard hook worker unavailable");
            false
        }
    }
}

/// 停止独立钩子线程、卸载系统钩子并清空槽位（幂等，可安全重复调用）。
pub(crate) fn uninstall() {
    let mut controller = CONTROLLER.lock().unwrap_or_else(PoisonError::into_inner);
    clear_shared();
    controller.release_with(stop_worker);
}

/// 锁屏、会话断开或系统休眠时清空所有槽位的 `pressed` 状态。
pub(crate) fn reset_pressed() {
    let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
    shared.state.reset_pressed();
}

pub(super) fn start_worker() -> Result<HookWorker, String> {
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);
    let join = std::thread::Builder::new()
        .name("clipboard-hotkey-hook".to_owned())
        .spawn(move || unsafe {
            if let Err(error) = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) {
                tracing::debug!(%error, "set clipboard hotkey hook thread priority failed");
            }
            // 先创建本线程消息队列，确保主线程立即发 WM_QUIT 不会落空
            let mut msg = MSG::default();
            if PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE).as_bool() {
                tracing::trace!("clipboard hotkey hook thread queue primed");
            }
            let handle = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), None, 0) {
                Ok(handle) => handle,
                Err(error) => {
                    if let Err(send_error) = ready_tx.send(Err(error.to_string())) {
                        tracing::debug!(%send_error, "hook startup receiver dropped");
                    }
                    return;
                }
            };
            let _local_hook = LocalHook(handle);
            let tid = GetCurrentThreadId();
            if ready_tx.send(Ok(tid)).is_err() {
                return;
            }
            tracing::info!(
                thread_id = tid,
                "clipboard fallback keyboard hook thread started"
            );
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                DispatchMessageW(&msg);
            }
            tracing::info!(
                thread_id = tid,
                "clipboard fallback keyboard hook thread stopped"
            );
        })
        .map_err(|error| error.to_string())?;
    match ready_rx.recv() {
        Ok(Ok(thread_id)) => Ok(HookWorker { thread_id, join }),
        Ok(Err(error)) => {
            if join.join().is_err() {
                tracing::warn!("clipboard hotkey hook thread panicked during startup");
            }
            Err(error)
        }
        Err(error) => {
            if join.join().is_err() {
                tracing::warn!("clipboard hotkey hook thread panicked before signaling ready");
            }
            Err(error.to_string())
        }
    }
}

pub(super) fn stop_worker(worker: HookWorker) {
    if let Err(error) =
        unsafe { PostThreadMessageW(worker.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) }
    {
        tracing::warn!(
            %error,
            thread_id = worker.thread_id,
            "post WM_QUIT to clipboard hotkey hook thread failed"
        );
    }
    if worker.join.join().is_err() {
        tracing::warn!(
            thread_id = worker.thread_id,
            "clipboard hotkey hook thread panicked on shutdown"
        );
    }
}

fn current_modifiers() -> u32 {
    let held = |vk: i32| unsafe { GetAsyncKeyState(vk) } < 0;
    let mut mask = 0u32;
    if held(0xA4) || held(0xA5) || held(0x12) {
        mask |= MOD_ALT.0;
    }
    if held(0xA2) || held(0xA3) || held(0x11) {
        mask |= MOD_CONTROL.0;
    }
    if held(0xA0) || held(0xA1) || held(0x10) {
        mask |= MOD_SHIFT.0;
    }
    if held(0x5B) || held(0x5C) {
        mask |= MOD_WIN.0;
    }
    mask
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    qingjian_ipc::ffi::guard_with(
        || unsafe { CallNextHookEx(None, code, wparam, lparam) },
        || {
            if code != HC_ACTION as i32
                || lparam.0 == 0
                || !(lparam.0 as *const KBDLLHOOKSTRUCT).is_aligned()
            {
                return unsafe { CallNextHookEx(None, code, wparam, lparam) };
            }
            let phase = match wparam.0 as u32 {
                WM_KEYDOWN | WM_SYSKEYDOWN => KeyPhase::Down,
                WM_KEYUP | WM_SYSKEYUP => KeyPhase::Up,
                _ => return unsafe { CallNextHookEx(None, code, wparam, lparam) },
            };
            let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            if info.flags.contains(LLKHF_INJECTED) || !may_watch_vk(info.vkCode) {
                return unsafe { CallNextHookEx(None, code, wparam, lparam) };
            }
            let (decision, target_raw) = {
                let mut shared = SHARED.lock().unwrap_or_else(PoisonError::into_inner);
                let decision =
                    shared
                        .state
                        .handle_lazy(info.vkCode, phase, false, current_modifiers);
                (decision, shared.target)
            };
            match decision {
                Decision::Pass => unsafe { CallNextHookEx(None, code, wparam, lparam) },
                Decision::SwallowOnly => LRESULT(1),
                Decision::FireAndSwallow(id) => {
                    let target = HWND(target_raw as *mut _);
                    if !target.is_invalid()
                        && let Err(error) = unsafe {
                            PostMessageW(
                                Some(target),
                                WM_APP_HOOK_HOTKEY,
                                WPARAM(id as usize),
                                LPARAM(0),
                            )
                        }
                    {
                        tracing::warn!(%error, id, "post clipboard hook hotkey failed");
                    }
                    LRESULT(1)
                }
            }
        },
    )
}
