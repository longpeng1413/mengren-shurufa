//! 编辑会话：TSF 不允许直接改文档，要经 `RequestEditSession` 申请，在回调里拿着 edit cookie 写。
//!
//! 必须用异步会话（不带 `TF_ES_SYNC`）：沉浸式应用（Win11 新记事本等）的文本存区隔着进程边界，
//! 同步读写会让 `textinputframework.dll` 访问违例把宿主整个搞崩。回调可能在 `OnKeyDown` 返回之后才跑。

use std::cell::{Cell, RefCell};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::UI::TextServices::{
    ITfComposition, ITfContext, ITfEditSession, ITfEditSession_Impl, TF_CONTEXT_EDIT_CONTEXT_FLAGS,
    TF_ES_ASYNC, TF_ES_READWRITE,
};
use windows::core::{Error, Result, implement};

use qingjian_ipc::foreground::InputFocus;

use crate::com::composition::{CommitPolicy, Shared, apply};
use crate::com::log::log;
use crate::com::service::SharedClient;

#[derive(Debug, PartialEq, Eq)]
enum CommitClaim {
    Ready(Option<String>),
    AlreadyApplied,
}

struct SingleShotCommit {
    applied: Cell<bool>,
    commit: RefCell<Option<String>>,
}

impl SingleShotCommit {
    fn new(commit: Option<String>) -> Self {
        Self {
            applied: Cell::new(false),
            commit: RefCell::new(commit),
        }
    }

    fn claim(&self) -> CommitClaim {
        if self.applied.replace(true) {
            return CommitClaim::AlreadyApplied;
        }
        CommitClaim::Ready(self.commit.borrow_mut().take())
    }
}

/// 一次性的读写会话：把本次按键的组句更新写进 `context`。
#[implement(ITfEditSession)]
pub(crate) struct UpdateSession {
    /// 目标文档上下文。
    context: crate::com::external::External<ITfContext>,

    /// 引擎层：量到光标矩形后报给 Server 摆候选窗口。
    engine: SharedClient,

    /// 组句状态。
    shared: Rc<Shared>,

    commit: SingleShotCommit,

    /// 本次组句拼音行；空串表示收起组句。
    preedit: String,

    focus: Option<InputFocus>,

    privacy_revision: u64,

    _module_ref: crate::com::module_ref::ModuleRefGuard,
}

impl ITfEditSession_Impl for UpdateSession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        crate::com::ffi::ffi_guard_result(|| {
            // 从框架的 C++ 调进来：panic 不能越过 FFI。
            let result = catch_unwind(AssertUnwindSafe(|| {
                let CommitClaim::Ready(commit) = self.commit.claim() else {
                    return Ok(());
                };
                let is_close_only = commit.is_none() && self.preedit.is_empty();
                // 较早的键应答可能在隐私异步检查之后才拿到编辑锁；但纯收尾关闭悬挂组句不受拦截。
                if !is_close_only && self.privacy_revision != self.shared.privacy_revision() {
                    return Ok(());
                }
                if let Some(focus) = self.focus
                    && (InputFocus::current() != Some(focus)
                        || crate::com::service::focused_document().as_ref() != Some(&*self.context)
                        || super::scope_is_private(&self.context, ec))
                {
                    return Ok(());
                }
                if self.focus.is_some()
                    && let Some(text) = commit.as_deref()
                {
                    log(format_args!(
                        "Applying focused voice commit chars={}",
                        text.chars().count()
                    ));
                }
                let commit_policy = if self.focus.is_some() {
                    CommitPolicy::ForceTransient
                } else {
                    CommitPolicy::AutoByText
                };
                apply(
                    &self.shared,
                    &self.engine,
                    &self.context,
                    ec,
                    commit.as_deref(),
                    &self.preedit,
                    commit_policy,
                )
            }));
            match result {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => {
                    log(format_args!("Composition update failed: {error}"));
                    Err(error)
                }
                Err(_) => {
                    log("组句更新回调 panic（已兜住）");
                    Err(Error::from(E_FAIL))
                }
            }
        })
    }
}

/// 请求一个异步读写会话。`Ok` 只说明已受理，写入结果在回调里记日志。
pub(crate) fn request_update(
    context: &ITfContext,
    client_id: u32,
    engine: SharedClient,
    shared: Rc<Shared>,
    commit: Option<String>,
    preedit: String,
) -> Result<()> {
    let session = UpdateSession {
        _module_ref: crate::com::module_ref::ModuleRefGuard::new(),
        context: crate::com::external::External::new(context.clone()),
        engine,
        privacy_revision: shared.privacy_revision(),
        shared,
        commit: SingleShotCommit::new(commit),
        preedit,
        focus: None,
    };
    request(context, client_id, session.into(), TF_ES_READWRITE)
}

/// 断连收尾专用编辑会话：仅清空并结束所移交的旧 [`ITfComposition`]，绝不误伤重连后新建的组句。
#[implement(ITfEditSession)]
struct CloseCompositionSession {
    composition: RefCell<Option<ITfComposition>>,
    shared: Rc<Shared>,
    _module_ref: crate::com::module_ref::ModuleRefGuard,
}

impl Drop for CloseCompositionSession {
    fn drop(&mut self) {
        crate::com::external::forget_on_exit(self.composition.get_mut());
    }
}

impl ITfEditSession_Impl for CloseCompositionSession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        crate::com::ffi::ffi_guard_result(|| {
            let result = catch_unwind(AssertUnwindSafe(|| {
                let Some(composition) = self.composition.borrow_mut().take() else {
                    return Ok(());
                };
                let range = unsafe { composition.GetRange()? };
                unsafe { range.SetText(ec, 0, &[])? };
                unsafe { composition.EndComposition(ec)? };
                if !self.shared.composing() && !self.shared.has_composition() {
                    self.shared.set_preedit("");
                }
                Ok(())
            }));
            match result {
                Ok(Ok(())) => Ok(()),
                Ok(Err(error)) => {
                    log(format_args!("Disconnect composition close failed: {error}"));
                    Err(error)
                }
                Err(_) => {
                    log("Disconnect composition close panicked");
                    Err(Error::from(E_FAIL))
                }
            }
        })
    }
}

pub(crate) fn request_close_composition(
    context: &ITfContext,
    client_id: u32,
    composition: ITfComposition,
    shared: Rc<Shared>,
) -> Result<()> {
    let session = CloseCompositionSession {
        _module_ref: crate::com::module_ref::ModuleRefGuard::new(),
        composition: RefCell::new(Some(composition)),
        shared,
    };
    request(
        context,
        client_id,
        session.into(),
        TF_ES_READWRITE | TF_ES_ASYNC,
    )
}

/// 语音结果只在请求时的输入窗口和 TSF 文档仍有焦点时写入。
pub(crate) fn request_focused_update(
    context: &ITfContext,
    client_id: u32,
    engine: SharedClient,
    shared: Rc<Shared>,
    commit: String,
    focus: InputFocus,
) -> Result<()> {
    let session = UpdateSession {
        _module_ref: crate::com::module_ref::ModuleRefGuard::new(),
        context: crate::com::external::External::new(context.clone()),
        engine,
        privacy_revision: shared.privacy_revision(),
        shared,
        commit: SingleShotCommit::new(Some(commit)),
        preedit: String::new(),
        focus: Some(focus),
    };
    request(context, client_id, session.into(), TF_ES_READWRITE)
}

/// 异步提交一个编辑会话；会话对象由框架持有到回调跑完。
pub(super) fn request(
    context: &ITfContext,
    client_id: u32,
    session: ITfEditSession,
    flags: TF_CONTEXT_EDIT_CONTEXT_FLAGS,
) -> Result<()> {
    unsafe { context.RequestEditSession(client_id, &session, flags)? }.ok()
}

#[cfg(test)]
mod tests {
    use super::{CommitClaim, SingleShotCommit};

    #[test]
    fn single_shot_commit_claims_text_at_most_once() {
        let slot = SingleShotCommit::new(Some("只插一次的语音文字".to_owned()));
        assert_eq!(
            slot.claim(),
            CommitClaim::Ready(Some("只插一次的语音文字".to_owned()))
        );
        assert_eq!(slot.claim(), CommitClaim::AlreadyApplied);
        assert_eq!(slot.claim(), CommitClaim::AlreadyApplied);

        let empty = SingleShotCommit::new(None);
        assert_eq!(empty.claim(), CommitClaim::Ready(None));
        assert_eq!(empty.claim(), CommitClaim::AlreadyApplied);
    }
}
