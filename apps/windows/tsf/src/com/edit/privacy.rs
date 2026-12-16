//! 异步检查焦点的输入范围，避免在跨进程 TSF 文本存区申请同步编辑锁。

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use windows::Win32::Foundation::E_FAIL;

use windows::Win32::UI::TextServices::{ITfContext, ITfEditSession_Impl, TF_ES_ASYNC, TF_ES_READ};
use windows::core::{Error, Result, implement};

use crate::com::composition::Shared;

#[implement(windows::Win32::UI::TextServices::ITfEditSession)]
struct PrivacySession {
    context: crate::com::external::External<ITfContext>,

    shared: Rc<Shared>,

    _module_ref: crate::com::module_ref::ModuleRefGuard,
}

impl ITfEditSession_Impl for PrivacySession_Impl {
    fn DoEditSession(&self, ec: u32) -> Result<()> {
        crate::com::ffi::ffi_guard_result(|| {
            catch_unwind(AssertUnwindSafe(|| {
                if crate::com::service::focused_document().as_ref() == Some(&*self.context) {
                    self.shared
                        .finish_privacy_probe(&self.context, scope_is_private(&self.context, ec));
                }
            }))
            .map_err(|_| {
                crate::com::log::error("Input privacy check panicked");
                Error::from(E_FAIL)
            })
        })
    }
}

pub(crate) fn scope_is_private(context: &ITfContext, ec: u32) -> bool {
    use crate::com::context::{empty_context, keyboard_disabled_only};
    !empty_context(context)
        && (keyboard_disabled_only(context)
            || super::anchor::selection_range(context, ec)
                .is_some_and(|range| super::surrounding::private_input(context, ec, &range)))
}

pub(crate) fn refresh_privacy(context: &ITfContext, client_id: u32, shared: Rc<Shared>) {
    if !shared.begin_privacy_probe(context) {
        return;
    }
    let session = PrivacySession {
        _module_ref: crate::com::module_ref::ModuleRefGuard::new(),
        context: crate::com::external::External::new(context.clone()),
        shared: Rc::clone(&shared),
    };
    if let Err(error) =
        super::update::request(context, client_id, session.into(), TF_ES_READ | TF_ES_ASYNC)
    {
        shared.cancel_privacy_probe(context);
        crate::com::log::log(format_args!(
            "Input privacy check unavailable: {}",
            error.code()
        ));
    }
}
