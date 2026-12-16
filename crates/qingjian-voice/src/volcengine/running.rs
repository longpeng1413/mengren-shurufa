//! 正在进行的一段识别：与它的后台线程之间的通道。

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, SyncSender};

use qingjian_core::TranscriptEvent;

use super::command::Command;

/// 正在进行的一段。
pub struct Running {
    pub commands: SyncSender<Command>,

    pub events: Receiver<TranscriptEvent>,

    /// 置位后线程不再交回出错（是被取消的）。
    pub cancelled: Arc<AtomicBool>,

    /// 即使音频队列满，也保证后台排空后收到结束信号。
    pub finished: Arc<AtomicBool>,
}
