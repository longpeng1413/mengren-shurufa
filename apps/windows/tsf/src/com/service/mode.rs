//! 中 / 英模式：全局一份，存在 Server 那边，所有应用共用。
//! 用户在这里切了就报给 Server（[`TextService_Impl::set_english_mode`]）；激活、得到焦点和每隔几拍的轮询
//! 向 Server 取当前模式跟上（[`TextService_Impl::sync_mode_from_server`]）。切模式先把组着的内容落定；
//! 指示器走语言栏按钮 + 转换模式 compartment；用户点任务栏中 / 英由 compartment 回调反向同步。
//! 切换键与内置英文模式开关由 Server 经协议下发（[`TextService_Impl::apply_input_settings`]），DLL 不读配置文件。

use std::time::Instant;

use windows::Win32::UI::TextServices::{ITfKeystrokeMgr, ITfLangBarItemMgr};
use windows::core::Interface;

use qingjian_ipc::SwitchKeys;
use qingjian_ipc::protocol::InputSettings;

use super::TextService_Impl;
use super::connection::DisconnectReason;
use crate::com::key::preserved;
use crate::com::log::log;
use crate::com::mode::{self, ModeButton, ModeState, sink};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum ModeSyncState {
    #[default]
    Synced,
    LocalDirty {
        english: bool,
        vietnamese: bool,
    },
}

/// 激活后多久内忽略系统写回的转换模式：msctf 在 TIP 激活后约 200–300 ms 会把 profile 存的
/// 转换模式写回 compartment，不忽略的话它会被当成用户点了任务栏、改掉全局模式。
pub(super) const CONVERSION_RESTORE_GUARD: std::time::Duration =
    std::time::Duration::from_millis(1200);

impl TextService_Impl {
    /// 应用中英模式的两项设置：激活时与配置变更时都走这里。
    ///
    /// 内置英文模式开关在运行中翻转时，语言栏的中 / 英按钮与转换模式回调跟着登记 / 撤掉（激活时由 `Activate`
    /// 自己按开关登记，这里只管激活之后的变化），设置窗口改完不用切走再切回输入法。
    pub(super) fn apply_mode_settings(&self, english_mode: bool, switch_keys: SwitchKeys) {
        let was_enabled = self.mode_state.enabled();
        let third = self
            .input_settings
            .get()
            .map_or(qingjian_ipc::ThirdInputMethod::Off, |input| {
                input.double_shift_input
            });
        self.mode_state
            .set_settings(english_mode, switch_keys, third);
        if !english_mode {
            self.mode_sync.set(ModeSyncState::Synced);
            if self.mode_state.english() {
                self.mode_state.set_english(false);
                self.refresh_mode_indicator();
            }
        }
        if was_enabled != english_mode && self.is_active() {
            if english_mode {
                log("打开了内置英文模式：登记中 / 英按钮");
                self.add_lang_bar_item();
                self.advise_mode_sinks();
            } else {
                log("关掉了内置英文模式：撤掉中 / 英按钮");
                self.unadvise_mode_sinks();
                self.remove_lang_bar_item();
            }
        }
        self.sync_switch_preserved_key(switch_keys.ctrl_alt_space);
    }

    /// `Activate` 是否已经走完（[`super::ACTIVE`] 在它末尾才设）。
    fn is_active(&self) -> bool {
        super::ACTIVE
            .try_with(|active| active.try_borrow().is_ok_and(|value| value.is_some()))
            .unwrap_or(false)
    }

    /// 应用 Server 下发的按键行为设置：`OpenSession` 的回包给一次，之后每一拍 `SyncMode` 也都带着。
    /// 值没变就什么都不做，所以设置窗口改完在下一拍（约 320 ms）生效，不用切走再切回输入法。
    pub(super) fn apply_input_settings(&self, input: InputSettings) {
        // 获焦可能早于 Activate；与标点键一样，只有登记成功才记住组合，下一拍可补登记。
        self.sync_punctuation_key(input.toggle_punctuation);
        self.sync_traditional_key(input.toggle_traditional);
        if self.predict_combo.get() != input.predict
            && let Some(thread_mgr) = self.thread_mgr.borrow().clone()
            && let Ok(keystroke) = thread_mgr.cast::<ITfKeystrokeMgr>()
        {
            if let Some(combo) = self.predict_combo.take() {
                preserved::unregister(&keystroke, &preserved::GUID_PREDICT, combo);
            }
            if let Some(combo) = input.predict {
                match preserved::register(
                    &keystroke,
                    self.client_id.get(),
                    &preserved::GUID_PREDICT,
                    combo,
                    "AI 联想（青简）",
                ) {
                    Ok(()) => {
                        self.predict_combo.set(Some(combo));
                        log(format_args!("AI 联想快捷键已登记为保留键: {combo}"));
                    }
                    Err(error) => log(format_args!("登记 AI 联想快捷键失败: {error}")),
                }
            }
        }
        if self.input_settings.replace(Some(input)) == Some(input) {
            return;
        }
        log(format_args!(
            "按键行为设置：中英切换键 {}，内置英文模式 {}，Shift 字母进组句 {}，英文候选 {}",
            input.switch_mode.describe(),
            input.english_mode,
            input.shift_letter_compose,
            input.english_candidates
        ));
        self.apply_mode_settings(input.english_mode, input.switch_mode);
    }

    /// 简繁组合由 Server 下发，热加载后撤旧键、登记新键。
    fn sync_traditional_key(&self, combo: Option<qingjian_ipc::KeyCombo>) {
        if self.traditional_combo.get() == combo {
            return;
        }
        let Some(thread_mgr) = self.thread_mgr.borrow().clone() else {
            return;
        };
        let Ok(keystroke) = thread_mgr.cast::<ITfKeystrokeMgr>() else {
            return;
        };
        if let Some(old) = self.traditional_combo.take() {
            preserved::unregister_traditional(&keystroke, old);
        }
        if let Some(combo) = combo {
            match preserved::register_traditional(&keystroke, self.client_id.get(), combo) {
                Ok(()) => {
                    self.traditional_combo.set(Some(combo));
                    log(format_args!("简繁切换快捷键已登记为保留键: {combo}"));
                }
                Err(error) => log(format_args!("登记简繁切换键失败: {error}")),
            }
        }
    }

    /// Ctrl + Alt + Space 是组合键、走 TSF 保留键（与「翻译选中文字」同一套）；没勾就撤掉登记，免得白占着。
    fn sync_switch_preserved_key(&self, want: bool) {
        if want == self.switch_preserved.get() {
            return;
        }
        let Some(thread_mgr) = self.thread_mgr.borrow().clone() else {
            return;
        };
        let Ok(keystroke) = thread_mgr.cast::<ITfKeystrokeMgr>() else {
            return;
        };
        if want {
            match preserved::register_switch_mode(&keystroke, self.client_id.get()) {
                Ok(()) => {
                    self.switch_preserved.set(true);
                    log("中英切换键 Ctrl + Alt + Space 已登记为保留键");
                }
                Err(error) => log(format_args!("登记 Ctrl + Alt + Space 切换键失败: {error}")),
            }
        } else {
            preserved::unregister_switch_mode(&keystroke);
            self.switch_preserved.set(false);
        }
    }

    /// 停用时撤掉 Ctrl + Alt + Space 的保留键登记。
    pub(super) fn drop_switch_preserved_key(&self, keystroke: &ITfKeystrokeMgr) {
        if self.switch_preserved.replace(false) {
            preserved::unregister_switch_mode(keystroke);
        }
    }

    pub(super) fn has_dirty_mode(&self) -> bool {
        matches!(self.mode_sync.get(), ModeSyncState::LocalDirty { .. })
    }

    pub(super) fn flush_dirty_mode(&self) -> bool {
        let ModeSyncState::LocalDirty {
            english,
            vietnamese,
        } = self.mode_sync.get()
        else {
            return true;
        };
        let result = self
            .engine
            .borrow_mut()
            .as_mut()
            .map(|client| client.mode_changed(english, vietnamese));
        match result {
            Some(Ok(())) => {
                self.mode_sync.set(ModeSyncState::Synced);
                true
            }
            Some(Err(error)) => {
                log(format_args!(
                    "上报中英模式失败，保留本地待同步状态: {error}"
                ));
                self.disconnect(DisconnectReason::TransientIo);
                false
            }
            None => false,
        }
    }

    pub(super) fn apply_local_mode_change(
        &self,
        update_compartments: bool,
        mutate: impl FnOnce(&ModeState),
    ) -> bool {
        if !self.mode_state.enabled() {
            return false;
        }
        self.commit_pending();
        mutate(&self.mode_state);
        if update_compartments {
            self.refresh_mode_indicator();
        } else {
            self.mode_state.notify();
        }
        let english = self.mode_state.english();
        let vietnamese = self.mode_state.vietnamese();
        log(if english {
            "切到英文模式"
        } else if vietnamese {
            "切到越南语模式"
        } else {
            "切到中文模式"
        });
        self.mode_sync.set(ModeSyncState::LocalDirty {
            english,
            vietnamese,
        });
        self.flush_dirty_mode();
        true
    }

    pub(super) fn set_english_mode(&self, english: bool) {
        if !self.mode_state.enabled() {
            if english {
                log("内置英文模式已关闭，忽略切到英文");
            }
            return;
        }
        self.apply_local_mode_change(true, |state| state.set_english(english));
    }

    pub(super) fn switch_chinese_foreign(&self) {
        self.apply_local_mode_change(true, ModeState::switch_chinese_foreign);
    }

    pub(super) fn switch_foreign(&self) {
        self.apply_local_mode_change(true, ModeState::switch_foreign);
    }

    pub(super) fn adopt_mode(&self, english: bool, vietnamese: Option<bool>) {
        if self.has_dirty_mode() {
            return;
        }
        let vietnamese = vietnamese.unwrap_or_else(|| self.mode_state.vietnamese());
        if (english != self.mode_state.english() || vietnamese != self.mode_state.vietnamese())
            && self.switch_mode(english)
        {
            if vietnamese && self.mode_state.third_enabled() {
                self.mode_state.set_vietnamese(true);
            }
            self.refresh_mode_indicator();
        }
    }

    pub(super) fn sync_mode_from_server(&self) {
        if !self.flush_dirty_mode() {
            return;
        }
        let reply = self
            .engine
            .borrow_mut()
            .as_mut()
            .map(|client| client.sync_mode(false));
        match reply {
            Some(Ok(reply)) => {
                self.apply_input_settings(reply.input);
                self.apply_indicator_state(reply.indicator);
                if let Some(english) = reply.english {
                    self.adopt_mode(english, reply.vietnamese);
                }
            }
            Some(Err(error)) => {
                log(format_args!("同步中英模式失败，断开，下一键重连: {error}"));
                self.disconnect(DisconnectReason::TransientIo);
            }
            None => {}
        }
    }

    // OnChange 回写 compartment 报 0x8000FFFF。
    fn follow_system_mode(&self, english: bool) {
        self.apply_local_mode_change(false, |state| state.set_english(english));
    }

    /// 两条路共用：先把组着的内容原样落定，再改状态。返回是否真的改了。
    ///
    /// 配置关掉了内置英文模式时什么都不做——切换键、语言栏按钮、悬浮状态条、任务栏转换模式四条入口
    /// 都汇到这里，一处拦住就再也进不了英文模式（见 issue #81）。
    fn switch_mode(&self, english: bool) -> bool {
        if !self.mode_state.enabled() {
            if english {
                log("内置英文模式已关闭，忽略切到英文");
            }
            return false;
        }
        self.commit_pending();
        self.mode_state.set_english(english);
        log(if english {
            "切到英文模式"
        } else {
            "切到中文模式"
        });
        true
    }

    /// 语言栏按钮换图标，写转换模式与输入法开关两条 compartment：开关跟着模式走（中文开、英文关），
    /// 系统的 Ctrl + Space 翻的就是它，对上了才能一按就切。
    pub(super) fn refresh_mode_indicator(&self) {
        self.mode_state.notify();
        let english = self.mode_state.english();
        if let Some(thread_mgr) = self.thread_mgr.borrow().as_ref() {
            mode::set_indicator(thread_mgr, self.client_id.get(), english);
            mode::set_keyboard_open(thread_mgr, self.client_id.get(), !english);
        }
    }

    /// 本线程得到 / 失去键盘焦点。失去：先把敲了一半的拼音原样落定。
    ///
    /// 切到别的应用（命令行、终端这类抢焦点的窗口）时 `ITfKeyEventSink::OnSetFocus` 不触发，
    /// 走的是 `ITfThreadFocusSink::OnKillThreadFocus`（见 [`crate::com::focus`]），两条路都进这里。
    /// 那边也落定的原因是：不落定的话拼音留在 Server 缓冲里，切回**同一个**应用时 Server 认作
    /// 同一会话、`ensure_focus` 不清缓冲，接着敲就接在旧拼音后面，候选窗口也一直挂着。
    /// 组句中才真有东西要落定（`commit_pending` 自己会判），没在组句时这条是空转。
    pub(super) fn set_focus(&self, foreground: bool) {
        if !foreground {
            self.key_tap.reset();
            self.commit_pending();
            crate::com::composition::report_privacy(&self.engine, false);
            self.shared.set_context_reported(false);
            self.shared.clear_privacy();
        }
        self.set_thread_focus(foreground);
        if foreground {
            self.sync_focused_document_privacy();
        }
        self.refresh_poll_timer();
    }

    /// 同线程内文档上下文焦点发生变化：立即同步新上下文的阶段 1 隐私熔断状态，并按最新聚焦状态启停 `WM_TIMER`。
    pub(super) fn handle_document_focus_changed(&self) {
        if crate::com::poll::in_foreground(self.shared.foreground()) {
            self.sync_focused_document_privacy();
        }
        self.refresh_poll_timer();
    }

    fn sync_focused_document_privacy(&self) {
        let document = self
            .thread_mgr
            .borrow()
            .as_ref()
            .and_then(|m| unsafe { m.GetFocus().ok()?.GetTop().ok() });
        match document {
            Some(document) if !crate::com::context::empty_context(&document) => {
                if crate::com::context::keyboard_disabled_only(&document) {
                    self.shared.note_privacy(&document, true);
                    self.shared.end_restricted_composition();
                } else {
                    crate::com::edit::refresh_privacy(
                        &document,
                        self.client_id.get(),
                        self.shared.clone(),
                    );
                }
            }
            _ => {
                self.shared.clear_privacy();
                crate::com::composition::report_privacy(&self.engine, false);
                self.shared.end_restricted_composition();
            }
        }
    }

    /// 根据当前激活、焦点上下文、组句/翻译与待定按键状态动态启停 `WM_TIMER`。
    pub(super) fn refresh_poll_timer(&self) {
        self.refresh_poll_timer_with_active(self.is_active());
    }

    pub(super) fn refresh_poll_timer_with_active(&self, active: bool) {
        if self.poll_timer.borrow().is_none() {
            return;
        }
        let has_focused_context = crate::com::poll::in_foreground(self.shared.foreground())
            && self
                .thread_mgr
                .borrow()
                .as_ref()
                .and_then(|m| unsafe { m.GetFocus().ok()?.GetTop().ok() })
                .is_some_and(|doc| !crate::com::context::empty_context(&doc));
        let demand = crate::com::poll::PollDemand {
            active: active && !crate::com::process_exiting(),
            composing_or_translating: self.shared.composing() || self.shared.translating(),
            pending_shift_or_indicator: self.key_tap.has_pending_shift()
                || self.indicator_stale.get(),
            has_focused_context,
        };
        if let Some(timer) = self.poll_timer.borrow().as_ref() {
            timer.reconcile(demand);
        }
    }

    pub(super) fn set_thread_focus(&self, foreground: bool) {
        if self.shared.foreground() == foreground {
            return;
        }
        self.shared.set_foreground(foreground);
        // AdviseKeyEventSink 会在 Activate 尚未准备好 thread_mgr 时同步获焦；连接由 Activate 随后补上。
        if foreground && self.thread_mgr.borrow().is_some() {
            let was_connected = self.engine.borrow().is_some();
            if !self.ensure_connected() {
                return;
            }
            if self.has_dirty_mode() {
                self.flush_dirty_mode();
            } else if was_connected {
                self.sync_mode_from_server();
            }
        }
    }

    pub(super) fn report_mode(&self) {
        let english = self.mode_state.english();
        let vietnamese = self.mode_state.vietnamese();
        let result = self
            .engine
            .borrow_mut()
            .as_mut()
            .map(|client| client.mode_changed(english, vietnamese));
        if let Some(Err(error)) = result {
            log(format_args!("上报中英模式失败: {error}"));
            self.disconnect(DisconnectReason::TransientIo);
        }
    }

    /// 挂上「转换模式」与「输入法开 / 关」的回调。
    pub(super) fn advise_mode_sinks(&self) {
        let Some(thread_mgr) = self.thread_mgr.borrow().clone() else {
            return;
        };
        *self.mode_sinks.borrow_mut() = sink::advise(&thread_mgr);
    }

    pub(super) fn unadvise_mode_sinks(&self) {
        sink::unadvise(std::mem::take(&mut *self.mode_sinks.borrow_mut()));
    }

    /// 用户在任务栏点了中 / 英：读回 `NATIVE` 位，与当前不同才跟着切（相同是自己那次写触发的，防回环）。
    ///
    /// 激活后的最初一瞬不算：那时 msctf 在把 profile 存的转换模式写回来，不是用户操作。
    pub(super) fn sync_from_conversion_mode(&self) {
        if let Some(until) = self.conversion_guard_until.get()
            && Instant::now() < until
        {
            log("激活后忽略一次系统写回的转换模式（msctf 的 profile 恢复，不是用户操作）");
            return;
        }
        let Some(thread_mgr) = self.thread_mgr.borrow().clone() else {
            return;
        };
        let Ok(compartment) = mode::conversion_compartment(&thread_mgr) else {
            return;
        };
        let english = mode::is_english(&compartment);
        if english != self.mode_state.english() {
            log(format_args!(
                "转换模式变了（任务栏 / 系统快捷键），english={english}"
            ));
            self.follow_system_change(english);
        }
    }

    /// 系统的「输入法/非输入法切换」（缺省 Ctrl + Space）翻了输入法开关：关 = 英文、开 = 中文，与微软拼音一致。
    /// 这个热键的 Space 被系统截走，按着的 Ctrl 抬起时别再当成单击。
    pub(super) fn sync_from_keyboard_open(&self) {
        self.key_tap.cancel();
        let Some(thread_mgr) = self.thread_mgr.borrow().clone() else {
            return;
        };
        let Ok(compartment) = mode::openclose_compartment(&thread_mgr) else {
            return;
        };
        let english = !mode::is_keyboard_open(&compartment);
        if english != self.mode_state.english() {
            log(format_args!(
                "输入法开关变了（系统 Ctrl + Space），english={english}"
            ));
            self.follow_system_change(english);
        }
    }

    /// 系统那边改了中 / 英：回中文照跟；改成英文不跟（2026-11-26 用户要求只认自己按的切换键、点的状态条）。
    /// 日志里闲置后、刚连上时变成英文，多半是系统或别的程序写的转换模式 / 输入法开关，不是用户操作；
    /// 跟了还会报给 Server 变成全局模式，之后每个程序都是英文。下一拍把指示写回中文，免得任务栏显示「英」。
    fn follow_system_change(&self, english: bool) {
        if english && !self.mode_state.english() {
            log("系统改成英文，只认用户自己切换：保持中文");
            self.indicator_stale.set(true);
            self.refresh_poll_timer();
            return;
        }
        self.follow_system_mode(english);
    }

    /// 轮询每拍调：系统刚把指示改成英文而我们没跟，就把任务栏中 / 英与输入法开关写回当前模式。
    pub(super) fn restore_indicator(&self) {
        if self.indicator_stale.replace(false) {
            self.refresh_mode_indicator();
        }
    }

    pub(super) fn add_lang_bar_item(&self) {
        let button = ModeButton::create(self.mode_state.clone());
        if let Some(thread_mgr) = self.thread_mgr.borrow().as_ref() {
            match thread_mgr.cast::<ITfLangBarItemMgr>() {
                Ok(mgr) => {
                    if let Err(error) = unsafe { mgr.AddItem(&button) } {
                        log(format_args!("登记中英指示器失败: {error}"));
                    }
                }
                Err(error) => log(format_args!("取语言栏管理器失败: {error}")),
            }
        }
        *self.mode_button.borrow_mut() = Some(button);
    }

    pub(super) fn remove_lang_bar_item(&self) {
        if let Some(button) = self.mode_button.borrow_mut().take()
            && let Some(thread_mgr) = self.thread_mgr.borrow().as_ref()
            && let Ok(mgr) = thread_mgr.cast::<ITfLangBarItemMgr>()
        {
            let _ = unsafe { mgr.RemoveItem(&button) };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::thread;
    use std::time::Instant;

    use qingjian_ipc::protocol::{
        ClientMessage, InputSettings, ServerMessage, SessionId, read_message, write_message,
    };
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows::core::{ComObject, HSTRING};

    use super::super::TextService;
    use super::ModeSyncState;
    use crate::client::EngineClient;
    use crate::client::pipe::connect;

    #[test]
    fn losing_focus_while_composing_clears_the_local_state() {
        let service: ComObject<TextService> = TextService::new().into();
        service.shared.set_composing(true);
        service.set_focus(false);
        assert!(
            !service.shared.composing(),
            "失焦后不该还当作在组句，否则功能键一直被吃掉"
        );
    }

    #[test]
    fn local_dirty_blocks_adopt_mode_until_flushed() {
        let service: ComObject<TextService> = TextService::new().into();
        service.set_english_mode(true);
        assert!(service.mode_state.english());
        assert_eq!(
            service.mode_sync.get(),
            ModeSyncState::LocalDirty {
                english: true,
                vietnamese: false,
            }
        );

        service.adopt_mode(false, None);
        assert!(service.mode_state.english());
        assert!(service.has_dirty_mode());

        let pipe_name = format!(
            r"\\.\pipe\qingjian-tsf-mode-sync-test-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        );
        let wide = HSTRING::from(pipe_name.as_str());
        let server_handle = unsafe {
            CreateNamedPipeW(
                &wide,
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                16 * 1024,
                16 * 1024,
                0,
                None,
            )
        };
        assert!(!server_handle.is_invalid());
        let raw_server = server_handle.0 as usize;

        let server_thread = thread::spawn(move || {
            let handle = HANDLE(raw_server as *mut core::ffi::c_void);
            let _ = unsafe { ConnectNamedPipe(handle, None) };
            let mut file = unsafe {
                use std::os::windows::io::FromRawHandle;
                std::fs::File::from_raw_handle(handle.0)
            };
            let _open: Option<ClientMessage> = read_message(&mut file).unwrap();
            write_message(
                &mut file,
                &ServerMessage::SessionOpened {
                    session: SessionId(3),
                    input: InputSettings::default(),
                },
            )
            .unwrap();
            let mode_msg: Option<ClientMessage> = read_message(&mut file).unwrap();
            let _ = unsafe { DisconnectNamedPipe(HANDLE(raw_server as *mut core::ffi::c_void)) };
            mode_msg
        });

        let stream = connect(&pipe_name).unwrap();
        let (client, _) = EngineClient::open(stream, SessionId(3), None).unwrap();
        *service.engine.borrow_mut() = Some(client);

        assert!(service.flush_dirty_mode());
        assert_eq!(service.mode_sync.get(), ModeSyncState::Synced);

        let received = server_thread.join().unwrap();
        assert_eq!(
            received,
            Some(ClientMessage::ModeChanged {
                session: SessionId(3),
                english: true,
                vietnamese: false,
            })
        );

        service.adopt_mode(false, None);
        assert!(!service.mode_state.english());
    }

    #[test]
    fn switch_foreign_respects_english_mode_guard() {
        let service: ComObject<TextService> = TextService::new().into();
        service.apply_mode_settings(false, qingjian_ipc::SwitchKeys::default());
        service.switch_chinese_foreign();
        service.switch_foreign();
        assert!(!service.mode_state.english());
        assert!(!service.mode_state.vietnamese());
        assert_eq!(service.mode_sync.get(), ModeSyncState::Synced);
    }
}
