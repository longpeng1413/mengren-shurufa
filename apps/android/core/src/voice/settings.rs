use std::path::PathBuf;

use qingjian_core::{NoTranscriber, Transcriber, VoiceCalibrationConfig};
use qingjian_voice::{
    GeminiConfig, GeminiTranscriber, GeminiTranscriptionMode, VolcengineConfig,
    VolcengineTranscriber,
};
use qingjian_voice_offline::{OfflineConfig, OfflineModelKind, OfflineTranscriber, SpeechModel};
use serde::Deserialize;

use super::computer::ComputerTranscriber;

#[derive(Deserialize)]
pub struct VoiceSettings {
    pub provider: String,

    #[serde(default)]
    pub api_key: String,

    #[serde(default)]
    pub resource_id: String,

    #[serde(default)]
    pub model_root: String,

    #[serde(default)]
    pub library_dir: String,

    #[serde(default)]
    pub offline_model: String,

    #[serde(default)]
    pub gemini_api_key: String,

    #[serde(default)]
    pub gemini_model: String,

    #[serde(default)]
    pub gemini_base_url: String,

    #[serde(default)]
    pub gemini_mode: String,

    #[serde(default)]
    pub proxy: String,

    #[serde(default = "default_true")]
    pub calibration_enabled: bool,

    #[serde(default = "default_true")]
    pub use_user_words: bool,

    #[serde(default = "default_true")]
    pub auto_learn: bool,

    #[serde(default)]
    pub smooth_colloquial: bool,
}

fn default_true() -> bool {
    true
}

impl VoiceSettings {
    pub fn volcengine(&self) -> Option<VolcengineConfig> {
        if self.provider != PROVIDER_VOLCENGINE {
            return None;
        }
        let resource = if self.resource_id.trim().is_empty() {
            VolcengineConfig::HOURLY
        } else {
            self.resource_id.as_str()
        };
        Some(VolcengineConfig::new(self.api_key.as_str(), resource))
    }

    pub fn offline(&self) -> Option<OfflineConfig> {
        if self.provider != PROVIDER_OFFLINE || self.model_root.trim().is_empty() {
            return None;
        }
        let library =
            Some(PathBuf::from(&self.library_dir)).filter(|_| !self.library_dir.is_empty());
        let kind = OfflineModelKind::from_id(&self.offline_model);
        Some(OfflineConfig::new(
            SpeechModel::with_kind(&self.model_root, kind),
            library,
        ))
    }

    pub fn gemini(&self) -> Option<GeminiConfig> {
        if self.provider != PROVIDER_GOOGLE || self.gemini_api_key.trim().is_empty() {
            return None;
        }
        let mut config = GeminiConfig::new(self.gemini_api_key.as_str());
        if !self.gemini_model.trim().is_empty() {
            config = config.with_model(self.gemini_model.as_str());
        }
        if !self.gemini_base_url.trim().is_empty() {
            config = config.with_base_url(self.gemini_base_url.as_str());
        }
        if !self.proxy.trim().is_empty() {
            config = config.with_proxy(self.proxy.as_str());
        }
        let mode = if self.gemini_mode.trim().eq_ignore_ascii_case("smart") {
            GeminiTranscriptionMode::Smart
        } else {
            GeminiTranscriptionMode::Verbatim
        };
        Some(config.with_mode(mode))
    }

    pub fn is_computer(&self) -> bool {
        self.provider == PROVIDER_COMPUTER
    }

    pub fn calibration_config(&self) -> VoiceCalibrationConfig {
        VoiceCalibrationConfig {
            enabled: self.calibration_enabled,
            use_user_words: self.use_user_words,
            auto_learn: self.auto_learn,
            smooth_colloquial: self.smooth_colloquial,
        }
    }

    pub fn transcriber(&self) -> Box<dyn Transcriber> {
        if let Some(config) = self.offline() {
            return Box::new(OfflineTranscriber::new(config));
        }
        if let Some(config) = self.volcengine() {
            return Box::new(VolcengineTranscriber::new(config));
        }
        if let Some(config) = self.gemini() {
            return Box::new(GeminiTranscriber::new(config));
        }
        if self.is_computer() {
            return Box::new(ComputerTranscriber::new());
        }
        Box::new(NoTranscriber)
    }
}

pub(crate) const PROVIDER_VOLCENGINE: &str = "volcengine";
pub(crate) const PROVIDER_OFFLINE: &str = "offline";
pub(crate) const PROVIDER_GOOGLE: &str = "google";
pub(crate) const PROVIDER_COMPUTER: &str = "computer";

#[cfg(test)]
mod tests {
    use super::VoiceSettings;

    fn parse(json: &str) -> VoiceSettings {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn offline_needs_model_root_and_downloaded_model() {
        let offline = parse(
            r#"{"provider":"offline","model_root":"/nonexistent/voice-model","library_dir":""}"#,
        );
        let config = offline.offline().expect("offline selected");
        assert!(config.library_dir.is_none());
        assert!(offline.volcengine().is_none());
        assert!(!offline.transcriber().available(), "model not downloaded");
        assert!(parse(r#"{"provider":"offline"}"#).offline().is_none());
        let cloud = parse(r#"{"provider":"volcengine","api_key":"k"}"#);
        assert!(cloud.offline().is_none());
        assert!(cloud.volcengine().is_some());
    }

    #[test]
    fn offline_transcriber_creation_does_not_trigger_warmup() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mengren-voice-no-warmup-{}-{nanos}",
            std::process::id()
        ));
        let model_dir = root.join(qingjian_voice_offline::OfflineModelKind::Qwen3Asr0_6B.folder());
        let tokenizer_dir = model_dir.join("tokenizer");
        std::fs::create_dir_all(&tokenizer_dir).unwrap();
        std::fs::write(model_dir.join(".verified"), b"ok").unwrap();
        std::fs::write(model_dir.join("conv_frontend.onnx"), b"1").unwrap();
        std::fs::write(model_dir.join("encoder.int8.onnx"), b"1").unwrap();
        std::fs::write(model_dir.join("decoder.int8.onnx"), b"1").unwrap();
        std::fs::write(tokenizer_dir.join("vocab.json"), b"{}").unwrap();

        let json = serde_json::json!({
            "provider": "offline",
            "model_root": root.to_string_lossy(),
            "library_dir": "",
            "offline_model": "qwen3-asr-0.6b"
        })
        .to_string();
        let settings = parse(&json);
        let config = settings.offline().expect("offline selected");
        assert!(config.model.installed());

        let _transcriber = settings.transcriber();
        std::thread::sleep(std::time::Duration::from_millis(20));

        assert!(!qingjian_voice_offline::model_loaded());
        assert!(!qingjian_voice_offline::trim_shared_async(
            qingjian_voice_offline::TrimUrgency::Aggressive
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn android_voice_settings_parses_google_and_computer_without_key_bleed() {
        let google = parse(
            r#"{
                "provider": "google",
                "api_key": "volc-secret",
                "gemini_api_key": "gem-secret",
                "gemini_model": "gemini-4-hydrogen",
                "gemini_base_url": "https://example.invalid/",
                "gemini_mode": "smart",
                "proxy": "http://127.0.0.1:7897",
                "model_root": "/nonexistent/voice-model"
            }"#,
        );
        assert!(google.volcengine().is_none());
        assert!(google.offline().is_none());
        assert!(!google.is_computer());
        let gcfg = google.gemini().expect("google config");
        assert_eq!(gcfg.api_key, "gem-secret");
        assert_eq!(gcfg.effective_model(), "gemini-4-hydrogen");
        assert_eq!(gcfg.effective_base_url(), "https://example.invalid");
        assert_eq!(gcfg.proxy, "http://127.0.0.1:7897");
        assert_eq!(gcfg.mode, qingjian_voice::GeminiTranscriptionMode::Smart);
        assert!(google.transcriber().available());
        assert!(!qingjian_voice_offline::model_loaded());

        let google_missing_key = parse(r#"{"provider":"google","api_key":"volc-secret"}"#);
        assert!(google_missing_key.gemini().is_none());
        assert!(!google_missing_key.transcriber().available());

        let computer = parse(
            r#"{
                "provider": "computer",
                "api_key": "volc-secret",
                "gemini_api_key": "gem-secret",
                "model_root": "/nonexistent/voice-model"
            }"#,
        );
        assert!(computer.is_computer());
        assert!(computer.volcengine().is_none());
        assert!(computer.gemini().is_none());
        assert!(computer.offline().is_none());
        assert!(!computer.transcriber().available());
        assert!(!qingjian_voice_offline::model_loaded());

        let volc = parse(
            r#"{
                "provider": "volcengine",
                "api_key": "volc-secret",
                "gemini_api_key": "gem-secret"
            }"#,
        );
        assert!(volc.gemini().is_none());
        assert!(volc.offline().is_none());
        assert!(!volc.is_computer());
        let vcfg = volc.volcengine().expect("volc config");
        assert_eq!(vcfg.api_key, "volc-secret");
    }
}
