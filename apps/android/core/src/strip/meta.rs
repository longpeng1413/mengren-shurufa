//! 画完一帧候选条交给壳的说明（JSON 过 JNI）；像素另经 `copyStrip` 拷进壳的缓冲区。

use serde::Serialize;

use super::StripHit;

#[derive(Debug, Serialize)]
pub struct StripMeta {
    /// 当前裁剪窗口输出位图的像素宽高；像素是预乘 RGBA，恒满足 `width < 2048`。
    pub width: u32,

    pub height: u32,

    /// 当前裁剪位图候选区在全局横向内容坐标系中的起始横坐标（像素）。
    pub window_x: i32,

    /// 全部候选完整排版后的总逻辑像素宽度（横向滚动总跨度）。
    pub content_width: u32,

    /// 当前窗口位图在全局内容坐标系中已完整覆盖的候选区间 `[covered_left, covered_right]`。
    pub covered_left: i32,

    pub covered_right: i32,

    /// 这一行以上是拼音行，壳钉在视口上；以下的候选随横向滚动。
    pub candidates_top: u32,

    /// 主题的底色（ARGB），位图没铺满的地方壳用它填。
    pub background: u32,

    /// 可点区域（横坐标已对齐至全局内容坐标系），译文在前（先命中）。
    pub hits: Vec<StripHit>,

    /// 拼音行上各字之间那道缝的 x（视口像素），第 `i` 个是第 `i` 个字之前；没有拼音行时为空。
    pub preedit_edges: Vec<f32>,

    /// 拼音行的上下沿（位图像素），点在这一条里才算点拼音行。
    pub preedit_top: f32,

    pub preedit_bottom: f32,

    /// 当前窗口内候选词含有 emoji 的全局下标：壳在词的位置上用原生 Canvas 补画彩色 emoji。
    pub emoji: Vec<usize>,
}
