//! 组句 preedit：把 Server 回的拼音行经 TSF 组句（[`ITfComposition`]）显示在文档光标处（对应 macOS 的内联 marked text）。
//! 只放最朴素的一行拼音；富样式的拼音行在候选窗口里另画。所有写操作都在异步读写编辑会话里做（理由见 `edit_session`）。

mod shared;
mod sink;
#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::mem::ManuallyDrop;
use std::rc::Rc;

use windows::Win32::UI::TextServices::{
    INSERT_TEXT_AT_SELECTION_FLAGS, ITfComposition, ITfCompositionSink, ITfContext,
    ITfContextComposition, ITfInsertAtSelection, ITfRange, TF_AE_END, TF_ANCHOR_END,
    TF_IAS_QUERYONLY, TF_SELECTION, TF_SELECTIONSTYLE,
};
use windows::core::{Error, Interface, Result};

use qingjian_ipc::protocol::{Frame, PreeditKind};

pub(crate) use self::shared::Shared;
use self::sink::{CompositionSink, TransientCompositionSink};
use super::edit::{InputContext, caret_rect, input_context, measured_rect, mouse_screen_rect};
use super::service::SharedClient;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitPolicy {
    /// 避免 Chromium/Electron 与 WPS 对裸 `InsertTextAtSelection` 重复落字，强制走瞬态 `ITfComposition`。
    ForceTransient,
    AutoByText,
}

/// 内联要显示的拼音行（跳过被纠错划掉的原字母）；空串表示没有组句内容。
pub(crate) fn preedit_string(frame: &Frame) -> String {
    frame
        .preedit
        .iter()
        .filter(|segment| segment.kind != PreeditKind::Corrected)
        .map(|segment| segment.text.as_str())
        .collect()
}

/// 在编辑会话回调（持写锁 `ec`）里调：先落定 `commit`，再按 `preedit` 起 / 改 / 收组句，最后把光标位置报给 Server。
/// 新起一段组句时顺手判输入框私密不私密（变了就告诉 Server）、把光标前的文字送给 Server（本地整句模型的前文）。
pub(crate) fn apply(
    shared: &Rc<Shared>,
    engine: &SharedClient,
    context: &ITfContext,
    ec: u32,
    commit: Option<&str>,
    preedit: &str,
    commit_policy: CommitPolicy,
) -> Result<()> {
    use crate::com::context::{empty_context, keyboard_disabled_only};
    let empty = empty_context(context);
    if empty || keyboard_disabled_only(context) {
        if empty {
            shared.clear_privacy();
            report_privacy(engine, false);
        } else {
            shared.note_privacy(context, true);
        }
        shared.end_restricted_composition();
        return end_composition(shared, ec);
    }
    let report_input = should_report_input(preedit, shared.composing(), shared.context_reported());
    if report_input {
        shared.set_context_reported(true);
    }
    let input = report_input.then(|| input_context(context, ec));
    if let Some(input) = &input {
        let entering_private = input.private && shared.privacy(context) != Some(true);
        shared.note_privacy(context, input.private);
        if entering_private {
            shared.end_restricted_composition();
            return end_composition(shared, ec);
        }
    } else if should_block_unreported_commit(commit.is_some(), shared.privacy(context), || {
        super::edit::scope_is_private(context, ec)
    }) {
        shared.note_privacy(context, true);
        shared.end_restricted_composition();
        return end_composition(shared, ec);
    }
    if let Some(text) = commit {
        commit_text(shared, context, ec, text, commit_policy)?;
    }
    if preedit.is_empty() {
        end_composition(shared, ec)?;
    } else {
        update_preedit(shared, context, ec, preedit)?;
    }
    shared.set_preedit(preedit);
    if let Some(InputContext {
        before, selected, ..
    }) = input
        && (before.is_some() || selected.is_some())
    {
        report_surrounding(engine, before, selected);
    }
    report_caret(shared, engine, context, ec);
    Ok(())
}

/// 告诉 Server 输入框私密与否（客户端只在变了时真发）；引擎正被别处借着（罕见）就算了，下段组句再报。
pub(crate) fn report_privacy(engine: &SharedClient, private: bool) {
    let failed = {
        let Ok(mut guard) = engine.try_borrow_mut() else {
            return;
        };
        guard
            .as_mut()
            .and_then(|client| client.set_private(private).err())
    };
    if let Some(error) = failed {
        super::log::warn(format_args!("Could not report input privacy: {error}"));
        super::service::on_transport_error(&error);
    }
}

fn report_surrounding(engine: &SharedClient, before: Option<String>, selected: Option<String>) {
    let failed = {
        let Ok(mut guard) = engine.try_borrow_mut() else {
            return;
        };
        let Some(client) = guard.as_mut() else {
            return;
        };
        let selected = client.supports_v10().then_some(selected).flatten();
        if before.is_none() && selected.is_none() {
            return;
        }
        let text = before.unwrap_or_default();
        let chars = text.chars().count();
        let selected_chars = selected.as_deref().map_or(0, |s| s.chars().count());
        match client.surrounding(text, selected) {
            Ok(()) => {
                super::log::log(format_args!(
                    "送光标前文 {chars} 字，选区 {selected_chars} 字"
                ));
                None
            }
            Err(error) => Some(error),
        }
    };
    if let Some(error) = failed {
        super::log::log(format_args!("送光标前文失败: {error}"));
        super::service::on_transport_error(&error);
    }
}

/// 组句进行中才报位置；组句已收 Server 会按空帧 / `Commit` 自行收窗口。
/// 量不到光标（Firefox 等应用的 GetTextExt 时灵时不灵）时沿用这一段先前的锚点，一段里第一次就量不到才用鼠标位置，
/// 也记下来：否则候选窗逐键跟着鼠标跑（#167）。
/// 应用（全屏游戏）自己画候选时也不报：Server 没收到位置就不画候选窗。
fn report_caret(shared: &Shared, engine: &SharedClient, context: &ITfContext, ec: u32) {
    if shared.candidate_list().app_draws() {
        return;
    }
    let measured = match shared.composition() {
        Some(composition) => {
            let Ok(range) = (unsafe { composition.GetRange() }) else {
                return;
            };
            measured_rect(context, ec, &range)
        }
        // 「只在候选窗口」模式应用里不放行内拼音：没有组句范围可量，量插入点。
        None if shared.composing() => caret_rect(context, ec),
        None => return,
    };
    let rect = match measured {
        Some(rect) => rect,
        None => match shared.anchor() {
            Some(rect) => {
                super::log::log("候选锚点 来源=沿用本段");
                rect
            }
            None => {
                super::log::log("候选锚点 来源=鼠标回退");
                mouse_screen_rect()
            }
        },
    };
    shared.set_anchor(Some(rect));
    // 引擎正被别处借着（罕见）就跳过这拍，Server 保持上次位置。
    let failed = {
        let Ok(mut guard) = engine.try_borrow_mut() else {
            return;
        };
        guard
            .as_mut()
            .and_then(|client| client.position_candidates(rect).err())
    };
    if let Some(error) = failed {
        super::log::log(format_args!("上报候选窗口位置失败: {error}"));
        super::service::on_transport_error(&error);
    }
}

fn commit_text(
    shared: &Shared,
    context: &ITfContext,
    ec: u32,
    text: &str,
    policy: CommitPolicy,
) -> Result<()> {
    let utf16: Vec<u16> = text.encode_utf16().collect();
    match shared.composition() {
        Some(composition) => {
            let range = unsafe { composition.GetRange()? };
            unsafe { range.SetText(ec, 0, &utf16)? };
            let move_result = move_selection_to_end(context, ec, &range);
            let end_result = unsafe { composition.EndComposition(ec) };
            shared.set_composition(None);
            move_result?;
            end_result?;
        }
        None => {
            // 「翻译选中文字」接受译文：替换评审开始时记下的选区，不信回车时的当前选区（可能已收成光标）
            if let Some(range) = shared.take_review_range() {
                match unsafe { range.SetText(ec, 0, &utf16) } {
                    Ok(()) => return move_selection_to_end(context, ec, &range),
                    Err(error) => super::log::log(format_args!(
                        "翻译评审：替换记下的选区失败，改在当前选区插入: {error}"
                    )),
                }
            }
            if should_use_transient_composition(policy, text) {
                let source = match policy {
                    CommitPolicy::ForceTransient => "focused_voice",
                    CommitPolicy::AutoByText => "auto_commit",
                };
                let _ = commit_via_transient_composition(
                    context,
                    ec,
                    &utf16,
                    text.chars().count(),
                    source,
                )?;
                return Ok(());
            }
            insert_text_at_selection(context, ec, &utf16)?;
        }
    }
    Ok(())
}

pub(super) fn should_use_transient_composition(policy: CommitPolicy, text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    match policy {
        CommitPolicy::ForceTransient => true,
        CommitPolicy::AutoByText => text.chars().count() > 1 || !text.is_ascii(),
    }
}

fn insert_text_at_selection(context: &ITfContext, ec: u32, utf16: &[u16]) -> Result<()> {
    let insert: ITfInsertAtSelection = context.cast()?;
    // 标志不能用 NOQUERY：它不回传 range，windows-rs 会把 NULL 当失败。
    let range =
        unsafe { insert.InsertTextAtSelection(ec, INSERT_TEXT_AT_SELECTION_FLAGS(0), utf16)? };
    // 不移光标的话下一次插入又落在原处，字会从右往左堆。
    move_selection_to_end(context, ec, &range)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TransientCommitOutcome {
    Transient { host_terminated: bool },
    FallbackInsert,
}

trait TransientCommitOps {
    type Composition;

    fn start_composition(&mut self) -> Result<Self::Composition>;

    fn write_and_move_caret(&mut self, composition: &Self::Composition) -> Result<()>;

    fn host_terminated(&self) -> bool;

    fn end_composition(&mut self, composition: Self::Composition) -> Result<()>;

    fn fallback_insert(&mut self) -> Result<()>;
}

struct TransientGuard<'a, O: TransientCommitOps> {
    ops: &'a mut O,
    composition: Option<O::Composition>,
}

impl<O: TransientCommitOps> TransientGuard<'_, O> {
    fn write_and_move_caret(&mut self) -> Result<()> {
        if self.ops.host_terminated() {
            return Ok(());
        }
        let Some(composition) = self.composition.as_ref() else {
            return Ok(());
        };
        self.ops.write_and_move_caret(composition)
    }

    fn finish(mut self) -> (bool, Result<()>) {
        let host_terminated = self.ops.host_terminated();
        let end_result = match self.composition.take() {
            Some(composition) if !host_terminated => self.ops.end_composition(composition),
            _ => Ok(()),
        };
        (host_terminated, end_result)
    }
}

impl<O: TransientCommitOps> Drop for TransientGuard<'_, O> {
    fn drop(&mut self) {
        if let Some(composition) = self.composition.take()
            && !self.ops.host_terminated()
        {
            let _ = self.ops.end_composition(composition);
        }
    }
}

fn run_transient_commit<O: TransientCommitOps>(
    ops: &mut O,
    mut on_start_failed: impl FnMut(&Error),
    mut on_end_failed_after_write_error: impl FnMut(&Error, &Error),
) -> Result<TransientCommitOutcome> {
    let composition = match ops.start_composition() {
        Ok(composition) => composition,
        Err(error) => {
            on_start_failed(&error);
            ops.fallback_insert()?;
            return Ok(TransientCommitOutcome::FallbackInsert);
        }
    };
    let mut guard = TransientGuard {
        ops,
        composition: Some(composition),
    };
    let write_result = guard.write_and_move_caret();
    let (host_terminated, end_result) = guard.finish();
    match (write_result, end_result) {
        (Ok(()), Ok(())) => Ok(TransientCommitOutcome::Transient { host_terminated }),
        (Err(write_err), end_res) => {
            if let Err(end_err) = end_res {
                on_end_failed_after_write_error(&write_err, &end_err);
            }
            Err(write_err)
        }
        (Ok(()), Err(end_err)) => Err(end_err),
    }
}

struct ContextTransientOps<'a> {
    context: &'a ITfContext,
    ec: u32,
    utf16: &'a [u16],
    terminated: Rc<Cell<bool>>,
}

impl TransientCommitOps for ContextTransientOps<'_> {
    type Composition = ITfComposition;

    fn start_composition(&mut self) -> Result<Self::Composition> {
        let insert: ITfInsertAtSelection = self.context.cast()?;
        let range = unsafe { insert.InsertTextAtSelection(self.ec, TF_IAS_QUERYONLY, &[])? };
        let context_composition: ITfContextComposition = self.context.cast()?;
        let sink: ITfCompositionSink =
            TransientCompositionSink::new(Rc::clone(&self.terminated)).into();
        unsafe { context_composition.StartComposition(self.ec, &range, &sink) }
    }

    fn write_and_move_caret(&mut self, composition: &Self::Composition) -> Result<()> {
        let range = unsafe { composition.GetRange()? };
        unsafe { range.SetText(self.ec, 0, self.utf16)? };
        move_selection_to_end(self.context, self.ec, &range)
    }

    fn host_terminated(&self) -> bool {
        self.terminated.get()
    }

    fn end_composition(&mut self, composition: Self::Composition) -> Result<()> {
        unsafe { composition.EndComposition(self.ec) }
    }

    fn fallback_insert(&mut self) -> Result<()> {
        insert_text_at_selection(self.context, self.ec, self.utf16)
    }
}

pub(super) fn commit_via_transient_composition(
    context: &ITfContext,
    ec: u32,
    utf16: &[u16],
    chars: usize,
    source: &str,
) -> Result<TransientCommitOutcome> {
    let mut ops = ContextTransientOps {
        context,
        ec,
        utf16,
        terminated: Rc::new(Cell::new(false)),
    };
    let outcome = run_transient_commit(
        &mut ops,
        |error| {
            super::log::warn(format_args!(
                "Transient composition unavailable source={source} ({error}); falling back to InsertTextAtSelection chars={chars}"
            ));
        },
        |write_err, end_err| {
            super::log::warn(format_args!(
                "Transient composition EndComposition failed after write error source={source}: write={write_err}, end={end_err}"
            ));
        },
    )?;
    match outcome {
        TransientCommitOutcome::Transient { host_terminated } => super::log::log(format_args!(
            "Commit applied via transient composition source={source} chars={chars} host_terminated={host_terminated}"
        )),
        TransientCommitOutcome::FallbackInsert => super::log::log(format_args!(
            "Commit applied via InsertTextAtSelection fallback source={source} chars={chars}"
        )),
    }
    Ok(outcome)
}

fn update_preedit(shared: &Rc<Shared>, context: &ITfContext, ec: u32, preedit: &str) -> Result<()> {
    let composition = match shared.composition() {
        Some(composition) => composition,
        None => start_composition(shared, context, ec)?,
    };
    let utf16: Vec<u16> = preedit.encode_utf16().collect();
    let range = unsafe { composition.GetRange()? };
    unsafe { range.SetText(ec, 0, &utf16)? };
    super::display_attribute::mark(context, ec, &range);
    move_selection_to_end(context, ec, &range)
}

/// 在当前选区处起一个空组句；组句 sink 交给框架持有。
fn start_composition(shared: &Rc<Shared>, context: &ITfContext, ec: u32) -> Result<ITfComposition> {
    let insert: ITfInsertAtSelection = context.cast()?;
    let range = unsafe { insert.InsertTextAtSelection(ec, TF_IAS_QUERYONLY, &[])? };
    let context_composition: ITfContextComposition = context.cast()?;
    let sink: ITfCompositionSink = CompositionSink::new(shared.clone()).into();
    let composition = unsafe { context_composition.StartComposition(ec, &range, &sink)? };
    shared.set_composition(Some(composition.clone()));
    Ok(composition)
}

/// 清空组句文本再结束，避免残留拼音。
fn end_composition(shared: &Shared, ec: u32) -> Result<()> {
    if let Some(composition) = shared.take_composition() {
        let range = unsafe { composition.GetRange()? };
        unsafe { range.SetText(ec, 0, &[])? };
        unsafe { composition.EndComposition(ec)? };
    }
    Ok(())
}

fn move_selection_to_end(context: &ITfContext, ec: u32, range: &ITfRange) -> Result<()> {
    let end = unsafe { range.Clone()? };
    unsafe { end.Collapse(ec, TF_ANCHOR_END)? };
    let selection = TF_SELECTION {
        range: ManuallyDrop::new(Some(end)),
        style: TF_SELECTIONSTYLE {
            ase: TF_AE_END,
            fInterimChar: false.into(),
        },
    };
    // SetSelection 不接管 range 的所有权，之后手动释放。
    let result = unsafe { context.SetSelection(ec, std::slice::from_ref(&selection)) };
    drop(ManuallyDrop::into_inner(selection.range));
    result
}

fn should_report_input(preedit: &str, composing: bool, context_reported: bool) -> bool {
    (!preedit.is_empty() || composing) && !context_reported
}

fn should_block_unreported_commit(
    has_commit: bool,
    cached_privacy: Option<bool>,
    probe_scope_private: impl FnOnce() -> bool,
) -> bool {
    has_commit && cached_privacy.is_none() && probe_scope_private()
}
