//! JNI 句柄背后的东西：输入会话加候选条画笔。

use crate::frame::Frame;
use crate::session::Session;
use std::sync::Arc;

pub struct Handle {
    pub session: Session,

    pub frame: Option<Arc<Frame>>,

    pub strip_appearance: Option<(String, f32)>,

    pub strip_pixels: Vec<u8>,
}

impl Handle {
    pub fn new(session: Session) -> Self {
        Self {
            session,
            frame: None,
            strip_appearance: None,
            strip_pixels: Vec::new(),
        }
    }

    /// 取回云联想的结果插进候选，有新的一帧就让画笔记下并返回；没有返回 `None`。
    pub fn poll_prediction(&mut self) -> Option<Arc<Frame>> {
        let frame = self.session.poll_prediction()?;
        let frame = Arc::new(frame);
        self.frame = Some(Arc::clone(&frame));
        Some(frame)
    }

    /// 跑一个会话操作，顺手让画笔记下这一帧；之前先收释义兜底的结果，这一帧的译词就用得上。
    pub fn operate(&mut self, operate: impl FnOnce(&mut Session) -> Frame) -> Arc<Frame> {
        self.session.poll_glosses();
        let frame = operate(&mut self.session);
        let frame = Arc::new(frame);
        self.frame = Some(Arc::clone(&frame));
        frame
    }
}
