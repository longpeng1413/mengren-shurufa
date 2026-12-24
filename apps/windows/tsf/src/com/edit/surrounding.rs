//! 组句起始时读应用光标前的文字，给本地整句模型当前文（对应 macOS 壳的 `surrounding_text`），
//! 顺手按输入范围判这个输入框私密不私密（[`private_input`]）。在起组句的那次读写会话里做（此时选区还是原来的插入点，
//! 拼音还没插进去），不另开会话。

use std::mem::ManuallyDrop;

use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VT_UNKNOWN;
use windows::Win32::UI::TextServices::{
    GUID_PROP_INPUTSCOPE, IS_ALPHANUMERIC_PIN, IS_NUMERIC_PASSWORD, IS_NUMERIC_PIN, IS_PASSWORD,
    IS_PRIVATE, ITfContext, ITfInputScope, ITfRange, InputScope, TF_ANCHOR_START,
    TF_DEFAULT_SELECTION, TF_SELECTION,
};
use windows::core::Interface;

/// 往前读多少字（与 macOS 壳的 `RESCORE_LOOKBACK` 一致）。
const LOOKBACK: i32 = 64;

const MAX_SELECTED_UTF16: usize = 32;

/// 起组句时对输入框的判断：私密不私密，以及不私密时光标前的文字与非空选区。
pub(crate) struct InputContext {
    /// 输入范围声明了私密 / 密码 / PIN（[`SECRET_SCOPES`]）：不读前文，Server 侧不学不记不发云端。
    pub(crate) private: bool,

    /// 当前选区起点之前最多 [`LOOKBACK`] 个 UTF-16 单元的文本。私密、没有选区、读不到时为 `None`。
    pub(crate) before: Option<String>,

    pub(crate) selected: Option<String>,
}

/// 起组句时读一次：先判私密，不私密再读选区与前文。
pub(crate) fn input_context(context: &ITfContext, ec: u32) -> InputContext {
    use crate::com::context::{empty_context, keyboard_disabled_only};
    if empty_context(context) {
        return InputContext {
            private: false,
            before: None,
            selected: None,
        };
    }
    if keyboard_disabled_only(context) {
        return InputContext {
            private: true,
            before: None,
            selected: None,
        };
    }
    let Some(range) = current_selection(context, ec) else {
        return InputContext {
            private: false,
            before: None,
            selected: None,
        };
    };
    if private_input(context, ec, &range) {
        crate::com::log::log("私密输入框，不读光标前文");
        return InputContext {
            private: true,
            before: None,
            selected: None,
        };
    }
    let selected = selected_text(&range, ec);
    let before = unsafe { range.Collapse(ec, TF_ANCHOR_START) }
        .ok()
        .and_then(|()| text_before_caret(context, ec, range));
    InputContext {
        private: false,
        before,
        selected,
    }
}

fn selected_text(range: &ITfRange, ec: u32) -> Option<String> {
    let mut buf = [0u16; MAX_SELECTED_UTF16 + 1];
    let mut fetched = 0u32;
    unsafe { range.GetText(ec, 0, &mut buf, &mut fetched) }.ok()?;
    let count = fetched as usize;
    if count == 0 || count > MAX_SELECTED_UTF16 {
        return None;
    }
    let text = String::from_utf16_lossy(&buf[..count]);
    (!text.is_empty()).then_some(text)
}

/// `range`（已折成插入点）之前最多 [`LOOKBACK`] 个 UTF-16 单元的文本；读不到 / 为空是 `None`。
fn text_before_caret(context: &ITfContext, ec: u32, range: ITfRange) -> Option<String> {
    let _ = context;
    let mut shifted = 0i32;
    unsafe { range.ShiftStart(ec, -LOOKBACK, &mut shifted, std::ptr::null()) }.ok()?;
    if shifted == 0 {
        return None;
    }
    let mut buf = [0u16; LOOKBACK as usize];
    let mut fetched = 0u32;
    unsafe { range.GetText(ec, 0, &mut buf, &mut fetched) }.ok()?;
    let text = String::from_utf16_lossy(&buf[..(fetched as usize).min(buf.len())]);
    (!text.is_empty()).then_some(text)
}

fn current_selection(context: &ITfContext, ec: u32) -> Option<ITfRange> {
    let mut selection = [TF_SELECTION::default()];
    let mut fetched = 0u32;
    unsafe {
        context
            .GetSelection(ec, TF_DEFAULT_SELECTION, &mut selection, &mut fetched)
            .ok()?;
    }
    if fetched == 0 {
        return None;
    }
    // GetSelection 移交 range 的所有权（ManuallyDrop），取出后由这里释放。
    unsafe { ManuallyDrop::take(&mut selection[0].range) }
}

/// 算作私密的输入范围：密码 / PIN 之外还有 `IS_PRIVATE`——Chromium（Edge / Chrome）给密码框与无痕窗口里所有输入框报的
/// 都是它（含义是「别学」），不是 `IS_PASSWORD`。真正的密码框另有 `KEYBOARD_DISABLED` compartment 让整键放行
/// （见 [`crate::com::context`]），到不了这里；这里兜的是没禁键盘但声明了私密的输入框：照常组句，但不读前文、不学、不记、不发云端。
const SECRET_SCOPES: [InputScope; 5] = [
    IS_PASSWORD,
    IS_PRIVATE,
    IS_NUMERIC_PASSWORD,
    IS_NUMERIC_PIN,
    IS_ALPHANUMERIC_PIN,
];

/// 输入框声明了私密类输入范围（`GUID_PROP_INPUTSCOPE` 里含 [`SECRET_SCOPES`] 之一）。拿不到属性按不私密。
pub(super) fn private_input(context: &ITfContext, ec: u32, range: &ITfRange) -> bool {
    input_scopes_are_private(context, ec, range).unwrap_or(false)
}

fn input_scopes_are_private(context: &ITfContext, ec: u32, range: &ITfRange) -> Option<bool> {
    let property = unsafe { context.GetAppProperty(&GUID_PROP_INPUTSCOPE).ok()? };
    let value = unsafe { property.GetValue(ec, range).ok()? };
    // SAFETY: 只在 vt 是 VT_UNKNOWN 时读 punkVal 那个联合体成员。
    let scope: ITfInputScope = unsafe {
        let inner = &value.Anonymous.Anonymous;
        if inner.vt != VT_UNKNOWN {
            return None;
        }
        inner.Anonymous.punkVal.as_ref()?.cast().ok()?
    };
    let mut scopes: *mut InputScope = std::ptr::null_mut();
    let mut count = 0u32;
    unsafe { scope.GetInputScopes(&mut scopes, &mut count).ok()? };
    if scopes.is_null() {
        return None;
    }
    // SAFETY: GetInputScopes 返回 count 个元素的 CoTaskMem 数组，由调用方释放。
    unsafe {
        let list = std::slice::from_raw_parts(scopes, count as usize);
        crate::com::log::log(format_args!("Input scopes: {list:?}"));
        let private = list.iter().any(|scope| SECRET_SCOPES.contains(scope));
        CoTaskMemFree(Some(scopes.cast()));
        Some(private)
    }
}
