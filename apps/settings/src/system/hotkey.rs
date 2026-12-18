//! Windows 简体中文输入法的 Ctrl + Space（输入法 / 非输入法切换）：状态由系统保存，不写进青简配置，也会影响微软拼音。
//! 另有全局快捷键的占用检查。

use qingjian_platform::KeyCombo;
use qingjian_platform::global_hotkey::{CLIPBOARD_LISTENER_CLASS, WM_APP_SUSPEND_HOTKEYS};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::Input::Ime::{
    IME_CHOTKEY_IME_NONIME_TOGGLE, ImmGetHotKey, ImmSetHotKey, MOD_IGNORE_ALL_MODIFIER, MOD_LEFT,
    MOD_RIGHT,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HKL, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, HWND_MESSAGE, PostMessageW};
use windows::core::PCWSTR;

use crate::i18n::tr;

/// 通知后台剪贴板进程临时暂停（`true`）或恢复（`false`）全局热键，
/// 防止用户在设置页录制已绑定的 `F11`/`F12` 等热键时被后台直接吞掉。
pub fn set_clipboard_hotkeys_suspended(suspended: bool) {
    let Ok(hwnd) = (unsafe {
        FindWindowExW(
            Some(HWND_MESSAGE),
            None,
            CLIPBOARD_LISTENER_CLASS,
            PCWSTR::null(),
        )
    }) else {
        return;
    };
    if hwnd.0.is_null() {
        return;
    }
    let flag = usize::from(suspended);
    if let Err(error) =
        unsafe { PostMessageW(Some(hwnd), WM_APP_SUSPEND_HOTKEYS, WPARAM(flag), LPARAM(0)) }
    {
        tracing::debug!(
            %error,
            suspended,
            "post clipboard hotkey suspend message failed"
        );
    }
}

/// 这个组合现在能注册成全局快捷键：试着注册一下马上放掉。系统保留的（Win + V）与别的程序占着的都注册不上；
/// 无修饰键 F12 由 Windows 调试器保留但剪贴板与 server 端走低级键盘钩子捕获，直接视作可用。
pub fn combo_available(combo: KeyCombo) -> bool {
    let Some((modifiers, key)) = qingjian_platform::global_hotkey::binding(
        combo.key,
        combo.modifiers.control,
        combo.modifiers.shift,
        combo.modifiers.option,
        combo.modifiers.command,
    ) else {
        return false;
    };
    if qingjian_platform::global_hotkey::is_system_reserved_bare_f12(modifiers, key) {
        return true;
    }
    const PROBE_ID: i32 = 0x5157;
    let registered =
        unsafe { RegisterHotKey(None, PROBE_ID, modifiers | MOD_NOREPEAT, key) }.is_ok();
    if registered && let Err(error) = unsafe { UnregisterHotKey(None, PROBE_ID) } {
        tracing::debug!(%error, "unregister probe hotkey failed");
    }
    registered
}

pub fn ctrl_space_enabled() -> bool {
    let mut modifiers = 0;
    let mut key = 0;
    let mut layout = HKL::default();
    unsafe {
        ImmGetHotKey(
            IME_CHOTKEY_IME_NONIME_TOGGLE.0,
            &mut modifiers,
            &mut key,
            &mut layout,
        )
    }
    .as_bool()
        && is_ctrl_space(modifiers, key, layout)
}

fn is_ctrl_space(modifiers: u32, key: u32, layout: HKL) -> bool {
    // 左右 Ctrl 标记不改变组合；忽略修饰键或叠加 Alt / Shift / Win 的绑定不能显示为 Ctrl + Space。
    key == u32::from(VK_SPACE.0)
        && modifiers & (0x0F | MOD_IGNORE_ALL_MODIFIER) == MOD_CONTROL.0
        && layout == HKL::default()
}

pub fn set_ctrl_space(enabled: bool) -> Result<(), String> {
    // 防止用户取消勾选前，别的程序已把此槽位改成另一种组合。
    if !enabled && !ctrl_space_enabled() {
        return Ok(());
    }
    let (modifiers, key) = if enabled {
        (MOD_CONTROL.0 | MOD_LEFT | MOD_RIGHT, u32::from(VK_SPACE.0))
    } else {
        (0, 0)
    };
    let changed = unsafe {
        ImmSetHotKey(
            IME_CHOTKEY_IME_NONIME_TOGGLE.0,
            modifiers,
            key,
            HKL::default(),
        )
    }
    .as_bool();
    if changed && ctrl_space_enabled() == enabled {
        Ok(())
    } else {
        Err(tr("language.ctrl_space_failed").to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_system_ctrl_space_binding_is_checked() {
        for side in [0, MOD_LEFT, MOD_RIGHT, MOD_LEFT | MOD_RIGHT] {
            assert!(is_ctrl_space(MOD_CONTROL.0 | side, 0x20, HKL::default()));
        }
        for modifiers in [0, 0x01, 0x03, 0x06, 0x0A, MOD_IGNORE_ALL_MODIFIER | 0x02] {
            assert!(!is_ctrl_space(modifiers, 0x20, HKL::default()));
        }
        assert!(!is_ctrl_space(0x02, 0, HKL::default()));
        assert!(!is_ctrl_space(0x02, 0x20, HKL(std::ptr::dangling_mut())));
    }

    #[test]
    fn bare_f12_is_treated_as_available_via_low_level_hook() {
        let f12: KeyCombo = "f12".parse().unwrap();
        assert!(combo_available(f12));
    }

    #[test]
    fn suspend_notification_tolerates_missing_listener_window() {
        set_clipboard_hotkeys_suspended(false);
    }
}
