//! 以 200 条虚拟文本测量剪贴板首帧的节点数与离屏耗时。

use std::path::Path;
use std::time::{Duration, Instant};

use bamboo_slip::{FontLibrary, Interaction, Stage, Ui};
use qingjian_clipboard::{ClipItem, ClipKind, ClipStore};

use super::build_view;
use crate::app::ClipboardApp;
use crate::system::Watch;

#[test]
fn two_hundred_cards_keep_the_same_first_frame_with_fewer_than_250_nodes() {
    let path = Path::new(":memory:");
    let mut app = ClipboardApp::new(
        ClipStore::open(path, 200).unwrap(),
        path,
        Watch {
            path: None,
            settings: Default::default(),
            managed: false,
        },
        None,
        Some(false),
        false,
    );
    app.items = (0..200)
        .map(|i| ClipItem {
            id: i.to_string(),
            kind: ClipKind::Text,
            text: format!("Sample {i}"),
            source: "".to_owned(),
            updated_at: 0,
        })
        .collect();
    let render = |visible_only| {
        let mut stage = Stage::new(FontLibrary::system("en-US").unwrap());
        let start = Instant::now();
        let interaction = Interaction::new();
        let mut ui = Ui::new(&interaction);
        let root = build_view(&mut ui, &app, 1.0, (384, 920), visible_only).unwrap();
        let (mut scene, _) = ui.finish();
        let content = scene.layout(root, stage.text()).unwrap();
        let nodes = scene.paint_order(root).unwrap().len();
        let frame = stage.rasterize(&scene, root, content, 1.0).unwrap();
        (nodes, start.elapsed(), frame.pixmap)
    };
    let (before, reference, full) = render(false);
    let (after, elapsed, visible) = render(true);
    assert!(before >= 3_000);
    assert!(after < 250);
    assert_eq!(full.data(), visible.data());
    eprintln!(
        "Clipboard 200 cards: {before} -> {after} nodes; offscreen first frame {reference:?} -> {elapsed:?}"
    );
    assert!(elapsed < Duration::from_secs(5));
}
