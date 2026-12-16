//! 窗口提交后回报实际完整可见的译词。

use super::DisplayIdentity;
use crate::protocol::SessionId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisplayAcknowledged {
    pub session: SessionId,

    pub identity: DisplayIdentity,

    pub senses: Vec<(usize, usize)>,
}
