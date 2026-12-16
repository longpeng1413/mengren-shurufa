//! 任务栏图标右键菜单命令与勾选状态。

use serde::{Deserialize, Serialize};

/// 任务栏「中 / 英」图标右键菜单里要交给 Server 办的项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndicatorCommand {
    TogglePunctuation,

    ToggleStatusBar,

    OpenSettings,

    OpenLegacySettings,

    OpenDownload,

    OpenSymbolPanel,
}

/// 右键菜单打勾用的开关状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IndicatorState {
    pub full_width_punctuation: bool,

    pub english_full_width_punctuation: bool,

    pub status_bar: bool,

    pub update_available: bool,

    pub symbol_panel: bool,
}
