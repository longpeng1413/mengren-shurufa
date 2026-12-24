//! 按 `[voice]` 配置装配识别方：本机离线优先，豆包云端备用，没配 / 没密钥就是 `NoTranscriber`。
//! 与安卓 `apps/android/core/src/voice/settings.rs` 同一套选择逻辑，只是配置来自 TOML 而不是 JNI JSON。

use std::path::{Path, PathBuf};

use qingjian_core::{NoTranscriber, Transcriber};
use qingjian_platform::VoiceConfig;
use qingjian_platform::windows_text::tr;
use qingjian_voice::{
    GeminiConfig, GeminiTranscriber, GeminiTranscriptionMode, VolcengineConfig,
    VolcengineTranscriber,
};
use qingjian_voice_offline::{
    OfflineConfig, OfflineError, OfflineModelKind, OfflineTranscriber, SpeechModel,
};

fn parse_gemini_mode(mode: &str) -> GeminiTranscriptionMode {
    if mode.trim().eq_ignore_ascii_case("smart") {
        GeminiTranscriptionMode::Smart
    } else {
        GeminiTranscriptionMode::Verbatim
    }
}

pub fn build(
    config: &VoiceConfig,
    proxy: &str,
    user_dir: Option<&Path>,
    exe_dir: Option<&Path>,
) -> Box<dyn Transcriber> {
    if config.is_offline() {
        let offline = offline_config(config, user_dir, exe_dir);
        tracing::info!(
            root = %offline.model.root().display(),
            model = offline.model.kind().id(),
            "语音识别：本机离线"
        );
        if offline.model.installed() {
            qingjian_voice_offline::warmup_offline(offline.clone());
        }
        return Box::new(OfflineTranscriber::new(offline));
    }
    if config.is_volcengine() {
        if let Some(key) = config.resolve_api_key() {
            tracing::info!(resource = %config.resource_id, "语音识别：豆包云端");
            return Box::new(VolcengineTranscriber::new(VolcengineConfig::new(
                key,
                &config.resource_id,
            )));
        }
        tracing::warn!("语音识别选了豆包但没填 API Key，入口不可用");
    }
    if config.is_google() {
        if let Some(key) = config.resolve_gemini_api_key() {
            let gemini = GeminiConfig::new(key)
                .with_model(&config.gemini_model)
                .with_base_url(&config.gemini_base_url)
                .with_proxy(proxy)
                .with_mode(parse_gemini_mode(&config.gemini_mode));
            tracing::info!(model = %gemini.effective_model(), "语音识别：Google Gemini");
            return Box::new(GeminiTranscriber::new(gemini));
        }
        tracing::warn!("语音识别选了 Google Gemini 但没填 API Key，入口不可用");
    }
    Box::new(NoTranscriber)
}

pub fn unavailable_reason(
    config: &VoiceConfig,
    user_dir: Option<&Path>,
    exe_dir: Option<&Path>,
) -> String {
    if config.is_offline() {
        match offline_config(config, user_dir, exe_dir).problem() {
            Some(OfflineError::ModelMissing) => return tr("voice_model").to_owned(),
            Some(error @ OfflineError::Library(_)) => {
                tracing::warn!(%error, "offline speech engine unavailable");
                return tr("voice_engine").to_owned();
            }
            Some(error) => {
                tracing::warn!(%error, "offline speech unavailable");
                return error.describe();
            }
            None => {}
        }
    }
    if config.is_volcengine() && config.resolve_api_key().is_none() {
        return tr("voice_key").to_owned();
    }
    if config.is_google() && config.resolve_gemini_api_key().is_none() {
        return tr("voice_key").to_owned();
    }
    tr("off").to_owned()
}

pub fn offline_config_for_remote(
    config: &VoiceConfig,
    user_dir: Option<&Path>,
    exe_dir: Option<&Path>,
) -> OfflineConfig {
    let primary = offline_config(config, user_dir, exe_dir);
    if primary.model.installed() {
        return primary;
    }
    let root = model_root(config, user_dir);
    for kind in [OfflineModelKind::Qwen3Asr0_6B, OfflineModelKind::SenseVoice] {
        if kind == primary.model.kind() {
            continue;
        }
        let candidate = SpeechModel::with_kind(&root, kind);
        if candidate.installed() {
            return OfflineConfig::new(candidate, exe_dir.map(Path::to_path_buf));
        }
    }
    primary
}

fn offline_config(
    config: &VoiceConfig,
    user_dir: Option<&Path>,
    exe_dir: Option<&Path>,
) -> OfflineConfig {
    let kind = OfflineModelKind::from_id(&config.offline_model);
    OfflineConfig::new(
        SpeechModel::with_kind(model_root(config, user_dir), kind),
        exe_dir.map(Path::to_path_buf),
    )
}

/// 模型根目录：配置没写就用 `<用户目录>/voice-model`（与安卓 filesDir/voice-model 对齐）；
/// 没有用户目录（测试）退回当前目录下的相对路径。
fn model_root(config: &VoiceConfig, user_dir: Option<&Path>) -> PathBuf {
    if !config.model_root.trim().is_empty() {
        return PathBuf::from(config.model_root.trim());
    }
    user_dir
        .map(|dir| dir.join("voice-model"))
        .unwrap_or_else(|| PathBuf::from("voice-model"))
}

#[cfg(test)]
mod tests {
    use super::{build, model_root, unavailable_reason};
    use qingjian_platform::VoiceConfig;
    use std::path::Path;

    #[test]
    fn providers_pick_a_transcriber_and_availability() {
        let none = VoiceConfig::default();
        assert!(!build(&none, "", None, None).available());

        let volc_no_key = VoiceConfig {
            provider: qingjian_platform::PROVIDER_VOLCENGINE.to_owned(),
            api_key: None,
            api_key_env: "MENGREN_TEST_VOICE_KEY_UNSET".to_owned(),
            ..VoiceConfig::default()
        };
        assert!(!build(&volc_no_key, "", None, None).available());
        assert_eq!(
            unavailable_reason(&volc_no_key, None, None),
            qingjian_platform::windows_text::tr("voice_key")
        );
        let google_no_key = VoiceConfig {
            provider: qingjian_platform::PROVIDER_GOOGLE.to_owned(),
            gemini_api_key: None,
            gemini_api_key_env: "MENGREN_TEST_GEMINI_KEY_UNSET".to_owned(),
            ..VoiceConfig::default()
        };
        assert!(!build(&google_no_key, "", None, None).available());
        assert_eq!(
            unavailable_reason(&google_no_key, None, None),
            qingjian_platform::windows_text::tr("voice_key")
        );
        let google_with_key = VoiceConfig {
            provider: qingjian_platform::PROVIDER_GOOGLE.to_owned(),
            gemini_api_key: Some("AIza-test-key".to_owned()),
            gemini_mode: "smart".to_owned(),
            ..VoiceConfig::default()
        };
        assert!(build(&google_with_key, "http://127.0.0.1:7897", None, None).available());
        assert_eq!(
            unavailable_reason(&none, None, None),
            qingjian_platform::windows_text::tr("off")
        );
        let offline = VoiceConfig {
            provider: qingjian_platform::PROVIDER_OFFLINE.to_owned(),
            model_root: std::env::temp_dir()
                .join("mengren-test-missing-voice-model")
                .display()
                .to_string(),
            ..VoiceConfig::default()
        };
        assert_eq!(
            unavailable_reason(&offline, None, None),
            qingjian_platform::windows_text::tr("voice_model")
        );
    }

    #[test]
    fn model_root_defaults_to_user_dir() {
        let config = VoiceConfig::default();
        assert_eq!(
            model_root(&config, Some(Path::new("/data/Qingjian"))),
            Path::new("/data/Qingjian/voice-model")
        );
        let custom = VoiceConfig {
            model_root: "D:/models/asr".to_owned(),
            ..VoiceConfig::default()
        };
        assert_eq!(model_root(&custom, None), Path::new("D:/models/asr"));
    }
}
