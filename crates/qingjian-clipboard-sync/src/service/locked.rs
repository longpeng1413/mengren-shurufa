//! [`LockedReplica`]：几条连接同时进来时，对存储的读写一次一个。只在单次调用内持锁，传输时不占着。

use std::sync::{Arc, Mutex};

use super::lock;
use crate::error::SyncError;
use crate::record::{Record, Stamp};
use crate::sync::{ApplyPreparer, PreparedRecord, Replica};

#[derive(Clone)]
pub(super) struct LockedReplica {
    inner: Arc<Mutex<Box<dyn Replica + Send>>>,

    preparer: Option<ApplyPreparer>,
}

impl LockedReplica {
    pub fn new(replica: Box<dyn Replica + Send>) -> Self {
        let preparer = replica.apply_preparer();
        Self {
            inner: Arc::new(Mutex::new(replica)),
            preparer,
        }
    }
}

impl Replica for LockedReplica {
    fn stamps(&self) -> Result<Vec<Stamp>, SyncError> {
        lock(&self.inner).stamps()
    }

    fn record(&self, id: &str) -> Result<Option<Record>, SyncError> {
        lock(&self.inner).record(id)
    }

    fn record_size(&self, id: &str) -> Result<Option<usize>, SyncError> {
        lock(&self.inner).record_size(id)
    }

    fn contains(&self, id: &str) -> Result<bool, SyncError> {
        lock(&self.inner).contains(id)
    }

    fn apply_preparer(&self) -> Option<ApplyPreparer> {
        self.preparer.clone()
    }

    fn apply(&mut self, record: Record) -> Result<(), SyncError> {
        let prepared = self.preparer.as_ref().and_then(|prepare| prepare(&record));
        lock(&self.inner).apply_prepared(record, prepared)
    }

    fn apply_prepared(
        &mut self,
        record: Record,
        prepared: Option<PreparedRecord>,
    ) -> Result<(), SyncError> {
        let prepared =
            prepared.or_else(|| self.preparer.as_ref().and_then(|prepare| prepare(&record)));
        lock(&self.inner).apply_prepared(record, prepared)
    }
}
