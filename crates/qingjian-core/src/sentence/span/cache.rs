use std::sync::Arc;

use foldhash::HashMap;
use qingjian_dictionary::{SyllablePattern, canonical_syllable};

use super::word::SpanWord;

/// 缓存最多存多少个格子，超过就整个清掉（一次整句最多几百个格子，正常输入远到不了）。
pub const MAX_SPAN_CACHE_ENTRIES: usize = 8192;

/// 词图格子候选的缓存：键是格子的模式（各位置的写法与是否完整），值是排好、截好的候选。
///
/// 敲键是增量的：第 n+1 键只新增以它结尾的几个格子，其余格子上一键都算过，而格子查词是整句转换里最贵的一步
/// （每个简拼位置都要在词库里逐音节块收窄）。候选与词库、用户词、用户选择次数、个人出现次数有关，
/// 这些一变（上屏 / 学习）就整个清掉，由 Engine 负责。
/// 搜索规模（[`SearchLimits`](crate::sentence::SearchLimits)）也决定候选留几条，一变同样整个清掉。
#[derive(Debug, Default)]
pub struct SpanCache {
    /// 格子模式 → 候选（`foldhash` + `Box<str>`，支持 `&str` 零分配探测）。
    entries: HashMap<Box<str>, Arc<[SpanWord]>>,

    /// 复用的键格式化缓冲，避免 Viterbi 双层循环每次缓存命中都在堆上临时分配 `String`。
    scratch: String,
}

impl SpanCache {
    fn write_key(buf: &mut String, span: &[Vec<SyllablePattern<'_>>]) {
        for (index, position) in span.iter().enumerate() {
            if index > 0 {
                buf.push(' ');
            }
            for (alt, pattern) in position.iter().enumerate() {
                if alt > 0 {
                    buf.push('|');
                }
                buf.push_str(canonical_syllable(pattern.text));
                if !pattern.complete {
                    buf.push('…');
                }
            }
        }
    }

    fn write_toned_key(buf: &mut String, span: &[Vec<SyllablePattern<'_>>], tones: &[Option<u8>]) {
        Self::write_key(buf, span);
        if tones.iter().any(Option::is_some) {
            buf.push('#');
            for (index, tone) in tones.iter().enumerate() {
                if index > 0 {
                    buf.push(' ');
                }
                buf.push(char::from(b'0' + tone.unwrap_or(0)));
            }
        }
    }

    /// 格子的缓存键：每个位置的各种写法用 `|` 连、前缀写法带 `…`，位置之间空格。
    pub fn key(span: &[Vec<SyllablePattern<'_>>]) -> String {
        let mut key = String::with_capacity(span.len() * 8);
        Self::write_key(&mut key, span);
        key
    }

    /// 同 [`Self::key`]，注音敲了声调时把各位置的声调接在后面（`ma ma#1 5`，没敲的记 0）：
    /// 格子候选按声调打折，同一串音节换了声调要另算。
    pub fn toned_key(span: &[Vec<SyllablePattern<'_>>], tones: &[Option<u8>]) -> String {
        let mut key = String::with_capacity(span.len() * 8 + tones.len() * 2);
        Self::write_toned_key(&mut key, span, tones);
        key
    }

    /// Viterbi 热路径专用：在复用缓冲 `scratch` 中拼键查找，缓存命中时 **0 堆分配**。
    pub fn get_or_insert_span(
        &mut self,
        span: &[Vec<SyllablePattern<'_>>],
        tones: &[Option<u8>],
        compute: impl FnOnce() -> Vec<SpanWord>,
    ) -> Arc<[SpanWord]> {
        self.scratch.clear();
        Self::write_toned_key(&mut self.scratch, span, tones);
        if let Some(found) = self.entries.get(self.scratch.as_str()) {
            return Arc::clone(found);
        }
        if self.entries.len() >= MAX_SPAN_CACHE_ENTRIES {
            self.entries.clear();
        }
        let words: Arc<[SpanWord]> = compute().into();
        self.entries
            .insert(Box::from(self.scratch.as_str()), Arc::clone(&words));
        words
    }

    /// 有就直接给，没有就算一次存起来。
    pub fn get_or_insert_with(
        &mut self,
        key: String,
        compute: impl FnOnce() -> Vec<SpanWord>,
    ) -> Arc<[SpanWord]> {
        if let Some(found) = self.entries.get(key.as_str()) {
            return Arc::clone(found);
        }
        if self.entries.len() >= MAX_SPAN_CACHE_ENTRIES {
            self.entries.clear();
        }
        let words: Arc<[SpanWord]> = compute().into();
        self.entries
            .insert(key.into_boxed_str(), Arc::clone(&words));
        words
    }

    /// 词库、用户词或学习数据变了：全部作废。
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_distinguishes_completeness_and_alternatives() {
        let full = vec![vec![SyllablePattern::complete("kai")]];
        let prefix = vec![vec![SyllablePattern::prefix("kai")]];
        let fuzzy = vec![vec![
            SyllablePattern::prefix("z"),
            SyllablePattern::prefix("zh"),
        ]];
        assert_eq!(SpanCache::key(&full), "kai");
        assert_eq!(SpanCache::key(&prefix), "kai…");
        assert_eq!(SpanCache::key(&fuzzy), "z…|zh…");
        assert_ne!(SpanCache::key(&full), SpanCache::key(&prefix));
        assert_eq!(SpanCache::toned_key(&full, &[]), "kai");
        assert_eq!(SpanCache::toned_key(&full, &[None]), "kai");
        assert_eq!(SpanCache::toned_key(&full, &[Some(3)]), "kai#3");
    }

    #[test]
    fn second_lookup_is_served_from_the_cache() {
        let mut cache = SpanCache::default();
        let mut computed = 0;
        let mut fetch = |cache: &mut SpanCache| {
            cache.get_or_insert_with("kai fa".to_owned(), || {
                computed += 1;
                vec![SpanWord {
                    text: "开发".to_owned(),
                    syllables: vec!["kai".to_owned(), "fa".to_owned()],
                    frequency: 9,
                    secondary: false,
                    penalty: 0.0,
                    tone: 0.0,
                    reading: 0.0,
                }]
            })
        };
        let first = fetch(&mut cache);
        let second = fetch(&mut cache);
        assert_eq!(first, second);
        assert_eq!(computed, 1);
        assert_eq!(cache.len(), 1);
        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn get_or_insert_span_reuses_scratch_and_separates_tones() {
        let mut cache = SpanCache::default();
        let span = vec![
            vec![SyllablePattern::complete("kai")],
            vec![SyllablePattern::complete("fa")],
        ];
        let mut computed = 0;
        let first = cache.get_or_insert_span(&span, &[], || {
            computed += 1;
            Vec::new()
        });
        let cap_after_first = cache.scratch.capacity();
        let second = cache.get_or_insert_span(&span, &[None, None], || {
            computed += 1;
            Vec::new()
        });
        assert_eq!(first, second);
        assert_eq!(computed, 1);
        assert_eq!(cache.scratch.capacity(), cap_after_first);

        let _toned = cache.get_or_insert_span(&span, &[Some(1), Some(1)], || {
            computed += 1;
            Vec::new()
        });
        assert_eq!(computed, 2);
        assert_eq!(cache.len(), 2);
    }
}
