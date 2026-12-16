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
            other => other,
        })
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
        commit.push_str(&self.engine.commit_voice(text));
        self.refresh(commit)
    }
}
