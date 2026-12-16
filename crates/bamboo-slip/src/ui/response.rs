//! 处理一个事件的结果。

use taffy::NodeId;

pub(crate) struct ScrollMotion {
    pub content: (NodeId, (f32, f32)),
    pub thumb: Option<(NodeId, (f32, f32))>,
}

pub struct Response<M> {
    /// 按产生的先后交给应用的 `update`。
    pub messages: Vec<M>,

    /// 交互状态（悬停、按下、焦点）变了，要按新状态重建。
    pub changed: bool,

    pub(crate) scroll: Option<ScrollMotion>,
    pub(crate) hover: Vec<(NodeId, crate::color::Color)>,
}

impl<M> Response<M> {
    pub(super) fn new() -> Self {
        Self {
            messages: Vec::new(),
            changed: false,
            scroll: None,
            hover: Vec::new(),
        }
    }

    /// 有消息或状态变了：更新完应用状态后重建、重画。
    pub fn needs_rebuild(&self) -> bool {
        self.changed || !self.messages.is_empty() || !self.hover.is_empty()
    }
}
