//! 悬停微更新与并行过渡的回归：只换悬停节点的颜色过渡，不打断别的动画。

use std::time::{Duration, Instant};

use taffy::{Dimension, NodeId, Position, Rect, Size, Style};

use crate::scene::Scene;
use crate::{Color, Easing, FontLibrary, Stage, Visual};

fn scene(mover_x: f32, color: Color) -> (Scene, NodeId, NodeId) {
    let mut scene = Scene::new();
    let hover = scene
        .node(
            Style {
                size: Size {
                    width: Dimension::length(40.0),
                    height: Dimension::length(20.0),
                },
                ..Style::default()
            },
            Visual::solid(color, 0.0),
            &[],
        )
        .unwrap();
    scene.set_fade(
        hover,
        "hover".to_owned(),
        Duration::from_millis(120),
        Easing::Linear,
    );
    let mover = scene
        .node(
            Style {
                position: Position::Absolute,
                inset: Rect {
                    left: taffy::LengthPercentageAuto::length(mover_x),
                    top: taffy::LengthPercentageAuto::length(10.0),
                    right: taffy::LengthPercentageAuto::auto(),
                    bottom: taffy::LengthPercentageAuto::auto(),
                },
                size: Size {
                    width: Dimension::length(40.0),
                    height: Dimension::length(20.0),
                },
                ..Style::default()
            },
            Visual::solid(Color::rgb(0, 120, 255), 0.0),
            &[],
        )
        .unwrap();
    scene.set_transition(
        mover,
        "mover".to_owned(),
        Duration::from_millis(400),
        Easing::Linear,
    );
    let root = scene
        .node(
            Style {
                size: Size {
                    width: Dimension::length(200.0),
                    height: Dimension::length(80.0),
                },
                ..Style::default()
            },
            Visual::solid(Color::rgb(250, 250, 250), 0.0),
            &[hover, mover],
        )
        .unwrap();
    (scene, root, hover)
}

#[test]
fn hover_micro_update_keeps_other_transitions_running() {
    let mut stage = Stage::new(FontLibrary::system("en-US").unwrap());
    let start = Instant::now();
    let (mut first, root, _) = scene(0.0, Color::rgb(200, 200, 200));
    let content = first.layout(root, stage.text()).unwrap();
    stage.present(first, root, content, 1, 1.0, start).unwrap();

    let moved_at = start + Duration::from_millis(10);
    let (mut second, root, hover) = scene(100.0, Color::rgb(200, 200, 200));
    let content = second.layout(root, stage.text()).unwrap();
    stage
        .present(second, root, content, 1, 1.0, moved_at)
        .unwrap();
    let running = stage
        .last
        .as_ref()
        .unwrap()
        .transitions
        .iter()
        .find(|transition| transition.key == "mover")
        .expect("mover transition");
    let (from, transition_start, duration) = (running.from, running.start, running.duration);
    assert_eq!(from.x, 0.0);
    assert_eq!(transition_start, moved_at);

    let hovered_at = moved_at + Duration::from_millis(50);
    let frame = stage
        .repaint_micro(
            None,
            vec![(hover, Color::rgb(255, 0, 0))],
            false,
            hovered_at,
        )
        .unwrap();
    assert!(frame.is_some());
    let retained = stage.last.as_ref().unwrap();
    let mover = retained
        .transitions
        .iter()
        .find(|transition| transition.key == "mover")
        .expect("mover keeps animating");
    assert_eq!(mover.from.x, from.x);
    assert_eq!(mover.start, transition_start);
    assert_eq!(mover.duration, duration);
    let hover_transition = retained
        .transitions
        .iter()
        .find(|transition| transition.key == "hover")
        .expect("hover gets its own transition");
    assert_eq!(hover_transition.start, hovered_at);
}
