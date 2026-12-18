//! Windows 剪贴板全局热键辅助：独立高优先级 `WH_KEYBOARD_LL` 兜底线程与设置页录制期暂停状态机。

pub(super) mod hook;
pub(super) mod suspend;

#[cfg(test)]
mod tests;

pub(super) use hook::{
    HookGuard, HookSlot, WM_APP_HOOK_HOTKEY, reset_pressed, sync, uninstall,
};
pub(super) use suspend::{SUSPEND_TIMEOUT, SuspendAction, SuspendState};
