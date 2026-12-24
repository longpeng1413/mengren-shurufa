//! 翻译窗消息队列在窗口分发返回后处理，避免持有界面状态触发模态回调。

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use qingjian_platform::windows_text::tr;
use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
use windows::Win32::UI::WindowsAndMessaging::{
    PostQuitMessage, SW_RESTORE, SetForegroundWindow, ShowWindow, WM_ACTIVATE, WM_CLOSE,
    WM_COMMAND, WM_SIZE, WM_TIMER,
};

use super::card::{CARD_CLOSE, CARD_COMMAND, CARD_ENGAGE, CARD_RESIZE};
use super::speech::{MM_MCINOTIFY, Outcome, VOICE_IN};
use super::{
    CARD_CANCEL_HOVER, CARD_IN, EVENTS, SOURCE, STATUS, TEXT_IN, TOGGLE, Window, incoming,
};

impl Window {
    pub(super) fn events(&mut self) {
        while let Some((msg, param, extra)) = EVENTS.with_borrow_mut(VecDeque::pop_front) {
            match msg {
                WM_TIMER => {
                    self.sync_lookup_config(false);
                    if self
                        .hidden
                        .is_some_and(|at| at.elapsed() >= Duration::from_secs(600))
                        && !self.lookup.selection
                        && self.lookup.hover == qingjian_platform::HoverMode::Off
                        && !self.card.borrow().visible()
                    {
                        unsafe { PostQuitMessage(0) };
                    } else {
                        let closing = self.card.borrow().watch_outside_click();
                        if !closing {
                            let translated = {
                                let mut card = self.card.borrow_mut();
                                if card.model.tick(Instant::now()) {
                                    card.render();
                                    true
                                } else {
                                    false
                                }
                            };
                            if translated {
                                self.card_translated();
                            }
                            if let Some(Outcome::Failed) = self.speech.tick() {
                                self.set(STATUS, tr("speech_online_failed"));
                            }
                        }
                        // 原文一变译文就清空，所以译文由空变有就是新结果到了
                        let waiting = self.model.output.is_empty();
                        if self.model.tick(Instant::now()) {
                            self.render();
                            if waiting && !self.model.output.is_empty() {
                                self.fit(false);
                            }
                        }
                    }
                }
                WM_SIZE => self.layout(),
                WM_COMMAND => self.command(param),
                WM_CLOSE => self.hide(),
                VOICE_IN => {
                    if let Some(Outcome::Failed) = self.speech.online_ready() {
                        self.set(STATUS, tr("speech_online_failed"));
                    }
                }
                MM_MCINOTIFY => {
                    if let Some(Outcome::Failed) =
                        self.speech.online_notify(param as u32, extra as u32)
                    {
                        self.set(STATUS, tr("speech_online_failed"));
                    }
                }
                WM_ACTIVATE => {
                    self.speech.refresh();
                    self.render();
                }
                TEXT_IN => {
                    if let Some(text) = incoming::take() {
                        self.receive(text);
                    }
                }
                CARD_IN => {
                    if let Some(request) = incoming::take_card() {
                        self.show_card(request);
                    }
                }
                CARD_CANCEL_HOVER => self.cancel_hover_card(param as u32, extra != 0),
                CARD_COMMAND => self.card_command(param),
                CARD_CLOSE => self.close_card(),
                CARD_ENGAGE => {
                    self.hover_state.on_engaged();
                    self.card.borrow_mut().engage();
                }
                CARD_RESIZE => self.card.borrow_mut().resize_visible(param == 0),
                TOGGLE => unsafe {
                    if param == 1 {
                        self.hide();
                    } else {
                        self.hidden = None;
                        self.speech.refresh();
                        self.render();
                        let _ = ShowWindow(self.hwnd, SW_RESTORE);
                        let _ = SetForegroundWindow(self.hwnd);
                        let _ = SetFocus(Some(self.controls[SOURCE]));
                    }
                },
                _ => {}
            }
        }
    }
}
