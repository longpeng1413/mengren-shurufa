//! 配置热加载：空闲时看 `config.toml` 的 mtime，改了就重读并应用（与 macOS 壳对齐）。
//! 便宜的设置无条件重设；云联想 / 释义表按配置变化重建，附加词库也检查文件增删与更新。热加载状态在 [`ConfigReload`]。

mod state;
mod watch;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use qingjian_core::{Engine, Language, NoGlossFiller, NoPredictor, NoTranslator};
use qingjian_platform::Config;
use qingjian_predict::{API_USAGE_FILE, CloudGlossFiller, CloudPredictor, PredictConfig};

pub(super) use self::state::ConfigReload;
pub use self::state::DataDirs;
use self::watch::{BackgroundWatch, ReloadStamps, SideEffect, SideEffectQueue, mtime};

/// 看配置文件 mtime 的最短间隔；工人循环空闲时按它等，重排的短节拍来得更勤时按这个节流。
pub(super) const CONFIG_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// 检查更新的结果文件名，在用户数据目录下（见 `qingjian-update::UpdateState`）。
const UPDATE_STATE_FILE: &str = "update.json";
use super::{Router, RouterConfig};
use crate::assembly;

/// 按 `[predict]` 接云联想与释义兜底；关着或缺密钥就退回本地实现。启动与热加载共用。
pub fn attach_cloud(engine: &mut Engine, predict: &PredictConfig, usage_path: Option<PathBuf>) {
    attach_translation(engine, predict);
    if !predict.enabled {
        tracing::info!("云联想未开启（[predict] enabled = false）");
        engine.set_predictor(Box::new(NoPredictor));
        engine.set_gloss_filler(Box::new(NoGlossFiller));
        return;
    }
    match CloudPredictor::new_with_usage(predict, usage_path.clone()) {
        Ok(predictor) => {
            engine.set_predictor(Box::new(predictor));
            tracing::info!(model = %predict.model, "云联想已接入");
        }
        Err(error) => {
            tracing::warn!(%error, "云联想接入失败（缺 API key？），退回本地候选");
            engine.set_predictor(Box::new(NoPredictor));
        }
    }
    if predict.enabled {
        match CloudGlossFiller::new_with_usage(predict, usage_path) {
            Ok(filler) => engine.set_gloss_filler(Box::new(filler)),
            Err(error) => {
                tracing::warn!(%error, "释义兜底未启用");
                engine.set_gloss_filler(Box::new(NoGlossFiller));
            }
        }
    } else {
        engine.set_gloss_filler(Box::new(NoGlossFiller));
    }
}

/// 开了有道就把它接成「显式翻译」专用通道（翻译选中文字等）：只开有道、不开 AI 云联想时，
/// 云联想换成了空实现，原先选区翻译因此整个不可用。用量不计入 AI 用量文件，与翻译窗口一致。
fn attach_translation(engine: &mut Engine, predict: &PredictConfig) {
    if !predict.youdao.enabled {
        engine.set_translation_predictor(None);
        return;
    }
    let mut config = predict.clone();
    config.debounce_ms = 0;
    config.min_interval_ms = 0;
    match CloudPredictor::new(&config) {
        Ok(predictor) => {
            engine.set_translation_predictor(Some(Box::new(predictor)));
            tracing::info!("selection translation uses Youdao");
        }
        Err(error) => {
            tracing::warn!(%error, "Youdao translation unavailable");
            engine.set_translation_predictor(None);
        }
    }
}

/// 学习语言变了就换释义表：关是不翻译；换语言重装随包 + 个人释义表，没有这门语言的表或装不上就保持原样。
/// 换成功（或关掉）返回 true。
fn swap_translator(
    engine: &mut Engine,
    language: Option<Language>,
    root: &Path,
    user_dir: Option<&Path>,
) -> bool {
    let Some(language) = language else {
        engine.set_translator(Box::new(NoTranslator));
        tracing::info!("学习语言已关，不显示译文");
        return true;
    };
    let Some(path) = assembly::glossary_file(root, language) else {
        tracing::warn!(
            language = language.code(),
            "没有这门语言的释义表，学习语言不变"
        );
        return false;
    };
    match assembly::load_glossary(language, &path, user_dir) {
        Ok(glossary) => {
            tracing::info!(language = language.code(), "释义表已切换");
            engine.set_translator(Box::new(glossary));
            true
        }
        Err(error) => {
            tracing::warn!(%error, "释义表加载失败，学习语言不变");
            false
        }
    }
}

impl Router {
    /// 检查更新查到了要提示的新版本（开关关着、本地开发包都不算）。
    pub(super) fn update_available(&self) -> bool {
        self.reload.as_ref().is_some_and(|reload| {
            reload
                .updates
                .as_ref()
                .is_some_and(|updates| updates.available(&reload.update).is_some())
        })
    }

    /// `config.toml` 路径；没开热加载（测试）时为 `None`。
    pub(super) fn config_path(&self) -> Option<&Path> {
        self.reload
            .as_ref()
            .map(|reload| reload.config_path.as_path())
    }

    pub(super) fn watched_user_dir(&self) -> Option<&Path> {
        self.reload
            .as_ref()
            .and_then(|reload| reload.dirs.user_root.as_deref())
    }

    pub(super) fn user_dir_or_global(&self) -> Option<PathBuf> {
        match &self.reload {
            Some(reload) => reload.user_root().map(Path::to_path_buf),
            None => qingjian_platform::dirs::user_dir(),
        }
    }

    pub(super) fn local_data_dir_or_global(&self) -> Option<PathBuf> {
        match &self.reload {
            Some(reload) => reload.dirs.local_data.clone(),
            None => qingjian_platform::dirs::local_data_dir(),
        }
    }

    #[cfg(any(windows, test))]
    pub fn sync_startup_default_ime(&mut self, enabled: bool) {
        if let Some(reload) = &mut self.reload {
            reload.applied_default_input_method = enabled;
            reload.side_effects.enqueue(SideEffect::DefaultIme(enabled));
        } else {
            #[cfg(all(windows, not(test)))]
            {
                let _ = std::thread::Builder::new()
                    .name("qingjian-default-ime".to_owned())
                    .spawn(move || crate::default_ime::apply(enabled));
            }
        }
    }

    /// 开启热加载：记下路径与当前已应用的 predict / dictionaries / aux_code / 学习语言，
    /// 以及启动用的那批数据目录。目录必须与启动同款语义（`dicts/` / `codes/`），
    /// 热加载才找得到文件。
    pub fn watch_config(
        &mut self,
        config: &Config,
        config_path: PathBuf,
        root: PathBuf,
        dirs: DataDirs,
    ) {
        let last_mtime = mtime(&config_path);
        let code_files = dirs.code_snapshot();
        let code_word_files = dirs.code_word_snapshot();
        let dictionary_files = dirs.dict_snapshot();
        let phrase_mtimes = dirs
            .user_root
            .as_deref()
            .map(|dir| {
                [
                    mtime(&dir.join("phrase-sync.json")),
                    mtime(&dir.join("phrase-sync-hidden.json")),
                    mtime(&dir.join("phrase-sync-v2.json")),
                ]
            })
            .unwrap_or_default();
        let voice_lexicon_mtime = dirs
            .user_root
            .as_deref()
            .and_then(|dir| mtime(&qingjian_learning::voice_lexicon_path(dir)));
        let voice_learned_mtime = dirs
            .user_root
            .as_deref()
            .and_then(|dir| mtime(&qingjian_learning::voice_learned_path(dir)));
        self.config.themes_stamp = dirs
            .user_root
            .as_deref()
            .map(|dir| qingjian_render::ThemeLibrary::stamp(&dir.join("themes")))
            .unwrap_or(0);
        let updates = dirs.user_root.as_deref().map(|dir| {
            qingjian_update::Checker::new(dir.join(UPDATE_STATE_FILE), env!("CARGO_PKG_VERSION"))
        });
        self.reload = Some(ConfigReload {
            config_path,
            last_check: Instant::now(),
            root,
            dirs,
            code_files,
            code_word_files,
            last_mtime,
            phrase_mtimes,
            voice_lexicon_mtime,
            voice_learned_mtime,
            deferred_voice_learned: false,
            applied_predict: config.predict.clone(),
            applied_dictionaries: config.dictionaries.clone(),
            applied_aux_code: config.aux_code.clone(),
            applied_clipboard_enabled: config.clipboard.enabled,
            applied_default_input_method: config.general.default_input_method,
            dictionary_files,
            applied_language: assembly::learning_language(config),
            update: config.update.clone(),
            updates,
            background_watch: None,
            side_effects: SideEffectQueue::new(),
        });
    }

    pub fn enable_background_config_watch(&mut self, wake: Box<dyn Fn() + Send>) {
        self.enable_background_config_watch_with_interval(CONFIG_POLL_INTERVAL, wake);
    }

    pub(crate) fn enable_background_config_watch_with_interval(
        &mut self,
        interval: Duration,
        wake: Box<dyn Fn() + Send>,
    ) {
        let current_themes_stamp = self.config.themes_stamp;
        let Some(reload) = &mut self.reload else {
            return;
        };
        let themes_dir = reload
            .dirs
            .user_root
            .as_deref()
            .map(|dir| dir.join("themes"));
        let initial = ReloadStamps {
            dictionary_files: reload.dictionary_files.clone(),
            themes_stamp: themes_dir.as_ref().map(|_| current_themes_stamp),
            voice_lexicon_mtime: reload.voice_lexicon_mtime,
            voice_learned_mtime: reload.voice_learned_mtime,
            config_mtime: reload.last_mtime,
            phrase_mtimes: reload.phrase_mtimes,
            code_files: reload.code_files.clone(),
            code_word_files: reload.code_word_files.clone(),
        };
        reload.background_watch = BackgroundWatch::spawn(
            reload.config_path.clone(),
            reload.dirs.clone(),
            themes_dir,
            initial,
            interval,
            wake,
        );
    }

    pub fn poll_config_reload(&mut self) {
        let (stamps, should_poll_updates) = {
            let Some(reload) = &mut self.reload else {
                return;
            };
            if let Some(watch) = &reload.background_watch {
                let due = reload.last_check.elapsed() >= CONFIG_POLL_INTERVAL;
                if due {
                    reload.last_check = Instant::now();
                }
                (watch.take_latest(), due)
            } else {
                if reload.last_check.elapsed() < CONFIG_POLL_INTERVAL {
                    return;
                }
                reload.last_check = Instant::now();
                let themes_dir = reload
                    .dirs
                    .user_root
                    .as_deref()
                    .map(|dir| dir.join("themes"));
                let scanned =
                    ReloadStamps::scan(&reload.config_path, &reload.dirs, themes_dir.as_deref());
                (Some(scanned), true)
            }
        };
        if should_poll_updates
            && let Some(reload) = &self.reload
            && let Some(updates) = &reload.updates
        {
            updates.poll(&reload.update);
        }
        if let Some(stamps) = stamps {
            self.apply_reload_stamps(stamps);
            return;
        }
        if should_poll_updates {
            self.retry_deferred_voice_learned();
        }
    }

    fn retry_deferred_voice_learned(&mut self) {
        let learned_path = self.reload.as_ref().and_then(|reload| {
            reload
                .deferred_voice_learned
                .then_some(reload.dirs.user_root.as_deref())
                .flatten()
                .map(qingjian_learning::voice_learned_path)
        });
        let Some(path) = learned_path else {
            return;
        };
        if qingjian_learning::is_path_pending(&path) {
            return;
        }
        let observed = mtime(&path);
        self.reconcile_voice_learned(observed);
    }

    fn reconcile_voice_learned(&mut self, observed: Option<std::time::SystemTime>) {
        let Some(reload) = &mut self.reload else {
            return;
        };
        let Some(dir) = reload.dirs.user_root.as_deref() else {
            reload.deferred_voice_learned = false;
            return;
        };
        if observed == reload.voice_learned_mtime && !reload.deferred_voice_learned {
            return;
        }
        let learned_path = qingjian_learning::voice_learned_path(dir);
        if qingjian_learning::is_path_pending(&learned_path) {
            reload.deferred_voice_learned = true;
            return;
        }
        reload.deferred_voice_learned = false;
        if observed == reload.voice_learned_mtime {
            return;
        }
        if observed.is_some() && observed == qingjian_learning::last_written_mtime(&learned_path) {
            reload.voice_learned_mtime = observed;
        } else {
            reload.voice_learned_mtime = observed;
            self.engine.set_voice_learner(Box::new(
                qingjian_learning::VoiceCorrectionStore::open_without_flush(dir),
            ));
            tracing::info!("语音自学习表已热加载");
        }
    }

    fn apply_reload_stamps(&mut self, stamps: ReloadStamps) {
        let Some(reload) = &mut self.reload else {
            return;
        };
        // 用户 `dicts/` 目录文件增删或更新：与配置改动无关，下一拍就生效
        if stamps.dictionary_files != reload.dictionary_files {
            // 配置损坏也继续使用上次有效的词库开关；文件变化不触发配置重试。
            self.engine
                .set_extra_dictionaries(reload.load_dictionaries());
            reload.dictionary_files = stamps.dictionary_files;
        }
        // 用户主题文件改了：戳变了设置就不等，UI 线程重读主题当场换上（边改主题边看效果）
        if let Some(stamp) = stamps.themes_stamp
            && stamp != self.config.themes_stamp
        {
            self.config.themes_stamp = stamp;
            self.candidates.configure(self.config.render_settings());
        }
        let Some(reload) = &mut self.reload else {
            return;
        };
        if let Some(dir) = reload.dirs.user_root.as_deref()
            && stamps.voice_lexicon_mtime != reload.voice_lexicon_mtime
        {
            reload.voice_lexicon_mtime = stamps.voice_lexicon_mtime;
            self.engine
                .set_voice_lexicon(qingjian_learning::load_voice_lexicon(dir));
            tracing::info!("语音专属词库已热加载");
        }
        self.reconcile_voice_learned(stamps.voice_learned_mtime);
        let Some(reload) = &mut self.reload else {
            return;
        };
        let config_changed = {
            let changed = stamps.config_mtime != reload.last_mtime
                || stamps.phrase_mtimes != reload.phrase_mtimes;
            reload.phrase_mtimes = stamps.phrase_mtimes;
            reload.last_mtime = stamps.config_mtime;
            changed
        };
        // 用户 `codes/` 或 `schemes/` 下的文件增删或更新（设置页刚导入 / 移除一张码表、改了辅码方案）：不必等配置改动，下一拍就生效
        let codes_changed = {
            let changed = stamps.code_files != reload.code_files;
            reload.code_files = stamps.code_files;
            changed
        };
        let words_changed = {
            let changed = stamps.code_word_files != reload.code_word_files;
            reload.code_word_files = stamps.code_word_files;
            changed
        };
        let path = reload.config_path.clone();
        if codes_changed {
            self.reload_aux_codes();
        }
        if !config_changed {
            if words_changed && let Ok(config) = Config::load(&path) {
                self.reload_schemes(&config);
            }
            return;
        }
        match Config::load(&path) {
            Ok(config) => {
                self.apply_config(&config);
                tracing::info!("配置已热加载");
            }
            Err(error) => tracing::error!(%error, "配置热加载解析失败，保持原配置"),
        }
    }

    /// 应用新配置。学习语言变了换释义表（词汇等级表启动时已全装，不用换）。
    fn apply_config(&mut self, config: &Config) {
        if let Some(reload) = &mut self.reload {
            let clipboard_enabled = config.clipboard.enabled;
            if clipboard_enabled != reload.applied_clipboard_enabled {
                reload.applied_clipboard_enabled = clipboard_enabled;
                reload
                    .side_effects
                    .enqueue(SideEffect::ClipboardSync(clipboard_enabled));
            }
            #[cfg(any(windows, test))]
            {
                let default_ime = config.general.default_input_method;
                if default_ime != reload.applied_default_input_method {
                    reload.applied_default_input_method = default_ime;
                    reload
                        .side_effects
                        .enqueue(SideEffect::DefaultIme(default_ime));
                }
            }
        }
        self.engine.set_fuzzy(config.fuzzy);
        // Windows 端此前漏装 custom_phrases（macOS 端 apply_config 有）；失败只记日志，保持原短语
        let custom_phrases = self
            .watched_user_dir()
            .map(|dir| qingjian_learning::merged_custom_phrases(dir, &config.custom_phrases))
            .unwrap_or_else(|| config.custom_phrases.clone());
        if let Err(error) = self.engine.set_custom_phrases(custom_phrases) {
            tracing::warn!(%error, "自定义短语配置未应用，保持原短语");
        }
        // 拼音侧与形码侧一起装配（双拼 / 注音 / 混输都在里面）
        self.reload_schemes(config);
        self.engine.set_traditional(config.general.traditional());
        self.engine.set_learning(config.general.learning);
        self.engine.set_mode_keys(config.shortcut.mode);
        self.engine
            .set_aux_code_key(config.general.aux_code_key(), config.general.page_keys());
        self.engine
            .set_aux_keep_empty(config.general.aux_code_keep_empty);
        self.engine.set_aux_enabled(config.aux_code.enabled);
        self.engine.set_aux_show(config.general.aux_code_show);
        self.engine.set_show_tones(config.general.show_tones);
        self.engine.set_chinese_first(config.general.chinese_first);
        self.engine
            .set_spelling_correction(config.general.spelling_correction);
        self.engine
            .set_emoji_limit(usize::from(config.general.emoji.get()));
        self.engine
            .set_kaomoji_limit(usize::from(config.general.kaomoji.get()));
        self.engine
            .set_symbol_limit(usize::from(config.general.symbols.get()));
        self.engine
            .set_english_in_chinese(config.general.english_in_chinese);
        self.engine
            .set_english_max_in_chinese(config.general.english_max_in_chinese());
        self.engine
            .set_english_min_position(config.general.english_min_position());
        self.engine
            .set_shift_letter_compose(config.general.shift_letter.compose());
        self.engine.set_auto_space(config.general.auto_space);
        self.engine
            .set_shuangpin_raw_preedit(config.general.shuangpin_raw_preedit);
        self.engine
            .set_shuangpin_raw_window(config.general.shuangpin_raw_window);
        self.engine
            .set_shuangpin_full_pinyin(config.general.shuangpin_full_pinyin);
        self.engine
            .set_hold_selections(config.general.hold_selections);
        self.engine
            .set_context_memory(config.model.context_memory_seconds);
        self.engine
            .set_voice_calibration(qingjian_core::VoiceCalibrationConfig {
                enabled: config.voice.calibration_enabled,
                use_user_words: config.voice.use_user_words,
                auto_learn: config.voice.auto_learn,
                smooth_colloquial: config.voice.smooth_colloquial,
            });
        let previous = self.config.render_settings();
        let next = RouterConfig::from(config);
        self.reload_mode(&next);
        let themes_stamp = self.config.themes_stamp;
        self.reload_voice(&next);
        self.config = next;
        self.config.themes_stamp = themes_stamp;
        // 两个展开开关都不生效了（排布切走 / 开关关掉）：展开着的矩阵收回去，等下一帧照单行画
        if !self.config.grid_keys() && !self.config.page_keys_expand() {
            self.collapse_grid();
        }
        let settings = self.config.render_settings();
        if settings != previous {
            self.candidates.configure(settings);
        }
        self.reconcile_status();
        self.apply_model_config(&config.model);

        let Some(reload) = &mut self.reload else {
            return;
        };
        reload.update = config.update.clone();
        if config.predict != reload.applied_predict {
            let usage_path = reload
                .dirs
                .user_root
                .as_ref()
                .map(|dir| dir.join(API_USAGE_FILE));
            attach_cloud(&mut self.engine, &config.predict, usage_path);
            reload.applied_predict = config.predict.clone();
        }
        let language = assembly::learning_language(config);
        if language != reload.applied_language
            && swap_translator(
                &mut self.engine,
                language,
                &reload.root,
                reload.dirs.user_root.as_deref(),
            )
        {
            reload.applied_language = language;
        }
        if config.dictionaries != reload.applied_dictionaries {
            reload.applied_dictionaries = config.dictionaries.clone();
            self.engine
                .set_extra_dictionaries(reload.load_dictionaries());
        }
        if config.aux_code != reload.applied_aux_code {
            reload.applied_aux_code = config.aux_code.clone();
            self.reload_aux_codes();
        }
    }

    /// 按当前配置重装辅码码表：`codes/` 目录变了或 `[aux_code]` 变了都走这里。
    fn reload_aux_codes(&mut self) {
        let Some(reload) = &self.reload else {
            return;
        };
        let tables = reload.dirs.aux_sources().load(&reload.applied_aux_code);
        if let Some(reload) = &mut self.reload {
            reload.code_files = reload.dirs.code_snapshot();
        }
        tracing::info!(count = tables.len(), "辅码码表已重装");
        self.engine.set_aux_codes(tables);
    }
}

#[cfg(test)]
mod traditional_tests;
