//! Windows 全局快捷键的物理键与符号映射，两处注册入口共用当前键盘布局。

use qingjian_ipc::HotkeyKey;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN, VkKeyScanW,
};
use windows::Win32::UI::WindowsAndMessaging::WM_APP;
use windows::core::{PCWSTR, w};

/// Win32 `VK_F12` 虚拟键码。
pub const VK_F12: u32 = 0x7B;

/// 剪贴板进程隐藏消息窗口类名（供设置页与 Server 跨进程通知用）。
pub const CLIPBOARD_LISTENER_CLASS: PCWSTR = w!("QingjianClipboardListener");

/// 通知剪贴板进程暂停或恢复全部全局热键的跨进程消息：`wParam = 1` 暂停，`wParam = 0` 恢复。
pub const WM_APP_SUSPEND_HOTKEYS: u32 = WM_APP + 3;

/// Windows 系统调试器默认保留无修饰键 `F12`（`RegisterHotKey` 会失败）；
/// 剪贴板与 server 端均通过低级键盘钩子捕获，设置页与监听线程据此绕开系统保留误报。
pub const fn is_system_reserved_bare_f12(modifiers: HOT_KEY_MODIFIERS, vk: u32) -> bool {
    modifiers.0 == 0 && vk == VK_F12
}

pub fn recorded_key(key: HotkeyKey, shift: bool) -> HotkeyKey {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyboardLayout, MAPVK_VK_TO_VSC, MapVirtualKeyW, ToUnicodeEx,
    };
    let HotkeyKey::Char(ch) = key else {
        return key;
    };
    if !shift || ch.is_ascii_alphabetic() {
        return key;
    }
    let Some((_, code)) = binding(key, false, false, false, false) else {
        return key;
    };
    let mut state = [0u8; 256];
    state[0x10] = 0x80;
    let mut text = [0u16; 8];
    let length = unsafe {
        ToUnicodeEx(
            code,
            MapVirtualKeyW(code, MAPVK_VK_TO_VSC),
            &state,
            &mut text,
            4,
            Some(GetKeyboardLayout(0)),
        )
    };
    if length == 1 {
        HotkeyKey::Char(
            char::from_u32(u32::from(text[0]))
                .filter(char::is_ascii_graphic)
                .unwrap_or(ch),
        )
    } else {
        key
    }
}

pub fn binding(
    key: HotkeyKey,
    control: bool,
    shift: bool,
    alt: bool,
    win: bool,
) -> Option<(HOT_KEY_MODIFIERS, u32)> {
    let (code, implicit) = match key {
        HotkeyKey::Function(number) => {
            if !(1..=24).contains(&number) {
                return None;
            }
            (0x6F + u32::from(number), 0)
        }
        HotkeyKey::Char(ch) => {
            if ch.is_ascii_alphanumeric() {
                (u32::from(ch.to_ascii_uppercase()), 0)
            } else {
                let scan = unsafe { VkKeyScanW(u16::try_from(u32::from(ch)).ok()?) };
                if scan == -1 {
                    return None;
                }
                ((scan as u16 & 0xff) as u32, (scan as u16 >> 8) as u32)
            }
        }
    };
    let mut flags = HOT_KEY_MODIFIERS(0);
    for (on, modifier) in [
        (control || implicit & 2 != 0, MOD_CONTROL),
        (shift || implicit & 1 != 0, MOD_SHIFT),
        (alt || implicit & 4 != 0, MOD_ALT),
        (win, MOD_WIN),
    ] {
        if on {
            flags |= modifier;
        }
    }
    Some((flags, code))
}

#[cfg(test)]
mod tests {
    use super::{VK_F12, binding, is_system_reserved_bare_f12, recorded_key};
    use qingjian_ipc::HotkeyKey;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_SHIFT,
    };

    #[test]
    fn question_mark_maps_to_the_shifted_slash_key() {
        let question = binding(HotkeyKey::Char('?'), true, true, false, false).unwrap();
        assert_eq!(question.0, MOD_CONTROL | MOD_SHIFT);
        assert!(question.1 > 0);
        assert_eq!(
            binding(HotkeyKey::Char('a'), true, false, false, false)
                .unwrap()
                .1,
            0x41
        );
    }

    #[test]
    fn function_keys_map_to_win32_vk_f1_through_f24() {
        for number in 1..=24 {
            let expected_vk = 0x6F + u32::from(number);
            let bare = binding(HotkeyKey::Function(number), false, false, false, false).unwrap();
            assert_eq!(bare, (HOT_KEY_MODIFIERS(0), expected_vk));
            let with_ctrl =
                binding(HotkeyKey::Function(number), true, false, false, false).unwrap();
            assert_eq!(with_ctrl, (MOD_CONTROL, expected_vk));
            assert_eq!(
                recorded_key(HotkeyKey::Function(number), true),
                HotkeyKey::Function(number)
            );
        }
        assert_eq!(
            binding(HotkeyKey::Function(0), false, false, false, false),
            None
        );
        assert_eq!(
            binding(HotkeyKey::Function(25), false, false, false, false),
            None
        );
    }

    #[test]
    fn identifies_system_reserved_bare_f12_only() {
        let (bare_mods, f12_vk) =
            binding(HotkeyKey::Function(12), false, false, false, false).unwrap();
        assert_eq!(f12_vk, VK_F12);
        assert!(is_system_reserved_bare_f12(bare_mods, f12_vk));

        let (ctrl_mods, ctrl_f12_vk) =
            binding(HotkeyKey::Function(12), true, false, false, false).unwrap();
        assert!(!is_system_reserved_bare_f12(ctrl_mods, ctrl_f12_vk));
        assert!(!is_system_reserved_bare_f12(MOD_ALT, VK_F12));

        let (bare_f11_mods, f11_vk) =
            binding(HotkeyKey::Function(11), false, false, false, false).unwrap();
        assert_eq!(f11_vk, 0x7A);
        assert!(!is_system_reserved_bare_f12(bare_f11_mods, f11_vk));
    }
}
