//! 输入会话标识。

use serde::{Deserialize, Serialize};

/// 一次输入会话的标识。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SessionId(pub u64);
