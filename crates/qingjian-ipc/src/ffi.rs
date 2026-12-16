//! Rust 回调在系统 ABI 边界处拦截 panic。

use std::panic::{AssertUnwindSafe, catch_unwind};

pub fn guard<T>(fallback: T, call: impl FnOnce() -> T) -> T {
    guard_with(|| fallback, call)
}

pub fn guard_with<T>(fallback: impl FnOnce() -> T, call: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(call)) {
        Ok(value) => value,
        Err(payload) => {
            // 自定义 panic 载荷的析构也可能 panic，不能在系统栈上析构。
            std::mem::forget(payload);
            fallback()
        }
    }
}
