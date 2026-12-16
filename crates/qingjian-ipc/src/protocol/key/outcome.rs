//! 按键处理结果枚举。

use serde::{Deserialize, Serialize};

/// Server 对一次按键的处置：DLL 据此决定 TSF 里 `OnKeyDown` 返回吃掉还是放行。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum KeyOutcome {
    Consumed,

    Passthrough,
}
