//! 编辑会话：TSF 不允许直接改文档，要经 `RequestEditSession` 申请，在回调里拿着 edit cookie 写。
//!
//! 必须用异步会话（不带 `TF_ES_SYNC`）：沉浸式应用（Win11 新记事本等）的文本存区隔着进程边界，
//! 同步读写会让 `textinputframework.dll` 访问违例把宿主整个搞崩。回调可能在 `OnKeyDown` 返回之后才跑。

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use windows::Win32::Foundation::E_FAIL;
use windows::Win32::UI::TextServices::{
    ITfContext, ITfEditSession, ITfEditSession_Impl, TF_CONTEXT_EDIT_CONTEXT_FLAGS, TF_ES_READWRITE,
};
use windows::core::{Error, Result, implement};

use qingjian_ipc::foreground::InputFocus;

use crate::com::composition::{Shared, apply};
use crate::com::log::log;
use crate::com::service::SharedClient;

/// 一次性的读写会话：把本次按键的组句更新写进 `context`。
#[implement(ITfEditSession)]
pub(crate) struct UpdateSession {
    /// 目标文档上下文。
    context: crate::com::external::External<ITfContext>,

    /// 引擎层：量到光标矩形后报给 Server 摆候选窗口。
    engine: SharedClient,

    /// 组句状态。
    shared: Rc<Shared>,

    /// 本次要落定上屏的文本。
    commit: Option<String>,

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
                // 较早的键应答可能在隐私异步检查之后才拿到编辑锁。
                if self.privacy_revision != self.shared.privacy_revision() {
                    return Ok(());
                }
                if let Some(focus) = self.focus
                    && (InputFocus::current() != Some(focus)
                        || crate::com::service::focused_document().as_ref() != Some(&*self.context)
                        || super::scope_is_private(&self.context, ec))
                {
                    return Ok(());
                }
                apply(
                    &self.shared,
                    &self.engine,
                    &self.context,
                    ec,
                    self.commit.as_deref(),
                    &self.preedit,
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
        commit,
        preedit,
        focus: None,
    };
    request(context, client_id, session.into(), TF_ES_READWRITE)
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
        commit: Some(commit),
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
