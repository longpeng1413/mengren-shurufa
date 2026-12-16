//! 输入法读不到选区时（网页正文这类不可编辑内容、非猛人会话、旧 DLL），翻译窗口快捷键改用的两种取法：
//! 先用系统辅助接口（[`uia`]，不碰剪贴板），取不到再模拟 Ctrl+Insert（Flutter 等不认时 Ctrl+C，终端除外）从剪贴板取（[`copy`]）。
//! 都在独立线程上跑，辅助接口限时，免得被卡住的应用拖住。

mod copy;
mod target;
pub(crate) mod uia;

use std::sync::mpsc;
use std::time::Duration;

use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetForegroundWindow};

pub use self::target::caret_rect;
use self::uia::TextPrivacy;

/// 当前前台窗口所属进程的 exe 名（小写），取不到时返回 `None`。
pub(crate) fn foreground_process_name() -> Option<String> {
    let window = unsafe { GetForegroundWindow() };
    (!window.is_invalid())
        .then(|| target::process_name(window))
        .flatten()
}

/// 带进翻译窗口的字数上限，与 DLL 读选区一致。
const MAX_CHARS: usize = 4000;

/// 辅助接口的等待上限。
const UIA_TIMEOUT: Duration = Duration::from_millis(800);

/// 划词判断有没有选中文字时等辅助接口的上限：图标要跟手，宁可不出。
const PROBE_TIMEOUT: Duration = Duration::from_millis(300);

/// 翻译窗口的窗口类名（`apps/windows/translator`）。
const TRANSLATOR_CLASS: &str = "Mengren.Translator.Window";

/// 划词时问一下：辅助接口能不能读到选中的文字（不碰剪贴板）。最多等 [`PROBE_TIMEOUT`]，读不到或超时都算没有。
pub fn has_selected_text() -> bool {
    if crate::lookup::is_private() {
        return false;
    }
    let (sender, receiver) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("qingjian-selection-probe".to_owned())
        .spawn(move || {
            // 调用方超时后会丢掉接收端。
            sender.send(uia::selected_text(64).1.is_some()).ok();
        });
    spawned.is_ok() && receiver.recv_timeout(PROBE_TIMEOUT).unwrap_or(false)
}

/// 前台是不是翻译窗口自己：是就只收起，不去读。
pub fn translator_in_front() -> bool {
    let window = unsafe { GetForegroundWindow() };
    if window.is_invalid() {
        return false;
    }
    let mut name = [0u16; 64];
    let len = unsafe { GetClassNameW(window, &mut name) };
    usize::try_from(len).is_ok_and(|len| String::from_utf16_lossy(&name[..len]) == TRANSLATOR_CLASS)
}

/// 取前台的选中文字：辅助接口 → 模拟复制。取不到回 `None`。会阻塞，在后台线程调。
pub fn read() -> Option<String> {
    if crate::lookup::is_private() {
        return None;
    }
    let target = unsafe { GetForegroundWindow() };
    let (sender, receiver) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("qingjian-selection-uia".to_owned())
        .spawn(move || {
            sender.send(uia::selected_text(MAX_CHARS)).ok();
        });
    let (privacy, from_uia) = spawned
        .ok()
        .and_then(|_| receiver.recv_timeout(UIA_TIMEOUT).ok())
        .unwrap_or((TextPrivacy::Unavailable, None));
    if privacy == TextPrivacy::Password
        || crate::lookup::is_private()
        || unsafe { GetForegroundWindow() } != target
    {
        return None;
    }
    if let Some(text) = from_uia {
        tracing::info!(
            chars = text.chars().count(),
            "selection read through UI Automation"
        );
        return Some(text);
    }
    let text = copy::copied_text(target, MAX_CHARS);
    tracing::info!(
        chars = text.as_ref().map_or(0, |text| text.chars().count()),
        "selection read through Ctrl+Insert"
    );
    text
}
