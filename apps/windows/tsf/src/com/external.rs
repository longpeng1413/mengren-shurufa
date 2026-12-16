//! 进程退出时避免调用宿主 DLL 已卸载的 COM 虚表。

use std::mem::{ManuallyDrop, forget};
use std::ops::Deref;

pub(super) struct External<T>(ManuallyDrop<T>);

impl<T> External<T> {
    pub(super) fn new(value: T) -> Self {
        Self(ManuallyDrop::new(value))
    }
}

impl<T> Deref for External<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> Drop for External<T> {
    fn drop(&mut self) {
        if !super::process_exiting() {
            // SAFETY: 只有这里会释放该值。
            unsafe { ManuallyDrop::drop(&mut self.0) };
        }
    }
}

pub(super) fn forget_on_exit<T: Default>(value: &mut T) {
    if super::process_exiting() {
        forget(std::mem::take(value));
    }
}
