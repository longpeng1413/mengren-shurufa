//! 场景图：一棵 Taffy 布局树，每个节点带一个 [`Visual`]。建树 → 布局（文字按实际整形量宽）→ 按树序画。
//!
//! 节点的位置全由布局给出：流内节点按 flex / grid 排，高亮条、光标这类叠在别的节点上的用绝对定位。
//! 单位是像素（点数由使用方在建树时乘好倍数），布局不取整，保证与直接算坐标的结果一致。

mod animated;
mod baseline;
mod box_paint;
mod cache_key;
mod draw;
mod effect;
mod extent;
mod fill;
mod icon;
mod keyed;
mod layer_place;
mod locate;
mod located;
mod node;
mod paint;
pub(crate) mod shadow_cache;
mod split;
mod visual;

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use taffy::prelude::TaffyMaxContent;
use taffy::{
    AlignItems, AvailableSpace, GridPlacement, Line, NodeId, Position, Size, Style, TaffyTree,
};

use crate::error::RenderError;
use crate::text::{TextPainter, TextSize};
use cache_key::CacheKey;
use draw::EffectMask;
use tiny_skia::Pixmap;

pub use box_paint::BoxPaint;
pub use effect::{Effect, EffectKind};
pub use fill::Fill;
pub use icon::Icon;
pub use keyed::Keyed;
pub use layer_place::LayerPlace;
pub use located::Located;
pub use node::SceneNode;
pub use split::SplitMark;
pub use visual::Visual;

pub struct Scene {
    /// 布局树，节点上下文是它画什么。
    tree: TaffyTree<SceneNode>,

    /// 算过的效果遮罩：动画帧重画时没动的节点直接复用（离屏图层里画的子树也用同一份，键里有画布大小）。
    effect_cache: RefCell<HashMap<CacheKey, Option<Arc<EffectMask>>>>,

    /// 画好的图片填充框（九宫格窗口背景这类，每像素都要采样）：动画帧里没动就贴回去。
    visual_cache: RefCell<HashMap<CacheKey, CachedVisual>>,

    /// 分段模式：只画画序编号落在这个范围里的节点（见 `split.rs`）；`None` 为正常画。
    split: RefCell<Option<std::ops::Range<usize>>>,

    /// 分段模式下下一个节点的编号。
    order: std::cell::Cell<usize>,

    /// 分段模式下跳过的动画节点。
    marks: RefCell<Vec<SplitMark>>,

    /// 表格的各行（不含横跨整行的格子），布局时按基线对齐。
    table_rows: Vec<Vec<NodeId>>,

    carets: Vec<NodeId>,
    translations: HashMap<NodeId, (f32, f32)>,

    /// 这一帧在根上挂了浮层（悬停说明、弹层）：纯滚动平移会漏掉它们，要整棵重建。
    has_overlays: bool,
}

/// 缓存的一块画面：左上角在画布里的整数位置与位图。
struct CachedVisual {
    left: i32,

    top: i32,

    pixmap: Pixmap,
}

impl Default for Scene {
    fn default() -> Self {
        Self::new()
    }
}

impl Scene {
    pub fn new() -> Self {
        let mut tree = TaffyTree::new();
        tree.disable_rounding();
        Self {
            tree,
            effect_cache: RefCell::new(HashMap::new()),
            visual_cache: RefCell::new(HashMap::new()),
            split: RefCell::new(None),
            order: std::cell::Cell::new(0),
            marks: RefCell::new(Vec::new()),
            table_rows: Vec::new(),
            carets: Vec::new(),
            translations: HashMap::new(),
            has_overlays: false,
        }
    }

    /// 记下这一帧挂了浮层。
    pub fn mark_overlays(&mut self) {
        self.has_overlays = true;
    }

    pub fn has_overlays(&self) -> bool {
        self.has_overlays
    }

    /// 加一个节点，`children` 按画的先后排。
    ///
    /// 节点一律是定位容器：绝对定位的子节点按直接父节点摆，控件与主题都按这条写。taffy 0.15 起缺省是
    /// CSS 的 `static`（绝对定位的子节点越过它去找更远的祖先），所以没写定位的节点在这里改成 `relative`。
    pub fn node(
        &mut self,
        style: Style,
        visual: Visual,
        children: &[NodeId],
    ) -> Result<NodeId, RenderError> {
        let style = if style.position == Position::Static {
            Style {
                position: Position::Relative,
                ..style
            }
        } else {
            style
        };
        let node = self.tree.new_with_children(style, children)?;
        self.tree.set_node_context(
            node,
            Some(SceneNode {
                visual,
                opacity: 1.0,
                effects: Vec::new(),
                transition: None,
                fade: false,
                enter: None,
                anchor: false,
                placed: None,
                animation: None,
                pose: None,
                clip: None,
            }),
        )?;
        Ok(node)
    }

    /// `node` 就是 `ancestor` 或在它的子树里。
    pub fn within(&self, node: NodeId, ancestor: NodeId) -> bool {
        std::iter::successors(Some(node), |&current| self.tree.parent(current))
            .any(|current| current == ancestor)
    }

    /// 给已建好的 `parent` 末尾再加一个子节点（画在原有子节点上面）。
    pub fn append(&mut self, parent: NodeId, child: NodeId) -> Result<(), RenderError> {
        self.tree.add_child(parent, child)?;
        Ok(())
    }

    /// 更新保留帧的滚动位置，不修改布局约束。
    pub(crate) fn translate(&mut self, node: NodeId, (x, y): (f32, f32)) {
        let offset = self.translations.entry(node).or_default();
        offset.0 += x;
        offset.1 += y;
        // 旧坐标键下的遮罩和图层不能随滚动无限积累。
        self.effect_cache.get_mut().clear();
        self.visual_cache.get_mut().clear();
    }

    fn box_layout(&self, node: NodeId) -> Result<taffy::Layout, RenderError> {
        let mut layout = *self.tree.layout(node)?;
        if let Some(&(x, y)) = self.translations.get(&node) {
            layout.location.x += x;
            layout.location.y += y;
        }
        Ok(layout)
    }

    pub(crate) fn repaint_color(&mut self, node: NodeId, color: crate::color::Color) {
        if let Some(context) = self.tree.get_node_context_mut(node) {
            context.visual = context.visual.recolored(color);
        }
        self.invalidate_paint(node);
    }

    pub(crate) fn register_caret(&mut self, node: NodeId, visible: bool) {
        self.carets.push(node);
        self.set_opacity(node, if visible { 1.0 } else { 0.0 });
    }

    pub(crate) fn show_carets(&mut self, visible: bool) -> bool {
        if self.carets.is_empty() {
            return false;
        }
        for &node in &self.carets {
            if let Some(context) = self.tree.get_node_context_mut(node) {
                context.opacity = if visible { 1.0 } else { 0.0 };
            }
        }
        for &node in &self.carets {
            self.invalidate_paint(node);
        }
        true
    }

    fn invalidate_paint(&self, node: NodeId) {
        let mut current = Some(node);
        while let Some(node) = current {
            self.visual_cache
                .borrow_mut()
                .retain(|key, _| key.node() != node);
            self.effect_cache
                .borrow_mut()
                .retain(|key, _| key.node() != node);
            current = self.tree.parent(node);
        }
    }

    /// 节点连同子节点的不透明度。
    pub fn set_opacity(&mut self, node: NodeId, opacity: f32) {
        if let Some(context) = self.tree.get_node_context_mut(node) {
            context.opacity = opacity.clamp(0.0, 1.0);
        }
    }

    /// 子节点只画在这个节点的盒子里（滚动区、圆角卡片），`radius` 是圆角（像素）。命中测试同样只认盒子里面。
    pub fn set_clip(&mut self, node: NodeId, radius: f32) {
        if let Some(context) = self.tree.get_node_context_mut(node) {
            context.clip = Some(radius.max(0.0));
        }
    }

    /// 节点的投影、内阴影。
    pub fn set_effects(&mut self, node: NodeId, effects: Vec<Effect>) {
        if let Some(context) = self.tree.get_node_context_mut(node) {
            context.effects = effects;
        }
    }

    /// 改一个节点的布局样式（布局之后按量出的位置挪内容，再布局一次）。
    pub fn restyle(
        &mut self,
        node: NodeId,
        edit: impl FnOnce(&mut Style),
    ) -> Result<(), RenderError> {
        let mut style = self.tree.style(node)?.clone();
        edit(&mut style);
        self.tree.set_style(node, style)?;
        Ok(())
    }

    /// 把表格里的格子放到指定的行、列；`stretch` 时撑满所占的格子（横跨整行的高亮条）。
    pub fn place(
        &mut self,
        node: NodeId,
        row: Line<GridPlacement>,
        column: Line<GridPlacement>,
        stretch: bool,
    ) -> Result<(), RenderError> {
        let mut style = self.tree.style(node)?.clone();
        style.grid_row = row;
        style.grid_column = column;
        if stretch {
            style.justify_self = Some(AlignItems::STRETCH);
            style.align_self = Some(AlignItems::STRETCH);
        }
        self.tree.set_style(node, style)?;
        Ok(())
    }

    /// 以 `root` 为根按内容撑开算布局，返回根节点的宽高。表格行里的格子基线没对齐时补上边距再算一遍。
    pub fn layout(
        &mut self,
        root: NodeId,
        text: &mut TextPainter,
    ) -> Result<(f32, f32), RenderError> {
        // 布局会对同一个叶子按不同约束量好几次；单行文字的尺寸与约束无关，量一次记下来
        let mut measured: HashMap<NodeId, TextSize> = HashMap::new();
        self.compute(root, text, &mut measured)?;
        if self.align_baselines(&measured)? {
            self.compute(root, text, &mut measured)?;
        }
        let size = self.tree.layout(root)?.size;
        Ok((size.width, size.height))
    }

    fn compute(
        &mut self,
        root: NodeId,
        text: &mut TextPainter,
        measured: &mut HashMap<NodeId, TextSize>,
    ) -> Result<(), RenderError> {
        self.tree.compute_layout_with_measure(
            root,
            Size::MAX_CONTENT,
            |inputs, node, visual, style| {
                taffy::compute_leaf_layout(
                    inputs,
                    style,
                    |_, _| 0.0,
                    |known, available: Size<AvailableSpace>| {
                        let (content, style, spans) = match visual.map(|node| &node.visual) {
                            Some(Visual::Text { text, style }) => (text, style, &[][..]),
                            Some(Visual::RichText { text, style, spans }) => {
                                (text, style, spans.as_slice())
                            }
                            _ => {
                                return Size {
                                    width: known.width.unwrap_or(0.0),
                                    height: known.height.unwrap_or(0.0),
                                };
                            }
                        };
                        let size = if style.wrap {
                            // 段落：最窄按一个字宽，最宽一行到底，给了宽度就按它折。
                            let width = known.width.or(match available.width {
                                AvailableSpace::Definite(width) => Some(width),
                                AvailableSpace::MinContent => Some(style.size),
                                AvailableSpace::MaxContent => None,
                            });
                            let size = text.measure_colored(content, style, width, spans);
                            measured.insert(node, size);
                            size
                        } else {
                            *measured.entry(node).or_insert_with(|| {
                                text.measure_colored(content, style, None, spans)
                            })
                        };
                        Size {
                            width: known.width.unwrap_or(size.width),
                            height: known.height.unwrap_or(size.height),
                        }
                    },
                )
            },
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
