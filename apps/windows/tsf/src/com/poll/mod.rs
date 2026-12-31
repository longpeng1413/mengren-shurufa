//! 轮询定时器：组句期间每隔一小段时间向 Server 拉一次异步结果（云端候选 / 整句补全）；
//! 没在组句、本线程在前台时，隔几拍向 Server 取一次全局中英模式（别的应用、悬浮状态条可能切过）。
//! 云端结果几百毫秒后才回，那时往往没有新按键来「顺手收一次」，所以在 TSF 线程上挂一个 `WM_TIMER`；
//! 传输仍是一问一答。定时器挂在隐藏的消息窗口上，与按键同在 STA 消息泵上跑。回调上下文在 [`context`]。
//! 鼠标点候选窗口上屏的文本也是这样拉回来的（Server 不能直接写文档），拉到就开编辑会话写进去。

mod context;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use windows::Win32::Foundation::{E_FAIL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClassNameW, GetForegroundWindow,
    GetWindowThreadProcessId, HWND_MESSAGE, KillTimer, SetTimer, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_TIMER, WNDCLASSEXW,
};
use windows::core::{PCWSTR, Result, w};

use qingjian_ipc::{foreground::InputFocus, protocol::Frame};

use self::context::PollContext;
use super::composition::{Shared, preedit_string};
use super::edit::request_update;
use super::log::log;
use super::service::SharedClient;
use super::window_class::WindowClass;

pub(super) const CLASS_NAME: PCWSTR = w!("QingjianPollWindow");
static CLASS: WindowClass = WindowClass::new();

const TIMER_ID: usize = 1;

/// 活跃组句 / 原地翻译评审 / 单击 Shift 待定期间的快速轮询周期（毫秒）。
pub(crate) const FAST_INTERVAL_MS: u32 = 80;

/// 前台聚焦可编辑上下文且无活跃组句时的模式/热键同步周期（毫秒）。
pub(crate) const IDLE_SYNC_INTERVAL_MS: u32 = 320;

/// 快速轮询期间每隔几拍顺带同步一次全局模式（4 * 80 = 320 ms）。
const MODE_SYNC_EVERY: u32 = 4;

/// 决定 `WM_TIMER` 按需启停与周期档位的输入条件。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PollDemand {
    /// TSF 文本服务处于激活态且进程未在退出。
    pub active: bool,

    /// 正在组句、面板打开或处于原地翻译评审态。
    pub composing_or_translating: bool,

    /// 有待超时判定的单击 Shift 或待写回的任务栏中英指示器。
    pub pending_shift_or_indicator: bool,

    /// 本宿主处于前台且存在非空的聚焦文档上下文。
    pub has_focused_context: bool,
}

/// 按需启停决策纯函数：
/// - 未激活，或后台 / 无聚焦上下文且无组句、无待定动作时返回 `None`（`KillTimer` 彻底停表，0 唤醒）；
/// - 组句 / 翻译评审 / 待定 Shift 时返回 `Some(80)`；
/// - 仅前台聚焦可编辑输入框空闲待命时返回 `Some(320)`。
pub(crate) fn desired_poll_interval(demand: PollDemand) -> Option<u32> {
    if !demand.active {
        return None;
    }
    if demand.composing_or_translating || demand.pending_shift_or_indicator {
        return Some(FAST_INTERVAL_MS);
    }
    if demand.has_focused_context {
        return Some(IDLE_SYNC_INTERVAL_MS);
    }
    None
}

thread_local! {
    /// 本线程活着的定时器：消息窗口 → 回调上下文。查不到（已析构）就忽略这一拍。
    static TIMERS: RefCell<HashMap<isize, Rc<PollContext>>> = RefCell::new(HashMap::new());
}

/// 承载轮询定时器的隐藏消息窗口；初始停表（0 唤醒），按焦点与组句需求动态启停；`Drop` 里停表并销毁窗口。
pub(crate) struct PollTimer {
    hwnd: HWND,
}

impl PollTimer {
    /// 失败返回 `Err`，调用方降级为只在按键时收云结果。创建时不挂常驻定时器，由激活/焦点事件按需启动。
    pub(crate) fn new(engine: SharedClient, shared: Rc<Shared>, client_id: u32) -> Result<Self> {
        CLASS.ensure(|| WNDCLASSEXW {
            lpfnWndProc: Some(wndproc),
            hInstance: super::dll_instance(),
            lpszClassName: CLASS_NAME,
            ..Default::default()
        })?;
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                CLASS_NAME,
                w!(""),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(super::dll_instance()),
                None,
            )?
        };
        let timer = Self { hwnd };
        TIMERS
            .try_with(|timers| {
                timers.borrow_mut().insert(
                    hwnd.0 as isize,
                    Rc::new(PollContext {
                        engine,
                        shared,
                        ticks: Cell::new(0),
                        active_interval: Cell::new(None),
                        client_id,
                    }),
                )
            })
            .map_err(|_| E_FAIL)?;
        Ok(timer)
    }

    /// 按最新输入状态动态启停或切换定时器档位；档位未变时不重设 `SetTimer`，避免打断正在计时的节拍。
    pub(crate) fn reconcile(&self, demand: PollDemand) {
        let context = TIMERS
            .try_with(|timers| {
                timers
                    .try_borrow()
                    .ok()?
                    .get(&(self.hwnd.0 as isize))
                    .cloned()
            })
            .ok()
            .flatten();
        if let Some(context) = context {
            apply_timer_interval(self.hwnd, &context, desired_poll_interval(demand));
        }
    }
}

fn apply_timer_interval(hwnd: HWND, context: &PollContext, desired: Option<u32>) {
    let current = context.active_interval.get();
    if current == desired {
        return;
    }
    match desired {
        Some(ms) => {
            if unsafe { SetTimer(Some(hwnd), TIMER_ID, ms, None) } != 0 {
                context.active_interval.set(Some(ms));
            }
        }
        None => {
            let _ = unsafe { KillTimer(Some(hwnd), TIMER_ID) };
            context.active_interval.set(None);
            context.ticks.set(0);
        }
    }
}

impl Drop for PollTimer {
    fn drop(&mut self) {
        if super::process_exiting() {
            return;
        }
        drop(TIMERS.try_with(|timers| {
            timers
                .try_borrow_mut()
                .ok()?
                .remove(&(self.hwnd.0 as isize))
        }));
        unsafe {
            let _ = KillTimer(Some(self.hwnd), TIMER_ID);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    super::ffi::ffi_guard_lresult(|| {
        if msg == WM_TIMER {
            // 先 clone 出来放开表的借用。
            if super::process_exiting() {
                return LRESULT(0);
            }
            let context = TIMERS
                .try_with(|timers| timers.try_borrow().ok()?.get(&(hwnd.0 as isize)).cloned())
                .ok()
                .flatten();
            if let Some(context) = context {
                poll_once(hwnd, &context);
            }
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    })
}

/// 组句中或翻译评审中拉云结果；空闲聚焦态同步全局模式与异步热键操作。每拍结束后复核状态，失焦或无聚焦上下文时立即停表归零。
fn poll_once(hwnd: HWND, context: &PollContext) {
    super::service::on_shift_tick();
    let tick = context.ticks.get().wrapping_add(1);
    context.ticks.set(tick);
    let translating = context.shared.translating();
    let composing = context.shared.composing();
    if !composing && !translating {
        let fast_mode = context.active_interval.get() == Some(FAST_INTERVAL_MS);
        if (!fast_mode || tick.is_multiple_of(MODE_SYNC_EVERY))
            && in_foreground(context.shared.foreground())
        {
            sync_mode(context);
        }
        reconcile_after_tick(hwnd, context);
        return;
    }
    if tick.is_multiple_of(MODE_SYNC_EVERY) && in_foreground(context.shared.foreground()) {
        // 组句期间也保持开关与模式设置可达
    }
    let outcome = {
        let Ok(mut guard) = context.engine.try_borrow_mut() else {
            return;
        };
        let Some(client) = guard.as_mut() else {
            reconcile_after_tick(hwnd, context);
            return;
        };
        client.poll()
    };
    match outcome {
        Ok((frame, Some(commit))) => {
            commit_clicked(context, &frame, commit);
        }
        Ok((frame, None)) => {
            context
                .shared
                .candidate_list()
                .show(&frame, context.shared.last_context().as_ref());
            if frame.symbol_panel {
                context.shared.follow_frame(&frame);
                follow_panel_preedit(context, &frame);
                reconcile_after_tick(hwnd, context);
                return;
            }
            // 翻译评审时回空帧 = 翻译已在 Server 侧结束（云端没给译文）。
            if translating && frame.is_empty() {
                log("翻译评审：Server 回空帧，结束评审");
                context.shared.set_translating(false);
                context.shared.hide_candidates();
            } else if frame.is_empty() && !context.shared.has_composition() {
                // 没在组句时打开的符号面板被鼠标关掉了：文档里没有组句要收，回到没在组句
                context.shared.set_composing(false);
            }
        }
        Err(error) => {
            log(format_args!("云联想轮询失败，断开并进入退避: {error}"));
            super::service::on_transport_error(&error);
        }
    }
    reconcile_after_tick(hwnd, context);
}

fn reconcile_after_tick(hwnd: HWND, context: &PollContext) {
    let has_focused_context = in_foreground(context.shared.foreground()) && has_editable_focus();
    let demand = PollDemand {
        active: !super::process_exiting() && super::service::is_service_active(),
        composing_or_translating: context.shared.composing() || context.shared.translating(),
        pending_shift_or_indicator: super::service::has_pending_timer_work(),
        has_focused_context,
    };
    apply_timer_interval(hwnd, context, desired_poll_interval(demand));
}

pub(crate) fn has_editable_focus() -> bool {
    super::service::focused_document()
        .as_ref()
        .is_some_and(|doc| !crate::com::context::empty_context(doc))
}

/// 符号面板翻译组的译文是轮询送来的：帧里的组句文字与文档里的不同就补写一次（没有按键来顺手写）。
fn follow_panel_preedit(context: &PollContext, frame: &Frame) {
    let preedit = if frame.preedit_mode.inline() {
        preedit_string(frame)
    } else {
        String::new()
    };
    if preedit == context.shared.preedit() {
        return;
    }
    let Some(document) = context.shared.last_context() else {
        return;
    };
    if let Err(error) = request_update(
        &document,
        context.client_id,
        context.engine.clone(),
        context.shared.clone(),
        None,
        preedit,
    ) {
        log(format_args!("panel preedit update rejected: {error}"));
    }
}

/// 鼠标点候选窗口上屏：与按键结果一样经异步编辑会话写进文档，剩下的拼音接着组句。
fn commit_clicked(context: &PollContext, frame: &Frame, commit: String) {
    let Some(document) = context.shared.last_context() else {
        log("Discarded clicked commit without a context");
        return;
    };
    // 「只在候选窗口」模式应用里不放行内拼音，与按键路径一致
    let preedit = if frame.preedit_mode.inline() {
        preedit_string(frame)
    } else {
        String::new()
    };
    context.shared.follow_frame(frame);
    context
        .shared
        .candidate_list()
        .show(frame, context.shared.last_context().as_ref());
    log(format_args!(
        "Clicked commit chars={}",
        commit.chars().count()
    ));
    if let Err(error) = request_update(
        &document,
        context.client_id,
        context.engine.clone(),
        context.shared.clone(),
        Some(commit),
        preedit,
    ) {
        log(format_args!("点击上屏的编辑会话没被受理: {error}"));
    }
}

/// 本进程是不是在前台：当场看前台窗口属于谁，不只信线程焦点标记（后台进程的标记可能一直不清，
/// 它来取模式会让 Server 以为青简仍是当前输入法）。UWP 应用的前台窗口在 ApplicationFrameHost 进程，那时退回看标记。
/// 键盘焦点就在本线程也算前台：WPS 这类多进程程序的外框窗口在另一个进程，编辑区在本进程。
pub(super) fn in_foreground(thread_foreground: bool) -> bool {
    if InputFocus::current().is_some_and(|focus| focus.session == crate::com::session_id()) {
        return true;
    }
    let window = unsafe { GetForegroundWindow() };
    if window.is_invalid() {
        return false;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    pid == unsafe { GetCurrentProcessId() } || (is_uwp_frame(window) && thread_foreground)
}

/// UWP 应用的框架窗口（类名 `ApplicationFrameWindow`）。
fn is_uwp_frame(window: HWND) -> bool {
    let mut name = [0u16; 32];
    let len = unsafe { GetClassNameW(window, &mut name) };
    usize::try_from(len)
        .is_ok_and(|len| String::from_utf16_lossy(&name[..len]) == "ApplicationFrameWindow")
}

/// 取一次全局中英模式，顺路取回 Server 下发的按键行为设置。切模式要落定组句、会借引擎，
/// 所以先放掉借用再切。
fn sync_mode(context: &PollContext) {
    let focus = InputFocus::current().filter(|focus| focus.session == crate::com::session_id());
    let document = focus.and_then(|_| super::service::focused_document());
    use crate::com::context::{empty_context, keyboard_disabled_only};
    let editable = document
        .as_ref()
        .filter(|document| !empty_context(document));
    let disabled = editable.is_some_and(keyboard_disabled_only);
    let privacy = match editable {
        Some(document) if disabled => {
            context.shared.note_privacy(document, true);
            true
        }
        Some(document) => {
            if context.shared.privacy(document).is_none() {
                crate::com::edit::refresh_privacy(
                    document,
                    context.client_id,
                    context.shared.clone(),
                );
            }
            context.shared.privacy(document).unwrap_or(false)
        }
        None => {
            context.shared.clear_privacy();
            false
        }
    };
    let connected = {
        let Ok(guard) = context.engine.try_borrow() else {
            return;
        };
        guard.is_some()
    };
    if !connected {
        super::service::on_reconnect_tick();
        return;
    }
    let mode_synced = super::service::flush_dirty_mode_if_needed();
    let Ok(mut guard) = context.engine.try_borrow_mut() else {
        return;
    };
    let Some(client) = guard.as_mut() else {
        return;
    };
    if let Err(error) = client.set_private(privacy) {
        crate::com::log::warn(format_args!("Could not report protected focus: {error}"));
        drop(guard);
        super::service::on_transport_error(&error);
        return;
    }
    let can_commit = editable.is_some() && !privacy;
    let reply = match client.sync_mode(can_commit) {
        Ok(reply) => reply,
        Err(error) => {
            log(format_args!("同步中英模式失败，断开并进入退避: {error}"));
            drop(guard);
            super::service::on_transport_error(&error);
            return;
        }
    };
    drop(guard);
    // 按键行为设置每一拍都带（DLL 不读配置文件），切换键与内置英文模式开关改完靠它生效。
    if can_commit && let Some(commit) = reply.commit {
        if let (Some(document), Some(focus)) = (&document, focus) {
            if let Err(error) = crate::com::edit::request_focused_update(
                document,
                context.client_id,
                context.engine.clone(),
                context.shared.clone(),
                commit,
                focus,
            ) {
                log(format_args!("语音编辑会话未受理: {error}"));
            }
        } else {
            log("语音结果没有焦点文档");
        }
    }
    // 翻译窗口 / 原地翻译快捷键：读当前选区交给 Server；读不到 Server 改用别的办法取
    if can_commit && reply.start_review {
        log("原地翻译：Server 已取到选中文字，进入评审");
        context.shared.set_translating(true);
    }
    if !disabled && let Some(request) = reply.read_selection {
        let purpose = if reply.review_selection {
            crate::com::edit::SelectionUse::Review
        } else {
            crate::com::edit::SelectionUse::Window
        };
        match &document {
            Some(document) => {
                if let Err(error) = crate::com::edit::request_selection(
                    document,
                    context.client_id,
                    context.engine.clone(),
                    context.shared.clone(),
                    request,
                    purpose,
                ) {
                    log(format_args!("翻译窗口读选区会话未受理: {error}"));
                    crate::com::edit::report_unreadable(&context.engine, request);
                }
            }
            None => {
                log("翻译窗口读选区：没有焦点文档");
                crate::com::edit::report_unreadable(&context.engine, request);
            }
        }
    }
    super::service::on_input_settings(reply.input);
    super::service::on_indicator_state(reply.indicator);
    if mode_synced && let Some(english) = reply.english {
        super::service::on_mode_sync(english, reply.vietnamese);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_stops_when_inactive_or_without_focused_context() {
        assert_eq!(
            desired_poll_interval(PollDemand {
                active: false,
                composing_or_translating: true,
                pending_shift_or_indicator: true,
                has_focused_context: true,
            }),
            None
        );
        assert_eq!(
            desired_poll_interval(PollDemand {
                active: true,
                composing_or_translating: false,
                pending_shift_or_indicator: false,
                has_focused_context: false,
            }),
            None,
            "idle background or non-editable window must trigger 0 wakeups"
        );
    }

    #[test]
    fn timer_uses_fast_cadence_for_composition_and_idle_cadence_for_focused_editor() {
        assert_eq!(
            desired_poll_interval(PollDemand {
                active: true,
                composing_or_translating: false,
                pending_shift_or_indicator: false,
                has_focused_context: true,
            }),
            Some(IDLE_SYNC_INTERVAL_MS)
        );
        assert_eq!(
            desired_poll_interval(PollDemand {
                active: true,
                composing_or_translating: true,
                pending_shift_or_indicator: false,
                has_focused_context: true,
            }),
            Some(FAST_INTERVAL_MS)
        );
        assert_eq!(
            desired_poll_interval(PollDemand {
                active: true,
                composing_or_translating: false,
                pending_shift_or_indicator: true,
                has_focused_context: false,
            }),
            Some(FAST_INTERVAL_MS)
        );
    }
}
