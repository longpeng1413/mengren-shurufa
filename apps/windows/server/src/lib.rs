//! Server 的库部分：Engine 装配（[`assembly`]）、协议分派（[`Router`]）与传输（[`ipc`]），供 bin 与集成测试共用。

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::wildcard_imports)
)]

pub mod assembly;
/// WASAPI 麦克风采集；仅 Windows。
#[cfg(windows)]
pub mod audio;
pub mod clipboard_process;
/// 「开机默认使用猛人输入法」：改系统的替代默认输入法；仅 Windows。
#[cfg(windows)]
pub mod default_ime;
pub mod dispatch;
pub mod error;
/// 全局语音热键（低级键盘钩子）；仅 Windows。
#[cfg(windows)]
pub mod hotkey;
pub mod ipc;
/// 划词翻译的「译」图标（低级鼠标钩子认拖选 / 双击）；仅 Windows。
#[cfg(windows)]
pub mod lookup;
/// 翻译窗口快捷键在输入法读不到选区时取选中文字（辅助接口 / 模拟复制）；仅 Windows。
#[cfg(windows)]
pub mod selection;
/// 候选窗口 / 状态条的自绘线程；仅 Windows。
#[cfg(windows)]
pub mod ui;

pub use assembly::{AssemblySpec, LanguageModelFiles};
pub use dispatch::{Router, RouterConfig};
pub use error::ServerError;
