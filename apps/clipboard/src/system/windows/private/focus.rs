//! 只查询焦点、控件类型和密码标记，不读取应用输入值。

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, UIA_DocumentControlTypeId,
    UIA_EditControlTypeId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GUITHREADINFO, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GetWindowThreadProcessId,
};

pub(super) struct Focus {
    automation: IUIAutomation,

    element: IUIAutomationElement,

    window: HWND,

    password: bool,
}

impl Focus {
    pub fn capture(password: bool) -> Option<Self> {
        let window = unsafe { GetForegroundWindow() };
        if window.is_invalid() {
            return None;
        }
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }.ok()?;
        let element = unsafe { automation.GetFocusedElement() }.ok()?;
        let kind = unsafe { element.CurrentControlType() }.ok()?;
        if kind != UIA_EditControlTypeId && kind != UIA_DocumentControlTypeId {
            return None;
        }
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

fn window_class(window: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(window, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

fn is_desktop_or_shell_window(window: HWND) -> bool {
    let class = window_class(window);
    matches!(
        class.as_str(),
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "DV2ControlHost"
    )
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
    unsafe { GetGUIThreadInfo(thread_id, &mut info) }.is_ok() && !info.hwndCaret.is_invalid()
}

pub(super) fn is_browser_window(window: HWND) -> bool {
    let class = window_class(window);
    class.contains("Chrome_WidgetWin")
        || class.contains("MozillaWindowClass")
        || class.contains("ApplicationFrameWindow")
}
