//! 字形遮罩热路径的分配计数与像素回归。

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use super::Canvas;
use crate::color::Color;

struct Counting;

thread_local! {
    static ALLOCATIONS: Cell<Option<usize>> = const { Cell::new(None) };
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

// SAFETY: 所有分配和释放都原样交给系统分配器，计数只在当前测试线程开启。
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = ALLOCATIONS.try_with(|counter| {
            if let Some(count) = counter.get() {
                counter.set(Some(count + 1));
            }
        });
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) }
    }
}

fn counted(draw: impl FnOnce()) -> usize {
    ALLOCATIONS.set(Some(0));
    draw();
    ALLOCATIONS.replace(None).unwrap()
}

#[test]
fn glyph_masks_are_pixel_identical_with_zero_heap_allocations() {
    let raw = [40u8, 80, 120, 160, 200, 240].repeat(16);
    let gamma =
        std::array::from_fn(|i| (i as f32 / 255.0).sqrt().mul_add(255.0, 0.0).round() as u8);
    let color = Color::rgba(223, 70, 30, 199);
    let mut reference = Canvas::new(96, 96).unwrap();
    let mut optimized = Canvas::new(96, 96).unwrap();
    reference.push_clip(0.3, 0.5, 82.0, 73.0, 4.0);
    optimized.push_clip(0.3, 0.5, 82.0, 73.0, 4.0);
    let _ = reference.clips[0].mask();
    let _ = optimized.clips[0].mask();
    let old = counted(|| {
        for x in 0..500 {
            let mask: Vec<_> = raw.iter().map(|&v| gamma[v as usize]).collect();
            let palette: Vec<_> = (0..=255).map(|a| color.premultiplied(a)).collect();
            std::hint::black_box(palette);
            reference.blend_mask(x % 82, 0, 12, 8, &mask, color);
        }
    });
    let new = counted(|| {
        for x in 0..500 {
            optimized.blend_glyph((x % 82, 0, 12, 8), &raw, color, &gamma);
        }
    });
    assert_eq!(optimized.pixmap.data(), reference.pixmap.data());
    assert_eq!((old, new), (1000, 0));
    eprintln!("Glyph mask path, 500 glyphs: {old} -> {new} heap allocations");
}
