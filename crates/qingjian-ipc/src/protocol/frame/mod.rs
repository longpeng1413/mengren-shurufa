//! 一次要绘制的组句状态：preedit 行加候选页。

pub mod preedit;

pub use preedit::{PreeditKind, PreeditSegment};

use serde::{Deserialize, Serialize};

use crate::{Appearance, CandidateList, LayoutMode, PreeditMode};

/// Server 告诉 DLL「现在屏幕上该是什么样」：组句的拼音行、候选页、高亮与页码。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    pub preedit: Vec<PreeditSegment>,

    #[serde(default)]
    pub preedit_mode: PreeditMode,

    pub cursor: usize,

    #[serde(default)]
    pub window_preedit: Option<Box<(Vec<PreeditSegment>, usize)>>,

    pub candidates: CandidateList,

    pub highlight: usize,

    pub page: usize,

    pub page_count: usize,

    pub layout: LayoutMode,

    #[serde(default)]
    pub columns: usize,

    #[serde(default)]
    pub column_ems: Vec<f32>,

    #[serde(rename = "theme")]
    pub appearance: Appearance,

    #[serde(default)]
    pub aux_code_show: bool,

    #[serde(default)]
    pub translation_pos: bool,

    pub sentence: Option<String>,

    #[serde(default)]
    pub notice: Option<String>,

    #[serde(default)]
    pub symbol_panel: bool,

    #[serde(default)]
    pub panel_text_box: bool,
}

impl Frame {
    /// 没有在组句：DLL 据此收起候选窗口。
    pub fn is_empty(&self) -> bool {
        self.preedit.is_empty() && self.candidates.items.is_empty() && !self.symbol_panel
    }
}
