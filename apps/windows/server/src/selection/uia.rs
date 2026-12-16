//! 用系统辅助接口（UI Automation）读前台的选中文字：读屏软件用的那套，不碰剪贴板。
//! Chrome、Edge、Word、记事本等的文本控件与网页文档实现了 TextPattern；焦点在链接、段落这类子元素上时往上找几层。

use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationTextPattern, UIA_TextPatternId,
};

/// 往上找带 TextPattern 的祖先的层数上限。
const MAX_PARENTS: usize = 6;

/// 辅助接口判定。只有系统确认私密时才禁止降级取词。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextPrivacy {
    Allowed,

    Password,

    Unavailable,
}

pub(super) fn selected_text(max_chars: usize) -> (TextPrivacy, Option<String>) {
    if crate::lookup::is_private() {
        return (TextPrivacy::Password, None);
    }
    if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
        return (TextPrivacy::Unavailable, None);
    }
    let text = read(max_chars).unwrap_or((TextPrivacy::Unavailable, None));
    unsafe { CoUninitialize() };
    text
}

fn read(max_chars: usize) -> windows::core::Result<(TextPrivacy, Option<String>)> {
    unsafe {
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let mut element = automation.GetFocusedElement()?;
        let privacy = allows_text(&automation, &element);
        if privacy != TextPrivacy::Allowed {
            return Ok((privacy, None));
        }
        let walker = automation.ControlViewWalker()?;
        for _ in 0..=MAX_PARENTS {
            if let Ok(pattern) =
                element.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
            {
                return Ok((privacy, selection_of(&pattern, max_chars)));
            }
            match walker.GetParentElement(&element) {
                Ok(parent) => element = parent,
                Err(_) => break,
            }
        }
        Ok((privacy, None))
    }
}

/// 走 RawView，避免 ControlView 跳过声明密码属性的容器。
pub(crate) fn allows_text(
    automation: &IUIAutomation,
    element: &IUIAutomationElement,
) -> TextPrivacy {
    let mut ancestry = None;
    walk_privacy(
        element.clone(),
        |element| unsafe {
            element
                .CurrentIsPassword()
                .map(|value| value.as_bool())
                .ok()
        },
        |element| unsafe {
            if ancestry.is_none() {
                ancestry = Some((
                    automation.GetRootElement().ok()?,
                    automation.RawViewWalker().ok()?,
                ));
            }
            let (root, walker) = ancestry.as_ref()?;
            if automation.CompareElements(element, root).ok()?.as_bool() {
                return Some(None);
            }
            Some(Some(walker.GetParentElement(element).ok()?))
        },
        crate::lookup::is_private,
    )
}

fn walk_privacy<T>(
    mut element: T,
    mut password: impl FnMut(&T) -> Option<bool>,
    mut parent: impl FnMut(&T) -> Option<Option<T>>,
    private: impl Fn() -> bool,
) -> TextPrivacy {
    let mut complete = true;
    for _ in 0..128 {
        if private() {
            return TextPrivacy::Password;
        }
        match password(&element) {
            Some(true) => return TextPrivacy::Password,
            Some(false) => {}
            None => complete = false,
        }
        match parent(&element) {
            Some(Some(next)) => element = next,
            Some(None) if complete => return TextPrivacy::Allowed,
            _ => return TextPrivacy::Unavailable,
        }
    }
    TextPrivacy::Unavailable
}

fn selection_of(pattern: &IUIAutomationTextPattern, max_chars: usize) -> Option<String> {
    let ranges = unsafe { pattern.GetSelection() }.ok()?;
    let count = unsafe { ranges.Length() }.unwrap_or(0);
    let mut text = String::new();
    for index in 0..count {
        let Ok(range) = (unsafe { ranges.GetElement(index) }) else {
            continue;
        };
        if let Ok(part) = unsafe { range.GetText(max_chars as i32) } {
            text.push_str(&part.to_string());
        }
    }
    let text = text.trim();
    (!text.is_empty()).then(|| text.chars().take(max_chars).collect())
}

#[cfg(test)]
mod tests {
    use super::{TextPrivacy, walk_privacy};

    #[test]
    fn unavailable_ancestor_does_not_hide_a_confirmed_password() {
        let result = walk_privacy(
            0,
            |node| match node {
                0 => None,
                95 => Some(true),
                _ => Some(false),
            },
            |node| Some(Some(node + 1)),
            || false,
        );
        assert_eq!(result, TextPrivacy::Password);
    }

    #[test]
    fn unknown_timeout_or_depth_are_distinct_from_password() {
        assert_eq!(
            walk_privacy(0, |_| Some(false), |node| Some(Some(node + 1)), || false),
            TextPrivacy::Unavailable
        );
        assert_eq!(
            walk_privacy(0, |_| None, |_| None, || false),
            TextPrivacy::Unavailable
        );
        assert_eq!(
            walk_privacy(0, |_| Some(false), |_| Some(None), || false),
            TextPrivacy::Allowed
        );
        assert_eq!(
            walk_privacy(0, |_| None, |_| None, || true),
            TextPrivacy::Password
        );
    }
}
