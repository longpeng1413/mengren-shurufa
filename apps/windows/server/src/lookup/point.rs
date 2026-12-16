//! 鼠标下的词：先问系统辅助接口（网页、Word、记事本这类给出文字范围的程序），
//! 程序不给文字范围时截图识字（[`super::ocr`]）。在独立的工作线程上调，可能被卡住的程序拖住。

use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    SAFEARRAY,
};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElemsize,
    SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTextPattern,
    IUIAutomationTextRange, TextUnit_Word, UIA_TextPatternId,
};

/// 往上找带 TextPattern 的祖先的层数上限。
const MAX_PARENTS: usize = 6;

/// 一个词最多取多少字。
const MAX_CHARS: i32 = 64;

/// 词框四周放宽多少再判断鼠标在不在词上（物理像素）：有的程序给的框比字形略小。
const SLACK: i32 = 2;

static CHECKING: AtomicBool = AtomicBool::new(false);

struct CheckingGuard(&'static AtomicBool);

impl CheckingGuard {
    fn acquire(checking: &'static AtomicBool) -> Option<Self> {
        if checking.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(Self(checking))
    }
}

impl Drop for CheckingGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// 鼠标 `(x, y)` 下的词及其屏幕位置；取不到回 `None`。
pub(super) fn word_at(x: i32, y: i32) -> Option<(String, RECT)> {
    use crate::selection::uia::TextPrivacy;
    use std::time::Duration;

    if super::is_private() {
        return None;
    }
    let target = super::icon::root_at(x, y);
    let result = CheckingGuard::acquire(&CHECKING).and_then(|checking| {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("qingjian-hover-uia".into())
            .spawn(move || {
                let result = inspect_point(x, y);
                drop(checking);
                send.send(result).ok();
            })
            .ok()?;
        receive.recv_timeout(Duration::from_millis(800)).ok()
    });
    if super::is_private() || super::icon::root_at(x, y) != target {
        return None;
    }
    match result {
        Some((TextPrivacy::Password, _)) => None,
        Some((TextPrivacy::Allowed, found)) => found,
        _ => {
            if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
                return None;
            }
            let result = super::ocr::word_at(x, y);
            unsafe { CoUninitialize() };
            result
        }
    }
}

fn inspect_point(x: i32, y: i32) -> (crate::selection::uia::TextPrivacy, Option<(String, RECT)>) {
    use crate::selection::uia::{TextPrivacy, allows_text};

    if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
        return (TextPrivacy::Unavailable, None);
    }
    let found = (|| -> windows::core::Result<_> {
        let (automation, element) = unsafe {
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
            let element = automation.ElementFromPoint(POINT { x, y })?;
            (automation, element)
        };
        let privacy = allows_text(&automation, &element);
        if privacy == TextPrivacy::Allowed {
            return automation_word(&automation, element, x, y).map(|found| (privacy, found));
        }
        Ok((privacy, None))
    })()
    .unwrap_or((TextPrivacy::Unavailable, None));
    unsafe { CoUninitialize() };
    found
}

/// 程序给了文字范围就回 Ok，没给回 Err 供调用方改用识字。
fn automation_word(
    automation: &IUIAutomation,
    mut element: IUIAutomationElement,
    x: i32,
    y: i32,
) -> windows::core::Result<Option<(String, RECT)>> {
    let point = POINT { x, y };
    unsafe {
        let walker = automation.ControlViewWalker()?;
        for _ in 0..=MAX_PARENTS {
            // 不支持时 windows 库把「成功但为空」也当错误交回来
            if let Ok(pattern) =
                element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
            {
                let range = pattern.RangeFromPoint(point)?;
                range.ExpandToEnclosingUnit(TextUnit_Word)?;
                let text = range.GetText(MAX_CHARS)?.to_string();
                let word = text.trim_matches(|c: char| !c.is_alphanumeric());
                // RangeFromPoint 给的是离鼠标最近的词，鼠标在空白处时也会给：看词框盖不盖住鼠标
                let rect = boxes(&range)?.into_iter().find(|rect| {
                    (rect.left - SLACK..rect.right + SLACK).contains(&x)
                        && (rect.top - SLACK..rect.bottom + SLACK).contains(&y)
                });
                return Ok(rect
                    .filter(|_| !word.is_empty())
                    .map(|rect| (word.to_owned(), rect)));
            }
            element = walker.GetParentElement(&element)?;
        }
        Err(windows::core::Error::empty())
    }
}

/// 文字范围的各段屏幕框（一个词折行时有多段）：`GetBoundingRectangles` 给的是按 左、上、宽、高 排的双精度数组。
fn boxes(range: &IUIAutomationTextRange) -> windows::core::Result<Vec<RECT>> {
    unsafe {
        let array = range.GetBoundingRectangles()?;
        if array.is_null() {
            return Ok(Vec::new());
        }
        let array = RectArray(array);
        if SafeArrayGetDim(array.0) != 1
            || SafeArrayGetElemsize(array.0) as usize != size_of::<f64>()
        {
            return Ok(Vec::new());
        }
        let lower = SafeArrayGetLBound(array.0, 1)?;
        let upper = SafeArrayGetUBound(array.0, 1)?;
        let count = usize::try_from(i64::from(upper) - i64::from(lower) + 1).unwrap_or(0);
        if count == 0 || count > isize::MAX as usize / size_of::<f64>() {
            return Ok(Vec::new());
        }
        let mut data = std::ptr::null_mut();
        SafeArrayAccessData(array.0, &mut data)?;
        let _access = ArrayAccess { array: &array };
        let data = data.cast::<f64>();
        if data.is_null() || !data.is_aligned() {
            return Ok(Vec::new());
        }
        let values = std::slice::from_raw_parts(data, count);
        let rects = values
            .chunks_exact(4)
            .map(|v| RECT {
                left: v[0] as i32,
                top: v[1] as i32,
                right: (v[0] + v[2]) as i32,
                bottom: (v[1] + v[3]) as i32,
            })
            .collect();
        Ok(rects)
    }
}

struct RectArray(*mut SAFEARRAY);

impl Drop for RectArray {
    fn drop(&mut self) {
        if let Err(error) = unsafe { SafeArrayDestroy(self.0) } {
            tracing::debug!(
                code = error.code().0,
                "Could not release UI Automation rectangles"
            );
        }
    }
}

struct ArrayAccess<'a> {
    array: &'a RectArray,
}

impl Drop for ArrayAccess<'_> {
    fn drop(&mut self) {
        if let Err(error) = unsafe { SafeArrayUnaccessData(self.array.0) } {
            tracing::debug!(
                code = error.code().0,
                "Could not unlock UI Automation rectangles"
            );
        }
    }
}

#[cfg(test)]
#[test]
fn checking_flag_is_released_when_the_worker_panics() {
    static CHECKING: AtomicBool = AtomicBool::new(false);
    let checking = CheckingGuard::acquire(&CHECKING).expect("initial UIA check");
    assert!(CheckingGuard::acquire(&CHECKING).is_none());
    let worker = std::thread::spawn(move || {
        let _checking = checking;
        panic!("simulated UIA worker failure");
    });
    assert!(worker.join().is_err());
    assert!(CheckingGuard::acquire(&CHECKING).is_some());
}
