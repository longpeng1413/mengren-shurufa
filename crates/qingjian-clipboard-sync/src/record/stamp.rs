//! [`Stamp`]：一条内容的 id、时刻与删除状态，同步时只比较它。

use serde::{Deserialize, Serialize};

/// 对端时钟最多允许领先本机这么多；再远就按本机当前时刻加这个值参与排序。
pub const MAX_FUTURE_SKEW_MS: i64 = 5 * 60 * 1000;

/// 把远端时间钳到本机 `now + 5min` 以内，避免错误时钟把本机新内容永远压在后面。
pub fn clamp_future_time(at: i64, now: i64) -> i64 {
    at.min(now.saturating_add(MAX_FUTURE_SKEW_MS))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    pub id: String,

    /// 最后修改的 Unix 毫秒。
    pub at: i64,

    pub deleted: bool,

    /// 只是本机不要了（超出条数上限、清空）：别的设备不跟着删，本机也不会再把旧内容要回来。
    #[serde(default)]
    pub forgotten: bool,
}

impl Stamp {
    /// 比 `other` 新：时刻大的新；同一时刻删除优先，免得删了的又回来。
    pub fn newer_than(&self, other: &Stamp) -> bool {
        (self.at, self.deleted) > (other.at, other.deleted)
    }
}
