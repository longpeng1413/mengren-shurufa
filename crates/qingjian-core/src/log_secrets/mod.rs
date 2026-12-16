//! 日志里的密钥掩码（统一复用 [`qingjian_ipc::logs::secrets`] 单例表）。

pub use qingjian_ipc::logs::secrets::{MaskingWriter, mask, register, register_exact};
