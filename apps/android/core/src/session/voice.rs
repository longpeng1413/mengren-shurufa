//! 语音：识别结果上屏（各种识别方式共用），以及 Rust 侧识别方（云端、离线模型）的录音进出。

use qingjian_core::{NoTranscriber, Transcriber, TranscriptEvent, VoiceCalibrationConfig};
use qingjian_learning::{VoiceCorrectionStore, load_voice_lexicon};

use super::Session;
use crate::frame::Frame;
use crate::voice::VoiceSettings;

impl Session {
    /// 按设置页「语音识别」那份换识别方；`None`（没配）退回 `NoTranscriber`。
    pub fn set_voice(&mut self, settings: Option<&VoiceSettings>) {
        crate::voice::set_active_offline(settings.and_then(VoiceSettings::offline));
        let calib = settings.map_or_else(
            VoiceCalibrationConfig::default,
            VoiceSettings::calibration_config,
        );
        self.engine.set_voice_calibration(calib);
        let transcriber = settings.map_or_else(
            || Box::new(NoTranscriber) as Box<dyn Transcriber>,
            VoiceSettings::transcriber,
        );
        self.set_transcriber(transcriber);
    }

    /// 从用户目录热重载语音专属词库与自动学习表。
    pub fn reload_voice_lexicon(&mut self) {
        self.engine
            .set_voice_lexicon(load_voice_lexicon(&self.user_dir));
        self.engine
            .set_voice_learner(Box::new(VoiceCorrectionStore::open(&self.user_dir)));
    }

    /// 换识别方；不用 Rust 侧识别时是 `NoTranscriber`。
    pub fn set_transcriber(&mut self, transcriber: Box<dyn Transcriber>) {
        self.transcriber.cancel();
        self.transcriber = transcriber;
    }

    /// Rust 侧的识别方能不能用；壳据此决定走不走这条路。
    pub fn voice_available(&self) -> bool {
        !self.engine.is_private() && self.transcriber.available()
    }

    pub fn voice_start(&mut self, sample_rate: u32) {
        if self.engine.is_private() {
            return;
        }
        let hotwords = self
            .engine
            .voice_hotwords(qingjian_core::Engine::DEFAULT_VOICE_HOTWORDS);
        self.transcriber.set_hotwords(&hotwords);
        self.transcriber.start(sample_rate);
    }

    pub fn voice_feed(&mut self, samples: &[i16]) {
        if self.engine.is_private() {
            return;
        }
        self.transcriber.feed(samples);
    }

    pub fn voice_finish(&mut self) {
        if self.engine.is_private() {
            return;
        }
        self.transcriber.finish();
    }

    pub fn voice_cancel(&mut self) {
        self.transcriber.cancel();
    }

    pub fn poll_voice(&mut self) -> Option<TranscriptEvent> {
        if self.engine.is_private() {
            return None;
        }
        let event = self.transcriber.poll()?;
        Some(match event {
            TranscriptEvent::Partial(text) => {
                TranscriptEvent::Partial(self.engine.preview_voice(&text))
            }
            TranscriptEvent::Final(text) => {
                let trimmed = text.trim();
                if qingjian_core::is_meaningful_voice_text(trimmed) {
                    TranscriptEvent::Final(trimmed.to_owned())
                } else {
                    TranscriptEvent::Final(String::new())
                }
            }
            other => other,
        })
    }

    /// 只读语音校准（不写本地历史、统计与自学习追踪，供远程直输电脑使用）。
    pub fn preview_voice(&self, text: &str) -> String {
        if self.engine.is_private() || !qingjian_core::is_meaningful_voice_text(text) {
            return String::new();
        }
        let calibrated = self.engine.preview_voice(text);
        if qingjian_core::is_meaningful_voice_text(&calibrated) {
            calibrated
        } else {
            String::new()
        }
    }

    /// 识别出的一段文字上屏：Core 转繁体、记历史与统计。组句中（壳没先落下）把敲的字母原样落在前面。
    pub fn commit_voice(&mut self, text: &str) -> Frame {
        if self.engine.is_private() {
            return self.refresh(String::new());
        }
        let mut commit = if self.engine.composition().is_empty() {
            String::new()
        } else {
            self.engine.take_raw()
        };
        if let Some(kana) = &mut self.kana {
            commit.push_str(&kana.hiragana());
            kana.clear();
        }
        if qingjian_core::is_meaningful_voice_text(text) {
            let calibrated = self.engine.commit_voice(text);
            if qingjian_core::is_meaningful_voice_text(&calibrated) {
                commit.push_str(&calibrated);
            }
        }
        self.refresh(commit)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use qingjian_core::{
        Candidate, CandidateKind, Engine, Transcriber, TranscriptEvent, VoiceLearner, VoiceLexicon,
    };
    use qingjian_dictionary::Dictionary;

    use crate::session::Session;

    #[derive(Default)]
    struct SpyVoiceLearner(Arc<Mutex<Vec<(String, String)>>>);

    impl VoiceLearner for SpyVoiceLearner {
        fn record_correction(&mut self, wrong: &str, right: &str) -> u32 {
            self.0
                .lock()
                .unwrap()
                .push((wrong.to_owned(), right.to_owned()));
            1
        }
        fn active_rules(&self) -> Vec<(String, String)> {
            Vec::new()
        }
    }

    struct OneEvent(Option<TranscriptEvent>);
    impl Transcriber for OneEvent {
        fn available(&self) -> bool {
            true
        }
        fn start(&mut self, _: u32) {}
        fn feed(&mut self, _: &[i16]) {}
        fn finish(&mut self) {}
        fn cancel(&mut self) {}
        fn poll(&mut self) -> Option<TranscriptEvent> {
            self.0.take()
        }
    }

    #[test]
    fn preview_voice_calibrates_readonly_without_polluting_trace_and_filters_noise() {
        let dict = Dictionary::parse("梦\tmeng\t500\n猛\tmeng\t500\n人\tren\t900\n").unwrap();
        let spy = SpyVoiceLearner::default();
        let records = Arc::clone(&spy.0);
        let mut engine = Engine::new(dict).with_voice_learner(Box::new(spy));
        engine.set_voice_lexicon(VoiceLexicon::parse("扣得 => Claude\n"));
        let mut session = Session::new(engine, PathBuf::new(), PathBuf::new(), PathBuf::new());

        // 只读校准应执行规则替换，但不写入本地 voice_trace（退格重打不触发误学）
        assert_eq!(session.preview_voice("打开梦人用扣得"), "打开梦人用Claude");
        session.note_backspace();
        session.note_backspace();
        let cand = Candidate {
            text: "猛人".to_owned(),
            kind: CandidateKind::Chinese,
            syllables: vec!["meng".to_owned(), "ren".to_owned()],
            reading: None,
            translation: None,
            aux_code: None,
        };
        session.engine.commit(&cand);
        assert!(records.lock().unwrap().is_empty());

        // 噪声和孤立标点在 preview / poll / commit 三处均被拦截
        assert_eq!(session.preview_voice("ㄱ."), "");
        assert_eq!(session.preview_voice("。"), "");
        assert_eq!(session.commit_voice("ㄱ.").commit, "");
        assert_eq!(session.commit_voice("。").commit, "");

        session.set_transcriber(Box::new(OneEvent(Some(TranscriptEvent::Final(
            "ㄱ.".to_owned(),
        )))));
        assert_eq!(
            session.poll_voice(),
            Some(TranscriptEvent::Final(String::new()))
        );
    }

    #[test]
    fn android_phrase_book_newest_voice_entries_stay_in_top_16_hotwords() {
        let dir =
            std::env::temp_dir().join(format!("qj-android-voice-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut book = qingjian_learning::PhraseBook::open(&dir);
        for i in 1..=20 {
            book.add_voice_rule(&format!("热词{i:02}")).unwrap();
        }
        // `PhraseBook::add_voice_rule` 使用 `insert(0, ...)`，最后加入的「热词20」在头部 index 0
        let mut engine = Engine::new(Dictionary::default());
        crate::assembly::load_phrases(&mut engine, &dir);
        let hotwords = engine.voice_hotwords(Engine::DEFAULT_VOICE_HOTWORDS);
        assert_eq!(hotwords.len(), 16);
        assert_eq!(hotwords[0], "热词20");
        assert_eq!(hotwords[15], "热词05");
        assert!(!hotwords.iter().any(|w| w == "热词01"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
