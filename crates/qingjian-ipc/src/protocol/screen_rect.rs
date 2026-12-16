//! 屏幕坐标系像素矩形。

use serde::{Deserialize, Serialize};

/// 屏幕坐标系里的一个矩形（像素）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRect {
    /// 左边界。
    pub left: i32,

    /// 上边界。
    pub top: i32,

    /// 右边界。
    pub right: i32,

    /// 下边界。
    pub bottom: i32,
}
