//! 语音上屏与校准：各平台的识别结果（系统识别器、云端、离线模型）都从这里进 Core，
//! 统一经过语音词库/同音校准、繁体转换，与打字同样记历史与统计。

use super::Engine;
use super::commit::LastCommit;
use super::input_log::InputSource;
use super::learning::Learner;
use crate::sentence::is_han;
use crate::voice_calib::{
    CharPinyinMap, VoiceCalibrationConfig, VoiceCommitTrace, VoiceLearner, VoiceLexicon,
    calibrate_text, push_prompt_hotword,
};

impl Engine {
    /// 离线语音默认热词上限：控制 Qwen3-ASR 提示词长度，兼顾命中率与推理速度。
    pub const DEFAULT_VOICE_HOTWORDS: usize = 32;
    /// 装配语音自学习器。
    pub fn with_voice_learner(mut self, learner: Box<dyn VoiceLearner>) -> Self {
        self.voice_learner = learner;
        self
    }

    /// 替换语音自学习器（热加载时用）。
    pub fn set_voice_learner(&mut self, learner: Box<dyn VoiceLearner>) {
        self.voice_learner = learner;
    }

    /// 替换语音专属词库。
    pub fn set_voice_lexicon(&mut self, lexicon: VoiceLexicon) {
        self.voice_lexicon = lexicon;
        *self.cached_voice_lexicon.borrow_mut() = None;
    }

    /// 更新语音校准开关配置。
    pub fn set_voice_calibration(&mut self, config: VoiceCalibrationConfig) {
        self.voice_calib_config = config;
        *self.cached_voice_lexicon.borrow_mut() = None;
    }

    /// 把语音自学习数据落盘。
    pub fn flush_voice_learner(&mut self) {
        self.voice_learner.flush();
    }

    /// 只读预览校准：供说话途中的中间结果展示，不写日志与统计、不记追踪。
    pub fn preview_voice(&self, text: &str) -> String {
        if self.private || text.trim().is_empty() {
            return String::new();
        }
        let calibrated = self.calibrate_voice(text);
        self.traditional.convert(&calibrated)
    }

    /// 语音识别出的一段文字上屏，返回交给应用的文字（先做词库校准，繁体输出开着时转成繁体）。
    ///
    /// 记进输入历史（云联想的上文）、例句、输入日志与输入统计（词数按语言模型切，不算选词）；
    /// 不记词频：识别结果不是从候选里挑的。组句要由调用方先落下，这里不碰缓冲区。
    pub fn commit_voice(&mut self, text: &str) -> String {
        if self.private || text.trim().is_empty() {
            return String::new();
        }
        let calibrated = self.calibrate_voice(text);
        // 上一段组句的查询快照与这段话无关，别让输入日志把它记成这条的作用域
        *self.last_query.borrow_mut() = None;
        self.log_commit("", &calibrated, InputSource::Voice);
        self.meter_commit(&calibrated, InputSource::Voice, false);
        self.remember_commit(LastCommit::plain(&calibrated));
        self.punctuation.note_committed(&calibrated);
        self.note_text(&calibrated);
        self.chain.reset();
        if !self.learner.is_muted() && self.voice_calib_config.auto_learn {
            self.voice_trace = Some(VoiceCommitTrace::new(&calibrated));
        } else {
            self.voice_trace = None;
        }
        self.traditional.convert(&calibrated)
    }

    /// 对识别结果做词库、自定义短语、用户词与语言模型校准。
    fn calibrate_voice(&self, text: &str) -> String {
        if !self.voice_calib_config.enabled {
            return text.to_owned();
        }
        if self.cached_voice_lexicon.borrow().is_none() {
            let mut merged = self.voice_lexicon.clone();
            for phrase in &self.custom_phrases {
                if !phrase.enabled {
                    continue;
                }
                if phrase.code.is_empty() || self.voice_calib_config.use_user_words {
                    merged.extend_from_phrase_text(&phrase.text);
                }
            }
            *self.cached_voice_lexicon.borrow_mut() = Some(merged);
        }
        let lexicon_ref = self.cached_voice_lexicon.borrow();
        let Some(effective_lexicon) = lexicon_ref.as_ref() else {
            return text.to_owned();
        };
        let extra = self.voice_extra_hotwords();
        let learned = if self.voice_calib_config.auto_learn {
            self.voice_learner.active_rules()
        } else {
            Vec::new()
        };
        if effective_lexicon.is_empty() && learned.is_empty() && extra.is_empty() {
            return text.to_owned();
        }
        self.ensure_char_pinyin();
        let pinyin_ref = self.char_pinyin.borrow();
        let Some(pinyin) = pinyin_ref.as_ref() else {
            return text.to_owned();
        };
        calibrate_text(
            text,
            self.voice_calib_config,
            effective_lexicon,
            &learned,
            &extra,
            pinyin,
            &self.dictionary,
            self.language_model.as_ref(),
        )
    }

    fn ensure_char_pinyin(&self) {
        if self.char_pinyin.borrow().is_none() {
            let map = CharPinyinMap::from_dictionary(&self.dictionary);
            *self.char_pinyin.borrow_mut() = Some(map);
        }
    }

    /// 按优先级汇聚 4 个免费本机热词源（显式词库 → 自学习正词 → 自定义短语 → 高频用户造词），去重并截断至 `limit`。
    pub fn voice_hotwords(&self, limit: usize) -> Vec<String> {
        if self.private || limit == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(limit.min(Self::DEFAULT_VOICE_HOTWORDS));
        for word in self.voice_lexicon.prompt_hotwords(limit) {
            push_prompt_hotword(&mut out, &word, limit);
        }
        if out.len() < limit && self.voice_calib_config.auto_learn {
            for (_, right) in self.voice_learner.active_rules() {
                if !right.chars().any(char::is_whitespace) {
                    push_prompt_hotword(&mut out, &right, limit);
                }
                if out.len() >= limit {
                    break;
                }
            }
        }
        if out.len() < limit {
            for phrase in &self.custom_phrases {
                if !phrase.enabled {
                    continue;
                }
                if phrase.code.is_empty() || self.voice_calib_config.use_user_words {
                    for word in VoiceLexicon::parse(&phrase.text).prompt_hotwords(limit) {
                        push_prompt_hotword(&mut out, &word, limit);
                    }
                }
                if out.len() >= limit {
                    break;
                }
            }
        }
        if out.len() < limit
            && self.voice_calib_config.use_user_words
            && let Some(dict) = self.learner.user_words()
        {
            let mut ranked: Vec<(&str, u32, u32)> = dict
                .entries()
                .filter(|entry| {
                    let len = entry.text.chars().count();
                    (2..=8).contains(&len) && entry.text.chars().all(is_han)
                })
                .map(|entry| (entry.text, self.learner.weight(entry.text), entry.frequency))
                .collect();
            ranked.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| b.2.cmp(&a.2))
                    .then_with(|| a.0.cmp(b.0))
            });
            for (word, _, _) in ranked {
                push_prompt_hotword(&mut out, word, limit);
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    /// 导出逗号分隔的精选热词串；为空返回 `None`。
    pub fn voice_hotwords_csv(&self, limit: usize) -> Option<String> {
        let words = self.voice_hotwords(limit);
        (!words.is_empty()).then(|| words.join(","))
    }

    /// 收集输入法已有用户造词作为联动热词（自定义短语已直接并入 `effective_lexicon`）。
    fn voice_extra_hotwords(&self) -> Vec<String> {
        if !self.voice_calib_config.use_user_words {
            return Vec::new();
        }
        let mut words = Vec::new();
        if let Some(dict) = self.learner.user_words() {
            for entry in dict.entries() {
                let len = entry.text.chars().count();
                if (2..=8).contains(&len) && entry.text.chars().all(is_han) {
                    words.push(entry.text.to_owned());
                }
            }
        }
        words
    }

    /// 检查用户是否刚删掉了语音上屏的错词/单字，并手打了同音/近音词来纠正。
    pub(super) fn maybe_learn_voice_correction(&mut self, typed_text: &str) {
        if self.learner.is_muted() || !self.voice_calib_config.auto_learn {
            self.voice_trace = None;
            return;
        }
        let Some(mut trace) = self.voice_trace.take() else {
            return;
        };
        if trace.is_expired() {
            return;
        }
        self.ensure_char_pinyin();
        let learned = {
            let pinyin_ref = self.char_pinyin.borrow();
            pinyin_ref
                .as_ref()
                .and_then(|pinyin| trace.match_correction(typed_text, pinyin))
        };
        if let Some((wrong, right)) = learned {
            let count = self.voice_learner.record_correction(&wrong, &right);
            tracing::info!(count, "Recorded voice correction");
        }
        // 保留 60 秒窗口内的追踪状态，支持同一句话中连续改多个地方
        self.voice_trace = Some(trace);
    }
}
