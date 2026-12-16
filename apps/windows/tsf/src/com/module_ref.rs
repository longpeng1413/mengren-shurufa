//! 让 COM 对象完整析构后才允许卸载 DLL。

use std::sync::atomic::Ordering;

use super::OBJECT_REFS;

pub(super) struct ModuleRefGuard;

impl ModuleRefGuard {
    pub(super) fn new() -> Self {
        OBJECT_REFS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for ModuleRefGuard {
    fn drop(&mut self) {
        OBJECT_REFS.fetch_sub(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn holds_module_while_alive() {
        let guard = super::ModuleRefGuard::new();
        assert_eq!(
            super::super::DllCanUnloadNow(),
            windows::Win32::Foundation::S_FALSE
        );
        drop(guard);
    }
}
