use std::cell::Cell;
use std::rc::Rc;

use windows::Win32::UI::TextServices::{
    ITfComposition, ITfCompositionSink, ITfCompositionSink_Impl,
};
use windows::core::{Ref, Result, implement};

use super::Shared;
use crate::com::log::log;

/// 应用强行结束我们的组句（如点到别处）时框架回调。拼音已被框架定成普通文本，
/// 只清本地状态、记下 Server 缓冲要清，绝不能再把 Server 交出的文本插一次。
#[implement(ITfCompositionSink)]
pub(super) struct CompositionSink {
    shared: Rc<Shared>,

    _module_ref: crate::com::module_ref::ModuleRefGuard,
}

impl CompositionSink {
    pub(super) fn new(shared: Rc<Shared>) -> Self {
        Self {
            shared,
            _module_ref: crate::com::module_ref::ModuleRefGuard::new(),
        }
    }
}

impl ITfCompositionSink_Impl for CompositionSink_Impl {
    fn OnCompositionTerminated(
        &self,
        _ecwrite: u32,
        _composition: Ref<ITfComposition>,
    ) -> Result<()> {
        crate::com::ffi::ffi_guard_result(|| {
            log("组句被应用终止，清本地状态");
            self.shared.terminated();
            Ok(())
        })
    }
}

/// 瞬态组句提交专用的轻量接收器：只记录宿主是否提前终止，不触发 [`Shared::terminated`]。
#[implement(ITfCompositionSink)]
pub(super) struct TransientCompositionSink {
    terminated: Rc<Cell<bool>>,

    _module_ref: crate::com::module_ref::ModuleRefGuard,
}

impl TransientCompositionSink {
    pub(super) fn new(terminated: Rc<Cell<bool>>) -> Self {
        Self {
            terminated,
            _module_ref: crate::com::module_ref::ModuleRefGuard::new(),
        }
    }
}

impl ITfCompositionSink_Impl for TransientCompositionSink_Impl {
    fn OnCompositionTerminated(
        &self,
        _ecwrite: u32,
        _composition: Ref<ITfComposition>,
    ) -> Result<()> {
        crate::com::ffi::ffi_guard_result(|| {
            self.terminated.set(true);
            Ok(())
        })
    }
}
