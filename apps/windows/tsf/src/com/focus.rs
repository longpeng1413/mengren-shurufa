//! 线程与文档焦点通知：
//! - `ITfThreadFocusSink`：本线程得到 / 失去键盘焦点时同步全局模式、落定组句、启停轮询定时器；
//! - `ITfThreadMgrEventSink`：同一线程内切换聚焦文档或上下文栈推入/弹出时，零延迟同步隐私状态并按需启停定时器。

use windows::Win32::UI::TextServices::{
    ITfContext, ITfDocumentMgr, ITfSource, ITfThreadFocusSink, ITfThreadFocusSink_Impl,
    ITfThreadMgr, ITfThreadMgrEventSink, ITfThreadMgrEventSink_Impl,
};
use windows::core::{ComObject, Interface, Ref, Result, implement};

pub(super) struct FocusAdvice {
    source: ITfSource,
    thread_cookie: u32,
    mgr_cookie: Option<u32>,
}

#[implement(ITfThreadFocusSink, ITfThreadMgrEventSink)]
struct ThreadFocusSink {
    _module_ref: crate::com::module_ref::ModuleRefGuard,
}

impl ITfThreadFocusSink_Impl for ThreadFocusSink_Impl {
    fn OnSetThreadFocus(&self) -> Result<()> {
        crate::com::ffi::ffi_guard_result(|| {
            super::service::on_thread_focus(true);
            Ok(())
        })
    }

    fn OnKillThreadFocus(&self) -> Result<()> {
        crate::com::ffi::ffi_guard_result(|| {
            super::service::on_thread_focus(false);
            Ok(())
        })
    }
}

impl ITfThreadMgrEventSink_Impl for ThreadFocusSink_Impl {
    fn OnInitDocumentMgr(&self, _pdim: Ref<ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }

    fn OnUninitDocumentMgr(&self, _pdim: Ref<ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }

    fn OnSetFocus(
        &self,
        _pdimfocus: Ref<ITfDocumentMgr>,
        _pdimprevfocus: Ref<ITfDocumentMgr>,
    ) -> Result<()> {
        crate::com::ffi::ffi_guard_result(|| {
            super::service::on_document_focus_changed();
            Ok(())
        })
    }

    fn OnPushContext(&self, _pic: Ref<ITfContext>) -> Result<()> {
        crate::com::ffi::ffi_guard_result(|| {
            super::service::on_document_focus_changed();
            Ok(())
        })
    }

    fn OnPopContext(&self, _pic: Ref<ITfContext>) -> Result<()> {
        crate::com::ffi::ffi_guard_result(|| {
            super::service::on_document_focus_changed();
            Ok(())
        })
    }
}

/// 挂上线程焦点与文档上下文焦点通知，返回句柄供 [`unadvise`]。
pub(super) fn advise(thread_mgr: &ITfThreadMgr) -> Result<FocusAdvice> {
    let source: ITfSource = thread_mgr.cast()?;
    let obj: ComObject<ThreadFocusSink> = ThreadFocusSink {
        _module_ref: crate::com::module_ref::ModuleRefGuard::new(),
    }
    .into();
    let thread_sink: ITfThreadFocusSink = obj.to_interface();
    let thread_cookie = unsafe { source.AdviseSink(&ITfThreadFocusSink::IID, &thread_sink)? };
    let mgr_sink: ITfThreadMgrEventSink = obj.to_interface();
    let mgr_cookie = unsafe { source.AdviseSink(&ITfThreadMgrEventSink::IID, &mgr_sink) }.ok();
    Ok(FocusAdvice {
        source,
        thread_cookie,
        mgr_cookie,
    })
}

pub(super) fn unadvise(advice: FocusAdvice) {
    if let Some(cookie) = advice.mgr_cookie {
        let _ = unsafe { advice.source.UnadviseSink(cookie) };
    }
    let _ = unsafe { advice.source.UnadviseSink(advice.thread_cookie) };
}
