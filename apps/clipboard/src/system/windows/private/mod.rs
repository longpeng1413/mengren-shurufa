//! 私密输入只用 Unicode SendInput，绝不写系统剪贴板；锁屏、休眠和退出立即撤销。

mod automation;
mod com;
mod focus;

use qingjian_clipboard_sync::private::PrivateVault;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, SendInput,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use zeroize::{Zeroize, Zeroizing};

static VAULT: Mutex<Weak<PrivateVault>> = Mutex::new(Weak::new());
static SENDER: Mutex<Option<qingjian_clipboard_sync::service::PrivateSender>> = Mutex::new(None);
static INPUT_GATE: qingjian_clipboard_sync::private::input::InputGate =
    qingjian_clipboard_sync::private::input::InputGate::new();
static RECEIVE: AtomicBool = AtomicBool::new(false);
static COMPAT_PASTE: AtomicBool = AtomicBool::new(false);
static LOCKED: AtomicBool = AtomicBool::new(true);
static SUSPENDED: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_compat_paste(enabled: bool) {
    COMPAT_PASTE.store(enabled, Ordering::SeqCst);
}

pub(crate) fn attach(
    vault: Arc<PrivateVault>,
    sender: qingjian_clipboard_sync::service::PrivateSender,
    enabled: bool,
) {
    automation::cancel();
    let mut current = VAULT.lock().unwrap_or_else(PoisonError::into_inner);
    RECEIVE.store(enabled, Ordering::SeqCst);
    if blocked() {
        vault.suspend();
    }
    *current = Arc::downgrade(&vault);
    *SENDER.lock().unwrap_or_else(PoisonError::into_inner) = Some(sender);
}

pub(crate) fn send_current(only_sensitive: bool) {
    if LOCKED.load(Ordering::SeqCst) || SUSPENDED.load(Ordering::SeqCst) {
        return;
    }
    let Some(secret) = super::clipboard::read_private(only_sensitive) else {
        if !only_sensitive {
            super::listener::notice("private.send_empty");
        }
        return;
    };
    if !SENDER
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .is_some_and(|sender| sender.send(secret))
    {
        super::listener::notice("private.send_failed");
    }
}

fn refresh(locked: Option<bool>, suspended: Option<bool>) {
    let guard = VAULT.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(value) = locked {
        LOCKED.store(value, Ordering::SeqCst);
    }
    if let Some(value) = suspended {
        SUSPENDED.store(value, Ordering::SeqCst);
    }
    if let Some(vault) = guard.upgrade() {
        if blocked() {
            vault.suspend();
        } else {
            vault.resume();
        }
    }
}

pub(crate) fn lock() {
    automation::cancel();
    refresh(Some(true), None);
}

pub(crate) fn unlock() {
    refresh(Some(false), None);
}

pub(crate) fn suspend() {
    automation::cancel();
    refresh(None, Some(true));
}

pub(crate) fn resume() {
    refresh(None, Some(false));
}

#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) fn is_locked() -> bool {
    LOCKED.load(Ordering::SeqCst)
}

fn heal_stale_lock_with(check_unlocked: impl FnOnce() -> bool) -> bool {
    if !LOCKED.load(Ordering::SeqCst) {
        return true;
    }
    if !SUSPENDED.load(Ordering::SeqCst) && check_unlocked() {
        unlock();
        return true;
    }
    false
}

pub(crate) fn session_unlocked() -> bool {
    use windows::Win32::System::RemoteDesktop::{
        WTS_CURRENT_SESSION, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW,
        WTSSessionInfoEx,
    };
    let mut buffer = windows::core::PWSTR::null();
    let mut size = 0;
    unsafe {
        if WTSQuerySessionInformationW(
            None,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut size,
        )
        .is_err()
        {
            return false;
        }
        let unlocked = size as usize >= size_of::<WTSINFOEXW>() && {
            let info = &*buffer.0.cast::<WTSINFOEXW>();
            info.Level == 1 && info.Data.WTSInfoExLevel1.SessionFlags == 1
        };
        WTSFreeMemory(buffer.0.cast());
        unlocked
    }
}

fn current() -> Option<Arc<PrivateVault>> {
    VAULT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .upgrade()
}

/// 有私密内容时吞掉快捷键，即使输入失败也不退回普通粘贴。
pub(crate) fn input() -> bool {
    if INPUT_GATE.active() {
        return true;
    }
    let Some(vault) = current() else {
        return false;
    };
    if !vault.pending() {
        return false;
    }
    input_at(None)
}

fn input_at(target: Option<isize>) -> bool {
    let Some(permit) = INPUT_GATE.acquire() else {
        return true;
    };
    let Some(vault) = current() else {
        return false;
    };
    let Some((secret_id, secret)) = vault.peek() else {
        return false;
    };
    let target = target.unwrap_or_else(|| unsafe { GetForegroundWindow() }.0 as isize);
    let generation = automation::generation();
    std::thread::spawn(move || {
        let _permit = permit;
        let _com = com::Com::new();
        let focus = (unsafe { GetForegroundWindow() }.0 as isize == target)
            .then(|| focus::Focus::capture(false))
            .flatten();
        let until = Instant::now() + Duration::from_secs(2);
        while unsafe { GetForegroundWindow() }.0 as isize != target
            || [0x10, 0x11, 0x12, 0x5B, 0x5C]
                .iter()
                .any(|key| super::key_down(*key))
        {
            if Instant::now() >= until || automation::generation() != generation || blocked() {
                super::listener::notice("private.failed");
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if blocked()
            || automation::generation() != generation
            || target == 0
            || unsafe { GetForegroundWindow() }.0 as isize != target
        {
            super::listener::notice("private.failed");
            return;
        }
        let hwnd = windows::Win32::Foundation::HWND(target as *mut _);
        if focus::is_desktop_or_shell_window(hwnd) {
            tracing::info!(
                window_class = %focus::window_class_name(hwnd),
                "Private input blocked on desktop or shell window"
            );
            super::listener::notice("private.no_input_focus");
            return;
        }
        // 松开快捷键后重确认焦点（按 Alt 可能短暂切焦，且部分浏览器 UIA 节点在松键后才就绪）
        let active_focus = if let Some(captured) = focus
            && captured.unchanged()
        {
            Some(captured)
        } else {
            let mut recaptured = focus::Focus::capture(false);
            if recaptured.is_none() && focus::is_browser_window(hwnd) {
                for _ in 0..3 {
                    std::thread::sleep(Duration::from_millis(25));
                    if blocked()
                        || automation::generation() != generation
                        || unsafe { GetForegroundWindow() }.0 as isize != target
                    {
                        super::listener::notice("private.failed");
                        return;
                    }
                    recaptured = focus::Focus::capture(false);
                    if recaptured.is_some() {
                        break;
                    }
                }
            }
            recaptured
        };
        if !focus::can_accept_text(hwnd, active_focus.as_ref()) {
            tracing::info!(
                window_class = %focus::window_class_name(hwnd),
                "Private input blocked: no editable focus"
            );
            super::listener::notice("private.no_input_focus");
            return;
        }
        let committed = inject(&secret, false);
        tracing::info!(
            committed,
            window_class = %focus::window_class_name(hwnd),
            "Private input completed"
        );
        if committed {
            vault.consume(secret_id);
            automation::cancel();
        } else {
            super::listener::notice("private.failed");
        }
    });
    true
}

pub(super) fn inject(secret: &qingjian_clipboard_sync::private::Secret, replace: bool) -> bool {
    if COMPAT_PASTE.load(Ordering::SeqCst) {
        super::clipboard::paste_secret_transient(secret, replace)
    } else {
        type_into(secret, replace)
    }
}

fn blocked() -> bool {
    LOCKED.load(Ordering::SeqCst)
        || SUSPENDED.load(Ordering::SeqCst)
        || !RECEIVE.load(Ordering::SeqCst)
}

pub(crate) fn received(automatic: bool) {
    automation::received(automatic);
}

pub(crate) fn input_target(target: isize) {
    if !input_at(Some(target)) {
        super::listener::notice("private.empty");
    }
}

pub(crate) fn input_current() {
    if !input() {
        super::listener::notice("private.empty");
    }
}

/// 把远端语音直输过来的文字通过 Unicode SendInput 打进当前焦点输入框（不碰剪贴板）。
pub(crate) fn inject_voice_text(text: &str) -> bool {
    let chars = text.chars().count();
    if text.is_empty() {
        tracing::warn!(
            reason = "empty_text",
            chars = 0,
            "remote voice injection rejected"
        );
        return false;
    }
    if SUSPENDED.load(Ordering::SeqCst) {
        tracing::warn!(
            reason = "suspended",
            chars,
            "remote voice injection rejected"
        );
        return false;
    }
    if LOCKED.load(Ordering::SeqCst) {
        if heal_stale_lock_with(session_unlocked) {
            tracing::info!(
                chars,
                "remote voice injection healed stale lock flag after confirming unlocked session"
            );
        } else {
            tracing::warn!(reason = "locked", chars, "remote voice injection rejected");
            return false;
        }
    }
    let until = Instant::now() + Duration::from_millis(350);
    while [0x10u32, 0x11, 0x12, 0x5B, 0x5C]
        .iter()
        .any(|key| super::key_down(*key))
    {
        if Instant::now() >= until {
            tracing::warn!(
                reason = "modifier_held",
                chars,
                "remote voice injection rejected"
            );
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        tracing::warn!(
            reason = "no_foreground_window",
            chars,
            "remote voice injection rejected"
        );
        return false;
    }
    if focus::is_desktop_or_shell_window(hwnd) {
        tracing::warn!(
            reason = "shell_window",
            window_class = %focus::window_class_name(hwnd),
            chars,
            "remote voice injection rejected"
        );
        return false;
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut keys = Vec::with_capacity(units.len() * 2);
    for unit in units {
        for flags in [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP] {
            keys.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: unit,
                        dwFlags: flags,
                        ..KEYBDINPUT::default()
                    },
                },
            });
        }
    }
    for chunk in keys.chunks(64) {
        let sent = unsafe { SendInput(chunk, size_of::<INPUT>() as i32) } as usize;
        if sent != chunk.len() {
            tracing::warn!(
                reason = "send_input_failed",
                sent,
                expected = chunk.len(),
                window_class = %focus::window_class_name(hwnd),
                chars,
                "remote voice injection failed"
            );
            return false;
        }
        if keys.len() > 64 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    true
}

fn type_into(secret: &qingjian_clipboard_sync::private::Secret, replace: bool) -> bool {
    let units = Zeroizing::new(secret.as_str().encode_utf16().collect::<Vec<_>>());
    let mut keys = Vec::with_capacity(units.len() * 2 + 4);
    if replace {
        use windows::Win32::UI::Input::KeyboardAndMouse::{KEYBD_EVENT_FLAGS, VK_A, VK_CONTROL};
        for (key, up) in [
            (VK_CONTROL, false),
            (VK_A, false),
            (VK_A, true),
            (VK_CONTROL, true),
        ] {
            keys.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: key,
                        dwFlags: if up {
                            KEYEVENTF_KEYUP
                        } else {
                            KEYBD_EVENT_FLAGS(0)
                        },
                        ..KEYBDINPUT::default()
                    },
                },
            });
        }
    }
    for unit in units.iter() {
        for flags in [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP] {
            keys.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: *unit,
                        dwFlags: flags,
                        ..KEYBDINPUT::default()
                    },
                },
            });
        }
    }
    // 分片发送，兼容丢长连续键事件的网页/Electron 密码框
    let mut ok = true;
    for chunk in keys.chunks(64) {
        let sent = unsafe { SendInput(chunk, size_of::<INPUT>() as i32) } as usize;
        if sent != chunk.len() {
            ok = false;
            break;
        }
        if keys.len() > 64 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    // INPUT 是无析构的 Win32 POD；覆盖编码后的键盘事件副本。
    unsafe {
        std::slice::from_raw_parts_mut(
            keys.as_mut_ptr().cast::<u8>(),
            keys.len() * size_of::<INPUT>(),
        )
    }
    .zeroize();

    ok
}

#[cfg(test)]
mod tests {
    use super::{heal_stale_lock_with, is_locked, lock, resume, suspend};

    #[test]
    fn stale_lock_heals_only_when_not_suspended_and_session_unlocked() {
        let _guard = super::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        resume();
        lock();
        assert!(is_locked());
        assert!(!heal_stale_lock_with(|| false));
        assert!(is_locked());

        suspend();
        assert!(!heal_stale_lock_with(|| true));
        assert!(is_locked());

        resume();
        assert!(heal_stale_lock_with(|| true));
        assert!(!is_locked());
        lock();
    }
}
