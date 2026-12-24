//! 语音设置页的状态维护：豆包密钥的 .env 读写、模型根目录、消息处理里的重活。
//! 密钥写进配置同目录的 `.env`（见 `VoiceConfig::api_key_env`），不进 config.toml、不进配置导出、不进日志。

use std::path::{Path, PathBuf};

use qingjian_core::CustomPhrase;

use super::Settings;
use crate::i18n::{tr, tr_args};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VoiceCalibrationStats {
    pub hotwords: usize,
    pub replacements: usize,
    pub learned_total: usize,
    pub learned_active: usize,
}

impl Settings {
    pub(crate) fn refresh_voice_stats(&mut self) {
        self.voice_stats = voice_calibration_stats(
            &self.config.custom_phrases,
            crate::system::paths::user_dir().as_deref(),
        );
    }

    /// 语音设置页「测试」：按当前服务测豆包连接或离线模型。
    pub(super) fn voice_test(&mut self) {
        if self.voice_test.running() {
            return;
        }
        let config = self.config.voice.clone();
        let outcome = if config.is_volcengine() {
            self.voice_test
                .start_volcengine(&config, self.waker.clone())
        } else if config.is_google() {
            let proxy = self.config.predict.proxy.clone();
            self.voice_test
                .start_google(&config, &proxy, self.waker.clone())
        } else if config.is_offline() {
            let root = self.voice_model_root();
            let kind = qingjian_voice_offline::OfflineModelKind::from_id(&config.offline_model);
            self.voice_test
                .start_offline(&root, kind, self.waker.clone())
        } else {
            Err(tr("voice.not_enabled").to_owned())
        };
        let text = match outcome {
            Ok(()) => tr("voice.testing").to_owned(),
            Err(error) => error,
        };
        self.notice = Some(("voice", text));
    }

    /// 模型根目录：与 Server 的默认一致（`<用户目录>/voice-model`）；配置里写了就用写的。
    pub(crate) fn voice_model_root(&self) -> PathBuf {
        let configured = &self.config.voice.model_root;
        if !configured.trim().is_empty() {
            return PathBuf::from(configured.trim());
        }
        crate::system::paths::user_dir()
            .map(|dir| dir.join("voice-model"))
            .unwrap_or_else(|| PathBuf::from("voice-model"))
    }

    pub(crate) fn voice_key_set(&self) -> bool {
        self.config.voice.resolve_api_key().is_some()
    }

    pub(crate) fn voice_gemini_key_set(&self) -> bool {
        self.config.voice.resolve_gemini_api_key().is_some()
    }

    pub(super) fn save_voice_key(&mut self, key: &str) -> Result<(), String> {
        let name = self.config.voice.api_key_env.clone();
        self.save_env_key(&name, key)
    }

    pub(super) fn clear_voice_key(&mut self) -> Result<(), String> {
        self.save_voice_key("")
    }

    pub(super) fn save_voice_gemini_key(&mut self, key: &str) -> Result<(), String> {
        let name = self.config.voice.gemini_api_key_env.clone();
        self.save_env_key(&name, key)
    }

    pub(super) fn clear_voice_gemini_key(&mut self) -> Result<(), String> {
        self.save_voice_gemini_key("")
    }

    fn save_env_key(&self, name: &str, key: &str) -> Result<(), String> {
        let env_file = self.voice_env_path().ok_or_else(no_env_dir)?;
        let old = std::fs::read_to_string(&env_file).unwrap_or_default();
        let next = set_env_value(&old, name, key);
        if let Some(parent) = env_file.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        atomic_write(&env_file, &next)?;
        if !key.is_empty() {
            qingjian_platform::logs::secrets::register(key);
        }
        // SAFETY: 设置程序主线程写 .env 同步到进程环境，供测试连接即时读取。
        unsafe {
            if key.is_empty() {
                std::env::remove_var(name);
            } else {
                std::env::set_var(name, key);
            }
        }
        Ok(())
    }

    /// 配置文件同目录的 `.env`。
    fn voice_env_path(&self) -> Option<PathBuf> {
        self.path.parent().map(|dir| dir.join(".env"))
    }
}

fn voice_calibration_stats(
    phrases: &[CustomPhrase],
    user_dir: Option<&Path>,
) -> VoiceCalibrationStats {
    let (hotwords, replacements) = qingjian_learning::count_voice_phrases(phrases, user_dir);
    let (learned_total, learned_active) = user_dir
        .map(|dir| {
            let store = qingjian_learning::VoiceCorrectionStore::open(dir);
            (store.entries().len(), store.active_count())
        })
        .unwrap_or((0, 0));
    VoiceCalibrationStats {
        hotwords,
        replacements,
        learned_total,
        learned_active,
    }
}

fn no_env_dir() -> String {
    tr("voice.env_no_dir").to_owned()
}

/// 在 .env 文本里设一个键；`value` 空串则删掉这一行。
fn set_env_value(text: &str, name: &str, value: &str) -> String {
    let mut kept: Vec<String> = text
        .lines()
        .filter(|line| {
            line.trim()
                .split_once('=')
                .is_none_or(|(key, _)| key.trim() != name)
        })
        .map(str::to_owned)
        .collect();
    if !value.is_empty() {
        let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
        kept.push(format!("{name}=\"{escaped}\""));
    }
    let mut out = kept.join("\n");
    out.push('\n');
    out
}

/// 写临时文件再改名，避免写一半断电留下半截 .env。
fn atomic_write(path: &Path, text: &str) -> Result<(), String> {
    let temporary = path.with_extension("env.tmp");
    std::fs::write(&temporary, text).map_err(|e| tr_args("voice.env_failed", &[("error", &e)]))?;
    std::fs::rename(&temporary, path).map_err(|e| tr_args("voice.env_failed", &[("error", &e)]))
}

#[cfg(test)]
mod tests {
    use super::{VoiceCalibrationStats, set_env_value, voice_calibration_stats};
    use qingjian_core::CustomPhrase;
    use qingjian_learning::VoiceCorrectionStore;

    #[test]
    fn set_and_clear_env_value() {
        let updated = set_env_value(
            "A=1\nQINGJIAN_VOICE_API_KEY=\"old\"\n",
            "QINGJIAN_VOICE_API_KEY",
            "new",
        );
        assert!(updated.contains("QINGJIAN_VOICE_API_KEY=\"new\""));
        assert!(updated.contains("A=1"));
        assert_eq!(updated.matches("QINGJIAN_VOICE_API_KEY").count(), 1);
        let cleared = set_env_value(&updated, "QINGJIAN_VOICE_API_KEY", "");
        assert!(!cleared.contains("QINGJIAN_VOICE_API_KEY"));
        assert!(cleared.contains("A=1"));
    }

    #[test]
    fn voice_calibration_stats_reads_and_refreshes_after_clear() {
        let dir = std::env::temp_dir().join(format!("qingjian-voice-stats-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("voice-learned.tsv"),
            "观测错词\t观测正词\t1\t20260401\n生效错词\t生效正词\t2\t20260401\n",
        )
        .unwrap();
        let phrases = vec![
            CustomPhrase::new("", "猛人热词"),
            CustomPhrase::new("", "错词 => 正词"),
        ];
        assert_eq!(
            voice_calibration_stats(&phrases, Some(&dir)),
            VoiceCalibrationStats {
                hotwords: 1,
                replacements: 1,
                learned_total: 2,
                learned_active: 1,
            }
        );

        let mut store = VoiceCorrectionStore::open(&dir);
        store.clear().unwrap();
        assert_eq!(
            voice_calibration_stats(&phrases, Some(&dir)),
            VoiceCalibrationStats {
                hotwords: 1,
                replacements: 1,
                learned_total: 0,
                learned_active: 0,
            }
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gemini_and_volcengine_env_keys_are_isolated() {
        let dir =
            std::env::temp_dir().join(format!("qingjian-voice-env-iso-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config_path = dir.join("config.toml");
        let env_path = dir.join(".env");

        let mut settings = super::Settings::load(config_path);
        settings.config.voice.api_key_env =
            format!("QINGJIAN_TEST_VOLC_KEY_{}", std::process::id());
        settings.config.voice.gemini_api_key_env =
            format!("QINGJIAN_TEST_GEMINI_KEY_{}", std::process::id());

        settings.save_voice_key("volc-secret-aaa").unwrap();
        settings.save_voice_gemini_key("AIza-secret-bbb").unwrap();

        let env_text = std::fs::read_to_string(&env_path).unwrap();
        assert!(env_text.contains(&format!(
            "{}=\"volc-secret-aaa\"",
            settings.config.voice.api_key_env
        )));
        assert!(env_text.contains(&format!(
            "{}=\"AIza-secret-bbb\"",
            settings.config.voice.gemini_api_key_env
        )));
        assert!(settings.voice_key_set());
        assert!(settings.voice_gemini_key_set());

        settings.clear_voice_gemini_key().unwrap();
        let after_clear_gemini = std::fs::read_to_string(&env_path).unwrap();
        assert!(after_clear_gemini.contains(&format!(
            "{}=\"volc-secret-aaa\"",
            settings.config.voice.api_key_env
        )));
        assert!(!after_clear_gemini.contains(&settings.config.voice.gemini_api_key_env));
        assert!(settings.voice_key_set());
        assert!(!settings.voice_gemini_key_set());

        settings.save_voice_gemini_key("AIza-secret-ccc").unwrap();
        settings.clear_voice_key().unwrap();
        let after_clear_volc = std::fs::read_to_string(&env_path).unwrap();
        assert!(!after_clear_volc.contains(&settings.config.voice.api_key_env));
        assert!(after_clear_volc.contains(&format!(
            "{}=\"AIza-secret-ccc\"",
            settings.config.voice.gemini_api_key_env
        )));
        assert!(!settings.voice_key_set());
        assert!(settings.voice_gemini_key_set());

        settings.clear_voice_gemini_key().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
