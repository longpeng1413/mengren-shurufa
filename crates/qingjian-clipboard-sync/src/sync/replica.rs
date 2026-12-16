//! [`Replica`]：同步看到的本机存储。Windows 的 SQLite 和安卓的 jsonl 各实现一份。

use std::any::Any;
use std::sync::Arc;

use crate::error::SyncError;
use crate::record::{Record, RecordKind, Stamp};

/// 落库前的无状态预处理结果，由并发包装层在锁外计算后交给 [`Replica::apply_prepared`]。
pub type PreparedRecord = Box<dyn Any + Send>;

/// 无状态预处理回调，避免大图解码等耗时操作占住存储锁。
pub type ApplyPreparer = Arc<dyn Fn(&Record) -> Option<PreparedRecord> + Send + Sync>;

pub trait Replica {
    /// 本机所有条目的清单，含删除标记。
    fn stamps(&self) -> Result<Vec<Stamp>, SyncError>;

    /// 按 id 取一条；已经没有了为 `None`。
    fn record(&self, id: &str) -> Result<Option<Record>, SyncError>;

    /// 内容字节数，不把整条内容读出来；删除标记为 0，不存在为 `None`。
    fn record_size(&self, id: &str) -> Result<Option<usize>, SyncError> {
        Ok(self.record(id)?.map(|record| match record.kind {
            RecordKind::Text => record.text.len(),
            RecordKind::Image => record.image.len(),
        }))
    }

    /// 这条还在不在；只比内容是否可用，不读正文。
    fn contains(&self, id: &str) -> Result<bool, SyncError> {
        Ok(self.record(id)?.is_some())
    }

    /// 返回可在锁外执行的无状态预处理回调（如大图解码）；无需预处理则为 `None`。
    fn apply_preparer(&self) -> Option<ApplyPreparer> {
        None
    }

    /// 记下对方的一条（已验过内容和 id 对得上），保留它的修改时刻。
    fn apply(&mut self, record: Record) -> Result<(), SyncError>;

    /// 使用锁外预处理结果落库；默认忽略预处理结果并直接转调 `apply`。
    fn apply_prepared(
        &mut self,
        record: Record,
        _prepared: Option<PreparedRecord>,
    ) -> Result<(), SyncError> {
        self.apply(record)
    }
}
