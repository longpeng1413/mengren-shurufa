//! 云联想：[`qingjian_core::Predictor`] 的网络实现，接 OpenAI 兼容的聊天接口（首个目标是 DeepSeek）。
//!
//! 请求在独立线程里发，主线程只往通道里丢请求、从通道里取结果，永远不阻塞输入。
//! 「最新请求优先」：防抖窗口内只发最后一个请求；结果带序号，Core 丢弃过期的。
//!
//! [`CloudGlossFiller`] 是释义兜底（[`qingjian_core::GlossFiller`]）的网络实现，独立线程，攒批问、不丢请求。

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::wildcard_imports)
)]

mod cache;
mod chat_client;
mod cloud_predictor;
mod config;
mod connection;
mod error;
mod gloss;
mod layout;
pub mod models;
mod prompt;
pub mod proxy;
mod reply;
mod session_token;
pub mod subscription;
mod suspension;
pub use session_token::SessionToken;
mod usage;
mod worker;
pub mod youdao;
mod youdao_config;
pub use youdao_config::YoudaoConfig;

pub use cloud_predictor::CloudPredictor;
pub use config::PredictConfig;
pub use connection::{ConnectionReport, ConnectionTest};
pub use error::PredictError;
pub use gloss::CloudGlossFiller;

pub use usage::{
    API_USAGE_FILE, API_USAGE_HOURLY_FILE, ApiUsageHour, ApiUsageHours, ApiUsageStats,
};
