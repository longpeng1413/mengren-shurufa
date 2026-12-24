//! 保留布局上的光标、悬停和滚动回归。

use std::cell::Cell;
use std::time::{Duration, Instant};

use taffy::{Dimension, LengthPercentageAuto, NodeId, Position, Rect, Size, Style};

use crate::app::{App, Runner};
use crate::error::RenderError;
use crate::fonts::FontLibrary;
use crate::scene::Visual;
use crate::ui::{Event, Key, Ui};
use crate::widgets::{Button, ScrollArea, TextEdit, TextField, WidgetColors, WidgetTheme};

struct TestApp {
    builds: Cell<usize>,
    edit: TextEdit,
}

impl App for TestApp {
    type Message = ();

    fn view(&self, ui: &mut Ui<()>, _scale: f32, _size: (u32, u32)) -> Result<NodeId, RenderError> {
        self.builds.set(self.builds.get() + 1);
        let theme = WidgetTheme::new(WidgetColors::LIGHT, 1.0);
        let button = Button::new("Test").build(ui, &theme, "button", ())?;
        let input = TextField::new(&self.edit).autofocus().build(
            ui,
            &theme,
            "input",
            |_| (),
            None,
            None,
        )?;
        let block = ui.scene().node(
            Style {
                size: Size {
                    width: Dimension::length(160.0),
                    height: Dimension::length(400.0),
                },
                flex_shrink: 0.0,
                ..Style::default()
            },
            Visual::solid(crate::Color::rgb(32, 89, 136), 0.0),
            &[],
        )?;
        let area = ScrollArea::new(Style {
            size: Size {
                width: Dimension::length(160.0),
                height: Dimension::length(80.0),
            },
            flex_shrink: 0.0,
            ..Style::default()
        })
        .build(ui, &theme, "scroll", block)?;
        ui.scene().node(
            Style {
                size: Size {
                    width: Dimension::length(280.0),
                    height: Dimension::length(200.0),
                },
                flex_direction: taffy::FlexDirection::Column,
                ..Style::default()
            },
            Visual::Group,
            &[button, input, area],
        )
    }

    fn update(&mut self, _: ()) -> bool {
        true
    }
}

#[test]
fn caret_hover_and_pure_scroll_reuse_the_layout() {
    let app = TestApp {
        builds: Cell::new(0),
        edit: TextEdit::new("test"),
    };
    let mut runner = Runner::new(app, FontLibrary::system("en-US").unwrap());
    runner.stage().set_animations(false);
    let now = Instant::now();
    let size = (280, 200);
    let shown = runner.frame(1.0, size, now).unwrap().unwrap();
    let built = runner.app().builds.get();
    let hidden = runner
        .frame(1.0, size, now + Duration::from_millis(531))
        .unwrap()
        .unwrap();
    assert_ne!(shown.pixmap.data(), hidden.pixmap.data());
    assert_eq!(runner.app().builds.get(), built);
    let (x, y, _, _) = runner
        .interaction()
        .rect(Key::ROOT.child("button"))
        .unwrap();
    assert!(runner.handle(&Event::PointerMoved {
        x: x + 3.0,
        y: y + 3.0
    }));
    assert!(
        runner
            .frame(1.0, size, now + Duration::from_millis(532))
            .unwrap()
            .is_some()
    );
    assert_eq!(runner.app().builds.get(), built);

    let (x, y, _, _) = runner
        .interaction()
        .rect(Key::ROOT.child("scroll"))
        .unwrap();
    runner.handle(&Event::PointerMoved {
        x: x + 10.0,
        y: y + 5.0,
    });
    runner
        .frame(1.0, size, now + Duration::from_secs(1))
        .unwrap();
    let built = runner.app().builds.get();
    assert!(runner.handle(&Event::Scroll { dx: 0.0, dy: 15.0 }));
    runner
        .frame(1.0, size, now + Duration::from_millis(1001))
        .unwrap()
        .unwrap();
    assert_eq!(runner.app().builds.get(), built);
    assert_eq!(
        runner
            .interaction()
            .scroll_offset(Key::ROOT.child("scroll")),
        (0.0, 15.0)
    );
    eprintln!("Taffy layout passes triggered by blink, button hover and pure scroll: 1 -> 0 each");
}

struct OverlayApp {
    builds: Cell<usize>,
}

impl App for OverlayApp {
    type Message = ();

    fn view(&self, ui: &mut Ui<()>, _scale: f32, _size: (u32, u32)) -> Result<NodeId, RenderError> {
        self.builds.set(self.builds.get() + 1);
        let theme = WidgetTheme::new(WidgetColors::LIGHT, 1.0);
        let block = ui.scene().node(
            Style {
                size: Size {
                    width: Dimension::length(160.0),
                    height: Dimension::length(400.0),
                },
                flex_shrink: 0.0,
                ..Style::default()
            },
            Visual::solid(crate::Color::rgb(32, 89, 136), 0.0),
            &[],
        )?;
        let area = ScrollArea::new(Style {
            size: Size {
                width: Dimension::length(160.0),
                height: Dimension::length(80.0),
            },
            flex_shrink: 0.0,
            ..Style::default()
        })
        .build(ui, &theme, "scroll", block)?;
        let tip = ui.scene().node(
            Style {
                position: Position::Absolute,
                inset: Rect {
                    left: LengthPercentageAuto::length(0.0),
                    top: LengthPercentageAuto::length(0.0),
                    right: LengthPercentageAuto::auto(),
                    bottom: LengthPercentageAuto::auto(),
                },
                size: Size {
                    width: Dimension::length(20.0),
                    height: Dimension::length(12.0),
                },
                ..Style::default()
            },
            Visual::solid(crate::Color::rgb(255, 0, 0), 0.0),
            &[],
        )?;
        ui.overlay(tip);
        ui.scene().node(
            Style {
                size: Size {
                    width: Dimension::length(280.0),
                    height: Dimension::length(200.0),
                },
                flex_direction: taffy::FlexDirection::Column,
                ..Style::default()
            },
            Visual::Group,
            &[area],
        )
    }

    fn update(&mut self, (): ()) -> bool {
        true
    }
}

#[test]
fn an_active_overlay_forces_a_full_rebuild_on_scroll() {
    let app = OverlayApp {
        builds: Cell::new(0),
    };
    let mut runner = Runner::new(app, FontLibrary::system("en-US").unwrap());
    runner.stage().set_animations(false);
    let now = Instant::now();
    let size = (280, 200);
    runner.frame(1.0, size, now).unwrap().unwrap();
    let (x, y, _, _) = runner
        .interaction()
        .rect(Key::ROOT.child("scroll"))
        .unwrap();
    runner.handle(&Event::PointerMoved {
        x: x + 10.0,
        y: y + 5.0,
    });
    runner
        .frame(1.0, size, now + Duration::from_millis(1))
        .unwrap();
    let built = runner.app().builds.get();
    assert!(runner.handle(&Event::Scroll { dx: 0.0, dy: 15.0 }));
    let frame = runner
        .frame(1.0, size, now + Duration::from_millis(2))
        .unwrap();
    assert!(
        frame.is_some(),
        "scroll with an overlay must paint a new frame"
    );
    assert!(
        runner.app().builds.get() > built,
        "an active overlay must disable retained scrolling and rebuild"
    );
}

struct VirtualListApp {
    rows: usize,
    built_rows: Cell<usize>,
    builds: Cell<usize>,
}

impl App for VirtualListApp {
    type Message = ();

    fn view(
        &self,
        ui: &mut Ui<()>,
        _scale: f32,
        (width, height): (u32, u32),
    ) -> Result<NodeId, RenderError> {
        self.builds.set(self.builds.get() + 1);
        let theme = WidgetTheme::new(WidgetColors::LIGHT, 1.0);
        let scroll = Key::ROOT.child("scroll");
        let ((_, offset), extent) = ui.scroll(scroll);
        let viewport = extent.map_or(height as f32, |extent| extent.viewport.1.max(height as f32));
        let row = 20.0;
        let first = ((offset / row).floor() as usize)
            .saturating_sub(2)
            .min(self.rows);
        let last = (((offset + viewport).max(0.0) / row).ceil() as usize + 3).min(self.rows);
        self.built_rows.set(last.saturating_sub(first));
        let mut children = Vec::new();
        for index in first..last {
            children.push(ui.scene().node(
                Style {
                    position: Position::Absolute,
                    inset: Rect {
                        left: LengthPercentageAuto::length(0.0),
                        top: LengthPercentageAuto::length(index as f32 * row),
                        right: LengthPercentageAuto::auto(),
                        bottom: LengthPercentageAuto::auto(),
                    },
                    size: Size {
                        width: Dimension::percent(1.0),
                        height: Dimension::length(row),
                    },
                    ..Style::default()
                },
                Visual::solid(crate::Color::rgb((index % 200) as u8, 40, 90), 0.0),
                &[],
            )?);
        }
        let list = ui.scene().node(
            Style {
                size: Size {
                    width: Dimension::percent(1.0),
                    height: Dimension::length(self.rows as f32 * row),
                },
                flex_shrink: 0.0,
                ..Style::default()
            },
            Visual::Group,
            &children,
        )?;
        ScrollArea::new(Style {
            size: Size {
                width: Dimension::length(width as f32),
                height: Dimension::length(height as f32),
            },
            ..Style::default()
        })
        .virtualized()
        .build(ui, &theme, "scroll", list)
    }

    fn update(&mut self, (): ()) -> bool {
        true
    }
}

#[test]
fn a_virtual_list_builds_rows_for_first_entry_and_a_grown_window() {
    let app = VirtualListApp {
        rows: 200,
        built_rows: Cell::new(0),
        builds: Cell::new(0),
    };
    let mut runner = Runner::new(app, FontLibrary::system("en-US").unwrap());
    runner.stage().set_animations(false);
    let now = Instant::now();
    let mut size = (100, 800);
    runner.frame(1.0, size, now).unwrap().unwrap();
    assert!(
        runner.app().built_rows.get() >= 40,
        "the first frame should build rows for the whole tall window"
    );
    let built = runner.app().builds.get();
    size = (100, 1200);
    runner
        .frame(1.0, size, now + Duration::from_millis(1))
        .unwrap()
        .unwrap();
    assert!(
        runner.app().built_rows.get() >= 60,
        "growing the window should build the newly visible rows at once"
    );
    assert!(
        runner.app().builds.get() > built,
        "the list must rebuild on growth"
    );
}
