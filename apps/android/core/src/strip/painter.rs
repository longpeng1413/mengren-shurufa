//! 候选条的画笔：记住最新一帧要显示的内容，先轻量测量全部候选的全局位置与总宽度，
//! 再按横向滚动视口裁剪候选切片光栅化，确保单次输出位图宽恒 `< 2048px`。

use qingjian_render::{
    FontLibrary, Frame as RenderFrame, HitTarget, Layout, Mode, Pixmap, Preedit, Rendered,
    Renderer, Theme,
};

use super::{StripHit, StripMeta, has_emoji, rows};
use crate::appearance;
use crate::error::AndroidError;
use crate::frame::Frame;

/// 中日同形字按简体选字形；学习语言是日语时译文里的汉字也用简体字形，与桌面端一致。
const LOCALE: &str = "zh-CN";

/// 单次输出候选条位图的像素宽度硬上限（严格 `< 2048px`，杜绝 `GL_MAX_TEXTURE_SIZE` 溢出）。
pub const MAX_STRIP_BITMAP_WIDTH: u32 = 2047;

/// 视口加两侧预渲染区的目标窗口预算（像素），给外边距留出安全余量。
const TARGET_WINDOW_WIDTH: u32 = 1920;

#[derive(Debug, Clone)]
struct CachedLayout {
    key: (u32, bool, u32),
    content_width: u32,
    cells: Vec<(f32, f32)>,
    side_padding: f32,
}

pub struct StripPainter {
    renderer: Renderer,

    light: Theme,

    dark: Theme,

    /// 字号档：候选字与译文一起的倍数，1 是主题自己的字号。
    text_scale: f32,

    /// 最新一帧要画的内容。
    content: RenderFrame,

    /// `content` 里有 emoji 的候选下标。
    emoji: Vec<usize>,

    /// 当前帧全部候选的轻量排版测量缓存，同一帧横向滚动时直接复用。
    layout_cache: Option<CachedLayout>,

    /// 上次画的像素与宽高，等壳来拷。
    last_pixels: Option<(Vec<u8>, u32, u32)>,
}

impl StripPainter {
    /// 加载字体（只按清单读几个系统字体文件）。首次渲染时在主线程创建并复用。
    pub fn new() -> Result<Self, AndroidError> {
        let renderer = Renderer::new(FontLibrary::system(LOCALE)?);
        // 高亮移动的过渡要壳按帧回调，候选条先不播
        Ok(Self {
            renderer,
            light: Theme::light().with_animations(false),
            dark: Theme::dark().with_animations(false),
            text_scale: 1.0,
            content: RenderFrame::default(),
            emoji: Vec::new(),
            layout_cache: None,
            last_pixels: None,
        })
    }

    /// 换主题（内置主题 id，没有的退回缺省）与字号档；下一帧起生效。
    pub fn set_appearance(&mut self, theme: &str, text_scale: f32) {
        let sized = |dark: bool| {
            let theme = appearance::theme(theme, dark);
            theme
                .with_text_sizes(appearance::text_sizes(&theme, text_scale))
                .with_animations(false)
        };
        self.light = sized(false);
        self.dark = sized(true);
        self.text_scale = text_scale;
        self.layout_cache = None;
    }

    /// 记下一帧要显示的拼音、提示与候选。
    pub fn show(&mut self, frame: &Frame) {
        self.emoji = frame
            .candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| has_emoji(&candidate.text))
            .map(|(i, _)| i)
            .collect();
        self.content = RenderFrame {
            preedit: (!frame.preedit.is_empty())
                .then(|| Preedit::plain(&frame.preedit, frame.preedit_cursor)),
            rows: rows(&frame.candidates, self.text_scale, |text, size| {
                self.renderer.measure_points(text, size)
            }),
            highlighted: None,
            footer: None,
            previous_page: false,
            next_page: false,
            sentence: None,
            status: (!frame.notice.is_empty()).then(|| frame.notice.clone()),
            mode: Mode::default(),
            columns: 0,
            column_ems: Vec::new(),
        };
        self.layout_cache = None;
    }

    /// 按缺省首屏视口画最新一帧。
    pub fn paint(
        &mut self,
        highlighted: Option<usize>,
        scale: f32,
        dark: bool,
        padding: f32,
    ) -> Result<StripMeta, AndroidError> {
        self.paint_viewport(highlighted, scale, dark, padding, 0, 1080)
    }

    /// 视口虚拟化裁剪渲染：仅光栅化 `[scroll_x - overscan, scroll_x + visible_width + overscan]` 内的候选切片，
    /// 硬上限保证输出位图宽度恒 `< 2048px`，返回 `window_x`、`content_width` 与对齐至全局坐标系的 `hits`。
    pub fn paint_viewport(
        &mut self,
        highlighted: Option<usize>,
        scale: f32,
        dark: bool,
        padding: f32,
        scroll_x: i32,
        visible_width: i32,
    ) -> Result<StripMeta, AndroidError> {
        let base_theme = if dark { &self.dark } else { &self.light };
        let theme = base_theme.with_strip_padding(padding);
        let background = theme.variable("surface").map_or(0, appearance::argb);
        let total_rows = self.content.rows.len();
        let preedit = self.viewport_preedit(&theme, scale, visible_width);

        if total_rows == 0 {
            self.content.highlighted = None;
            let frame = self.sliced_frame(0, 0, None, preedit);
            let rendered = self.renderer.render(&frame, Layout::Strip, &theme, scale)?;
            return Ok(self.finish_rendered(rendered, background, 0, 0, 0, 0, &[], true));
        }

        let layout = self.ensure_measured(&theme, scale, dark, padding)?;
        let content_width = layout.content_width;
        let (mut start, mut end) = select_window_slice(&layout, scroll_x, visible_width);

        let rendered = loop {
            let sliced = self.sliced_frame(start, end, highlighted, preedit.clone());
            let candidate = self
                .renderer
                .render(&sliced, Layout::Strip, &theme, scale)?;
            if candidate.pixmap.width() <= MAX_STRIP_BITMAP_WIDTH || end <= start + 1 {
                break candidate;
            }
            // 若切片加拼音行后触及 2048px 硬上限，向远离当前滚动焦点的方向收缩一格再画。
            let focus = scroll_x.max(0) as f32 + (visible_width.max(1) as f32) * 0.5;
            let dist_left = (focus - layout.cells[start].0).abs();
            let dist_right = (layout.cells[end - 1].1 - focus).abs();
            if dist_right >= dist_left {
                end -= 1;
            } else {
                start += 1;
            }
        };

        let slice_first_x = first_candidate_x(&rendered).unwrap_or(0.0);
        let window_x = if start == 0 {
            0
        } else {
            (layout.cells[start].0 - slice_first_x).round() as i32
        };
        let covered_left = if start == 0 {
            0
        } else {
            layout.cells[start].0.floor() as i32
        };
        let covered_right = if end >= total_rows {
            content_width as i32
        } else {
            layout.cells[end - 1].1.ceil() as i32
        };
        let emoji: Vec<usize> = self
            .emoji
            .iter()
            .copied()
            .filter(|&idx| idx >= start && idx < end)
            .collect();

        Ok(self
            .finish_rendered(
                rendered,
                background,
                start,
                window_x,
                content_width,
                covered_left,
                &emoji,
                false,
            )
            .with_covered_right(covered_right))
    }

    fn ensure_measured(
        &mut self,
        theme: &Theme,
        scale: f32,
        dark: bool,
        padding: f32,
    ) -> Result<CachedLayout, AndroidError> {
        let key = (scale.to_bits(), dark, padding.to_bits());
        if let Some(cached) = &self.layout_cache
            && cached.key == key
        {
            return Ok(cached.clone());
        }
        self.content.highlighted = None;
        let mut candidates = self.content.clone();
        candidates.preedit = None;
        let measured = self
            .renderer
            .measure(&candidates, Layout::Strip, theme, scale)?;
        let n = self.content.rows.len();
        let mut cells = vec![(0.0f32, 0.0f32); n];
        for region in &measured.hits {
            if let HitTarget::Candidate(idx) = region.target
                && idx < n
            {
                cells[idx] = (region.x, region.x + region.width);
            }
        }
        let span = match (cells.first(), cells.last()) {
            (Some(first), Some(last)) => (last.1 - first.0).max(0.0),
            _ => 0.0,
        };
        let side_padding = (measured.content_width as f32 - span).max(0.0);
        let cached = CachedLayout {
            key,
            content_width: measured.content_width,
            cells,
            side_padding,
        };
        self.layout_cache = Some(cached.clone());
        Ok(cached)
    }

    fn viewport_preedit(
        &mut self,
        theme: &Theme,
        scale: f32,
        visible_width: i32,
    ) -> Option<Preedit> {
        let original = self.content.preedit.as_ref()?;
        let text = original.text();
        let font = theme.theme_size("preedit").unwrap_or(14.0) * self.text_scale;
        let room = (visible_width.clamp(1, MAX_STRIP_BITMAP_WIDTH as i32) as f32 / scale.max(0.1)
            - 24.0)
            .max(1.0);
        let boundaries: Vec<usize> = text
            .char_indices()
            .map(|(offset, _)| offset)
            .chain(std::iter::once(text.len()))
            .collect();
        let count = boundaries.len() - 1;
        if self.renderer.measure_points(&text, font) <= room {
            return Some(original.clone());
        }
        let mut left = 0;
        let mut right = count;
        while left < right {
            let middle = left + (right - left).div_ceil(2);
            let prefix = format!("{}…", &text[..boundaries[middle]]);
            if self.renderer.measure_points(&prefix, font) <= room {
                left = middle;
            } else {
                right = middle - 1;
            }
        }
        Some(Preedit::plain(
            &format!("{}…", &text[..boundaries[left]]),
            original.cursor.min(left),
        ))
    }

    fn sliced_frame(
        &self,
        start: usize,
        end: usize,
        highlighted: Option<usize>,
        preedit: Option<Preedit>,
    ) -> RenderFrame {
        let local_highlight = highlighted
            .and_then(|idx| idx.checked_sub(start))
            .filter(|&local| local < end.saturating_sub(start));
        RenderFrame {
            preedit,
            rows: self.content.rows[start..end].to_vec(),
            highlighted: local_highlight,
            footer: None,
            previous_page: false,
            next_page: false,
            sentence: None,
            status: self.content.status.clone(),
            mode: self.content.mode.clone(),
            columns: 0,
            column_ems: Vec::new(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_rendered(
        &mut self,
        rendered: Rendered,
        background: u32,
        candidate_base: usize,
        window_x: i32,
        full_width: u32,
        covered_left: i32,
        emoji: &[usize],
        empty_rows: bool,
    ) -> StripMeta {
        let offset = (rendered.content_x, rendered.content_y);
        let candidates_top = rendered.candidates_top();
        let raw_w = rendered.pixmap.width();
        let height = rendered.pixmap.height();
        let (width, pixels) = cap_pixmap_width(rendered.pixmap, MAX_STRIP_BITMAP_WIDTH);
        let content_width = if empty_rows {
            width
        } else {
            full_width.max(width)
        };
        let covered_right = if empty_rows {
            width as i32
        } else {
            raw_w.min(width) as i32
        };
        let hits = rendered
            .hits
            .iter()
            .filter_map(|region| StripHit::with_window(region, offset, candidate_base, window_x))
            .collect();
        let preedit_edges = rendered.preedit.as_ref().map_or_else(Vec::new, |hit| {
            hit.edges.iter().map(|x| x + offset.0 as f32).collect()
        });
        let preedit_top = rendered
            .preedit
            .as_ref()
            .map_or(0.0, |hit| hit.y + offset.1 as f32);
        let preedit_bottom = rendered
            .preedit
            .as_ref()
            .map_or(0.0, |hit| hit.y + hit.height + offset.1 as f32);
        self.last_pixels = Some((pixels, width, height));
        StripMeta {
            width,
            height,
            window_x,
            content_width,
            covered_left,
            covered_right,
            candidates_top,
            background,
            hits,
            preedit_edges,
            preedit_top,
            preedit_bottom,
            emoji: emoji.to_vec(),
        }
    }

    pub(crate) fn take_pixels(&mut self) -> Vec<u8> {
        self.last_pixels
            .take()
            .map_or_else(Vec::new, |(pixels, _, _)| pixels)
    }

    /// 把上次画的像素拷进 `out`；没画过或 `out` 不够大返回 `false`。
    pub fn copy_pixels(&self, out: &mut [u8]) -> bool {
        let Some((data, _, _)) = &self.last_pixels else {
            return false;
        };
        match out.get_mut(..data.len()) {
            Some(target) => {
                target.copy_from_slice(data);
                true
            }
            None => false,
        }
    }
}

impl StripMeta {
    fn with_covered_right(mut self, covered_right: i32) -> Self {
        self.covered_right = covered_right.min(self.window_x.saturating_add(self.width as i32));
        self
    }
}

fn first_candidate_x(rendered: &Rendered) -> Option<f32> {
    rendered
        .hits
        .iter()
        .find(|region| matches!(region.target, HitTarget::Candidate(0)))
        .map(|region| region.x + rendered.content_x as f32)
}

/// 根据滚动视口 `[scroll_x, scroll_x + visible_width]` 选择候选区间 `start..end`：
/// 先保证当前可见视口内的候选全部入选（滚至尾端时必然触达最后一个候选），再向两侧对称扩展预渲染区，
/// 并硬约束候选跨度严格低于 `MAX_STRIP_BITMAP_WIDTH`。
fn select_window_slice(layout: &CachedLayout, scroll_x: i32, visible_width: i32) -> (usize, usize) {
    let n = layout.cells.len();
    if n <= 1 {
        return (0, n);
    }
    let total_w = layout.content_width as f32;
    let max_span = (MAX_STRIP_BITMAP_WIDTH as f32 - layout.side_padding - 8.0).max(64.0);
    let target_span = (TARGET_WINDOW_WIDTH as f32 - layout.side_padding).clamp(64.0, max_span);
    if total_w <= TARGET_WINDOW_WIDTH as f32 {
        return (0, n);
    }

    let view_w = (visible_width.max(1) as f32).min(target_span);
    let vis_left = (scroll_x.max(0) as f32).min((total_w - view_w).max(0.0));
    let vis_right = (vis_left + view_w).min(total_w);

    let mut start = layout
        .cells
        .iter()
        .position(|&(_, right)| right > vis_left)
        .unwrap_or(n - 1);
    let mut end = start + 1;
    while end < n && layout.cells[end].0 < vis_right {
        if layout.cells[end].1 - layout.cells[start].0 > max_span {
            // 仅当左端跨界候选太宽导致可见右端装不下时，优先向右推进保住当前滚动焦点。
            if end > start + 1 && layout.cells[start].1 - vis_left < vis_right - layout.cells[end].0
            {
                start += 1;
                if layout.cells[end].1 - layout.cells[start].0 <= max_span {
                    end += 1;
                }
            }
            break;
        }
        end += 1;
    }

    // 在剩余的 target_span 预算内向左右两侧对称扩展 overscan 预渲染候选。
    loop {
        let can_left =
            start > 0 && (layout.cells[end - 1].1 - layout.cells[start - 1].0) <= target_span;
        let can_right = end < n && (layout.cells[end].1 - layout.cells[start].0) <= target_span;
        match (can_left, can_right) {
            (true, true) => {
                let left_room = vis_left - layout.cells[start].0;
                let right_room = layout.cells[end - 1].1 - vis_right;
                if left_room <= right_room {
                    start -= 1;
                } else {
                    end += 1;
                }
            }
            (true, false) => start -= 1,
            (false, true) => end += 1,
            (false, false) => break,
        }
    }
    (start, end)
}

/// 兜底硬裁剪：当单个超长候选或超长拼音行自身宽度超过 `max_width` 时，按行裁剪至 `max_width`，
/// 物理杜绝任何 `>= 2048px` 的纹理上传崩溃。
fn cap_pixmap_width(pixmap: Pixmap, max_width: u32) -> (u32, Vec<u8>) {
    let width = pixmap.width();
    let height = pixmap.height();
    if width <= max_width {
        return (width, pixmap.take());
    }
    let capped = max_width;
    let src_stride = width as usize * 4;
    let dst_stride = capped as usize * 4;
    let src = pixmap.data();
    let mut out = Vec::with_capacity(dst_stride * height as usize);
    for row in 0..height as usize {
        let row_start = row * src_stride;
        out.extend_from_slice(&src[row_start..row_start + dst_stride]);
    }
    (capped, out)
}
