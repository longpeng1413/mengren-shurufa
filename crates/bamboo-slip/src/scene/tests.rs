//! 对照剪枝前后的裁剪像素和子树绘制调用次数。

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use taffy::{Dimension, LengthPercentageAuto, Position, Rect, Size, Style};

use super::{Icon, Scene, Visual};
use crate::{Canvas, Color, FontLibrary, TextPainter};

#[derive(Debug)]
struct Mark(Arc<AtomicUsize>);

impl Icon for Mark {
    fn draw(&self, canvas: &mut Canvas, x: f32, y: f32, size: f32, color: Color) {
        self.0.fetch_add(1, Ordering::Relaxed);
        canvas.fill_rect(x, y, size, size, color);
    }
}

#[test]
fn offscreen_clipped_subtree_pruning_preserves_pixels() {
    let mut scene = Scene::new();
    let count = Arc::new(AtomicUsize::new(0));
    let shape = scene
        .node(
            Style {
                size: Size {
                    width: Dimension::length(16.0),
                    height: Dimension::length(16.0),
                },
                ..Style::default()
            },
            Visual::Icon {
                icon: Arc::new(Mark(count.clone())),
                size: 16.0,
                color: Color::rgb(255, 0, 0),
            },
            &[],
        )
        .unwrap();
    let parent = scene
        .node(
            Style {
                size: Size {
                    width: Dimension::length(16.0),
                    height: Dimension::length(16.0),
                },
                position: Position::Absolute,
                inset: Rect {
                    top: LengthPercentageAuto::length(100.0),
                    bottom: LengthPercentageAuto::auto(),
                    left: LengthPercentageAuto::length(0.0),
                    right: LengthPercentageAuto::auto(),
                },
                ..Style::default()
            },
            Visual::Group,
            &[shape],
        )
        .unwrap();
    scene.set_clip(parent, 1.0);
    let root = scene
        .node(
            Style {
                size: Size {
                    width: Dimension::length(40.0),
                    height: Dimension::length(40.0),
                },
                ..Style::default()
            },
            Visual::solid(Color::rgb(0, 0, 255), 0.0),
            &[parent],
        )
        .unwrap();
    scene.set_clip(root, 0.0);
    let mut text = TextPainter::new(FontLibrary::system("en-US").unwrap());
    scene.layout(root, &mut text).unwrap();
    let mut pruned = Canvas::new(40, 40).unwrap();
    scene.paint(root, &mut pruned, &mut text, 0.0, 0.0).unwrap();
    assert_eq!(count.load(Ordering::Relaxed), 0);
    let mut reference = Canvas::new(40, 40).unwrap();
    scene
        .paint_range(root, &mut reference, &mut text, (0.0, 0.0), 0..usize::MAX)
        .unwrap();
    assert_eq!(pruned.into_pixmap().data(), reference.into_pixmap().data());
}
