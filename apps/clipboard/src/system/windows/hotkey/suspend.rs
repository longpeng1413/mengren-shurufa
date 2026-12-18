//! 设置页快捷键录制期临时暂停/恢复状态机：
//! 收到 `WM_APP_SUSPEND_HOTKEYS(1)` 后注销剪贴板热键并启动 15 秒自动恢复兜底定时器；
//! 收到 `WM_APP_SUSPEND_HOTKEYS(0)` 或超时到期后自动恢复全部热键与钩子。

use std::time::Duration;

/// 设置页异常退出时自动恢复全局热键的安全兜底时长。
pub(crate) const SUSPEND_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SuspendAction {
    /// 注销热键并（重新）启动 15 秒自动恢复安全定时器。
    SuspendAndArmTimer,

    /// 停止安全定时器并恢复注册全部热键。
    ResumeAndClearTimer,

    /// 状态未变化，无需动作。
    Noop,
}

#[derive(Debug, Default)]
pub(crate) struct SuspendState {
    suspended: bool,
}

impl SuspendState {
    pub(crate) const fn new() -> Self {
        Self { suspended: false }
    }

    pub(crate) const fn is_suspended(&self) -> bool {
        self.suspended
    }

    /// 收到跨进程 `WM_APP_SUSPEND_HOTKEYS`（`suspend = wParam != 0`）。
    pub(crate) fn on_request(&mut self, suspend: bool) -> SuspendAction {
        if suspend {
            self.suspended = true;
            SuspendAction::SuspendAndArmTimer
        } else if self.suspended {
            self.suspended = false;
            SuspendAction::ResumeAndClearTimer
        } else {
            SuspendAction::Noop
        }
    }

    /// 15 秒安全恢复定时器到期。
    pub(crate) fn on_timeout(&mut self) -> SuspendAction {
        if self.suspended {
            self.suspended = false;
            SuspendAction::ResumeAndClearTimer
        } else {
            SuspendAction::Noop
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{SUSPEND_TIMEOUT, SuspendAction, SuspendState};
    use std::time::Duration;

    #[test]
    fn suspend_resume_rearm_and_timeout_recovery() {
        assert_eq!(SUSPEND_TIMEOUT, Duration::from_secs(15));
        let mut state = SuspendState::new();
        assert!(!state.is_suspended());
        // 未暂停时收到恢复或超时均为幂等空操作
        assert_eq!(state.on_request(false), SuspendAction::Noop);
        assert_eq!(state.on_timeout(), SuspendAction::Noop);

        // 进入录制：暂停并设 15 秒兜底定时器；连续切换录制项刷新定时器
        assert_eq!(state.on_request(true), SuspendAction::SuspendAndArmTimer);
        assert!(state.is_suspended());
        assert_eq!(state.on_request(true), SuspendAction::SuspendAndArmTimer);

        // 正常结束录制：恢复并清除定时器
        assert_eq!(state.on_request(false), SuspendAction::ResumeAndClearTimer);
        assert!(!state.is_suspended());
        assert_eq!(state.on_request(false), SuspendAction::Noop);

        // 模拟设置页异常崩溃未发恢复：15 秒定时器到期自动恢复
        assert_eq!(state.on_request(true), SuspendAction::SuspendAndArmTimer);
        assert_eq!(state.on_timeout(), SuspendAction::ResumeAndClearTimer);
        assert!(!state.is_suspended());
        assert_eq!(state.on_timeout(), SuspendAction::Noop);
    }
}
