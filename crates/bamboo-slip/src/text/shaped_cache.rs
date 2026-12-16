//! 整形缓冲缓存：按配对键存快照，满了只淘汰最久没用的一个，不再整表清空。

use std::collections::HashMap;
use std::sync::Arc;

use cosmic_text::Buffer;

use super::measure_key::MeasureKey;

pub(super) struct ShapedCache {
    entries: HashMap<(MeasureKey, bool), (Arc<Buffer>, u64)>,

    /// 单调递增的最近使用时间。
    clock: u64,

    limit: usize,
}

impl ShapedCache {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            entries: HashMap::new(),
            clock: 0,
            limit,
        }
    }

    /// 取缓存并刷新它的最近使用时间。
    pub(super) fn get(&mut self, key: &(MeasureKey, bool)) -> Option<Arc<Buffer>> {
        self.clock = self.clock.wrapping_add(1);
        let used = self.clock;
        let entry = self.entries.get_mut(key)?;
        entry.1 = used;
        Some(Arc::clone(&entry.0))
    }

    pub(super) fn insert(&mut self, key: (MeasureKey, bool), buffer: Arc<Buffer>) {
        self.clock = self.clock.wrapping_add(1);
        let used = self.clock;
        if !self.entries.contains_key(&key) && self.entries.len() >= self.limit {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(key, (buffer, used));
    }

    /// 没有这个键才放进去（作为别的宽度的复用来源）。
    pub(super) fn entry_or_insert(&mut self, key: (MeasureKey, bool), buffer: Arc<Buffer>) {
        if self.entries.contains_key(&key) {
            return;
        }
        self.insert(key, buffer);
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}
