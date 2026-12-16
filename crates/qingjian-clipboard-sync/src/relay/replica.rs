//! 公网同步文字和图片，单条内容限制为 100 MB；过滤清单不修改本地记录。

use crate::record::Stamp;
use crate::{Record, RecordKind, Replica, SyncError};

pub(crate) struct BoundedReplica<'a>(pub &'a mut dyn Replica);

impl Replica for BoundedReplica<'_> {
    fn stamps(&self) -> Result<Vec<Stamp>, SyncError> {
        let mut stamps = Vec::new();
        for stamp in self.0.stamps()? {
            if self
                .0
                .record_size(&stamp.id)?
                .is_some_and(|size| size < super::MAX_CONTENT_BYTES)
            {
                stamps.push(stamp);
            }
        }
        Ok(stamps)
    }
    fn record(&self, id: &str) -> Result<Option<Record>, SyncError> {
        Ok(self.0.record(id)?.filter(allowed))
    }
    fn contains(&self, id: &str) -> Result<bool, SyncError> {
        Ok(self
            .0
            .record_size(id)?
            .is_some_and(|size| size < super::MAX_CONTENT_BYTES))
    }
    fn apply(&mut self, record: Record) -> Result<(), SyncError> {
        if !allowed(&record) {
            return Err(super::invalid());
        }
        self.0.apply(record)
    }
}

fn allowed(record: &Record) -> bool {
    match record.kind {
        RecordKind::Text => record.image.is_empty() && record.text.len() < super::MAX_CONTENT_BYTES,
        RecordKind::Image => {
            record.text.is_empty() && record.image.len() < super::MAX_CONTENT_BYTES
        }
    }
}

#[cfg(test)]
mod tests {
    use super::BoundedReplica;
    use super::allowed;
    use crate::Record;
    use crate::record::{RecordKind, Stamp};
    use crate::sync::Replica;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingReplica {
        record: Record,
        loads: AtomicUsize,
    }

    impl Replica for CountingReplica {
        fn stamps(&self) -> Result<Vec<Stamp>, crate::SyncError> {
            Ok(vec![self.record.stamp.clone()])
        }

        fn record(&self, id: &str) -> Result<Option<Record>, crate::SyncError> {
            self.loads.fetch_add(1, Ordering::Relaxed);
            Ok((self.record.stamp.id == id).then(|| self.record.clone()))
        }

        fn record_size(&self, id: &str) -> Result<Option<usize>, crate::SyncError> {
            Ok(
                (self.record.stamp.id == id).then_some(match self.record.kind {
                    RecordKind::Text => self.record.text.len(),
                    RecordKind::Image => self.record.image.len(),
                }),
            )
        }

        fn contains(&self, id: &str) -> Result<bool, crate::SyncError> {
            Ok(self.record.stamp.id == id)
        }

        fn apply(&mut self, _: Record) -> Result<(), crate::SyncError> {
            Ok(())
        }
    }

    #[test]
    fn image_boundary_is_decimal_one_hundred_megabytes() {
        let mut record = Record::image(
            vec![7; crate::relay::MAX_CONTENT_BYTES - 1],
            "png".into(),
            1,
        );
        assert!(allowed(&record));
        record.image.push(7);
        assert!(!allowed(&record));
    }

    #[test]
    fn relay_reconciliation_never_loads_image_blobs() {
        let record = Record::image(vec![7; 1024 * 1024], "png".into(), 1);
        let mut replica = CountingReplica {
            record: record.clone(),
            loads: AtomicUsize::new(0),
        };
        let filtered = BoundedReplica(&mut replica);
        let stamps = filtered.stamps().unwrap();
        assert_eq!(stamps, vec![record.stamp.clone()]);
        assert!(filtered.contains(&record.stamp.id).unwrap());
        assert_eq!(replica.loads.load(Ordering::Relaxed), 0);
    }
}
