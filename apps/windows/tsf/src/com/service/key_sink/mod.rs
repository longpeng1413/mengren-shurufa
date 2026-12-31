//! `ITfKeyEventSink`：所有键先经 `OnTestKeyDown` 判吃不吃（[`TextService_Impl::would_eat`]，与 Router 的分派对齐），
//! 吃的键在 `OnKeyDown` 里转发给 Server 并按结果更新文档；单击中英切换键（`[shortcut] switch_mode`）的判定与保留键命中也在这里。
//! 上下文禁了键盘（密码框，见 [`context`](crate::com::context)）时没在组句的键一律放行。
//! 没在组句的数字在 Test 里先问 Server：Passthrough 不吃（原生投递），避免 `InsertTextAtSelection`
//! 在未设 `KEYBOARD_DISABLED` 的 `IS_NUMERIC_PASSWORD`（绿联等）里光标不前进导致倒序。

use std::time::Instant;

use windows::Win32::Foundation::{FALSE, LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{VK_BACK, VK_CAPITAL, VK_DELETE, VK_PACKET};
use windows::Win32::UI::TextServices::{ITfContext, ITfKeyEventSink_Impl};
use windows::core::{BOOL, GUID, Ref, Result};

use qingjian_ipc::protocol::{EditSignalKind, KeyEvent, KeyOutcome};

use super::TextService_Impl;
use super::next::Next;
use crate::client::KeyReply;
use crate::com::composition::preedit_string;
use crate::com::key::event::{
    digit_key, is_edit, is_letter, is_mode_letter, is_nav, to_key_event_with_modes,
};
use crate::com::key::preserved;
use crate::com::log::log;

impl ITfKeyEventSink_Impl for TextService_Impl {
    /// 失焦：把敲了一半的拼音原样落定（对应 macOS 的 `commitComposition`）。切窗口时这条回调不触发，
    /// 靠的是 [`crate::com::focus`]；两条路都汇到 [`TextService_Impl::set_focus`]，落定只有一份。
    fn OnSetFocus(&self, fforeground: BOOL) -> Result<()> {
        crate::com::ffi::ffi_guard_result(|| {
            self.set_focus(fforeground.as_bool());
            Ok(())
        })
    }

    /// 所有键（含之后被吃掉的）都先经过这里，Shift 单击的判定放在这一层。
    fn OnTestKeyDown(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        crate::com::ffi::ffi_guard_result(|| {
            let vk = wparam.0 as u32;
            if vk == u32::from(VK_PACKET.0) {
                return Ok(FALSE);
            }
            self.note_key_down(vk, lparam);
            if self.keyboard_disabled(&pic) {
                return Ok(FALSE);
            }
            let event = self.key_event(vk);
            if !self.shared.composing()
                && !self.shared.translating()
                && !event.modifiers.has_command_key()
                && let Some(kind) = edit_signal_kind(vk)
                && self.engine.borrow().is_some()
            {
                let supports_v10 = self
                    .input_settings
                    .get()
                    .is_some_and(|input| input.server_protocol >= 10);
                if supports_v10 {
                    let result = self
                        .engine
                        .borrow_mut()
                        .as_mut()
                        .map(|client| client.edit_signal(kind));
                    if let Some(Err(error)) = result {
                        crate::com::log::warn(format_args!("Could not send edit signal: {error}"));
                        self.disconnect_for_error(&error);
                    }
                } else if kind == EditSignalKind::Backspace {
                    let _ = self.query_key(&pic, event);
                }
            }
            if let Some(eat) = self.preflight_digit(&pic, event) {
                self.refresh_poll_timer();
                return Ok(eat.into());
            }
            let eat = self.would_eat_for_test(&event);
            self.refresh_poll_timer();
            Ok(eat.into())
        })
    }

    fn OnKeyDown(&self, pic: Ref<ITfContext>, wparam: WPARAM, lparam: LPARAM) -> Result<BOOL> {
        crate::com::ffi::ffi_guard_result(|| {
            let vk = wparam.0 as u32;
            if vk == u32::from(VK_PACKET.0) {
                return Ok(FALSE);
            }
            self.note_key_down(vk, lparam);
            if self.keyboard_disabled(&pic) {
                self.refresh_poll_timer();
                return Ok(FALSE);
            }
            let event = self.key_event(vk);
            if let Some(next) = self.pending_digit.borrow_mut().take() {
                let eaten = self.apply_key_outcome(pic, &event, next);
                self.refresh_poll_timer();
                return Ok(eaten.into());
            }
            let eaten = self.handle_key(pic, event);
            self.refresh_poll_timer();
            Ok(eaten.into())
        })
    }

    fn OnTestKeyUp(&self, _pic: Ref<ITfContext>, wparam: WPARAM, _lparam: LPARAM) -> Result<BOOL> {
        crate::com::ffi::ffi_guard_result(|| {
            let vk = wparam.0 as u32;
            if vk == u32::from(VK_PACKET.0) {
                return Ok(FALSE);
            }
            self.note_key_up(vk);
            self.refresh_poll_timer();
            Ok(FALSE)
        })
    }

    fn OnKeyUp(&self, _pic: Ref<ITfContext>, wparam: WPARAM, _lparam: LPARAM) -> Result<BOOL> {
        crate::com::ffi::ffi_guard_result(|| {
            let vk = wparam.0 as u32;
            if vk == u32::from(VK_PACKET.0) {
                return Ok(FALSE);
            }
            self.note_key_up(vk);
            self.refresh_poll_timer();
            Ok(FALSE)
        })
    }

    /// 保留键命中：切中英由 DLL 处理，翻译和组句中的 AI 联想转发给 Server。
    fn OnPreservedKey(&self, pic: Ref<ITfContext>, rguid: *const GUID) -> Result<BOOL> {
        crate::com::ffi::ffi_guard_result(|| {
            let guid = unsafe { crate::com::ffi::read_guid(rguid)? };
            log(format_args!("保留键命中 guid={guid:?}"));
            if self.keyboard_disabled(&pic) {
                return Ok(FALSE);
            }
            self.key_tap.cancel();
            if guid == preserved::GUID_PUNCTUATION {
                return Ok(
                    (self.punctuation_combo.get().is_some() && self.toggle_punctuation()).into(),
                );
            }
            if guid == preserved::GUID_SWITCH_MODE {
                self.set_english_mode(!self.mode_state.english());
                return Ok(true.into());
            }
            let combo = if guid == preserved::GUID_TRANSLATE {
                self.translate_combo.get()
            } else if guid == preserved::GUID_TRANSLATE_PANEL && !self.shared.composing() {
                self.translate_panel_combo.get()
            } else if guid == preserved::GUID_PREDICT && self.shared.composing() {
                self.predict_combo.get()
            } else if guid == preserved::GUID_TRADITIONAL {
                self.traditional_combo.get()
            } else {
                None
            };
            let Some(combo) = combo else {
                return Ok(FALSE);
            };
            let event = preserved::key_event(combo, self.mode_state.english());
            let eaten = self.forward_key(pic, event);
            if eaten {
                // 主键被吃，Alt 单独松开会让应用进菜单访问键模式、夺走焦点，刚开始的翻译评审随即被结束
                crate::com::key::mask::mask_menu_activation();
            }
            self.refresh_poll_timer();
            Ok(eaten.into())
        })
    }
}

impl TextService_Impl {
    /// 密码框登录场景原样投递按键，并在已连接时同步 Server 的隐私状态。
    fn keyboard_disabled(&self, pic: &Ref<ITfContext>) -> bool {
        let Ok(context) = pic.ok() else {
            return false;
        };
        use crate::com::context::{empty_context, keyboard_disabled_only};
        let empty = empty_context(context);
        let private = !empty && keyboard_disabled_only(context);
        if empty || private {
            self.pending_digit.borrow_mut().take();
            if empty {
                self.shared.clear_privacy();
                crate::com::composition::report_privacy(&self.engine, false);
            } else {
                self.shared.note_privacy(context, true);
            }
            self.shared.end_restricted_composition();
        }
        empty || private
    }

    fn key_event(&self, vk: u32) -> KeyEvent {
        to_key_event_with_modes(vk, self.mode_state.english(), self.mode_state.vietnamese())
    }

    fn note_key_down(&self, vk: u32, lparam: LPARAM) {
        if !is_shift_vk(vk)
            && self.key_tap.take_pending_shift()
            && self.mode_state.switch_keys().shift
        {
            self.switch_chinese_foreign();
        }
        self.key_tap
            .key_down(vk, lparam, self.mode_state.tap_keys());
    }

    fn note_key_up(&self, vk: u32) {
        if vk == u32::from(VK_CAPITAL.0) {
            self.mode_state.notify();
        }
        if self.key_tap.key_up(vk, self.mode_state.tap_keys()) {
            if is_shift_vk(vk) {
                if !self.mode_state.third_enabled() {
                    if self.mode_state.switch_keys().shift {
                        self.set_english_mode(!self.mode_state.english());
                    }
                } else if self.key_tap.double_shift(true) {
                    self.switch_foreign();
                }
            } else if self.mode_state.third_enabled() {
                self.switch_chinese_foreign();
            } else {
                self.set_english_mode(!self.mode_state.english());
            }
        }
    }

    pub(super) fn resolve_pending_shift(&self) {
        if !self.key_tap.resolve_shift() {
            return;
        }
        if !self.mode_state.switch_keys().shift {
            return;
        }
        self.switch_chinese_foreign();
    }

    /// 这个键吃不吃，与 Router 的分派对齐；`OnTestKeyDown` 用，无副作用。判定见 [`eats_key`]。
    ///
    /// 带 Ctrl/Alt/Win 只有组句中的「修饰键 + 数字」送 Server（译词 / 删候选）、面板翻译框里的 Ctrl+A 送 Server（全选），
    /// 其余归应用（翻译选中文字走保留键）；
    /// 字母只有「中文模式、没在组句、按住 Shift 的大写」归应用（`[general] shift_letter = "compose"` 时也吃，
    /// 让它起一段组句），其中 V / U / I 仍送 Server：双拼下是表达式 / 问字入口；
    /// 组句中功能键 / 方向键 / 可打印字符都吃；没在组句时数字 / 标点也先「测吃」送去转全角（中英各有一份开关），
    /// Server 不转的回 Passthrough 再放行；`?` 是问字前缀。
    /// 没在组句的数字另走 [`Self::preflight_digit`]：Passthrough 时 Test 就不吃。
    fn would_eat(&self, event: &KeyEvent) -> bool {
        if self.shared.text_box() && is_select_all(event) {
            return true;
        }
        let input = self.input_settings.get().unwrap_or_default();
        eats_key(
            event,
            self.shared.composing(),
            self.shared.translating(),
            input.shift_letter_compose,
            input.english_candidates,
        ) || (self.shared.composing()
            && input.predict.is_some_and(|combo| {
                event.virtual_key
                    == preserved::key_event(combo, self.mode_state.english()).virtual_key
                    && event.modifiers.chord() == combo.modifiers.into()
            }))
    }

    /// 断连退避窗口内与 [`eats_without_server`] 对齐，避免 Chromium/Electron 因 Test/Down 不一致出现死键盘。
    fn would_eat_for_test(&self, event: &KeyEvent) -> bool {
        let wants_eat = self.would_eat(event);
        if !wants_eat {
            return false;
        }
        let now = Instant::now();
        test_key_down_eat(
            KeyDownTestState {
                wants_eat,
                connected: self.engine.borrow().is_some(),
                can_attempt_reconnect: self.reconnect_backoff.get().can_attempt(now),
                composing: self.shared.composing(),
                translating: self.shared.translating(),
                grace_active: self.launch_grace_active(now),
            },
            event,
        )
    }

    fn launch_grace_active(&self, now: Instant) -> bool {
        match self.launch_grace_until.get() {
            Some(until) if now < until => true,
            Some(_) => {
                if !self.launch_grace_logged.get() {
                    self.launch_grace_logged.set(true);
                    crate::com::log::warn("Server startup grace period expired");
                }
                false
            }
            None => false,
        }
    }

    /// 没在组句的数字：在 Test 里先问 Server。
    ///
    /// - Passthrough（且无待上屏 / 组句）：返回 `Some(false)`——不吃，键原生进应用（绿联
    ///   `IS_NUMERIC_PASSWORD` 等未设 `KEYBOARD_DISABLED` 的框里，`InsertTextAtSelection` 光标不跟会倒序）；
    /// - Consumed（注音音节键等）：缓存结果并返回 `Some(true)`，`OnKeyDown` 再应用；
    /// - 不是这类键：返回 `None`，走普通 `would_eat`。
    fn preflight_digit(&self, pic: &Ref<ITfContext>, event: KeyEvent) -> Option<bool> {
        if self.shared.composing() || self.shared.translating() {
            return None;
        }
        if event.modifiers.has_command_key() {
            return None;
        }
        if !event.character.is_some_and(|c| c.is_ascii_digit()) {
            return None;
        }
        self.pending_digit.borrow_mut().take();
        if !self.ensure_connected() {
            // 与 eats_without_server 一致：断连时数字原样交给应用
            return Some(false);
        }
        let Some(next) = self.query_key(pic, event) else {
            return Some(false);
        };
        if digit_passthrough_native(&next) {
            log("数字 Passthrough，Test 放行给应用（不经 InsertTextAtSelection）");
            return Some(false);
        }
        *self.pending_digit.borrow_mut() = Some(next);
        Some(true)
    }

    /// 不吃的键绝不碰组句（否则光标一移，组句会把拼音重插到别处）。
    fn handle_key(&self, pic: Ref<ITfContext>, event: KeyEvent) -> bool {
        if !self.would_eat(&event) {
            return false;
        }
        self.forward_key(pic, event)
    }

    /// 把按键送给 Server 并按结果更新文档；返回吃不吃。
    fn forward_key(&self, pic: Ref<ITfContext>, event: KeyEvent) -> bool {
        // 没连上 Server（没起、刚重启、转发失败后的退避期）：只在「拉起宽限期」内吃「可能是在打拼音」的键，
        // 别让拼音字母漏进应用；宽限一过（Server 迟迟不来）就全放行——死键盘比漏字母难看，
        // 而且一律吃掉会表现为「按了没反应」（连不上时按 `-`、数字都没反应）。
        if !self.ensure_connected() {
            let grace = self.launch_grace_active(Instant::now());
            if eats_without_server(&event, grace) {
                return true;
            }
            let ch = event.character.filter(|c| !c.is_control());
            let insertable = !event.modifiers.has_command_key();
            if let Some(c) = abort_fallback_char(&event, ch, insertable) {
                self.update_document(pic, Some(c.to_string()), String::new());
                return true;
            }
            return false;
        }
        let Some(next) = self.query_key(&pic, event) else {
            return false;
        };
        self.apply_key_outcome(pic, &event, next)
    }

    /// 向 Server 问一次按键，在引擎借用里做完；调用方再按 [`Next`] 更新文档。
    fn query_key(&self, pic: &Ref<ITfContext>, event: KeyEvent) -> Option<Next> {
        let was_composing = self.shared.composing() || self.shared.has_composition();
        let context = pic.ok().ok();
        let cached = context.and_then(|context| {
            self.shared.set_last_context(Some(context.clone()));
            self.shared.privacy(context)
        });
        let privacy = key_privacy(cached);
        let response = {
            let mut guard = self.engine.borrow_mut();
            let client = guard.as_mut()?;
            (|| {
                client.set_private(privacy)?;
                if self.shared.take_server_stale() {
                    client.commit()?;
                }
                client.key(event)
            })()
        };
        Some(match response {
            Ok(KeyReply::Result(response)) => {
                // 「只在候选窗口」模式应用里不放行内拼音（那一行由 Server 画在候选窗口顶部）。
                let preedit = if response.frame.preedit_mode.inline() {
                    preedit_string(&response.frame)
                } else {
                    String::new()
                };
                self.shared.follow_frame(&response.frame);
                self.shared
                    .candidate_list()
                    .show(&response.frame, pic.ok().ok());
                // 翻译评审的任何键都结束评审（Server 侧已同步结束）。
                self.shared.set_translating(false);
                let consumed = matches!(response.outcome, KeyOutcome::Consumed);
                Next::Document {
                    commit: response.commit,
                    preedit,
                    consumed,
                }
            }
            Ok(KeyReply::NeedSelection { request }) => {
                log(format_args!(
                    "翻译选中文字：Server 请读选区 request={request}"
                ));
                Next::ReadSelection { request }
            }
            Err(error) => {
                crate::com::log::warn(format_args!("Could not forward key event: {error}"));
                self.disconnect_for_error(&error);
                Next::Abort { was_composing }
            }
        })
    }

    /// 按 Server 结果更新文档或交还应用；返回吃不吃。
    fn apply_key_outcome(&self, pic: Ref<ITfContext>, event: &KeyEvent, next: Next) -> bool {
        // OnTestKeyDown 已声明吃的可打印字符，Server 放行时由输入法自己插入：退回应用的话，企业微信 /
        // 微信 / notepad++ 这类自绘输入框会把它丢掉。功能键（无字符）仍交给应用。
        // 数字 Passthrough 已在 [`Self::preflight_digit`] 里 Test 不吃，一般走不到这里；若仍落到
        // 此臂（有待上屏前缀等），无前缀的数字继续交还应用，不经 InsertTextAtSelection。
        let passthrough_char = event.character.filter(|c| !c.is_control());
        // 带 Ctrl / Alt / Win 的组合（翻译保留键）放行时仍交还应用，别把热键的字母插进文档。
        let insertable = !event.modifiers.has_command_key();
        match (next, passthrough_char) {
            (
                Next::Document {
                    consumed: false,
                    commit,
                    preedit,
                },
                Some(c),
            ) if insertable && preedit.is_empty() => {
                if passthrough_digit_to_app(c, commit.as_deref()) {
                    return false;
                }
                let mut text = commit.unwrap_or_default();
                text.push(c);
                self.update_document(pic, Some(text), String::new());
                true
            }
            // 放行的功能键：Server 没动缓冲区，交还应用（应用处理这个键时光标可能会移）。
            (
                Next::Document {
                    consumed: false, ..
                },
                _,
            ) => false,
            (
                Next::Document {
                    commit, preedit, ..
                },
                _,
            ) => {
                self.update_document(pic, commit, preedit);
                true
            }
            // 读选区是异步的：先吃掉这个键，选区文本在回调里发给 Server。
            (Next::ReadSelection { request }, _) => {
                self.read_selection(pic, request);
                true
            }
            (Next::Abort { was_composing }, ch) => {
                match abort_action(
                    was_composing,
                    self.shared.has_composition(),
                    event,
                    ch,
                    insertable,
                ) {
                    AbortAction::ClearAndConsume { clear_inline } => {
                        if clear_inline {
                            self.update_document(pic, None, String::new());
                        }
                        true
                    }
                    AbortAction::InsertFallback(c) => {
                        self.update_document(pic, Some(c.to_string()), String::new());
                        true
                    }
                    AbortAction::PassThrough => false,
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AbortAction {
    ClearAndConsume { clear_inline: bool },
    InsertFallback(char),
    PassThrough,
}

#[derive(Debug, Clone, Copy)]
struct KeyDownTestState {
    wants_eat: bool,
    connected: bool,
    can_attempt_reconnect: bool,
    composing: bool,
    translating: bool,
    grace_active: bool,
}

fn abort_action(
    was_composing: bool,
    has_composition: bool,
    event: &KeyEvent,
    ch: Option<char>,
    insertable: bool,
) -> AbortAction {
    if was_composing || has_composition {
        AbortAction::ClearAndConsume {
            clear_inline: has_composition,
        }
    } else if let Some(c) = abort_fallback_char(event, ch, insertable) {
        AbortAction::InsertFallback(c)
    } else {
        AbortAction::PassThrough
    }
}

fn test_key_down_eat(state: KeyDownTestState, event: &KeyEvent) -> bool {
    if !state.wants_eat {
        return false;
    }
    if !state.connected && !state.can_attempt_reconnect && !state.composing && !state.translating {
        return eats_without_server(event, state.grace_active);
    }
    true
}

/// Server 回的数字结果能否在 Test 阶段直接放行（不吃、不 InsertText）。
fn digit_passthrough_native(next: &Next) -> bool {
    matches!(
        next,
        Next::Document {
            consumed: false,
            commit,
            preedit,
        } if preedit.is_empty() && commit.as_ref().is_none_or(|text| text.is_empty())
    ) || matches!(next, Next::Abort { .. })
}

fn abort_fallback_char(event: &KeyEvent, ch: Option<char>, insertable: bool) -> Option<char> {
    let c = ch?;
    (insertable && !passthrough_digit_to_app(c, None) && !eats_without_server(event, true))
        .then_some(c)
}

/// Server 回 Passthrough 的 ASCII 数字：无待上屏前缀时真正交还应用，不走 `InsertTextAtSelection`。
fn passthrough_digit_to_app(c: char, commit: Option<&str>) -> bool {
    c.is_ascii_digit() && commit.is_none_or(|text| text.is_empty())
}

/// 连不上 Server 时这个键吃不吃。`grace_active` 是拉起宽限是否还在（见 [`Self::forward_key`] 的调用处）。
///
/// 只有「中文模式下可能是拼音」的字母要吃掉：漏进应用会变成一串字母，比什么都不出更难看——
/// 但只在宽限期内吃：宽限说明自启拉起已在路上，一两秒内就该恢复。标点 / 数字（会话外本来就走
/// Passthrough 交给应用）与英文模式、Caps 亮着时敲的字母都放行——一律吃掉会表现为「按了没反应」，
/// 而且连日志都不留（这就是「中文模式按 `-` 偶发无反应」的成因：断连到重连成功之间的键全被吞了）。
fn eats_without_server(event: &KeyEvent, grace_active: bool) -> bool {
    grace_active
        && !event.modifiers.has_command_key()
        && is_letter(event.virtual_key)
        && !(event.modifiers.caps || event.modifiers.english_mode)
}

/// Ctrl+A：面板停在翻译框时交给 Server 全选框里的字。
fn is_select_all(event: &KeyEvent) -> bool {
    let modifiers = event.modifiers;
    event.virtual_key == 0x41 && modifiers.ctrl && !modifiers.alt && !modifiers.win
}

/// 这个键吃不吃（[`TextService_Impl::would_eat`] 的纯逻辑，便于单测）。
///
/// - 翻译评审中一律吃，交给 Server 定接受 / 取消；
/// - 带 Ctrl / Alt / Win：只有组句中的「修饰键 + 数字」吃（译词 / 删候选），其余归应用（翻译选中文字走保留键）；
/// - 没在组句时 Caps 亮着、或英文模式而这个应用不给英文候选（`english_candidates`）：字母归应用。
///   Server 对它们本来就只是原样上屏，吃了反而让应用收不到按键——Photoshop 画布上的 W / H / V 快捷键就这样失灵；
/// - 字母只有「中文模式、没在组句、按住 Shift 的大写」归应用，其中 V / U / I 仍吃：双拼下是表达式 / 问字入口。
///   `[general] shift_letter = "compose"`（Server 经 [`InputSettings`](qingjian_ipc::protocol::InputSettings) 下发）时这种大写也吃：送去 Core 起一段组句，
///   `⇧C` 接 `pan` 才能出「C盘」；组句一开始，后面的 Shift 字母本来就被 `composing` 兜住；
/// - 组句中功能键 / 方向键 / 可打印字符都吃；
/// - 没在组句时数字 / 标点也先「测吃」送去转全角（中英各有一份开关），Server 不转的回 Passthrough 再放行；`?` 是问字前缀。
fn eats_key(
    event: &KeyEvent,
    composing: bool,
    translating: bool,
    shift_letter_compose: bool,
    english_candidates: bool,
) -> bool {
    if translating {
        return true;
    }
    let modifiers = event.modifiers;
    if modifiers.has_command_key() {
        return composing && digit_key(event.virtual_key);
    }
    let vk = event.virtual_key;
    if is_letter(vk) {
        if modifiers.vietnamese_mode {
            return true;
        }
        if !composing && (modifiers.caps || (modifiers.english_mode && !english_candidates)) {
            return false;
        }
        return modifiers.caps
            || modifiers.english_mode
            || !modifiers.shift
            || composing
            || shift_letter_compose
            || is_mode_letter(vk);
    }
    if composing {
        return is_edit(vk) || is_nav(vk) || event.character.is_some_and(|c| !c.is_control());
    }
    if modifiers.vietnamese_mode {
        return is_edit(vk) || event.character.is_some_and(|c| !c.is_control());
    }
    event
        .character
        .is_some_and(|c| c.is_ascii_punctuation() || c.is_ascii_digit())
}

fn is_shift_vk(vk: u32) -> bool {
    matches!(vk, 0x10 | 0xA0 | 0xA1)
}

fn edit_signal_kind(vk: u32) -> Option<EditSignalKind> {
    if vk == u32::from(VK_BACK.0) {
        Some(EditSignalKind::Backspace)
    } else if vk == u32::from(VK_DELETE.0) {
        Some(EditSignalKind::Delete)
    } else {
        None
    }
}

// 未确认的可编辑上下文按普通输入排队，避免异步复位清掉首键。
fn key_privacy(cached: Option<bool>) -> bool {
    cached == Some(true)
}

#[cfg(test)]
mod tests;
