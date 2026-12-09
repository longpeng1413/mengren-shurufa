//! 只查询焦点、控件类型和密码标记，不读取应用输入值。

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationValuePattern,
    UIA_DocumentControlTypeId, UIA_EditControlTypeId, UIA_TextEditPatternId, UIA_ValuePatternId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GA_ROOT, GUI_CARETBLINKING, GUITHREADINFO, GetAncestor, GetClassNameW,
    GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId,
};
use windows::core::w;

pub(super) struct Focus {
    automation: IUIAutomation,

    element: IUIAutomationElement,

    window: HWND,

    password: bool,
}

impl Focus {
    pub fn capture(password: bool) -> Option<Self> {
        let window = unsafe { GetForegroundWindow() };
        if window.is_invalid() || is_desktop_or_shell_window(window) {
            return None;
        }
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok()?;
        let element = unsafe { automation.GetFocusedElement() }.ok()?;
        let kind = unsafe { element.CurrentControlType() }.ok()?;
        if !unsafe { element.CurrentIsKeyboardFocusable() }
            .ok()?
            .as_bool()
            || !unsafe { element.CurrentIsEnabled() }.ok()?.as_bool()
        {
            return None;
        }
        let is_password = unsafe { element.CurrentIsPassword() }.ok()?.as_bool();
        if password && !is_password {
            return None;
        }
        let value_pattern =
            unsafe { element.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) };
        let (has_value_pattern, value_read_only) = match value_pattern {
            Ok(pattern) => (
                true,
                unsafe { pattern.CurrentIsReadOnly() }
                    .ok()
                    .map(|value| value.as_bool()),
            ),
            Err(_) => (false, None),
        };
        let has_text_edit_pattern =
            unsafe { element.GetCurrentPattern(UIA_TextEditPatternId) }.is_ok();
        let editable = is_editable_uia_control(
            kind.0,
            has_value_pattern,
            value_read_only,
            has_text_edit_pattern,
        ) || (kind == UIA_DocumentControlTypeId
            && value_read_only != Some(true)
            && !is_browser_window(window)
            && has_active_caret(window));
        if !editable {
            return None;
        }
        Some(Self {
            automation,
            element,
            window,
            password: is_password,
        })
    }

    pub fn unchanged(&self) -> bool {
        if unsafe { GetForegroundWindow() } != self.window {
            return false;
        }
        let browser = is_browser_window(self.window);
        // 手动触发时，浏览器内部 DOM 局部刷新极易导致 UIA 节点句柄变动，只要窗口没切走就允许注入
        if !self.password && browser {
            return true;
        }
        let Ok(focused) = (unsafe { self.automation.GetFocusedElement() }) else {
            return false;
        };
        if self.password {
            let is_pw = unsafe { focused.CurrentIsPassword() }.is_ok_and(|value| value.as_bool());
            if !is_pw {
                return false;
            }
            if browser && unsafe { focused.CurrentIsEnabled() }.is_ok_and(|value| value.as_bool()) {
                return true;
            }
        }
        unsafe { self.automation.CompareElements(&self.element, &focused) }
            .is_ok_and(|value| value.as_bool())
    }

    pub fn password(&self) -> bool {
        self.password
    }
}

pub(super) fn can_accept_text(window: HWND, captured: Option<&Focus>) -> bool {
    if window.is_invalid() || is_desktop_or_shell_window(window) {
        return false;
    }
    if captured.is_some() {
        return true;
    }
    has_active_caret(window) || is_terminal_window(window)
}

pub(super) fn window_class_name(window: HWND) -> String {
    window_class(window)
}

fn window_class(window: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(window, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

fn is_desktop_or_shell_class(class: &str) -> bool {
    matches!(
        class,
        "Progman"
            | "WorkerW"
            | "SHELLDLL_DefView"
            | "SysListView32"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "DV2ControlHost"
            | "TopLevelWindowForOverflowXamlIsland"
            | "XamlExplorerHostIslandWindow"
            | "Shell_InputSwitchTopLevelWindow"
            | "EdgeUiInputTopWndClass"
            | "DummyDWMListenerWindow"
            | "TaskListThumbnailWnd"
            | "Shell_LightDismissOverlay"
            | "TaskManagerWindow"
    )
}

fn is_editable_uia_control(
    control_type: i32,
    has_value_pattern: bool,
    value_read_only: Option<bool>,
    has_text_edit_pattern: bool,
) -> bool {
    if value_read_only == Some(true) {
        return false;
    }
    if has_value_pattern && value_read_only == Some(false) {
        return true;
    }
    if control_type == UIA_EditControlTypeId.0 {
        return true;
    }
    has_text_edit_pattern
}

pub(super) fn is_desktop_or_shell_window(window: HWND) -> bool {
    if window.is_invalid() {
        return true;
    }
    if is_desktop_or_shell_class(&window_class(window)) {
        return true;
    }
    let root = unsafe { GetAncestor(window, GA_ROOT) };
    if !root.is_invalid() && root != window && is_desktop_or_shell_class(&window_class(root)) {
        return true;
    }
    let host = if !root.is_invalid() { root } else { window };
    unsafe { FindWindowExW(Some(host), None, w!("SHELLDLL_DefView"), None) }
        .is_ok_and(|child| !child.is_invalid())
}

fn is_terminal_window(window: HWND) -> bool {
    let class = window_class(window);
    matches!(
        class.as_str(),
        "ConsoleWindowClass" | "CASCADIA_HOSTING_WINDOW_CLASS" | "mintty" | "VirtualConsoleClass"
    )
}

fn has_active_caret(window: HWND) -> bool {
    let thread_id = unsafe { GetWindowThreadProcessId(window, None) };
    if thread_id == 0 {
        return false;
    }
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetGUIThreadInfo(thread_id, &mut info) }.is_err() || info.hwndCaret.is_invalid() {
        return false;
    }
    let blinking = (info.flags.0 & GUI_CARETBLINKING.0) != 0;
    let has_size = info.rcCaret.right > info.rcCaret.left || info.rcCaret.bottom > info.rcCaret.top;
    blinking && has_size && !is_desktop_or_shell_window(info.hwndCaret)
}

pub(super) fn is_browser_window(window: HWND) -> bool {
    let class = window_class(window);
    class.contains("Chrome_WidgetWin")
        || class.contains("MozillaWindowClass")
        || class.contains("ApplicationFrameWindow")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_and_shell_classes_are_blocked() {
        for class in [
            "Progman",
            "WorkerW",
            "SHELLDLL_DefView",
            "SysListView32",
            "Shell_TrayWnd",
            "Shell_SecondaryTrayWnd",
            "NotifyIconOverflowWindow",
            "DV2ControlHost",
            "TopLevelWindowForOverflowXamlIsland",
            "XamlExplorerHostIslandWindow",
            "Shell_InputSwitchTopLevelWindow",
            "EdgeUiInputTopWndClass",
            "DummyDWMListenerWindow",
            "TaskListThumbnailWnd",
            "Shell_LightDismissOverlay",
            "TaskManagerWindow",
        ] {
            assert!(
                is_desktop_or_shell_class(class),
                "{class} should be blocked"
            );
        }
        assert!(!is_desktop_or_shell_class("Chrome_WidgetWin_1"));
        assert!(!is_desktop_or_shell_class("Notepad"));
    }

    #[test]
    fn editable_uia_control_distinguishes_readonly_document_from_inputs() {
        assert!(is_editable_uia_control(
            UIA_EditControlTypeId.0,
            true,
            Some(false),
            false
        ));
        assert!(is_editable_uia_control(
            UIA_EditControlTypeId.0,
            false,
            None,
            false
        ));
        assert!(!is_editable_uia_control(
            UIA_EditControlTypeId.0,
            true,
            Some(true),
            true
        ));
        assert!(!is_editable_uia_control(
            UIA_DocumentControlTypeId.0,
            false,
            None,
            false
        ));
        assert!(!is_editable_uia_control(
            UIA_DocumentControlTypeId.0,
            true,
            Some(true),
            true
        ));
        assert!(is_editable_uia_control(
            UIA_DocumentControlTypeId.0,
            true,
            Some(false),
            false
        ));
        assert!(is_editable_uia_control(
            UIA_DocumentControlTypeId.0,
            false,
            None,
            true
        ));
        // 聊天软件 / Electron 富文本输入框常暴露为 ComboBox(50003) + 可写 ValuePattern
        assert!(is_editable_uia_control(50003, true, Some(false), false));
        assert!(!is_editable_uia_control(50003, true, Some(true), false));
        assert!(!is_editable_uia_control(50003, false, None, false));
    }
}
