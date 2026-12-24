//! 候选窗口的定位锚点：组句起点 / 选区在屏幕上的矩形，拿不到时退到鼠标位置。
//! 组句期间拿不到时不再逐键追着鼠标走，由调用方沿用这一段先前的锚点（见 `composition::report_caret`）。
//!
//! 微信 4.x 对「非空范围」的 GetTextExt 只回终点处 1 像素残片（首键却给整行高，实测
//! (…,1062,…,1082) 对 (…,1063,…,1064)），锚点因此逐键跳、贴下方还盖住输入行——组句
//! 一律折叠到起点再量（对齐 weasel），残片按上次的正常行高补回整行。

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicI32, Ordering};

use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    DPI_AWARENESS_PER_MONITOR_AWARE, GetAwarenessFromDpiAwarenessContext,
    GetThreadDpiAwarenessContext, GetWindowDpiAwarenessContext,
    LogicalToPhysicalPointForPerMonitorDPI, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetFocus;
use windows::Win32::UI::TextServices::{
    ITfContext, ITfContextView, ITfRange, TF_ANCHOR_START, TF_DEFAULT_SELECTION, TF_SELECTION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetPhysicalCursorPos,
};
use windows::core::BOOL;

use qingjian_ipc::protocol::ScreenRect;

/// `range` 的屏幕矩形，拿不到（有些应用给全零 / 空矩形）退到鼠标处；残片矩形补回整行。
pub(crate) fn anchor_rect(context: &ITfContext, ec: u32, range: &ITfRange) -> ScreenRect {
    measured_rect(context, ec, range).unwrap_or_else(|| {
        crate::com::log::log("候选锚点 来源=鼠标回退");
        mouse_screen_rect()
    })
}

/// `range` 的屏幕矩形，拿不到（有些应用给全零 / 空矩形）为 `None`；残片矩形补回整行。
/// 每次量都留一行日志：候选框「上下乱跳」的排查全靠它（微信首键矩形坏掉一类的应用怪癖要有数据才能定）。
pub(crate) fn measured_rect(context: &ITfContext, ec: u32, range: &ITfRange) -> Option<ScreenRect> {
    let (mut rect, source) = collapsed_rect(context, ec, range)
        .map(|rect| (rect, "起点"))
        .or_else(|| range_rect(context, ec, range).map(|rect| (rect, "整段")))?;
    let repaired = repair_degenerate(&mut rect);
    crate::com::log::log(format_args!(
        "候选锚点 来源={source} rect=({},{},{},{}){}",
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        if repaired {
            "（残片已补整行）"
        } else {
            ""
        },
    ));
    Some(to_screen(rect))
}

/// 组句**起点**的矩形：克隆范围折叠到起点再量。组句期间起点不动，锚点逐键稳定；
/// 微信对空范围（光标点）的 GetTextExt 正常，正好绕开非空范围的残片实现（小狼毫
/// Composition.cpp 同款策略）。克隆再折叠，不动组句本体的范围。
fn collapsed_rect(context: &ITfContext, ec: u32, range: &ITfRange) -> Option<RECT> {
    let clone = unsafe { range.Clone() }.ok()?;
    unsafe { clone.Collapse(ec, TF_ANCHOR_START) }.ok()?;
    range_rect(context, ec, &clone)
}

/// 插入点（没有选区时是光标，有选区时是选区）的屏幕矩形，量不到为 `None`。「只在候选窗口」模式应用里不放 marked text，
/// 没有组句范围可量，就用它给候选窗口定位。
pub(crate) fn caret_rect(context: &ITfContext, ec: u32) -> Option<ScreenRect> {
    measured_rect(context, ec, &selection_range(context, ec)?)
}

/// 当前选区的范围；`GetSelection` 移交所有权，由调用方释放。
pub(crate) fn selection_range(context: &ITfContext, ec: u32) -> Option<ITfRange> {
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
    unsafe { ManuallyDrop::take(&mut selection[0].range) }
}

/// 没有可量的范围时的锚点：鼠标处一个零宽、约一行高的矩形。
pub(crate) fn mouse_screen_rect() -> ScreenRect {
    to_screen(mouse_anchor())
}

/// 上一条正常锚点矩形量到的行高（物理像素），见 `repair_degenerate`。
static LAST_LINE_HEIGHT: AtomicI32 = AtomicI32::new(0);

/// 行高的可信区间：低于下限的是光标残片，高于上限的多半是整个编辑框，都不能当「一行」记。
const MIN_LINE_HEIGHT: i32 = 8;
const MAX_LINE_HEIGHT: i32 = 200;

/// 残片矩形按「顶边＝行顶、行高＝上次的正常行高」补回整行：同一行内摆放不再翻转，
/// 残片底边也不会把窗口顶进输入行。返回是否补过。
fn repair_degenerate(rect: &mut RECT) -> bool {
    let height = rect.bottom - rect.top;
    if (MIN_LINE_HEIGHT..=MAX_LINE_HEIGHT).contains(&height) {
        LAST_LINE_HEIGHT.store(height, Ordering::Relaxed);
        return false;
    }
    let remembered = LAST_LINE_HEIGHT.load(Ordering::Relaxed);
    if height < MIN_LINE_HEIGHT && remembered >= MIN_LINE_HEIGHT {
        rect.bottom = rect.top + remembered;
        return true;
    }
    false
}

/// 单轴合理跨度上限（物理像素）：防止损坏的宿主坐标或异常缩放溢出。
const MAX_REASONABLE_EXTENT: i32 = 32_768;

fn range_rect(context: &ITfContext, ec: u32, range: &ITfRange) -> Option<RECT> {
    let mut rect = RECT::default();
    let mut clipped = BOOL(0);
    let view = unsafe { context.GetActiveView().ok()? };
    unsafe {
        view.GetTextExt(ec, range, &mut rect, &mut clipped).ok()?;
    }
    let hwnd = resolve_host_window(&view);
    let per_monitor_aware = is_host_per_monitor_aware(hwnd);
    let normalized = normalize_anchor_rect(
        rect,
        per_monitor_aware,
        |mut pt| {
            let target = hwnd.filter(|w| !w.is_invalid() && !w.0.is_null());
            unsafe { LogicalToPhysicalPointForPerMonitorDPI(target, &mut pt).as_bool() }
                .then_some(pt)
        },
        point_on_real_monitor,
    );
    if normalized.is_none() && (rect.right > rect.left || rect.bottom > rect.top) {
        crate::com::log::log(format_args!(
            "GetTextExt anchor rejected after physical DPI normalization raw=({},{},{},{}) pm_aware={per_monitor_aware}",
            rect.left, rect.top, rect.right, rect.bottom
        ));
    }
    normalized
}

/// 获取宿主视图关联的窗口句柄，失败时依次回退本线程键盘焦点窗与前台窗口。
fn resolve_host_window(view: &ITfContextView) -> Option<HWND> {
    let valid = |hwnd: HWND| (!hwnd.is_invalid() && !hwnd.0.is_null()).then_some(hwnd);
    if let Ok(hwnd) = unsafe { view.GetWnd() }
        && let Some(hwnd) = valid(hwnd)
    {
        return Some(hwnd);
    }
    let focused = unsafe { GetFocus() };
    if let Some(hwnd) = valid(focused) {
        return Some(hwnd);
    }
    valid(unsafe { GetForegroundWindow() })
}

/// 判断宿主窗口（无句柄时取当前线程）是否已具备 Per-Monitor DPI 感知（PMv1 / PMv2）。
fn is_host_per_monitor_aware(hwnd: Option<HWND>) -> bool {
    let context = match hwnd {
        Some(hwnd) => {
            let ctx = unsafe { GetWindowDpiAwarenessContext(hwnd) };
            if ctx.0.is_null() {
                unsafe { GetThreadDpiAwarenessContext() }
            } else {
                ctx
            }
        }
        None => unsafe { GetThreadDpiAwarenessContext() },
    };
    unsafe { GetAwarenessFromDpiAwarenessContext(context) == DPI_AWARENESS_PER_MONITOR_AWARE }
}

/// 异构 DPI 物理坐标归一化纯函数：
/// - 若宿主本身已是 Per-Monitor Aware，验证矩形落在真实物理屏上且无异常越界后原样返回；
/// - 若宿主是非 PMv2（Unaware / System-Aware），将左上与右下逻辑坐标转换为物理像素，
///   做坐标反转、越界与在屏校验；API 不可用时安全回退原坐标在屏检查。
fn normalize_anchor_rect(
    raw: RECT,
    per_monitor_aware: bool,
    convert: impl Fn(POINT) -> Option<POINT>,
    on_monitor: impl Fn(POINT) -> bool,
) -> Option<RECT> {
    if raw.right < raw.left || raw.bottom < raw.top {
        return None;
    }
    if raw.right == raw.left && raw.bottom == raw.top {
        return None;
    }
    let valid_extent = |r: &RECT| {
        let w = i64::from(r.right) - i64::from(r.left);
        let h = i64::from(r.bottom) - i64::from(r.top);
        w >= 0
            && h >= 0
            && (w > 0 || h > 0)
            && w <= i64::from(MAX_REASONABLE_EXTENT)
            && h <= i64::from(MAX_REASONABLE_EXTENT)
    };
    let rect_on_monitor = |r: &RECT| {
        let center = POINT {
            x: r.left + (r.right - r.left) / 2,
            y: r.top + (r.bottom - r.top) / 2,
        };
        let end_x = if r.right > r.left {
            r.right - 1
        } else {
            r.left
        };
        let end_y = if r.bottom > r.top {
            r.bottom - 1
        } else {
            r.top
        };
        let samples = [
            POINT {
                x: r.left,
                y: r.top,
            },
            center,
            POINT { x: end_x, y: r.top },
            POINT {
                x: r.left,
                y: end_y,
            },
            POINT { x: end_x, y: end_y },
        ];
        samples
            .iter()
            .enumerate()
            .any(|(idx, &pt)| !samples[..idx].contains(&pt) && on_monitor(pt))
    };
    let is_valid = |r: &RECT| valid_extent(r) && rect_on_monitor(r);

    if per_monitor_aware {
        return is_valid(&raw).then_some(raw);
    }

    let tl = convert(POINT {
        x: raw.left,
        y: raw.top,
    });
    let br = convert(POINT {
        x: raw.right,
        y: raw.bottom,
    });
    if let (Some(tl), Some(br)) = (tl, br) {
        let physical = RECT {
            left: tl.x,
            top: tl.y,
            right: br.x,
            bottom: br.y,
        };
        return is_valid(&physical).then_some(physical);
    }
    is_valid(&raw).then_some(raw)
}

/// 点是否落在真实物理显示器上（多屏副屏负坐标合法，仅完全脱屏如 (-1000,-1000) 判无效）。
struct DpiContext(DPI_AWARENESS_CONTEXT);

impl Drop for DpiContext {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }
}

fn point_on_real_monitor(point: POINT) -> bool {
    let _dpi = DpiContext(unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    });
    unsafe { !MonitorFromPoint(point, MONITOR_DEFAULTTONULL).is_invalid() }
}

fn mouse_anchor() -> RECT {
    let mut point = POINT::default();
    if unsafe { GetPhysicalCursorPos(&mut point) }.is_err() {
        let _ = unsafe { GetCursorPos(&mut point) };
        let focused = unsafe { GetFocus() };
        if !focused.is_invalid()
            && !focused.0.is_null()
            && !is_host_per_monitor_aware(Some(focused))
        {
            let _ = unsafe { LogicalToPhysicalPointForPerMonitorDPI(Some(focused), &mut point) };
        }
    }
    RECT {
        left: point.x,
        top: point.y,
        right: point.x,
        bottom: point.y + 16,
    }
}

fn to_screen(rect: RECT) -> ScreenRect {
    ScreenRect {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard};

    use super::*;

    /// 各测试都读写全局的 `LAST_LINE_HEIGHT`，并行跑会互相踩，拿这把锁排队。
    fn serial() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn rect(top: i32, bottom: i32) -> RECT {
        RECT {
            left: 100,
            top,
            right: 103,
            bottom,
        }
    }

    // 微信输入框实测形状：首键整行高 20，之后每键 1 像素残片；补回后同一行底边一致，
    // 摆放判定不再翻转。
    #[test]
    fn fragment_is_repaired_to_last_line_height() {
        let _serial = serial();
        LAST_LINE_HEIGHT.store(0, Ordering::Relaxed);
        let mut orphan = rect(1063, 1064);
        assert!(!repair_degenerate(&mut orphan)); // 还没记过行高，照用残片
        assert_eq!(orphan.bottom, 1064);

        let mut first = rect(1062, 1082);
        assert!(!repair_degenerate(&mut first)); // 整行高，记下不补
        assert_eq!(first.bottom, 1082);

        let mut later = rect(1063, 1064);
        assert!(repair_degenerate(&mut later)); // 同行的残片补回整行
        assert_eq!(later.bottom, 1083);
    }

    // 整框矩形（整个编辑框那么高）不能当行高记，也不许被补。
    #[test]
    fn oversized_rect_is_neither_stored_nor_repaired() {
        let _serial = serial();
        LAST_LINE_HEIGHT.store(0, Ordering::Relaxed);
        let mut whole = rect(0, 900);
        assert!(!repair_degenerate(&mut whole));
        assert_eq!(whole.bottom, 900);
        assert_eq!(LAST_LINE_HEIGHT.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn normalizes_logical_anchor_on_heterogeneous_dpi_secondary_monitors() {
        // 场景 1：主屏 100% (0..1920)，右副屏 200% 物理区 [1920..5760, 0..2160]。
        // System-Aware (96 DPI) 宿主在右副屏的虚拟逻辑坐标落在 (2120, 100, 2120, 116)，
        // LogicalToPhysicalPointForPerMonitorDPI 按 2x 映射至物理坐标 (2320, 200, 2320, 232)。
        let in_monitors = |pt: POINT| {
            (0..1920).contains(&pt.x) && (0..1080).contains(&pt.y)
                || (1920..5760).contains(&pt.x) && (0..2160).contains(&pt.y)
                || (-1920..0).contains(&pt.x) && (0..1080).contains(&pt.y)
        };
        let scale_2x_on_right = |pt: POINT| {
            Some(if pt.x >= 1920 {
                POINT {
                    x: 1920 + (pt.x - 1920) * 2,
                    y: pt.y * 2,
                }
            } else {
                pt
            })
        };

        let logical_caret = RECT {
            left: 2120,
            top: 100,
            right: 2120,
            bottom: 116,
        };
        let normalized =
            normalize_anchor_rect(logical_caret, false, scale_2x_on_right, in_monitors)
                .expect("converted zero-width caret must be valid");
        assert_eq!(
            normalized,
            RECT {
                left: 2320,
                top: 200,
                right: 2320,
                bottom: 232,
            }
        );

        // 场景 2：PMv2 宿主返回物理坐标，不应二次缩放（含左侧负坐标副屏）。
        let pmv2_left_monitor = RECT {
            left: -800,
            top: 300,
            right: -798,
            bottom: 324,
        };
        let kept = normalize_anchor_rect(pmv2_left_monitor, true, scale_2x_on_right, in_monitors)
            .expect("PMv2 coordinates pass through unchanged");
        assert_eq!(kept, pmv2_left_monitor);

        // 场景 3：屏幕外假坐标（如全屏游戏 (-1000, -1000)）或反转越界矩形被防呆拦截。
        let bogus = RECT {
            left: -5000,
            top: -5000,
            right: -4990,
            bottom: -4970,
        };
        assert_eq!(normalize_anchor_rect(bogus, false, Some, in_monitors), None);
        let inverted_conversion = normalize_anchor_rect(
            RECT {
                left: 100,
                top: 100,
                right: 120,
                bottom: 120,
            },
            false,
            |pt| Some(POINT { x: -pt.x, y: -pt.y }),
            |_| true,
        );
        assert_eq!(inverted_conversion, None);
    }

    #[test]
    fn keeps_edge_touching_anchors_and_rejects_fully_offscreen_rects() {
        let in_monitor = |pt: POINT| (0..1920).contains(&pt.x) && (0..1080).contains(&pt.y);

        let edge_cases = [
            RECT {
                left: 500,
                top: 1079,
                right: 500,
                bottom: 1095,
            },
            RECT {
                left: 500,
                top: 1075,
                right: 500,
                bottom: 1091,
            },
            RECT {
                left: 1919,
                top: 500,
                right: 1935,
                bottom: 516,
            },
            RECT {
                left: 1919,
                top: 1079,
                right: 1919,
                bottom: 1095,
            },
            RECT {
                left: 500,
                top: -15,
                right: 500,
                bottom: 1,
            },
            RECT {
                left: -15,
                top: 500,
                right: 1,
                bottom: 516,
            },
        ];
        for rect in edge_cases {
            assert_eq!(
                normalize_anchor_rect(rect, true, Some, in_monitor),
                Some(rect)
            );
            assert_eq!(
                normalize_anchor_rect(rect, false, Some, in_monitor),
                Some(rect)
            );
        }

        let offscreen_cases = [
            RECT {
                left: 500,
                top: 1080,
                right: 500,
                bottom: 1096,
            },
            RECT {
                left: 1920,
                top: 500,
                right: 1936,
                bottom: 516,
            },
            RECT {
                left: 500,
                top: -16,
                right: 500,
                bottom: 0,
            },
            RECT {
                left: -32_000,
                top: -32_000,
                right: -32_000,
                bottom: -31_984,
            },
        ];
        for rect in offscreen_cases {
            assert_eq!(normalize_anchor_rect(rect, true, Some, in_monitor), None);
            assert_eq!(normalize_anchor_rect(rect, false, Some, in_monitor), None);
        }
    }
}

#[cfg(test)]
#[test]
fn validates_physical_cursor_and_restores_non_per_monitor_context() {
    use windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_UNAWARE;
    let mut point = POINT::default();
    if unsafe { GetPhysicalCursorPos(&mut point) }.is_err() {
        return;
    }
    let previous = unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE) };
    assert!(!previous.is_invalid());
    let _restore = DpiContext(previous);
    let under_test = unsafe { GetThreadDpiAwarenessContext() };
    assert!(point_on_real_monitor(point));
    assert!(
        normalize_anchor_rect(
            RECT {
                left: point.x,
                right: point.x,
                top: point.y,
                bottom: point.y + 10
            },
            false,
            Some,
            point_on_real_monitor
        )
        .is_some()
    );
    assert_eq!(unsafe { GetThreadDpiAwarenessContext() }, under_test);
}
