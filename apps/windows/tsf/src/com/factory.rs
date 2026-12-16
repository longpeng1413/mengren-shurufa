use core::ffi::c_void;
use std::sync::atomic::Ordering;

use windows::Win32::Foundation::{CLASS_E_NOAGGREGATION, E_FAIL, E_POINTER};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::core::{BOOL, GUID, IUnknown, Interface, Ref, Result, implement};

use super::SERVER_LOCKS;
use super::ffi::{ffi_guard_result, ffi_guard_result_allow_exit, valid_pointer};
use super::service::TextService;

/// 造 [`TextService`] 的无状态类厂。
#[implement(IClassFactory)]
pub struct ClassFactory {
    _module_ref: super::module_ref::ModuleRefGuard,
}

impl ClassFactory {
    pub(super) fn new() -> Self {
        Self {
            _module_ref: super::module_ref::ModuleRefGuard::new(),
        }
    }
}

impl IClassFactory_Impl for ClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Ref<IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> Result<()> {
        create_instance(punkouter, riid, ppvobject, super::process_exiting)
    }

    fn LockServer(&self, flock: BOOL) -> Result<()> {
        ffi_guard_result(|| {
            if flock.as_bool() {
                SERVER_LOCKS.fetch_add(1, Ordering::SeqCst);
            } else {
                // 0 时保留原值，避免在宿主多次解锁时下溢。
                SERVER_LOCKS
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |count| {
                        count.checked_sub(1)
                    })
                    .ok();
            }
            Ok(())
        })
    }
}

fn create_instance(
    outer: Ref<IUnknown>,
    iid: *const GUID,
    output: *mut *mut c_void,
    exiting: impl FnOnce() -> bool,
) -> Result<()> {
    ffi_guard_result_allow_exit(|| {
        if !valid_pointer(output) {
            return Err(E_POINTER.into());
        }
        unsafe { output.write(std::ptr::null_mut()) };
        if exiting() {
            return Err(E_FAIL.into());
        }
        if !outer.is_null() {
            return CLASS_E_NOAGGREGATION.ok();
        }
        if !valid_pointer(iid) {
            return Err(E_POINTER.into());
        }
        let unknown: IUnknown = TextService::new().into();
        unsafe { unknown.query(iid, output).ok() }
    })
}

#[cfg(test)]
mod tests {
    use super::{ClassFactory, SERVER_LOCKS, create_instance};
    use std::sync::atomic::Ordering;
    use windows::Win32::Foundation::{E_FAIL, S_FALSE};
    use windows::Win32::System::Com::IClassFactory;
    use windows::core::Ref;

    #[test]
    fn repeated_unlock_preserves_zero_and_never_hides_live_objects() {
        let factory: IClassFactory = ClassFactory::new().into();
        unsafe { factory.LockServer(true) }.expect("lock server");
        assert_eq!(SERVER_LOCKS.load(Ordering::SeqCst), 1);
        for _ in 0..3 {
            unsafe { factory.LockServer(false) }.expect("release server lock");
            assert_eq!(SERVER_LOCKS.load(Ordering::SeqCst), 0);
            assert_eq!(crate::com::DllCanUnloadNow(), S_FALSE);
        }
    }

    #[test]
    fn exiting_create_instance_clears_output_before_returning() {
        let mut output = std::ptr::dangling_mut();
        let error = create_instance(Ref::default(), std::ptr::null(), &mut output, || true)
            .expect_err("exiting instance creation");
        assert_eq!(error.code(), E_FAIL);
        assert!(output.is_null());
    }
}
