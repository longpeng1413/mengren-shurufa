//! 格子图：一列一周、一格一天，颜色深浅是那天的量，像代码托管网站上的提交日历。

use std::hash::Hash;
use std::sync::Arc;

use taffy::{NodeId, Style};

use super::{Datum, axis_label, placed, shade, tip_at};
use crate::canvas::{Canvas, round_rect};
use crate::color::Color;
use crate::error::RenderError;
use crate::scene::{Icon, Visual};
use crate::ui::{Interact, Ui};
use crate::widgets::WidgetTheme;
use crate::widgets::parts::size;

/// 格与格的间距（点）。
const GAP: f32 = 3.0;

/// 左边星期标签留的宽度（点）。
const ROW_LABEL_WIDTH: f32 = 26.0;

/// 上边月份标签留的高度（点）。
const COLUMN_LABEL_HEIGHT: f32 = 18.0;

pub struct Heatmap {
    /// 每列从上到下的格；`None` 是范围外的空位（不画）。
    columns: Vec<Vec<Option<Datum>>>,

    /// 格的边长（点）。
    cell: f32,

    /// 标在某几列上方的字（月份）。
    column_labels: Vec<(usize, String)>,

    /// 标在某几行左边的字（星期）。
    row_labels: Vec<(usize, String)>,
}

impl Heatmap {
    pub fn new(columns: Vec<Vec<Option<Datum>>>) -> Self {
        Self {
            columns,
            cell: 10.0,
            column_labels: Vec::new(),
            row_labels: Vec::new(),
        }
    }

    pub fn cell(mut self, points: f32) -> Self {
        self.cell = points;
        self
    }

    pub fn column_labels(mut self, labels: Vec<(usize, String)>) -> Self {
        self.column_labels = labels;
        self
    }

    pub fn row_labels(mut self, labels: Vec<(usize, String)>) -> Self {
        self.row_labels = labels;
        self
    }

    /// 放得下 `columns` 列时格子最大能多大（点），给使用方按可用宽度挑格子大小。
    pub fn fit(width: f32, columns: usize) -> f32 {
        let columns = columns.max(1) as f32;
        ((width - ROW_LABEL_WIDTH + GAP) / columns - GAP).max(4.0)
    }

    pub fn cell_center(
        rect: (f32, f32, f32, f32),
        scale: f32,
        columns: usize,
        rows: usize,
        column: usize,
        row: usize,
    ) -> Option<(f32, f32)> {
        if columns == 0 || rows == 0 || column >= columns || row >= rows {
            return None;
        }
        let left = ROW_LABEL_WIDTH * scale;
        let top = COLUMN_LABEL_HEIGHT * scale;
        let gap = GAP * scale;
        let step = (rect.2 - left + gap) / columns as f32;
        let cell = step - gap;
        if cell <= 0.0 {
            return None;
        }
        Some((
            rect.0 + left + column as f32 * step + cell / 2.0,
            rect.1 + top + row as f32 * step + cell / 2.0,
        ))
    }

    pub fn build<M>(
        self,
        ui: &mut Ui<M>,
        theme: &WidgetTheme,
        local: impl Hash,
    ) -> Result<NodeId, RenderError> {
        let scope = ui.key(local);
        let (cell, gap) = (theme.px(self.cell), theme.px(GAP));
        let step = cell + gap;
        let left = theme.px(ROW_LABEL_WIDTH);
        let top = theme.px(COLUMN_LABEL_HEIGHT);
        let rows = self.columns.iter().map(Vec::len).max().unwrap_or(0);
        let radius = theme.px(2.0);
        let mut children = Vec::new();
        for (column, label) in &self.column_labels {
            children.push(axis_label(
                ui,
                theme,
                label,
                placed(left + *column as f32 * step, 0.0),
            )?);
        }
        for (row, label) in &self.row_labels {
            let y = top + *row as f32 * step + (cell - theme.px(theme.small)) / 2.0;
            children.push(axis_label(
                ui,
                theme,
                label,
                placed(0.0, y - theme.px(1.0)),
            )?);
        }
        let geometry = GridGeometry {
            cell,
            step,
            left,
            top,
            rows,
            columns: self.columns.len(),
        };
        let selected = ui
            .rect(scope)
            .zip(ui.pointer())
            .filter(|_| ui.state(scope).hovered)
            .and_then(|((x, y, _, _), (px, py))| geometry.hit((px - x, py - y)));
        if let Some((column, row)) = selected
            && let Some(datum) = self
                .columns
                .get(column)
                .and_then(|column| column.get(row))
                .and_then(Option::as_ref)
            && let Some((x, y, _, _)) = ui.rect(scope)
        {
            tip_at(
                ui,
                theme,
                scope,
                (
                    x + left + column as f32 * step,
                    y + top + row as f32 * step,
                    cell,
                ),
                &datum.tip,
            )?;
        }
        let tiles = self
            .columns
            .iter()
            .enumerate()
            .flat_map(|(x, column)| {
                column.iter().enumerate().filter_map(move |(y, datum)| {
                    datum
                        .as_ref()
                        .map(|datum| ((x, y), shade(theme, datum.level)))
                })
            })
            .collect();
        let (width, height) = content_size(left, top, step, gap, self.columns.len(), rows);
        let node = ui.scene().node(
            Style {
                size: size(Some(width), Some(height)),
                flex_shrink: 0.0,
                ..Style::default()
            },
            Visual::Icon {
                icon: Arc::new(Tiles {
                    geometry,
                    tiles,
                    selected,
                    radius,
                    border: theme.px(1.0),
                }),
                size: height,
                color: theme.colors.text,
            },
            &children,
        )?;
        // 登记整张图，下一帧才知道它在哪（说明框往哪边展开）。未来/范围外的空格不算命中，
        // 指针在空位上挪动不该一格一次重建。
        let filled: Vec<Vec<bool>> = self
            .columns
            .iter()
            .map(|column| column.iter().map(Option::is_some).collect())
            .collect();
        ui.interact(
            node,
            scope,
            Interact::new().hover_region(move |point| {
                geometry.hit(point).and_then(|(column, row)| {
                    filled
                        .get(column)
                        .and_then(|column| column.get(row))
                        .copied()
                        .unwrap_or(false)
                        .then_some(column * rows + row)
                })
            }),
        );
        Ok(node)
    }
}

/// 整张图（含左边与上边的标签留白）的尺寸；没有列、没有行时不再白白扣掉一格间距。
fn content_size(
    left: f32,
    top: f32,
    step: f32,
    gap: f32,
    columns: usize,
    rows: usize,
) -> (f32, f32) {
    (
        left + (columns as f32 * step - gap).max(0.0),
        top + (rows as f32 * step - gap).max(0.0),
    )
}

#[derive(Debug, Clone, Copy)]
struct GridGeometry {
    cell: f32,
    step: f32,
    left: f32,
    top: f32,
    rows: usize,
    columns: usize,
}

impl GridGeometry {
    fn hit(self, (x, y): (f32, f32)) -> Option<(usize, usize)> {
        let (x, y) = (x - self.left, y - self.top);
        if x < 0.0 || y < 0.0 || x % self.step >= self.cell || y % self.step >= self.cell {
            return None;
        }
        let column = (x / self.step) as usize;
        let row = (y / self.step) as usize;
        (column < self.columns && row < self.rows).then_some((column, row))
    }
}

#[derive(Debug)]
struct Tiles {
    geometry: GridGeometry,
    tiles: Vec<((usize, usize), Color)>,
    selected: Option<(usize, usize)>,
    radius: f32,
    border: f32,
}

impl Icon for Tiles {
    fn draw(&self, canvas: &mut Canvas, x: f32, y: f32, _: f32, outline: Color) {
        let GridGeometry {
            left,
            top,
            cell,
            step,
            ..
        } = self.geometry;
        for &((column, row), fill) in &self.tiles {
            let x = x + left + column as f32 * step;
            let y = y + top + row as f32 * step;
            canvas.fill_round_rect(x, y, cell, cell, self.radius, fill);
            if self.selected == Some((column, row)) {
                // 描边顺着格子内沿描一圈，不再先铺一块不透明的 outline 把深色空格的底色盖掉。
                let half = self.border / 2.0;
                if let Some(path) = round_rect(
                    x + half,
                    y + half,
                    (cell - self.border).max(0.0),
                    (cell - self.border).max(0.0),
                    (self.radius - half).max(0.0),
                ) {
                    canvas.stroke_path(&path, self.border, outline);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    use taffy::{Dimension, NodeId, Size, Style};

    use super::{GridGeometry, content_size};
    use crate::app::{App, Runner};
    use crate::error::RenderError;
    use crate::ui::{Event, Key, Ui};
    use crate::widgets::WidgetTheme;
    use crate::widgets::chart::Datum;

    #[test]
    fn annual_heatmap_draws_all_dates_in_one_node() {
        let state = crate::Interaction::<()>::new();
        let mut ui = crate::Ui::new(&state);
        let columns = (0..53)
            .map(|column| {
                (0..7)
                    .map(|row| (column * 7 + row < 365).then(|| super::Datum::new(0.5, "date")))
                    .collect()
            })
            .collect();
        let theme = crate::WidgetTheme::new(crate::WidgetColors::LIGHT, 1.0);
        let root = super::Heatmap::new(columns)
            .build(&mut ui, &theme, "activity")
            .unwrap();
        let (mut scene, _) = ui.finish();
        let mut text = crate::TextPainter::new(crate::FontLibrary::system("en-US").unwrap());
        scene.layout(root, &mut text).unwrap();
        let nodes = scene.paint_order(root).unwrap().len();
        assert_eq!(nodes, 1);
        eprintln!(
            "365 day cells: 365 dedicated cell nodes -> {nodes} shared drawing node (axis labels separate)"
        );
    }

    #[test]
    fn heatmap_hits_cells_but_not_gaps_or_axis_labels() {
        let grid = GridGeometry {
            cell: 8.0,
            step: 11.0,
            left: 26.0,
            top: 18.0,
            rows: 7,
            columns: 53,
        };
        assert_eq!(grid.hit((26.0, 18.0)), Some((0, 0)));
        assert_eq!(grid.hit((34.0, 20.0)), None);
        assert_eq!(grid.hit((25.9, 18.0)), None);
        assert_eq!(grid.hit((37.0, 29.0)), Some((1, 1)));
        assert_eq!(grid.hit((26.0 + 53.0 * 11.0, 18.0)), None);
    }

    #[test]
    fn cell_center_hits_target_cells_and_rejects_out_of_bounds() {
        for scale in [1.0_f32, 2.0_f32] {
            let cell = 8.0 * scale;
            let gap = super::GAP * scale;
            let step = cell + gap;
            let left = super::ROW_LABEL_WIDTH * scale;
            let top = super::COLUMN_LABEL_HEIGHT * scale;
            let (width, height) = content_size(left, top, step, gap, 53, 7);
            let rect = (120.0, 64.0, width, height);
            let grid = GridGeometry {
                cell,
                step,
                left,
                top,
                rows: 7,
                columns: 53,
            };
            for (column, row) in [(0, 0), (50, 2), (52, 6)] {
                let (x, y) = super::Heatmap::cell_center(rect, scale, 53, 7, column, row).unwrap();
                assert_eq!(grid.hit((x - rect.0, y - rect.1)), Some((column, row)));
            }
            assert_eq!(super::Heatmap::cell_center(rect, scale, 0, 7, 0, 0), None);
            assert_eq!(super::Heatmap::cell_center(rect, scale, 53, 0, 0, 0), None);
            assert_eq!(super::Heatmap::cell_center(rect, scale, 53, 7, 53, 0), None);
            assert_eq!(super::Heatmap::cell_center(rect, scale, 53, 7, 0, 7), None);
            assert_eq!(
                super::Heatmap::cell_center((0.0, 0.0, left, height), scale, 53, 7, 0, 0),
                None
            );
        }
    }

    struct MapApp {
        builds: Cell<usize>,
        columns: Vec<Vec<Option<Datum>>>,
    }

    impl App for MapApp {
        type Message = ();

        fn view(
            &self,
            ui: &mut Ui<()>,
            _scale: f32,
            _size: (u32, u32),
        ) -> Result<NodeId, RenderError> {
            self.builds.set(self.builds.get() + 1);
            let theme = WidgetTheme::new(crate::WidgetColors::LIGHT, 1.0);
            let map = super::Heatmap::new(self.columns.clone())
                .cell(10.0)
                .build(ui, &theme, "activity")?;
            ui.scene().node(
                Style {
                    size: Size {
                        width: Dimension::length(120.0),
                        height: Dimension::length(80.0),
                    },
                    ..Style::default()
                },
                crate::Visual::Group,
                &[map],
            )
        }

        fn update(&mut self, (): ()) -> bool {
            true
        }
    }

    #[test]
    fn pointer_moves_across_cells_rebuild_but_empty_future_cells_do_not() {
        let columns = vec![
            vec![Some(Datum::new(0.5, "a")), Some(Datum::new(0.5, "b"))],
            vec![Some(Datum::new(0.5, "c")), Some(Datum::new(0.5, "d"))],
            vec![None, None],
        ];
        let app = MapApp {
            builds: Cell::new(0),
            columns,
        };
        let mut runner = Runner::new(app, crate::FontLibrary::system("en-US").unwrap());
        runner.stage().set_animations(false);
        let now = Instant::now();
        let size = (120, 80);
        runner.frame(1.0, size, now).unwrap().unwrap();
        let (rx, ry, _, _) = runner
            .interaction()
            .rect(Key::ROOT.child("activity"))
            .unwrap();
        let point = |column: usize, row: usize| {
            (
                rx + 26.0 + column as f32 * 13.0 + 5.0,
                ry + 18.0 + row as f32 * 13.0 + 5.0,
            )
        };
        let (x, y) = point(0, 0);
        assert!(runner.handle(&Event::PointerMoved { x, y }));
        runner
            .frame(1.0, size, now + Duration::from_millis(1))
            .unwrap()
            .unwrap();

        // 从一格挪到另一格有数据的格子：命中分区变了，要重建。
        let built = runner.app().builds.get();
        let (x, y) = point(1, 0);
        assert!(runner.handle(&Event::PointerMoved { x, y }));
        assert!(
            runner
                .frame(1.0, size, now + Duration::from_millis(2))
                .unwrap()
                .is_some()
        );
        assert!(runner.app().builds.get() > built);

        // 进未来空格：收掉说明后，空格之间移动不再触发重建。
        let (x, y) = point(2, 0);
        assert!(runner.handle(&Event::PointerMoved { x, y }));
        runner
            .frame(1.0, size, now + Duration::from_millis(3))
            .unwrap()
            .unwrap();
        let built = runner.app().builds.get();
        let (x, y) = point(2, 1);
        assert!(!runner.handle(&Event::PointerMoved { x, y }));
        assert!(
            runner
                .frame(1.0, size, now + Duration::from_millis(4))
                .unwrap()
                .is_none()
        );
        assert_eq!(runner.app().builds.get(), built);
    }

    #[test]
    fn empty_size_and_selected_dark_cell_keep_the_fill() {
        assert_eq!(content_size(26.0, 18.0, 13.0, 3.0, 0, 0), (26.0, 18.0));
        assert_eq!(content_size(26.0, 18.0, 13.0, 3.0, 1, 1), (36.0, 28.0));

        use crate::canvas::Canvas;
        use crate::scene::Icon;

        let theme = WidgetTheme::new(crate::WidgetColors::DARK, 1.0);
        let geometry = GridGeometry {
            cell: 10.0,
            step: 13.0,
            left: 0.0,
            top: 0.0,
            rows: 1,
            columns: 1,
        };
        let fill = theme.colors.well;
        let outline = theme.colors.text;
        let centre = |selected: Option<(usize, usize)>| -> (u8, u8, u8) {
            let tiles = super::Tiles {
                geometry,
                tiles: vec![((0, 0), fill)],
                selected,
                radius: 2.0,
                border: 1.0,
            };
            let mut canvas = Canvas::new(20, 20).unwrap();
            canvas.fill_rect(0.0, 0.0, 20.0, 20.0, crate::Color::rgb(18, 18, 18));
            tiles.draw(&mut canvas, 2.0, 2.0, 1.0, outline);
            let pixmap = canvas.into_pixmap();
            let pixel = pixmap.pixel(7, 7).unwrap().demultiply();
            (pixel.red(), pixel.green(), pixel.blue())
        };
        assert_eq!(
            centre(Some((0, 0))),
            centre(None),
            "the inward stroke must not flood the selected empty cell"
        );
    }
}
