use std::sync::{Mutex, PoisonError};

use windows::Win32::Foundation::{E_FAIL, ERROR_CLASS_ALREADY_EXISTS, GetLastError};
use windows::Win32::UI::WindowsAndMessaging::{RegisterClassExW, UnregisterClassW, WNDCLASSEXW};
use windows::core::{Error, Result};

/// 进程内只注册一次的窗口类，放 `static` 里，每次建窗口前 [`Self::ensure`] 一下。
pub(crate) struct WindowClass {
    registered: Mutex<bool>,
}

impl WindowClass {
    pub(crate) const fn new() -> Self {
        Self {
            registered: Mutex::new(false),
        }
    }

    /// 首次注册；类残留时先注销，避免重载后仍调用旧的窗口过程。
    pub(crate) fn ensure(&self, build: impl FnOnce() -> WNDCLASSEXW) -> Result<()> {
        let mut registered = self
            .registered
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *registered {
            return Ok(());
        }
        let mut class = build();
        class.cbSize = size_of::<WNDCLASSEXW>() as u32;
        let mut atom = unsafe { RegisterClassExW(&class) };
        if atom == 0
            && unsafe { GetLastError() } == ERROR_CLASS_ALREADY_EXISTS
            && unsafe { UnregisterClassW(class.lpszClassName, Some(class.hInstance)) }.is_ok()
        {
            atom = unsafe { RegisterClassExW(&class) };
        }
        if atom == 0 {
            return Err(Error::from(E_FAIL));
        }
        *registered = true;
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn class_registration_retries_after_the_residual_window_is_destroyed() {
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, WINDOW_EX_STYLE, WS_POPUP,
    };
    use windows::core::w;

    unsafe extern "system" fn procedure(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        qingjian_ipc::ffi::guard(LRESULT(0), || unsafe {
            DefWindowProcW(hwnd, msg, wparam, lparam)
        })
    }

    let module = unsafe { GetModuleHandleW(None) }
        .expect("test module")
        .into();
    let name = w!("QingjianTsfRetryWindowClass");
    let build = || WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(procedure),
        hInstance: module,
        lpszClassName: name,
        ..Default::default()
    };
    assert_ne!(unsafe { RegisterClassExW(&build()) }, 0);
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            name,
            w!(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(module),
            None,
        )
    }
    .expect("residual window");
    let class = WindowClass::new();
    let blocked = class.ensure(build);
    unsafe { DestroyWindow(hwnd) }.expect("destroy residual window");
    assert!(blocked.is_err());
    class.ensure(build).expect("retry after destruction");
    class
        .ensure(|| panic!("registered class must be reused"))
        .expect("reuse registration");
    unsafe { UnregisterClassW(name, Some(module)) }.expect("release test class");
}
