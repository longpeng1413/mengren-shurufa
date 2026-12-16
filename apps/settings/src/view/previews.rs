//! 候选窗预览：用 qingjian-render 按主题、外观、排布画样例帧，同样的参数只画一次。

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;

use bamboo_slip::FontLibrary;
use qingjian_render::{Frame, Layout, Pixmap, Renderer, Theme, sample};

/// 一张预览的参数：主题 id、深浅色、排布、几个候选、倍数与真正生效的字号。
type PreviewKey = (String, bool, bool, usize, u32, [Option<u32>; 2]);
type FittedKey = (PreviewKey, [u32; 2]);
const CACHE_LIMIT: usize = 64;

/// 缓存键完全由 `theme` 自己带的深浅色与字号决定，调用方不能再传错。
fn preview_key(theme: &Theme, horizontal: bool, rows: usize, scale: f32) -> PreviewKey {
    let sizes = theme.text_sizes();
    (
        theme.id().to_owned(),
        theme.is_dark(),
        horizontal,
        rows,
        scale.to_bits(),
        [
            sizes.candidate.map(f32::to_bits),
            sizes.annotation.map(f32::to_bits),
        ],
    )
}

fn fitted_key(
    theme: &Theme,
    horizontal: bool,
    rows: usize,
    scale: f32,
    fit: (f32, f32),
) -> FittedKey {
    (
        preview_key(theme, horizontal, rows, scale),
        [fit.0.floor().to_bits(), fit.1.floor().to_bits()],
    )
}

/// 满了只淘汰最少使用的那一项，命中会刷新它的位置。
struct Lru<K, V> {
    entries: HashMap<K, (V, u64)>,
    clock: u64,
    limit: usize,
}

impl<K: Eq + Hash + Clone, V: Clone> Lru<K, V> {
    fn new(limit: usize) -> Self {
        Self {
            entries: HashMap::new(),
            clock: 0,
            limit,
        }
    }

    fn get(&mut self, key: &K) -> Option<V> {
        self.clock = self.clock.wrapping_add(1);
        let used = self.clock;
        let entry = self.entries.get_mut(key)?;
        entry.1 = used;
        Some(entry.0.clone())
    }

    fn insert(&mut self, key: K, value: V) {
        self.clock = self.clock.wrapping_add(1);
        let used = self.clock;
        if !self.entries.contains_key(&key) && self.entries.len() >= self.limit {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, (_, last_used))| *last_used)
                .map(|(oldest, _)| oldest.clone());
            if let Some(oldest) = oldest {
                self.entries.remove(&oldest);
            }
        }
        self.entries.insert(key, (value, used));
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

pub struct Previews {
    renderer: Option<Renderer>,

    cache: Lru<PreviewKey, Arc<Pixmap>>,
    fitted: Lru<FittedKey, Arc<Pixmap>>,
}

impl Previews {
    pub fn new() -> Self {
        let renderer = match FontLibrary::system("zh-CN") {
            Ok(library) => Some(Renderer::new(library)),
            Err(error) => {
                tracing::warn!(%error, "字体库加载失败，不画候选窗预览");
                None
            }
        };
        Self {
            renderer,
            cache: Lru::new(CACHE_LIMIT),
            fitted: Lru::new(CACHE_LIMIT),
        }
    }

    /// `theme` 已带好深浅色与字号；画不出来时为 `None`。
    pub fn get(
        &mut self,
        theme: &Theme,
        horizontal: bool,
        rows: usize,
        scale: f32,
    ) -> Option<Arc<Pixmap>> {
        let key = preview_key(theme, horizontal, rows, scale);
        if let Some(pixmap) = self.cache.get(&key) {
            return Some(pixmap);
        }
        let renderer = self.renderer.as_mut()?;
        renderer.load_theme_fonts(theme, |_| Vec::new());
        // 每张预览都从头画，不与上一张配对过渡
        renderer.forget();
        let layout = if horizontal {
            Layout::Horizontal
        } else {
            Layout::Vertical
        };
        let frame = shorter(rows);
        match renderer.render(&frame, layout, &theme.with_animations(false), scale) {
            Ok(rendered) => {
                let pixmap = Arc::new(rendered.pixmap);
                self.cache.insert(key, Arc::clone(&pixmap));
                Some(pixmap)
            }
            Err(error) => {
                tracing::warn!(%error, theme = theme.id(), "候选窗预览画不出来");
                None
            }
        }
    }
}

impl Previews {
    /// 每个主题只栅格一次。适配空间时等比缩小已缓存位图，缩略图也按像素尺寸缓存。
    pub fn fitted(
        &mut self,
        theme: &Theme,
        horizontal: bool,
        rows: usize,
        scale: f32,
        fit: (f32, f32),
    ) -> Option<Arc<Pixmap>> {
        use bamboo_slip::tiny_skia::{FilterQuality, PixmapPaint, Transform};
        let key = fitted_key(theme, horizontal, rows, scale, fit);
        if let Some(pixmap) = self.fitted.get(&key) {
            return Some(pixmap);
        }
        let full = self.get(theme, horizontal, rows, scale)?;
        let ratio = (fit.0 / full.width() as f32).min(fit.1 / full.height() as f32);
        if ratio >= 1.0 {
            return Some(full);
        }
        let width = (full.width() as f32 * ratio).floor().max(1.0) as u32;
        let height = (full.height() as f32 * ratio).floor().max(1.0) as u32;
        let mut pixmap = Pixmap::new(width, height)?;
        pixmap.draw_pixmap(
            0,
            0,
            full.as_ref().as_ref(),
            &PixmapPaint {
                quality: FilterQuality::Bilinear,
                ..Default::default()
            },
            Transform::from_scale(
                width as f32 / full.width() as f32,
                height as f32 / full.height() as f32,
            ),
            None,
        );
        let pixmap = Arc::new(pixmap);
        self.fitted.insert(key, Arc::clone(&pixmap));
        Some(pixmap)
    }
}

/// 真机敲 nihao 的第一页，只留前 `rows` 个候选。
fn shorter(rows: usize) -> Frame {
    let mut frame = sample::nihao();
    frame.rows.truncate(rows);
    frame
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use qingjian_render::{TextSizes, Theme};

    use super::{Lru, Previews, fitted_key, preview_key};

    fn theme() -> Theme {
        Theme::builtin("qingjian", false).expect("built-in theme")
    }

    #[test]
    fn preview_keys_follow_the_theme_sizes_and_darkness() {
        let light = theme();
        let dark = light.with_dark(true);
        let small = light.with_text_sizes(TextSizes::new(14.0, 10.0));
        let large = light.with_text_sizes(TextSizes::new(22.0, 10.0));
        assert_eq!(
            preview_key(&light, true, 3, 0.5),
            preview_key(&light, true, 3, 0.5)
        );
        assert_ne!(
            preview_key(&small, true, 3, 0.5),
            preview_key(&large, true, 3, 0.5)
        );
        assert_ne!(
            preview_key(&light, true, 3, 0.5),
            preview_key(&dark, true, 3, 0.5)
        );
        let other = Theme::builtin("system-blue", false).expect("built-in theme");
        assert_ne!(
            preview_key(&light, true, 3, 0.5),
            preview_key(&other, true, 3, 0.5)
        );
        // 卡片变宽变窄只换缩略图键，全尺寸预览的键不跟着动。
        let wide = fitted_key(&light, true, 3, 0.5, (140.0, 60.0));
        let narrow = fitted_key(&light, true, 3, 0.5, (90.0, 60.0));
        assert_eq!(wide.0, narrow.0);
        assert_ne!(wide, narrow);
    }

    #[test]
    fn lru_keeps_recent_entries_and_evicts_the_oldest() {
        let mut cache = Lru::<u32, u32>::new(2);
        cache.insert(1, 10);
        cache.insert(2, 20);
        assert_eq!(cache.get(&1), Some(10));
        cache.insert(3, 30);
        assert_eq!(cache.get(&2), None);
        assert_eq!(cache.get(&1), Some(10));
        assert_eq!(cache.get(&3), Some(30));
        assert_eq!(cache.len(), 2);
        cache.insert(1, 11);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get(&1), Some(11));
    }

    #[test]
    fn identical_preview_requests_hit_the_cache() {
        let light = theme().with_text_sizes(TextSizes::new(14.0, 10.0));
        let mut previews = Previews::new();
        if previews.renderer.is_none() {
            return;
        }
        let Some(first) = previews.get(&light, true, 3, 0.5) else {
            return;
        };
        let second = previews.get(&light, true, 3, 0.5).expect("cache hit");
        assert!(Arc::ptr_eq(&first, &second));
        let bigger = light.with_text_sizes(TextSizes::new(24.0, 10.0));
        let Some(third) = previews.get(&bigger, true, 3, 0.5) else {
            return;
        };
        assert!(!Arc::ptr_eq(&first, &third));
    }
}
