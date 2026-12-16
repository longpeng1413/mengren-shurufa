//! 云候选分页布局；可显式选择 AI 候选优先，自定义短语保留固定位置。

use super::super::{Candidate, CandidateKind};
use super::Cell;

/// 本地候选 + 云端词的分页排布；旧入口放在末尾，优先入口按模型顺序置顶。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CandidateLayout {
    /// 本地候选，顺序就是 Engine 排好的顺序。
    local: Vec<Candidate>,

    /// 已到的云端词；同文的普通本地候选在显示时隐藏。
    cloud: Vec<Candidate>,

    /// 每页几格。
    page_size: usize,

    /// 配置的云端槽位数；0 表示不要云端词。
    slots: usize,

    /// 当前云候选是否采用优先入口；旧平台调用保持原末尾布局。
    cloud_first: bool,
}

impl CandidateLayout {
    pub fn new(local: Vec<Candidate>, page_size: usize, slots: usize) -> Self {
        Self {
            local,
            cloud: Vec::new(),
            page_size: page_size.max(1),
            slots,
            cloud_first: false,
        }
    }

    pub fn page_size(&self) -> usize {
        self.page_size
    }

    pub fn local(&self) -> &[Candidate] {
        &self.local
    }

    pub fn local_mut(&mut self) -> &mut [Candidate] {
        &mut self.local
    }

    pub fn cloud(&self) -> &[Candidate] {
        &self.cloud
    }

    pub fn cloud_mut(&mut self) -> &mut [Candidate] {
        &mut self.cloud
    }

    /// 当前布局是否使用显式候选优先入口。
    pub fn cloud_first(&self) -> bool {
        self.cloud_first
    }

    /// 第一页最多给云端几格，避开自定义短语的固定位置；问字模式整页都给云端。
    pub fn capacity(&self) -> usize {
        if self.local.is_empty() {
            self.page_size
        } else if !self.cloud_first {
            let fixed = self
                .local
                .iter()
                .filter_map(|c| match c.kind {
                    CandidateKind::Custom(n) => Some(n),
                    _ => None,
                })
                .max()
                .unwrap_or(1);
            self.slots.min(self.page_size.saturating_sub(fixed.max(1)))
        } else {
            let fixed = self
                .local
                .iter()
                .filter(
                    |c| matches!(c.kind, CandidateKind::Custom(n) if n > 0 && n <= self.page_size),
                )
                .count();
            self.slots.min(self.page_size.saturating_sub(fixed))
        }
    }

    /// 保留旧平台入口：过滤本地同文候选，补入第一页末尾。
    pub fn set_cloud(&mut self, words: Vec<Candidate>) -> usize {
        self.replace_cloud(words, false)
    }

    /// 按模型顺序置顶；同文候选合并，自定义短语固定位置优先。返回采纳的条数。
    pub fn set_cloud_first(&mut self, words: Vec<Candidate>) -> usize {
        self.replace_cloud(words, true)
    }

    fn replace_cloud(&mut self, words: Vec<Candidate>, first: bool) -> usize {
        self.cloud_first = first;
        self.cloud.clear();
        let capacity = self.capacity();
        for mut word in words {
            if self.cloud.len() >= capacity
                || self.local.iter().any(|c| {
                    c.text == word.text && (!first || matches!(c.kind, CandidateKind::Custom(_)))
                })
                || self.cloud.iter().any(|c| c.text == word.text)
            {
                continue;
            }
            word.kind = CandidateKind::Cloud;
            self.cloud.push(word);
        }
        self.cloud.len()
    }

    fn visible_local(&self) -> impl Iterator<Item = &Candidate> {
        self.local
            .iter()
            .filter(|c| !self.cloud.iter().any(|word| word.text == c.text))
    }

    #[inline]
    pub(crate) fn has_custom(&self) -> bool {
        self.local
            .iter()
            .any(|c| matches!(c.kind, CandidateKind::Custom(_)))
    }

    /// 固定位置先放好，普通候选按当前入口的顺序填入。
    pub fn cells(&self) -> Vec<Cell<'_>> {
        if !self.has_custom() && self.cloud.is_empty() {
            return self.local.iter().map(Cell::Local).collect();
        }
        let local_len = self.len()
            - if self.cloud_first {
                0
            } else {
                self.cloud.len()
            };
        let mut cells = vec![Cell::Empty; local_len];
        for candidate in &self.local {
            if let CandidateKind::Custom(position) = candidate.kind
                && let Some(cell) = position.checked_sub(1).and_then(|i| cells.get_mut(i))
            {
                *cell = Cell::Local(candidate);
            }
        }
        let mut normal = self
            .cloud
            .iter()
            .filter(|_| self.cloud_first)
            .map(Cell::Cloud)
            .chain(
                self.visible_local()
                    .filter(|c| !matches!(c.kind, CandidateKind::Custom(_)))
                    .map(Cell::Local),
            );
        for cell in &mut cells {
            if matches!(cell, Cell::Empty)
                && let Some(candidate) = normal.next()
            {
                *cell = candidate;
            }
        }
        if !self.cloud_first {
            let first = cells.len().min(self.page_size - self.cloud.len());
            cells.splice(first..first, self.cloud.iter().map(Cell::Cloud));
        }
        cells
    }

    /// 零堆分配读取第 `index` 格的 [`Cell`]；越界返回 `None`。
    pub fn cell(&self, index: usize) -> Option<Cell<'_>> {
        let has_custom = self.has_custom();
        if !has_custom && self.cloud.is_empty() {
            return self.local.get(index).map(Cell::Local);
        }
        let total_len = self.len();
        if index >= total_len {
            return None;
        }
        let slot = if !self.cloud_first && !self.cloud.is_empty() {
            let local_len = total_len - self.cloud.len();
            let first = local_len.min(self.page_size.saturating_sub(self.cloud.len()));
            if index >= first && index < first + self.cloud.len() {
                return Some(Cell::Cloud(&self.cloud[index - first]));
            }
            if index < first {
                index
            } else {
                index - self.cloud.len()
            }
        } else {
            index
        };
        if has_custom
            && let Some(custom) = self.local.iter().rev().find(|c| {
                matches!(c.kind, CandidateKind::Custom(pos) if pos.checked_sub(1) == Some(slot))
            })
        {
            return Some(Cell::Local(custom));
        }
        let occupied_before = if has_custom {
            self.distinct_custom_before(slot)
        } else {
            0
        };
        let normal_idx = slot - occupied_before;
        let item = self
            .cloud
            .iter()
            .filter(|_| self.cloud_first)
            .map(Cell::Cloud)
            .chain(
                self.visible_local()
                    .filter(|c| !matches!(c.kind, CandidateKind::Custom(_)))
                    .map(Cell::Local),
            )
            .nth(normal_idx)
            .unwrap_or(Cell::Empty);
        Some(item)
    }

    fn distinct_custom_before(&self, slot: usize) -> usize {
        let mut mask = 0u64;
        let mut high = 0usize;
        for (idx, candidate) in self.local.iter().enumerate() {
            let CandidateKind::Custom(pos) = candidate.kind else {
                continue;
            };
            let Some(pos_idx) = pos.checked_sub(1) else {
                continue;
            };
            if pos_idx >= slot {
                continue;
            }
            if pos_idx < 64 {
                mask |= 1u64 << pos_idx;
            } else if !self.local[..idx]
                .iter()
                .any(|prev| prev.kind == CandidateKind::Custom(pos))
            {
                high += 1;
            }
        }
        (mask.count_ones() as usize) + high
    }

    pub fn len(&self) -> usize {
        let fixed = self
            .local
            .iter()
            .filter_map(|c| match c.kind {
                CandidateKind::Custom(position) => Some(position),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        if self.cloud_first {
            fixed.max(self.visible_local().count() + self.cloud.len())
        } else {
            fixed.max(self.local.len()) + self.cloud.len()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn pages(&self) -> usize {
        self.len().div_ceil(self.page_size)
    }

    /// 第 `index` 格的候选；越界返回 `None`（0 堆内存分配）。
    pub fn candidate(&self, index: usize) -> Option<&Candidate> {
        self.cell(index).and_then(|cell| cell.candidate())
    }

    /// 第 `page` 页的格子（有云词或固定位置时一次排布，避免逐格重复扫描）。
    pub fn page(&self, page: usize) -> Vec<Cell<'_>> {
        let start = page.saturating_mul(self.page_size);
        if !self.has_custom() && self.cloud.is_empty() {
            if start >= self.local.len() {
                return Vec::new();
            }
            let end = (start + self.page_size).min(self.local.len());
            return self.local[start..end].iter().map(Cell::Local).collect();
        }
        let total = self.len();
        if start >= total {
            return Vec::new();
        }
        let end = (start + self.page_size).min(total);
        self.cells()
            .into_iter()
            .skip(start)
            .take(end - start)
            .collect()
    }
}
