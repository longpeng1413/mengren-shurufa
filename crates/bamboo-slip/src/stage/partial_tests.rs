//! 对照在同一时刻按脏区合成和全量绘制的像素。

use std::time::{Duration, Instant};

use taffy::{Dimension, Size, Style};

use crate::{Color, Easing, FontLibrary, Keyframe, Keyframes, Scene, Stage, Visual};

#[test]
fn partial_frames_match_full_repaint_and_restore_old_bounds() {
    let mut stage = Stage::new(FontLibrary::system("en-US").unwrap());
    let mut scene = Scene::new();
    let moving = scene
        .node(
            Style {
                size: Size {
                    width: Dimension::length(12.0),
                    height: Dimension::length(12.0),
                },
                ..Style::default()
            },
            Visual::solid(Color::rgb(235, 40, 45), 0.0),
            &[],
        )
        .unwrap();
    scene.set_animation(
        moving,
        Keyframes::new(
            Duration::from_secs(1),
            true,
            Easing::Linear,
            vec![Keyframe {
                at: 1.0,
                x: Some(40.0),
                ..Default::default()
            }],
        ),
    );
    let root = scene
        .node(
            Style {
                size: Size {
                    width: Dimension::length(160.0),
                    height: Dimension::length(64.0),
                },
                ..Style::default()
            },
            Visual::solid(Color::rgb(11, 40, 55), 0.0),
            &[moving],
        )
        .unwrap();
    let content = scene.layout(root, stage.text()).unwrap();
    let start = Instant::now();
    stage.present(scene, root, content, 1, 1.0, start).unwrap();
    let mut retained = stage.last.take().unwrap();
    let mut frames = Vec::new();
    for elapsed in [100, 400, 850, 1100] {
        let now = start + Duration::from_millis(elapsed);
        let frame = stage.paint_partial(&mut retained, now).unwrap().unwrap();
        frames.push((now, frame));
    }
    for (now, frame) in frames {
        let full = stage.paint_retained(&mut retained, now).unwrap();
        assert_eq!(frame.pixmap.data(), full.pixmap.data());
    }
}
