//! 连接代次、上下文身份与服务端帧版本共同标识一次展示。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayIdentity {
    pub generation: u64,

    pub context: String,

    pub revision: u64,
}
