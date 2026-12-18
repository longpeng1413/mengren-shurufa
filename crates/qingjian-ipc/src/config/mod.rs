//! 协议与按键边界共用的轻量配置数据类型。

mod appearance;
mod hotkey_key;
mod key_combo;
mod layout_mode;
mod modifiers;
mod preedit_mode;
mod switch_key;
mod third_input_method;

pub use appearance::Appearance;
pub use hotkey_key::HotkeyKey;
pub use key_combo::KeyCombo;
pub use layout_mode::LayoutMode;
pub use modifiers::Modifiers;
pub use preedit_mode::PreeditMode;
pub use switch_key::{SwitchKey, SwitchKeys};
pub use third_input_method::ThirdInputMethod;
