//! 取词：划词卡片的弹出与按钮、翻译窗口顶部的「取词…」菜单（划词翻译、弹出卡片时自动朗读外文两个开关）。
//! 开关写进配置文件 `[lookup]`，Server 热加载后按新设置显示「译」图标。
//! 自动朗读读外文那一边：英文单词与外文句子读原文，中文等译文回来后读译文。

use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use qingjian_platform::{Config, HoverMode, LookupConfig, dirs, windows_text::tr};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VIRTUAL_KEY, VK_CONTROL, VK_LCONTROL, VK_LWIN, VK_MENU, VK_RCONTROL, VK_RWIN,
    VK_SHIFT,
};

use super::card::{CLOSE, COPY, LOOP, OPEN, SPEAK_RESULT, SPEAK_SOURCE};
use super::incoming::{self, CardRequest, CardTrigger};
use super::speech::Side;
use super::{LOOKUP, STATUS, Window};

/// 词卡发音用的语言（美式英语，与卡片上的美式音标一致）。
const WORD_VOICE: &str = "en";

/// 「取词…」菜单里悬停三项的起始下标与对应方式。
const HOVER_ITEM: usize = 3;
const HOVERS: [HoverMode; 3] = [HoverMode::Off, HoverMode::Ctrl, HoverMode::Always];

const LOOKUP_SYNC_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Default)]
pub(super) struct HoverCardState {
    cancelled_epoch: u32,

    active_epoch: Option<u32>,
}

impl HoverCardState {
    pub(super) fn allow_show(
        &self,
        trigger: CardTrigger,
        mode: HoverMode,
        ctrl_only_held: bool,
    ) -> bool {
        let CardTrigger::Hover { epoch } = trigger else {
            return true;
        };
        if mode == HoverMode::Off {
            return false;
        }
        if epoch != 0 && epoch <= self.cancelled_epoch {
            return false;
        }
        if mode == HoverMode::Ctrl && !ctrl_only_held {
            return false;
        }
        true
    }

    pub(super) fn on_shown(&mut self, trigger: CardTrigger) {
        self.active_epoch = match trigger {
            CardTrigger::Selection => None,
            CardTrigger::Hover { epoch } => Some(epoch),
        };
    }

    pub(super) fn on_engaged(&mut self) {
        self.active_epoch = None;
    }

    pub(super) fn on_closed(&mut self) {
        self.active_epoch = None;
    }

    pub(super) fn cancel(&mut self, epoch: u32, pending_only: bool) -> bool {
        if epoch > self.cancelled_epoch {
            self.cancelled_epoch = epoch;
        }
        if pending_only {
            return false;
        }
        let should_close = self
            .active_epoch
            .is_some_and(|active| active == 0 || epoch == 0 || active <= epoch);
        if should_close {
            self.active_epoch = None;
        }
        should_close
    }

    pub(super) fn is_hover_active(&self) -> bool {
        self.active_epoch.is_some()
    }
}

pub(super) fn read_config_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn reload_lookup_if_changed(
    path: &Path,
    stamp: &mut Option<(SystemTime, u64)>,
    lookup: &mut LookupConfig,
    force: bool,
) -> bool {
    let Some(current) = read_config_stamp(path) else {
        return false;
    };
    if !force && *stamp == Some(current) {
        return false;
    }
    let Ok(config) = Config::load(path) else {
        return false;
    };
    *stamp = Some(current);
    let changed = *lookup != config.lookup;
    *lookup = config.lookup;
    changed
}

fn ctrl_only_held() -> bool {
    let down = |key: VIRTUAL_KEY| unsafe { GetAsyncKeyState(i32::from(key.0)) < 0 };
    let ctrl = down(VK_LCONTROL) || down(VK_RCONTROL) || down(VK_CONTROL);
    let other = down(VK_SHIFT) || down(VK_MENU) || down(VK_LWIN) || down(VK_RWIN);
    ctrl && !other
}

impl Window {
    pub(super) fn sync_lookup_config(&mut self, force: bool) {
        if !force && self.lookup_sync_at.elapsed() < LOOKUP_SYNC_INTERVAL {
            return;
        }
        self.lookup_sync_at = Instant::now();
        let Some(path) = self.lookup_config_path.as_deref() else {
            return;
        };
        if reload_lookup_if_changed(path, &mut self.lookup_config_stamp, &mut self.lookup, force) {
            tracing::debug!(
                selection = self.lookup.selection,
                auto_speak = self.lookup.auto_speak,
                hover = self.lookup.hover.key(),
                "lookup config hot reloaded"
            );
            if self.lookup.hover == HoverMode::Off && self.hover_state.is_hover_active() {
                self.close_card();
            }
            if self.lookup.selection || self.lookup.hover != HoverMode::Off {
                self.card.borrow_mut().preload();
            }
        }
    }

    pub(super) fn cancel_hover_card(&mut self, epoch: u32, pending_only: bool) {
        incoming::discard_pending_hover(epoch);
        if self.hover_state.cancel(epoch, pending_only) {
            tracing::debug!(epoch, "closing active hover card on cancel");
            self.close_card();
        }
    }

    /// Server 请求在 `(x, y)` 弹卡片；`Hover` 为悬停取词卡片（不抢焦点，鼠标走开或取消即收）。
    pub(super) fn show_card(&mut self, request: CardRequest) {
        self.sync_lookup_config(true);
        if !self
            .hover_state
            .allow_show(request.trigger, self.lookup.hover, ctrl_only_held())
        {
            tracing::debug!(
                trigger = ?request.trigger,
                mode = self.lookup.hover.key(),
                "hover card rejected by terminal gate"
            );
            return;
        }
        if self.card_speech {
            self.speech.stop();
            self.card_speech = false;
        }
        self.speech.refresh();
        let label = self.loop_label();
        let mut card = self.card.borrow_mut();
        card.set_loop_label(&label);
        let word = card.show(
            request.x,
            request.y,
            request.text,
            self.model.language,
            request.trigger.is_hover(),
        );
        let empty = card.text.is_empty();
        self.hover_state.on_shown(request.trigger);
        tracing::info!(
            word = word.is_some(),
            empty,
            auto_speak = self.lookup.auto_speak,
            "lookup card shown"
        );
        if !self.lookup.auto_speak || empty {
            return;
        }
        let (source, _) = card.model.voices();
        let (text, language) = match word {
            Some(word) => (word, WORD_VOICE),
            None if source != "zh" => (card.text.clone(), source),
            None => {
                card.read_when_translated = true;
                return;
            }
        };
        drop(card);
        self.auto_read(Side::Source, &text, language);
    }

    /// 卡片的译文到了：原文是中文且开着自动朗读，就读译文。
    pub(super) fn card_translated(&mut self) {
        let mut card = self.card.borrow_mut();
        if card.read_when_translated && !card.model.output.is_empty() {
            card.read_when_translated = false;
            let (_, language) = card.model.voices();
            let text = card.model.output.clone();
            drop(card);
            self.auto_read(Side::Result, &text, &language);
        }
    }

    /// 收起卡片；卡片发起的朗读（含循环的下一遍）一并停掉，主窗口自己在读的不动。
    pub(super) fn close_card(&mut self) {
        self.hover_state.on_closed();
        self.card.borrow_mut().hide();
        if self.card_speech {
            self.speech.stop();
            self.card_speech = false;
        }
    }

    fn auto_read(&mut self, side: Side, text: &str, language: &str) {
        if self.card.borrow().visible()
            && (self.card_speech || !self.speech.busy())
            && self.speech.readable(language)
        {
            self.card_speech = true;
            let spoken = self.speech.read(side, text, language);
            tracing::info!(ok = spoken.is_ok(), language, "lookup card auto read");
        }
    }

    pub(super) fn card_command(&mut self, param: usize) {
        // 只认按钮的点击（BN_CLICKED 为 0），文本框的通知不管
        if param >> 16 != 0 {
            return;
        }
        self.hover_state.on_engaged();
        self.card.borrow_mut().engage();
        match param & 0xffff {
            CLOSE => self.close_card(),
            SPEAK_SOURCE => {
                let (text, language) = {
                    let card = self.card.borrow();
                    match &card.word {
                        Some(word) => (word.word.clone(), WORD_VOICE),
                        None => (card.text.clone(), card.model.voices().0),
                    }
                };
                self.card_speech = true;
                if self.speech.read(Side::Source, &text, language).is_err() {
                    tracing::warn!("card speech failed");
                }
            }
            SPEAK_RESULT => {
                let (text, language) = {
                    let card = self.card.borrow();
                    (card.model.output.clone(), card.model.voices().1)
                };
                self.card_speech = true;
                if self.speech.read(Side::Result, &text, &language).is_err() {
                    tracing::warn!("card speech failed");
                }
            }
            COPY => self.card.borrow().copy(),
            LOOP => {
                let (owner, anchor) = {
                    let card = self.card.borrow();
                    (card.hwnd, card.loop_anchor())
                };
                self.loop_menu(owner, anchor);
            }
            OPEN => {
                let text = self.card.borrow().text.clone();
                self.close_card();
                self.receive(text);
            }
            _ => {}
        }
    }

    /// 「取词…」菜单：划词翻译、自动朗读两个开关（选中就反过来），分隔线下是悬停取词三选一。
    pub(super) fn lookup_menu(&mut self) {
        self.sync_lookup_config(true);
        let labels = [
            tr("lookup_selection"),
            tr("lookup_auto_speak"),
            "",
            tr("lookup_hover_off"),
            tr("lookup_hover_ctrl"),
            tr("lookup_hover_always"),
        ];
        let mut checked: Vec<usize> = [self.lookup.selection, self.lookup.auto_speak]
            .iter()
            .enumerate()
            .filter_map(|(index, on)| on.then_some(index))
            .collect();
        checked.push(
            HOVER_ITEM
                + HOVERS
                    .iter()
                    .position(|m| *m == self.lookup.hover)
                    .unwrap_or(0),
        );
        match self.menu(LOOKUP, &labels, &checked) {
            Some(0) => self.set_lookup("selection", !self.lookup.selection),
            Some(1) => self.set_lookup("auto_speak", !self.lookup.auto_speak),
            Some(index) if index >= HOVER_ITEM => {
                if let Some(&mode) = HOVERS.get(index - HOVER_ITEM) {
                    self.set_hover(mode);
                }
            }
            _ => {}
        }
    }

    fn set_hover(&mut self, mode: HoverMode) {
        let saved = dirs::config_path()
            .ok_or_else(|| "no config directory".to_owned())
            .and_then(|path| {
                Config::set_value(&path, "lookup", "hover", mode.key())
                    .map_err(|error| error.to_string())
            });
        if let Err(error) = saved {
            tracing::warn!(%error, "hover lookup setting could not be saved");
            self.set(STATUS, tr("lookup_save_failed"));
            return;
        }
        self.lookup.hover = mode;
        self.lookup_config_stamp = self
            .lookup_config_path
            .as_deref()
            .and_then(read_config_stamp);
        if mode == HoverMode::Off && self.hover_state.is_hover_active() {
            self.close_card();
        }
        if mode != HoverMode::Off {
            self.card.borrow_mut().preload();
        }
    }

    fn set_lookup(&mut self, key: &str, value: bool) {
        let saved = dirs::config_path()
            .ok_or_else(|| "no config directory".to_owned())
            .and_then(|path| {
                Config::set_bool(&path, "lookup", key, value).map_err(|error| error.to_string())
            });
        if let Err(error) = saved {
            tracing::warn!(%error, key, "lookup setting could not be saved");
            self.set(STATUS, tr("lookup_save_failed"));
            return;
        }
        match key {
            "selection" => {
                self.lookup.selection = value;
                if value {
                    self.card.borrow_mut().preload();
                }
            }
            _ => self.lookup.auto_speak = value,
        }
        self.lookup_config_stamp = self
            .lookup_config_path
            .as_deref()
            .and_then(read_config_stamp);
    }
}

#[cfg(test)]
mod tests {
    use super::{HoverCardState, read_config_stamp, reload_lookup_if_changed};
    use crate::window::incoming::CardTrigger;
    use qingjian_platform::{HoverMode, LookupConfig};

    #[test]
    fn hover_cancel_watermark_blocks_out_of_order_requests_and_respects_scope() {
        let mut state = HoverCardState::default();
        assert!(!state.cancel(5, true));
        assert!(!state.allow_show(CardTrigger::Hover { epoch: 5 }, HoverMode::Always, false));
        assert!(!state.allow_show(CardTrigger::Hover { epoch: 4 }, HoverMode::Always, false));
        assert!(state.allow_show(CardTrigger::Hover { epoch: 6 }, HoverMode::Always, false));
        assert!(state.allow_show(CardTrigger::Selection, HoverMode::Off, false));

        assert!(!state.allow_show(CardTrigger::Hover { epoch: 6 }, HoverMode::Off, true));
        assert!(!state.allow_show(CardTrigger::Hover { epoch: 6 }, HoverMode::Ctrl, false));
        assert!(state.allow_show(CardTrigger::Hover { epoch: 6 }, HoverMode::Ctrl, true));

        state.on_shown(CardTrigger::Hover { epoch: 6 });
        assert!(!state.cancel(6, true), "PendingOnly keeps visible card");
        assert!(state.is_hover_active());
        assert!(state.cancel(6, false), "AllHover closes visible card");
        assert!(!state.is_hover_active());

        state.on_shown(CardTrigger::Hover { epoch: 7 });
        state.on_engaged();
        assert!(!state.cancel(7, false), "engaged card is not auto-closed");

        state.on_shown(CardTrigger::Selection);
        assert!(!state.cancel(99, false), "selection card is never closed");
    }

    #[test]
    fn lookup_config_hot_sync_picks_up_disabled_auto_speak_and_hover() {
        let dir = std::env::temp_dir().join(format!(
            "qingjian-translator-lookup-sync-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("config.toml");

        std::fs::write(
            &path,
            "[lookup]\nselection = true\nauto_speak = true\nhover = \"ctrl\"\n",
        )
        .expect("write initial config");

        let mut stamp = read_config_stamp(&path);
        let mut lookup = LookupConfig {
            selection: true,
            auto_speak: true,
            hover: HoverMode::Ctrl,
        };
        assert!(!reload_lookup_if_changed(
            &path,
            &mut stamp,
            &mut lookup,
            false
        ));

        std::fs::write(
            &path,
            "[lookup]\nselection = false\nauto_speak = false\nhover = \"off\"\n",
        )
        .expect("write updated config");

        assert!(reload_lookup_if_changed(
            &path,
            &mut stamp,
            &mut lookup,
            true
        ));
        assert!(!lookup.selection);
        assert!(!lookup.auto_speak);
        assert_eq!(lookup.hover, HoverMode::Off);

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir(&dir);
    }
}
