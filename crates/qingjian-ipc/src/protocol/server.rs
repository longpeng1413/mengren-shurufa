//! Server 发给 DLL 的消息与按键行为设置。

use serde::{Deserialize, Serialize};

use super::frame::Frame;
use super::indicator::IndicatorState;
use super::key::KeyOutcome;
use super::session::SessionId;
use crate::config::{KeyCombo, SwitchKeys, ThirdInputMethod};

/// Server 下发给 DLL 的「按键行为」设置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputSettings {
    #[serde(default)]
    pub toggle_punctuation: Option<KeyCombo>,

    pub switch_mode: SwitchKeys,

    pub english_mode: bool,

    #[serde(default)]
    pub double_shift_input: ThirdInputMethod,

    #[serde(default)]
    pub shift_letter_compose: bool,

    #[serde(default)]
    pub restore_mode: bool,

    #[serde(default)]
    pub toggle_traditional: Option<KeyCombo>,

    #[serde(default = "english_candidates_default")]
    pub english_candidates: bool,

    #[serde(default)]
    pub predict: Option<KeyCombo>,

    #[serde(default)]
    pub voice: Option<VoiceInputSettings>,
}

/// 下发给 DLL 的语音触发设置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceInputSettings {
    pub combo: Option<KeyCombo>,

    pub hold_ms: u32,
}

fn english_candidates_default() -> bool {
    true
}

impl Default for InputSettings {
    fn default() -> Self {
        Self {
            toggle_punctuation: None,
            switch_mode: SwitchKeys::default(),
            english_mode: true,
            double_shift_input: ThirdInputMethod::Off,
            shift_letter_compose: false,
            restore_mode: false,
            toggle_traditional: None,
            english_candidates: true,
            predict: None,
            voice: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::InputSettings;
    use crate::config::KeyCombo;

    #[test]
    fn old_server_settings_disable_the_new_preserved_shortcut() {
        let input = InputSettings {
            predict: Some(KeyCombo::PREDICT_DEFAULT),
            ..InputSettings::default()
        };
        let mut wire = serde_json::to_value(input).unwrap();
        assert_eq!(
            serde_json::from_value::<InputSettings>(wire.clone()).unwrap(),
            input
        );
        wire.as_object_mut().unwrap().remove("predict");
        let old = serde_json::from_value::<InputSettings>(wire).unwrap();
        assert_eq!(old.predict, None);
        assert_eq!(old.switch_mode, input.switch_mode);
        assert_eq!(old.english_mode, input.english_mode);
    }

    #[test]
    fn old_server_does_not_register_new_hotkey_and_new_field_roundtrips() {
        let old: InputSettings =
            serde_json::from_str(r#"{"switch_mode":"shift","english_mode":true}"#).unwrap();
        assert!(old.toggle_traditional.is_none());
        assert!(old.english_candidates);
        let new = InputSettings {
            toggle_traditional: Some(KeyCombo::TRADITIONAL_DEFAULT),
            english_candidates: false,
            ..old
        };
        assert_eq!(
            serde_json::from_str::<InputSettings>(&serde_json::to_string(&new).unwrap()).unwrap(),
            new
        );
    }
}

/// Server 发给 DLL 的消息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ServerMessage {
    SessionOpened {
        session: SessionId,

        input: InputSettings,
    },

    KeyResult {
        session: SessionId,

        outcome: KeyOutcome,

        commit: Option<String>,

        frame: Frame,

        #[serde(default)]
        english: Option<bool>,
    },

    Committed {
        session: SessionId,

        text: Option<String>,
    },

    Update {
        session: SessionId,

        frame: Frame,

        #[serde(default)]
        commit: Option<String>,
    },

    ModeSync {
        #[serde(default)]
        commit: Option<String>,

        session: SessionId,

        english: Option<bool>,

        #[serde(default)]
        vietnamese: Option<bool>,

        #[serde(default)]
        input: InputSettings,

        #[serde(default)]
        indicator: IndicatorState,

        #[serde(default)]
        read_selection: Option<u64>,

        #[serde(default)]
        review_selection: bool,

        #[serde(default)]
        start_review: bool,
    },

    RequestSelection {
        session: SessionId,

        request: u64,
    },
}
