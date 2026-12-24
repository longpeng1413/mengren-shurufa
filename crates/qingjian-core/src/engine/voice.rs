//! 语音上屏与校准：各平台的识别结果（系统识别器、云端、离线模型）都从这里进 Core，
//! 统一经过语音词库/同音校准、繁体转换，与打字同样记历史与统计。

use std::collections::HashSet;

use super::Engine;
use super::commit::LastCommit;
use super::input_log::InputSource;
use super::learning::Learner;
use crate::sentence::{is_han, unigram_log_prob};
use crate::voice_calib::{
    CharPinyinMap, VoiceCalibrationConfig, VoiceCommitTrace, VoiceLearner, VoiceLexicon,
    calibrate_text, is_meaningful_voice_text, is_noisy_user_word, push_prompt_hotword,
};

/// 静态语言模型一元对数概率不低于该阈值时，视为常见日常词，不占 ASR Prompt 热词槽位。
const COMMON_LM_WORD_MIN_LOG_PROB: f64 = -13.0;

/// 自动用户造词进入语音阶段 B 同音联动的最低用户选择权重（过滤偶发误造词）。
const MIN_USER_WORD_VOICE_WEIGHT: u32 = 2;

/// 自动用户造词参与语音同音联动的最大条数上限（按权重降序截断）。
const MAX_USER_VOICE_HOTWORDS: usize = 128;

impl Engine {
    /// 离线语音默认热词上限：少而精（16 条），防 Qwen3-ASR 触发提示词回声幻觉。
    pub const DEFAULT_VOICE_HOTWORDS: usize = 16;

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

    /// 标识 `custom_phrases` 中最新添加的条目是否位于头部（Android `PhraseBook` 为 `true`，桌面末尾追加为 `false`），
    /// 在不改变打字同码候选与 UI 列表顺序的前提下统一两端语音热词最新优先排序。
    pub fn set_voice_phrases_newest_first(&mut self, newest_first: bool) {
        if self.voice_phrases_newest_first != newest_first {
            self.voice_phrases_newest_first = newest_first;
            *self.cached_voice_lexicon.borrow_mut() = None;
        }
    }

    /// 把语音自学习数据落盘。
    pub fn flush_voice_learner(&mut self) {
        self.voice_learner.flush();
    }

    /// 只读预览校准：供说话途中的中间结果展示或远程直输电脑，不写日志、统计与自学习追踪。
    pub fn preview_voice(&self, text: &str) -> String {
        if self.private || !is_meaningful_voice_text(text) {
            return String::new();
        }
        let calibrated = self.calibrate_voice(text);
        if !is_meaningful_voice_text(&calibrated) {
            return String::new();
        }
        self.traditional.convert(&calibrated)
    }

    /// 语音识别出的一段文字上屏，返回交给应用的文字（先做词库校准，繁体输出开着时转成繁体）。
    ///
    /// 记进输入历史（云联想的上文）、例句、输入日志与输入统计（词数按语言模型切，不算选词）；
    /// 不记词频：识别结果不是从候选里挑的。组句要由调用方先落下，这里不碰缓冲区。
    pub fn commit_voice(&mut self, text: &str) -> String {
        if self.private || !is_meaningful_voice_text(text) {
            return String::new();
        }
        let calibrated = self.calibrate_voice(text);
        if !is_meaningful_voice_text(&calibrated) {
            return String::new();
        }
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

    /// 对识别结果做口语顺滑、标点归一化、版本号 ITN、显式/自学习替换与防误杀同音校准。
    fn calibrate_voice(&self, text: &str) -> String {
        if !self.voice_calib_config.enabled {
            return text.to_owned();
        }
        if self.cached_voice_lexicon.borrow().is_none() {
            let mut merged = self.voice_lexicon.clone();
            // 无编码（code.is_empty）的短语整条进入显式语音词库；
            // 带编码但包含显式 `=>` 纠错规则的短语同样纳入 `replacements`，普通带码打字短语仍按低信任档隔离。
            self.for_each_phrase_newest_first(|phrase| {
                if !phrase.enabled {
                    return;
                }
                if phrase.code.is_empty() {
                    merged.extend_from_phrase_text(&phrase.text);
                } else {
                    merged.extend_replacements_from_phrase_text(&phrase.text);
                }
            });
            *self.cached_voice_lexicon.borrow_mut() = Some(merged);
        }
        let lexicon_ref = self.cached_voice_lexicon.borrow();
        let Some(effective_lexicon) = lexicon_ref.as_ref() else {
            return text.to_owned();
        };
        let learned = if self.voice_calib_config.auto_learn {
            self.voice_learner.active_rules()
        } else {
            Vec::new()
        };
        let blocked_wrongs: HashSet<&str> = effective_lexicon
            .replacements
            .iter()
            .chain(learned.iter())
            .map(|(wrong, _)| wrong.as_str())
            .filter(|w| !w.is_empty())
            .collect();
        let extra = self.voice_extra_hotwords(&blocked_wrongs);

        // 词库全空时同样跑完整流水线（口语顺滑、标点归一化与版本号 ITN），仅按需懒构建单字拼音索引。
        let needs_pinyin = !effective_lexicon.hotwords.is_empty()
            || !effective_lexicon.replacements.is_empty()
            || !extra.is_empty();
        if needs_pinyin {
            self.ensure_char_pinyin();
        }
        let pinyin_ref = self.char_pinyin.borrow();
        let empty_pinyin = CharPinyinMap::default();
        let pinyin = pinyin_ref.as_ref().unwrap_or(&empty_pinyin);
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

    /// 按工业优先级汇聚本机 ASR Prompt 热词：
    /// 1. `voice_lexicon` 显式语音词库目标正词与纯热词；
    /// 2. `custom_phrases` 中所有显式 `=>` 纠错规则正词（含带码与无码），最新添加优先；
    /// 3. `custom_phrases` 中无编码（`code.is_empty()`）的纯语音热词，最新添加优先；
    /// 4. 高置信自学习正词，且必须通过静态 LM 高频日常词过滤；
    ///
    /// 普通无 `=>` 的带码打字短语与 `user-words.tsv` 绝不占用 ASR Prompt 槽位。
    pub fn voice_hotwords(&self, limit: usize) -> Vec<String> {
        if self.private || limit == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(limit.min(Self::DEFAULT_VOICE_HOTWORDS));
        for word in self.voice_lexicon.prompt_hotwords(limit) {
            push_prompt_hotword(&mut out, &word, limit);
        }
        // 显式 `=>` 规则正词（含带码与无码）优先于普通无码常用语，防止常用句把专名规则挤出前 16 槽。
        if out.len() < limit {
            self.for_each_phrase_newest_first(|phrase| {
                if !phrase.enabled || out.len() >= limit {
                    return;
                }
                let parsed = VoiceLexicon::parse(&phrase.text);
                for (_, right) in &parsed.replacements {
                    push_prompt_hotword(&mut out, right, limit);
                    if out.len() >= limit {
                        break;
                    }
                }
            });
        }
        if out.len() < limit {
            self.for_each_phrase_newest_first(|phrase| {
                if !phrase.enabled || !phrase.code.is_empty() || out.len() >= limit {
                    return;
                }
                let parsed = VoiceLexicon::parse(&phrase.text);
                for word in parsed
                    .hotwords
                    .iter()
                    .chain(parsed.ascii_hotwords.iter())
                    .chain(parsed.mixed_hotwords.iter())
                {
                    push_prompt_hotword(&mut out, word, limit);
                    if out.len() >= limit {
                        break;
                    }
                }
            });
        }
        if out.len() < limit && self.voice_calib_config.auto_learn {
            let lm = self.language_model.as_ref();
            for (_, right) in self.voice_learner.active_rules() {
                if !right.chars().any(char::is_whitespace) && !is_common_lm_word(&right, lm) {
                    push_prompt_hotword(&mut out, &right, limit);
                }
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    fn for_each_phrase_newest_first(&self, mut f: impl FnMut(&crate::CustomPhrase)) {
        if self.voice_phrases_newest_first {
            for phrase in &self.custom_phrases {
                f(phrase);
            }
        } else {
            for phrase in self.custom_phrases.iter().rev() {
                f(phrase);
            }
        }
    }

    /// 导出逗号分隔的精选热词串；为空返回 `None`。
    pub fn voice_hotwords_csv(&self, limit: usize) -> Option<String> {
        let words = self.voice_hotwords(limit);
        (!words.is_empty()).then(|| words.join(","))
    }

    /// 收集清洗隔离后的低信任档联动词（带码纯汉字短语 + 高权重 `user-words.tsv` Top 128）：
    /// 永久拉黑任何规则左侧 `wrong` 错词，严滤首尾虚词碎片，并按权重过滤低频偶发造词。
    fn voice_extra_hotwords(&self, blocked_wrongs: &HashSet<&str>) -> Vec<String> {
        if !self.voice_calib_config.use_user_words {
            return Vec::new();
        }
        let mut words = Vec::new();
        let mut seen = HashSet::new();

        for phrase in &self.custom_phrases {
            if !phrase.enabled || phrase.code.is_empty() {
                continue;
            }
            let text = phrase.text.trim();
            let len = text.chars().count();
            if (2..=8).contains(&len)
                && text.chars().all(is_han)
                && !blocked_wrongs.contains(text)
                && !is_noisy_user_word(text)
                && seen.insert(text.to_owned())
            {
                words.push(text.to_owned());
            }
        }

        if let Some(dict) = self.learner.user_words() {
            let mut ranked: Vec<(&str, u32, u32)> = dict
                .entries()
                .filter_map(|entry| {
                    let word = entry.text;
                    let len = word.chars().count();
                    if !(2..=8).contains(&len)
                        || !word.chars().all(is_han)
                        || blocked_wrongs.contains(word)
                        || is_noisy_user_word(word)
                    {
                        return None;
                    }
                    let weight = self.learner.weight(word);
                    (weight >= MIN_USER_WORD_VOICE_WEIGHT).then_some((
                        word,
                        weight,
                        entry.frequency,
                    ))
                })
                .collect();
            ranked.sort_by(|a, b| {
                b.1.cmp(&a.1)
                    .then_with(|| b.2.cmp(&a.2))
                    .then_with(|| a.0.cmp(b.0))
            });
            for (word, _, _) in ranked.into_iter().take(MAX_USER_VOICE_HOTWORDS) {
                if seen.insert(word.to_owned()) {
                    words.push(word.to_owned());
                }
            }
        }
        words
    }

    /// 壳告知：语音上屏后用户执行了删除/选区删除（仅推进语音自学习追踪，不污染 `recent_commits`）。
    pub fn note_voice_delete(&mut self) {
        if self.private {
            return;
        }
        if let Some(trace) = &mut self.voice_trace {
            if trace.is_expired() {
                self.voice_trace = None;
            } else {
                trace.note_backspace();
            }
        }
    }

    /// 壳告知：本次起组句瞬间宿主存在高亮选区文本（仅对紧接着的这一次上屏有效，空串或过长自动忽略）。
    pub fn note_selection_replace(&mut self, selected: &str) {
        if self.private {
            return;
        }
        if let Some(trace) = &mut self.voice_trace {
            if trace.is_expired() {
                self.voice_trace = None;
            } else {
                trace.set_replaced_selection(selected);
            }
        }
    }

    /// 检查用户是否刚删掉了语音上屏的错词/单字，并手打了同音/近音词或英文词来纠正。
    pub(super) fn maybe_learn_voice_correction(&mut self, typed_text: &str) {
        if self.private || self.learner.is_muted() || !self.voice_calib_config.auto_learn {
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
        let lm = self.language_model.as_ref();
        let learned = {
            let pinyin_ref = self.char_pinyin.borrow();
            pinyin_ref
                .as_ref()
                .and_then(|pinyin| trace.match_correction(typed_text, pinyin, lm))
        };
        trace.clear_replaced_selection();
        if let Some((wrong, right)) = learned {
            let count = self.voice_learner.record_correction(&wrong, &right);
            tracing::info!(count, "Recorded voice correction");
        }
        // 保留 60 秒窗口内的追踪状态，支持同一句话中连续改多个地方
        self.voice_trace = Some(trace);
    }
}

fn is_common_lm_word(word: &str, lm: &dyn crate::sentence::LanguageModel) -> bool {
    unigram_log_prob(word, lm).is_some_and(|lp| lp >= COMMON_LM_WORD_MIN_LOG_PROB)
}
