//! 跨帧共享纯色圆角盒阴影。键保留像素几何与裁剪范围，混色仍在合成时完成。

use std::collections::HashMap;
use std::sync::Arc;

use super::draw::EffectMask;
use super::{Effect, Fill, Visual};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct ShadowKey {
    geometry: [u32; 9],
    bounds: (u32, u32),
    inner: bool,
    alpha: u8,
}

impl ShadowKey {
    pub(super) fn new(
        visual: &Visual,
        effect: &Effect,
        (x, y, w, h): (f32, f32, f32, f32),
        bounds: (u32, u32),
    ) -> Option<Self> {
        let Visual::Box(paint) = visual else {
            return None;
        };
        let Some(Fill::Solid(color)) = &paint.fill else {
            return None;
        };
        if paint.border.is_some() {
            return None;
        }
        Some(Self {
            geometry: [
                x,
                y,
                w,
                h,
                paint.radius,
                effect.x,
                effect.y,
                effect.blur,
                effect.spread,
            ]
            .map(f32::to_bits),
            bounds,
            inner: effect.kind == super::EffectKind::InnerShadow,
            alpha: color.a,
        })
    }
}

#[derive(Default)]
pub(crate) struct ShadowCache {
    masks: HashMap<ShadowKey, Option<Arc<EffectMask>>>,
}

impl ShadowCache {
    pub(super) fn get(&self, key: &ShadowKey) -> Option<Option<Arc<EffectMask>>> {
        self.masks.get(key).cloned()
    }

    pub(super) fn insert(&mut self, key: ShadowKey, mask: Option<Arc<EffectMask>>) {
        const MAX_ENTRIES: usize = 32;
        const MAX_MASK_BYTES: usize = 512 * 1024;
        if mask
            .as_ref()
            .is_some_and(|mask| mask.alpha.len() > MAX_MASK_BYTES)
        {
            return;
        }
        if self.masks.len() >= MAX_ENTRIES {
            self.masks.clear();
        }
        self.masks.insert(key, mask);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Instant;

    use super::{ShadowCache, ShadowKey};
    use crate::color::Color;
    use crate::scene::draw::effect_mask;
    use crate::scene::{Effect, EffectKind, Visual};

    #[test]
    fn shadow_cache_hits_are_pixel_identical_and_skip_blur() {
        let rect = (16.0, 16.0, 340.0, 95.0);
        let bounds = (380, 128);
        let visual = Visual::solid(Color::rgb(255, 255, 255), 12.0);
        let effect = Effect {
            kind: EffectKind::DropShadow,
            x: 0.0,
            y: 2.0,
            blur: 14.0,
            spread: 0.0,
            color: Color::rgba(0, 0, 0, 90),
        };
        let key = ShadowKey::new(&visual, &effect, rect, bounds).unwrap();
        let mut shape = |canvas: &mut crate::Canvas, (x, y, w, h), _: f32| {
            canvas.fill_round_rect(x, y, w, h, 12.0, Color::rgb(255, 255, 255));
            Ok(())
        };
        let start = Instant::now();
        let mut mask = None;
        for _ in 0..100 {
            mask = effect_mask(bounds, rect, &effect, &mut shape).unwrap();
        }
        let before = start.elapsed();
        let mask = Arc::new(mask.unwrap());
        let mut cache = ShadowCache::default();
        cache.insert(key, Some(mask.clone()));
        let start = Instant::now();
        for _ in 0..100 {
            let got = cache.get(&key).unwrap().unwrap();
            assert!(Arc::ptr_eq(&got, &mask));
        }
        let after = start.elapsed();
        assert!(
            cache
                .get(&ShadowKey::new(&visual, &effect, rect, (381, 128)).unwrap())
                .is_none()
        );
        eprintln!("Shadow 100 masks: {before:?} uncached / {after:?} all cache hits");
    }
}
