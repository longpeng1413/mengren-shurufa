//! 接上 bamboo-slip：建界面、处理消息、后台任务完成时叫醒。

use std::sync::Arc;
use std::time::Instant;

use bamboo_slip::taffy::NodeId;
use bamboo_slip::{App, FamilyList, FamilyTable, Key, RenderError, TextPainter, Ui, Waker};

use super::{SIZES, Settings};

use crate::i18n::tr;
use crate::jobs::model_download::Pack;
use crate::library::{self, Library};
use crate::message::{FieldId, Message, Popup, SizeKind};
use crate::page_id::PageId;
use crate::stats::Stats;
use crate::system::action::{self, Action};
use crate::system::fonts;
use crate::view;

impl App for Settings {
    type Message = Message;

    fn view(
        &self,
        ui: &mut Ui<Message>,
        scale: f32,
        size: (u32, u32),
    ) -> Result<NodeId, RenderError> {
        view::view(ui, self, scale, size)
    }

    fn update(&mut self, message: Message) -> bool {
        let armed = self.armed.take();
        let remove_armed = self.remove_armed.take();
        let voice_remove_armed = std::mem::take(&mut self.voice_remove_armed);
        if !matches!(
            message,
            Message::Run(_)
                | Message::ImportConfig
                | Message::ExportConfig
                | Message::TestCloud
                | Message::VoiceTest
                | Message::VoiceDownloadModel
                | Message::CheckUpdate
                | Message::InstallUpdate
                | Message::DownloadModel(_)
                | Message::Import(_)
                | Message::VocabularyExport(_)
                | Message::ImportPhrases
                | Message::ExportPhrases
        ) {
            self.notice = None;
        }
        match message {
            Message::Page(page) => {
                // 输入框在别的页上会直接消失、收不到失焦，这里补存
                for id in FieldId::ALL {
                    self.commit(id);
                }
                self.page = page;
                self.set_recording(None);
                self.close_phrase();
                self.remove_armed = None;
                self.voice_remove_armed = false;
                self.reload();
                if page == PageId::Dictionaries {
                    self.library = Library::scan();
                }
                if page == PageId::Input {
                    self.library.rescan_schemes();
                }
                if page == PageId::Stats {
                    self.stats = Some(Stats::load(&self.config.general));
                }
                if page == PageId::Vocabulary {
                    self.open_vocabulary();
                }
                if page == PageId::Voice {
                    self.refresh_voice_stats();
                }
            }
            Message::SystemCtrlSpace(on) => self.set_ctrl_space(on),
            Message::Record(shortcut) => self.set_recording(Some(shortcut)),
            Message::StopRecording => self.set_recording(None),
            Message::Recorded(shortcut, press) => match shortcut.accept(&press, &self.config) {
                Ok(value) if shortcut.taken(&value, &self.config) => {
                    self.notice = Some((shortcut.title(), tr("shortcut.hotkey_taken").to_owned()));
                }
                Ok(value) => {
                    let (section, key) = shortcut.config_key();
                    self.write(section, key, value);
                    if shortcut == crate::shortcut::Shortcut::Voice {
                        self.write("voice", "hotkey", "shortcut");
                    }
                    self.set_recording(None);
                }
                Err(reason) => self.notice = Some((shortcut.title(), reason)),
            },
            Message::ResetShortcuts => self.reset_shortcuts(),
            Message::OpenPhrase(index) => self.open_phrase(index),
            Message::SetPhraseKind(kind) => {
                if let Some(editor) = self.phrase.as_mut() {
                    editor.kind = kind;
                    editor.error = None;
                }
            }
            Message::SavePhrase => self.save_phrase(false),
            Message::DeletePhrase => {
                let confirmed = self
                    .phrase
                    .as_ref()
                    .is_some_and(|editor| editor.confirm_delete);
                if confirmed {
                    self.save_phrase(true);
                } else if let Some(editor) = self.phrase.as_mut() {
                    editor.confirm_delete = true;
                }
            }
            Message::ClosePhrase => self.close_phrase(),
            Message::TogglePhrase(index) => {
                let mut list = self.config.custom_phrases.clone();
                if let Some(phrase) = list.get_mut(index) {
                    phrase.enabled = !phrase.enabled;
                    self.write_phrases(&list).unwrap_or_else(|error| {
                        self.notice = Some(("phrases", error));
                    });
                }
            }
            Message::ImportPhrases => self.import_phrases(),
            Message::ExportPhrases => self.export_phrases(),
            Message::ImportConfig => self.import_config(),
            Message::ExportConfig => self.export_config(),
            Message::Import(kind) => {
                match self
                    .import
                    .start(kind, self.code_target(), self.waker.clone())
                {
                    Ok(true) => {
                        self.notice = Some((kind.slot(), tr("common.importing").to_owned()))
                    }
                    Ok(false) => {}
                    Err(error) => self.notice = Some((kind.slot(), error)),
                }
            }
            Message::Remove(kind, stem) => {
                if let Err(error) = library::remove(kind, &stem) {
                    self.notice = Some((kind.slot(), error));
                }
                self.library = Library::scan();
            }
            Message::ModeKey(key, letter) => {
                let mode = self.config.shortcut.mode.sanitized();
                let (current, other, other_key) = if key == "expression" {
                    (mode.expression, mode.question, "question")
                } else {
                    (mode.question, mode.expression, "expression")
                };
                if letter == other {
                    self.write("shortcut", other_key, current.to_string());
                }
                self.write("shortcut", key, letter.to_string());
            }
            Message::VocabularyView(_)
            | Message::VocabularyLanguage(_)
            | Message::VocabularyDay(_)
            | Message::VocabularyFilter(_)
            | Message::VocabularySort(_)
            | Message::VocabularyPage(_)
            | Message::VocabularyKnown(..)
            | Message::VocabularyRemove(_)
            | Message::VocabularyClear
            | Message::VocabularyExport(_) => self.vocabulary_message(message),
            Message::Edit(id, edit) => {
                if id == FieldId::VocabularySearch
                    && let Some(vocabulary) = self.vocabulary.as_mut()
                {
                    vocabulary.page = 0;
                }
                if let Some(copied) = self
                    .fields
                    .get_mut(&id)
                    .and_then(|field| field.apply(&edit))
                {
                    bamboo_slip::set_clipboard(&copied);
                }
            }
            Message::CancelUpdate => self.update_install.cancel(),
            Message::InstallUpdate => {
                if let Some(offer) = self.update.available(&self.config.update) {
                    match self.update_install.start(
                        offer,
                        self.config.update.channel,
                        self.waker.clone(),
                    ) {
                        Ok(()) => {
                            self.notice = Some(("update", tr("update.downloading").to_owned()))
                        }
                        Err(error) => self.notice = Some(("update", error)),
                    }
                }
            }
            Message::CheckUpdate => {
                if !self.update.running() {
                    let started = self.update.start(&self.config.update, self.waker.clone());
                    self.notice = Some((
                        "update",
                        started
                            .err()
                            .unwrap_or_else(|| tr("about.checking").to_owned()),
                    ));
                }
            }
            Message::DownloadModel(model) => {
                if let Err(error) = self.download.start(model, self.waker.clone()) {
                    self.notice = Some(("download", error));
                }
            }
            Message::CancelDownload => self.download.cancel(),
            Message::UseModel(model) => self.use_model(model),
            Message::RemoveModel(model) => {
                if remove_armed != Some(model) {
                    self.remove_armed = Some(model);
                } else if let Some(pack) = Pack::of(model) {
                    // 先关掉再删，输入法不会去读删了一半的目录
                    if self.config.model.name == model {
                        self.use_model(None);
                    }
                    if let Err(error) = pack.remove() {
                        self.notice = Some(("download", error));
                    }
                }
            }
            Message::Commit(id) => self.commit(id),
            Message::Cancel(id) => self.reset_field(id),
            Message::ShowRelayToken => {
                if self.relay_token_visible {
                    self.reset_field(FieldId::RelayToken);
                    return true;
                }
                #[cfg(windows)]
                if let Some(secret) = qingjian_platform::member::load_relay_secret() {
                    self.fields
                        .insert(FieldId::RelayToken, bamboo_slip::TextEdit::new(secret));
                    self.relay_token_visible = true;
                }
            }
            Message::ClearRelayToken =>
            {
                #[cfg(windows)]
                if qingjian_platform::member::clear_relay_secret().is_ok() {
                    self.write(
                        "clipboard",
                        "relay_revision",
                        uuid::Uuid::new_v4().to_string(),
                    );
                    self.reset_field(FieldId::RelayToken);
                    self.notice = Some(("relay", tr("relay.cleared").to_owned()));
                }
            }
            Message::TestCloud => {
                if !self.cloud_test.running() {
                    let text = match self
                        .cloud_test
                        .start(&self.config.predict, self.waker.clone())
                    {
                        Ok(()) => tr("cloud.testing").to_owned(),
                        Err(error) => error,
                    };
                    self.notice = Some(("cloud", text));
                }
            }
            Message::VoiceTest => self.voice_test(),
            Message::VoiceDownloadModel => {
                let root = self.voice_model_root();
                let kind = qingjian_voice_offline::OfflineModelKind::from_id(
                    &self.config.voice.offline_model,
                );
                let proxy = self.config.predict.proxy.clone();
                match self
                    .voice_download
                    .start(&root, kind, &proxy, self.waker.clone())
                {
                    Ok(()) => {
                        self.notice = Some(("voice", tr("voice.downloading").to_owned()));
                    }
                    Err(error) => self.notice = Some(("voice", error)),
                }
            }
            Message::VoiceCancelDownload => {
                self.voice_download.cancel();
                self.notice = Some(("voice", tr("voice.download_cancelled").to_owned()));
            }
            Message::VoiceRemoveModel => {
                if !voice_remove_armed {
                    self.voice_remove_armed = true;
                } else {
                    let root = self.voice_model_root();
                    let kind = qingjian_voice_offline::OfflineModelKind::from_id(
                        &self.config.voice.offline_model,
                    );
                    match crate::jobs::voice::remove_model(&root, kind) {
                        Ok(()) => {
                            self.voice_download.clear_finished();
                            self.notice = Some(("voice", tr("voice.model_removed").to_owned()))
                        }
                        Err(error) => self.notice = Some(("voice", error)),
                    }
                }
            }
            Message::VoiceClearKey => match self.clear_voice_key() {
                Ok(()) => {
                    self.reset_field(FieldId::VoiceApiKey);
                    self.notice = Some(("voice", tr("voice.key_cleared").to_owned()));
                }
                Err(error) => self.notice = Some(("voice", error)),
            },
            Message::VoiceClearGeminiKey => match self.clear_voice_gemini_key() {
                Ok(()) => {
                    self.reset_field(FieldId::VoiceGeminiApiKey);
                    self.notice = Some(("voice", tr("voice.key_cleared").to_owned()));
                }
                Err(error) => self.notice = Some(("voice", error)),
            },
            Message::Set(section, key, value) => {
                self.menu = None;
                self.write(section, key, value);
                if section == "voice" && key == "offline_model" {
                    self.voice_download.clear_finished();
                }
                if section == "voice" && key == "gemini_model" {
                    self.reset_field(FieldId::VoiceGeminiModel);
                }
            }
            Message::SetList(section, key, values) => self.write_list(section, key, &values),
            Message::SetCodeRule(key, value) => {
                if let Some(id) = self.config.general.code() {
                    self.write(&format!("code.{id}"), key, value);
                }
            }
            Message::OpenMenu(popup) => {
                if popup == Popup::Font && self.fonts.is_none() {
                    self.fonts = Some(fonts::families());
                }
                self.menu = Some(popup);
            }
            Message::CloseMenu => self.menu = None,
            Message::Size(kind, delta) => {
                let value = (self.size(kind) + delta as f32).clamp(*SIZES.start(), *SIZES.end());
                let key = match kind {
                    SizeKind::Candidate => "candidate_font_size",
                    SizeKind::Annotation => "annotation_font_size",
                };
                self.write("general", key, f64::from(value));
            }
            Message::ResetSizes => {
                self.write("general", "candidate_font_size", 0.0);
                self.write("general", "annotation_font_size", 0.0);
            }
            Message::Run(action) => {
                // 清空要点两下：第一下只是把按钮换成确认
                if matches!(
                    action,
                    Action::ClearInputLog | Action::ClearClipboard | Action::ClearVoiceLearned
                ) && armed != Some(action)
                {
                    self.armed = Some(action);
                    self.notice = None;
                } else {
                    self.notice = action.run(&self.path).map(|text| (action.slot(), text));
                    if let Ok(config) = qingjian_platform::Config::load(&self.path) {
                        self.config = config;
                    }
                    if matches!(action, Action::ClearVoiceLearned | Action::OpenVoiceLearned) {
                        self.refresh_voice_stats();
                    }
                }
            }
            Message::ExcludeClipboardApp => self.exclude_clipboard_app(),
            Message::ToggleSources => self.sources_open = !self.sources_open,
            Message::StatsCloud(cloud) => self.stats_cloud = cloud,
            Message::Search(edit) => {
                self.search.edit.apply(&edit);
                if !self.search.active() {
                    self.search.index = None;
                } else if self.search.index.is_none() {
                    self.search.index = Some(view::index(self));
                }
                self.search.refresh();
            }
            Message::SearchFirst => {
                if !self.search.hits.is_empty() {
                    return self.update(Message::Jump(0));
                }
            }
            Message::ClearSearch => self.search.clear(),
            Message::OpenDoc(url) => {
                if let Err(error) = action::open(&url) {
                    tracing::warn!(%error, url, "打开文档失败");
                }
            }
            Message::Jump(index) => {
                if let Some(hit) = self.search.hits.get(index).cloned() {
                    self.update(Message::Page(hit.page));
                    self.spotlight(hit.key);
                }
            }
            Message::Quit => {
                self.set_recording(None);
                return false;
            }
        }
        true
    }

    fn setup(&mut self, text: &mut TextPainter) {
        let mut table = FamilyTable::new(FamilyList::system());
        self.serif = table.intern(&FamilyList(vec![
            "Songti SC".to_owned(),
            "SimSun".to_owned(),
            "Noto Serif CJK SC".to_owned(),
        ]));
        text.use_families(&Arc::new(table));
    }

    fn set_waker(&mut self, waker: Waker) {
        self.waker = Some(waker);
    }

    fn wake(&mut self) -> bool {
        let mut changed = self.search.expire(Instant::now());
        if let Some(result) = self.update_install.finish() {
            let message = match result.and_then(|path| crate::system::installer::launch(&path)) {
                Ok(()) => tr("update.installing").to_owned(),
                Err(error) => error,
            };
            self.notice = Some(("update", message));
            changed = true;
        }
        if self.update_install.running() {
            changed = true;
        }
        if let Some(text) = self.cloud_test.finish() {
            self.notice = Some(("cloud", text));
            changed = true;
        }
        if let Some(outcome) = self.voice_test.finish() {
            let text = match outcome {
                Ok(message) => message,
                Err(message) => message,
            };
            self.notice = Some(("voice", text));
            changed = true;
        }
        // 离线模型下载：周期性推进进度、结束后收起任务
        changed |= self.voice_download.tick();
        match self.voice_download.finished() {
            crate::jobs::voice::DownloadFinished::Done => {
                self.notice = Some(("voice", tr("voice.model_ready").to_owned()));
                changed = true;
            }
            crate::jobs::voice::DownloadFinished::Cancelled
            | crate::jobs::voice::DownloadFinished::Failed => {
                changed = true;
            }
            crate::jobs::voice::DownloadFinished::None => {}
        }
        if let Some(report) = self.import.finish() {
            self.imported(report);
            changed = true;
        }
        // 下载线程每报一次进度都叫醒一次，重画进度条
        changed |= self.download.stage().is_some();
        if let Some(model) = self.download.finished() {
            // 下好了直接用上它：用户点下载就是想用
            self.use_model(Some(model));
        }
        if let Some(text) = self.update.finish(&self.config.update) {
            self.notice = Some(("update", text));
            changed = true;
        }
        changed
    }

    fn set_system_dark(&mut self, dark: bool) {
        self.system_dark = dark;
    }

    /// 切回设置窗口时重扫输入方案：用户多半是刚在访达 / 资源管理器里往 `schemes/` 放了方案。
    fn set_active(&mut self, active: bool) {
        if !active {
            if self.recording.is_some() {
                self.set_recording(None);
            }
            if self.relay_token_visible {
                self.reset_field(FieldId::RelayToken);
            }
        }
        if active {
            if let Ok(config) = qingjian_platform::Config::load(&self.path)
                && config.predict != self.config.predict
            {
                self.config = config;
                for id in FieldId::ALL {
                    self.reset_field(id);
                }
            }
            self.library.rescan_schemes();
            self.reload();
        }
    }

    fn spotlight(&self) -> Option<Key> {
        self.search.spotlight.map(|(key, _)| key)
    }
}
