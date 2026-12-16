//! 返回符合 COM 与 Win32 约定的 panic 回退值，并检查 ABI 指针的空值与对齐。

use windows::Win32::Foundation::{E_FAIL, E_POINTER, LRESULT};
use windows::core::{BOOL, GUID, HRESULT, Result};

use qingjian_ipc::ffi::guard;

pub(super) fn ffi_guard_result<T>(call: impl FnOnce() -> Result<T>) -> Result<T> {
    ffi_guard_result_allow_exit(|| {
        if super::process_exiting() {
            return Err(E_FAIL.into());
        }
        call()
    })
}

/// 要在退出态初始化 ABI 输出参数的入口也需要先拦截 panic。
pub(super) fn ffi_guard_result_allow_exit<T>(call: impl FnOnce() -> Result<T>) -> Result<T> {
    qingjian_ipc::ffi::guard_with(|| Err(E_FAIL.into()), call)
}

pub(super) fn ffi_guard_hr(fallback: HRESULT, call: impl FnOnce() -> HRESULT) -> HRESULT {
    guard(fallback, call)
}

pub(super) fn ffi_guard_bool(call: impl FnOnce() -> BOOL) -> BOOL {
    guard(false.into(), call)
}

pub(super) fn ffi_guard_lresult(call: impl FnOnce() -> LRESULT) -> LRESULT {
    guard(LRESULT(0), call)
}

pub(super) fn valid_pointer<T>(pointer: *const T) -> bool {
    !pointer.is_null() && pointer.is_aligned()
}

/// 调用方要保证非空且对齐的指针指向可读取的 COM GUID。
pub(super) unsafe fn read_guid(pointer: *const GUID) -> Result<GUID> {
    if !valid_pointer(pointer) {
        return Err(E_POINTER.into());
    }
    Ok(unsafe { pointer.read() })
}

#[cfg(test)]
mod tests {
    use super::{ffi_guard_result, read_guid};
    use windows::Win32::Foundation::{E_FAIL, E_POINTER};
    use windows::core::GUID;

    #[test]
    fn rejects_null_and_misaligned_guids() {
        assert_eq!(
            unsafe { read_guid(std::ptr::null()) }
                .expect_err("null GUID")
                .code(),
            E_POINTER
        );
        let value = GUID::from_u128(42);
        let misaligned = (&raw const value).cast::<u8>().wrapping_add(1).cast();
        assert_eq!(
            unsafe { read_guid(misaligned) }
                .expect_err("misaligned GUID")
                .code(),
            E_POINTER
        );
        assert_eq!(unsafe { read_guid(&value) }.expect("valid GUID"), value);
    }

    #[test]
    fn maps_panics_to_com_failures() {
        assert_eq!(
            ffi_guard_result::<()>(|| panic!("boundary test"))
                .expect_err("panic")
                .code(),
            E_FAIL
        );
    }
}
