//! 悬浮状态条：桌面上常驻、可拖动的四格浮窗 `[中 / 英][，。/ ,.][符][⚙]`，「符」打开符号面板。缺省由青简渲染器画（[`super::painter`]），
//! `renderer = "system"` 时复用分层窗口合成器与候选窗口的 GDI 主题。
//!
//! 按下鼠标先 `DragDetect`：挪出拖动阈值就交给系统的移动循环（`WM_NCLBUTTONDOWN` + `HTCAPTION`），
//! 拖动中 `WM_MOVING` 把内容区挡在工作区里，结束时 `WM_EXITSIZEMOVE` 报新位置；没挪就是点击，按 x 落进哪格。`WM_MOUSEACTIVATE` 回 `MA_NOACTIVATE` 不抢焦点。
//! 一格的规格在 [`cell`]，摆放与点击在 [`placement`]。

mod cell;
mod fullscreen;
mod placement;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use windows::Win32::Foundation::{
    COLORREF, E_INVALIDARG, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{GetDC, HDC, ReleaseDC, SetBkMode, TRANSPARENT};
use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::{DragDetect, ReleaseCapture};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, HTCAPTION, HTCLIENT, IDC_HAND,
    LoadCursorW, MA_NOACTIVATE, SendMessageW, WM_ENTERSIZEMOVE, WM_EXITSIZEMOVE, WM_LBUTTONDOWN,
    WM_MOUSEACTIVATE, WM_MOVING, WM_NCHITTEST, WM_NCLBUTTONDOWN, WM_TIMER, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{Error, PCWSTR, Result, w};

use qingjian_platform::Appearance;
use qingjian_render::StatusCell;

use self::cell::CellSpec;
use self::placement::{Placement, StatusAction};
use super::StatusEvents;
use super::candidates::resolve_dark;
use super::candidates::theme::Theme;
use super::candidates::view;
use super::layered::{self, Layered};
use super::monitor;
use super::painter::SharedPainter;
use super::window_class::WindowClass;
use crate::dispatch::StatusView;

const CLASS_NAME: PCWSTR = w!("QingjianStatusBar");
static CLASS: WindowClass = WindowClass::new();

/// 状态条与屏幕边缘的间隙（逻辑像素）。
const EDGE_GAP: i32 = 8;
pub(super) const DPI_REDRAW: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 1;

thread_local! {
    /// 本线程活着的状态条：HWND → 摆放状态。窗口过程按 HWND 查，查不到（已析构）就忽略。
    static WINDOWS: RefCell<HashMap<isize, Weak<StatusBar>>> = RefCell::new(HashMap::new());
    static PLACEMENTS: RefCell<HashMap<isize, Rc<Placement>>> = RefCell::new(HashMap::new());
}

/// 悬浮状态条窗口。
pub(super) struct StatusBar {
    hwnd: HWND,
    surface: layered::Surface,
    pending_dpi: Cell<Option<(u32, RECT)>>,

    /// DPI 在拖动 / 隐藏期间变了（没当场重画）：可见时按最新 DPI 补画一次。
    dpi_dirty: Cell<bool>,

    /// 最近一次要显示的内容；还没显示过时为 `None`。
    data: RefCell<Option<StatusView>>,

    /// 按 DPI / 深浅造好的主题（复用候选窗口那套）。
    theme: RefCell<Rc<Theme>>,

    /// 上次用的 DPI，变了重建主题。
    dpi: Cell<u32>,

    /// 上次解析出的深浅，变了重建配色。
    dark: Cell<bool>,

    /// 摆放状态，与窗口过程共享。
    placement: Rc<Placement>,

    /// 青简渲染器；`None` 走 GDI。
    painter: SharedPainter,
}

/// 各格从左到右的动作。
const ACTIONS: [StatusAction; 6] = [
    StatusAction::ToggleMode,
    StatusAction::TogglePunctuation,
    StatusAction::ToggleVoice,
    StatusAction::OpenTranslator,
    StatusAction::OpenSymbolPanel,
    StatusAction::OpenSettings,
];

/// 打开符号面板那一格的字。
const PANEL_TEXT: &str = "符";

impl StatusBar {
    /// 建一个隐藏的状态条窗口。
    pub(super) fn new(events: StatusEvents, painter: SharedPainter) -> Result<Rc<Self>> {
        CLASS.ensure(|| WNDCLASSEXW {
            lpfnWndProc: Some(wndproc),
            hInstance: super::module_handle(),
            hCursor: unsafe { LoadCursorW(None, IDC_HAND) }.unwrap_or_default(),
            lpszClassName: CLASS_NAME,
            ..Default::default()
        })?;
        let dpi = unsafe { GetDpiForSystem() }.max(96);
        let dark = resolve_dark(Appearance::default());
        // NOACTIVATE：显示时不抢应用焦点。
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                CLASS_NAME,
                w!("猛人输入法状态条"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(super::module_handle()),
                None,
            )?
        };
        let placement = Rc::new(Placement::new(hwnd, layered::shadow_margin(dpi), events));
        PLACEMENTS.with(|map| map.borrow_mut().insert(hwnd.0 as isize, placement.clone()));
        let window = Rc::new(Self {
            hwnd,
            surface: layered::Surface::default(),
            pending_dpi: Cell::new(None),
            dpi_dirty: Cell::new(false),
            data: RefCell::new(None),
            theme: RefCell::new(Rc::new(Theme::new(dpi, dark))),
            dpi: Cell::new(dpi),
            dark: Cell::new(dark),
            placement,
            painter,
        });
        WINDOWS.with_borrow_mut(|map| map.insert(hwnd.0 as isize, Rc::downgrade(&window)));
        Ok(window)
    }

    fn redraw_dpi(&self) {
        let Some((dpi, rect)) = self.pending_dpi.take() else {
            return;
        };
        if dpi == 0 || self.data.borrow().is_none() {
            return;
        }
        // 拖动中建议矩形会随拖动过时，隐藏时也画不出去：只记下要按最新 DPI 重画，
        // 等松手 / 重新可见时再推进 dpi 与 offset，别拿半截状态算错位置。
        if self.placement.moving.get()
            || !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(self.hwnd) }
                .as_bool()
        {
            self.dpi_dirty.set(true);
            return;
        }
        let (x, y) = self.placement.offset.get();
        let scale = |offset: i32| {
            ((i64::from(offset) * i64::from(dpi)) / i64::from(self.dpi.get().max(1))) as i32
        };
        self.placement.pos.set(Some((
            rect.left.saturating_add(scale(x)),
            rect.top.saturating_add(scale(y)),
        )));
        self.dpi.set(dpi);
        *self.theme.borrow_mut() = Rc::new(Theme::new(dpi, self.dark.get()));
        // UpdateLayeredWindow 同步提交建议位置与按新 DPI 画出的尺寸。
        if unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(self.hwnd) }.as_bool()
        {
            self.render();
        }
    }

    /// 显示 / 更新：按记住的位置（首次用 `view.anchor`，都没有就右下角）摆放并重绘。
    pub(super) fn update(&self, view: StatusView) {
        if self.placement.pos.get().is_none() {
            self.placement.pos.set(view.anchor);
        }
        *self.data.borrow_mut() = Some(view);
        self.sync_theme();
        self.render();
    }

    pub(super) fn hide(&self) {
        fullscreen::hide(self.hwnd, &self.placement.fullscreen_hidden);
    }

    /// 系统深浅色或设置里的外观变了：刷新主题，可见时按新配色重画。
    pub(super) fn theme_changed(&self) {
        self.sync_theme();
        if unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(self.hwnd) }.as_bool()
        {
            self.render();
        }
    }

    /// DPI 或深浅变了就重建主题。DPI 优先取所在位置显示器的，理由同候选窗口（#146）。
    fn sync_theme(&self) {
        let monitor_dpi = self
            .placement
            .pos
            .get()
            .and_then(|(x, y)| monitor::dpi_near(POINT { x, y }));
        let dpi = match (monitor_dpi, unsafe { GetDpiForWindow(self.hwnd) }) {
            (Some(dpi), _) => dpi,
            (None, 0) => self.dpi.get(),
            (None, dpi) => dpi,
        };
        let mode = self
            .data
            .borrow()
            .as_ref()
            .map(|view| view.appearance)
            .unwrap_or_default();
        let dark = resolve_dark(mode);
        if dpi != self.dpi.get() || dark != self.dark.get() {
            *self.theme.borrow_mut() = Rc::new(Theme::new(dpi, dark));
            self.dpi.set(dpi);
            self.dark.set(dark);
        }
    }

    /// 模式格的文字：中 / 英 / 越 / 注，开着双拼时跟方案名。
    fn mode_text(view: &StatusView) -> String {
        if view.vietnamese {
            "越".to_owned()
        } else if view.english {
            "英".to_owned()
        } else if view.zhuyin {
            "注".to_owned()
        } else {
            match &view.scheme {
                Some(scheme) => format!("中 · {scheme}"),
                None => "中".to_owned(),
            }
        }
    }

    /// 渲染器要的四格：模式（品牌色）、标点（生效时品牌色，否则灰）、符号面板（灰）、齿轮。
    fn status_cells(view: &StatusView) -> Vec<StatusCell> {
        vec![
            StatusCell::text(Self::mode_text(view), true),
            StatusCell::text(if view.full_width { "，。" } else { ",." }, view.full_width),
            StatusCell::text(
                qingjian_platform::windows_text::tr("speak"),
                view.voice_active,
            ),
            StatusCell::text(qingjian_platform::windows_text::tr("translate"), false),
            StatusCell::text(PANEL_TEXT, false),
            StatusCell::Gear,
        ]
    }

    /// GDI 画法的各格，顺序同 [`ACTIONS`]。
    fn cells(&self, theme: &Theme) -> Vec<CellSpec> {
        let data = self.data.borrow();
        let Some(view) = data.as_ref() else {
            return Vec::new();
        };
        let punctuation_active = view.full_width;
        vec![
            CellSpec {
                text: Self::mode_text(view),
                font: theme.text_font,
                color: theme.cloud_color,
                action: StatusAction::ToggleMode,
            },
            CellSpec {
                text: if punctuation_active { "，。" } else { ",." }.to_owned(),
                font: theme.text_font,
                color: if punctuation_active {
                    theme.cloud_color
                } else {
                    theme.gloss_color
                },
                action: StatusAction::TogglePunctuation,
            },
            CellSpec {
                text: qingjian_platform::windows_text::tr("speak").into(),
                font: theme.text_font,
                color: if view.voice_active {
                    theme.cloud_color
                } else {
                    theme.gloss_color
                },
                action: StatusAction::ToggleVoice,
            },
            CellSpec {
                text: qingjian_platform::windows_text::tr("translate").into(),
                font: theme.text_font,
                color: theme.gloss_color,
                action: StatusAction::OpenTranslator,
            },
            CellSpec {
                text: PANEL_TEXT.to_owned(),
                font: theme.text_font,
                color: theme.gloss_color,
                action: StatusAction::OpenSymbolPanel,
            },
            CellSpec {
                text: "\u{2699}".to_owned(),
                font: theme.symbol_font,
                color: theme.gloss_color,
                action: StatusAction::OpenSettings,
            },
        ]
    }

    /// 画好贴上并显示；顺带记下各格边界给点击用。渲染器画不成就走 GDI。
    fn render(&self) {
        let rendered = {
            let data = self.data.borrow();
            let mut painter = self.painter.borrow_mut();
            match (data.as_ref(), painter.as_mut()) {
                (Some(view), Some(painter)) => painter.render_status(
                    &Self::status_cells(view),
                    &view.mode,
                    self.dark.get(),
                    self.dpi.get(),
                    view.size,
                ),
                _ => None,
            }
        };
        let updated = match rendered {
            Some(rendered) => {
                let bitmap = &rendered.rendered;
                let content = (bitmap.content_width as i32, bitmap.content_height as i32);
                if content.0 <= 0 || content.1 <= 0 {
                    self.hide();
                    return;
                }
                let offset = (bitmap.content_x as i32, bitmap.content_y as i32);
                let size = (bitmap.pixmap.width() as i32, bitmap.pixmap.height() as i32);
                *self.placement.cells.borrow_mut() = rendered
                    .cell_edges
                    .iter()
                    .zip(ACTIONS)
                    .map(|(edge, action)| (edge.round() as i32, action))
                    .collect();
                let anchor = self.anchor(offset, size, content);
                layered::present(
                    &self.surface,
                    self.hwnd,
                    &bitmap.pixmap,
                    (anchor.0 - offset.0, anchor.1 - offset.1),
                )
            }
            None => self.render_gdi(),
        };
        if updated.is_ok() {
            self.dpi_dirty.set(false);
            fullscreen::show(self.hwnd, &self.placement.fullscreen_hidden);
        } else {
            self.hide();
        }
    }

    /// 拖完或全屏收起后恢复显示：拖动 / 隐藏期间攒下的 DPI 变更按最新位置补画一次。
    fn refresh_if_dpi_dirty(&self) {
        if !self.dpi_dirty.get()
            || !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(self.hwnd) }
                .as_bool()
        {
            return;
        }
        self.dpi_dirty.set(false);
        self.sync_theme();
        self.render();
    }

    /// 内容左上角：记住的位置，没有就右下角，再夹进工作区；顺带记下，连同这次的留白与内容大小（拖动时用）。
    /// `offset` 是内容左上角在窗口里的位置，`size` 是窗口大小：带装饰的主题四边留白不等，不能拿一个边距通用（#707）。
    fn anchor(&self, offset: (i32, i32), size: (i32, i32), content: (i32, i32)) -> (i32, i32) {
        self.placement.offset.set(offset);
        self.placement.content.set(content);
        let anchor = self
            .placement
            .pos
            .get()
            .unwrap_or_else(|| default_anchor(offset, size));
        let anchor = clamp_anchor(anchor, content);
        self.placement.pos.set(Some(anchor));
        anchor
    }

    /// GDI 画法：量各格、算内容尺寸、摆位置、合成贴上。
    fn render_gdi(&self) -> Result<()> {
        let theme = self.theme.borrow().clone();
        let margin = layered::shadow_margin(self.dpi.get());
        let cells = self.cells(&theme);
        let hdc = unsafe { GetDC(Some(self.hwnd)) };
        let sizes: Vec<SIZE> = cells
            .iter()
            .map(|cell| view::measure(hdc, cell.font, &cell.text))
            .collect();
        unsafe { ReleaseDC(Some(self.hwnd), hdc) };
        let line = sizes.iter().map(|size| size.cy).max().unwrap_or(0);
        // 每格：左右各一个 padding；格间一条细线。
        let widths: Vec<i32> = sizes
            .iter()
            .map(|size| size.cx + theme.padding * 2)
            .collect();
        let content = (widths.iter().sum::<i32>(), line + theme.padding);
        if content.0 <= 0 || content.1 <= 0 || cells.is_empty() {
            return Err(Error::from(E_INVALIDARG));
        }
        let mut right = 0;
        let bounds: Vec<(i32, StatusAction)> = cells
            .iter()
            .zip(&widths)
            .map(|(cell, width)| {
                right += width;
                (right, cell.action)
            })
            .collect();
        *self.placement.cells.borrow_mut() = bounds;
        let win_size = (content.0 + margin * 2, content.1 + margin * 2);
        let anchor = self.anchor((margin, margin), win_size, content);

        let separator = theme.pos_color;
        let inset = theme.padding / 2;
        layered::composite(
            &self.surface,
            self.hwnd,
            &Layered {
                content,
                margin,
                win_pos: (anchor.0 - margin, anchor.1 - margin),
                win_size,
                background: theme.background,
                corner_radius: theme.corner_radius,
                paint: &|hdc, client| {
                    unsafe { SetBkMode(hdc, TRANSPARENT) };
                    paint_cells(hdc, client, &cells, &sizes, &widths, separator, inset);
                },
            },
        )
    }
}

/// 每格文字居中；格与格之间一条上下留 `inset` 的细线。
fn paint_cells(
    hdc: HDC,
    client: RECT,
    cells: &[CellSpec],
    sizes: &[SIZE],
    widths: &[i32],
    separator: COLORREF,
    inset: i32,
) {
    let mut x = 0;
    for (index, ((cell, size), width)) in cells.iter().zip(sizes).zip(widths).enumerate() {
        if index > 0 {
            view::fill_rect(
                hdc,
                RECT {
                    left: x,
                    top: inset,
                    right: x + 1,
                    bottom: client.bottom - inset,
                },
                separator,
            );
        }
        let ox = x + (width - size.cx) / 2;
        let oy = (client.bottom - size.cy) / 2;
        view::draw_text(hdc, cell.font, cell.color, ox, oy, &cell.text);
        x += width;
    }
}

impl Drop for StatusBar {
    fn drop(&mut self) {
        WINDOWS.with_borrow_mut(|map| map.remove(&(self.hwnd.0 as isize)));
        PLACEMENTS.with(|map| map.borrow_mut().remove(&(self.hwnd.0 as isize)));
        let _ = unsafe { DestroyWindow(self.hwnd) };
    }
}

/// 首次出现的位置：窗口（含阴影）贴主显示器工作区右下角，留出边距；返回内容左上角。
fn default_anchor(offset: (i32, i32), size: (i32, i32)) -> (i32, i32) {
    let work = monitor::primary_work_area();
    let gap = ((EDGE_GAP * offset.0) / 16).max(EDGE_GAP);
    (
        work.right - gap - size.0 + offset.0,
        work.bottom - gap - size.1 + offset.1,
    )
}

/// 把内容区（不含阴影 / 装饰）夹进它中心所在显示器的工作区，能紧贴任务栏与屏幕边，阴影与装饰伸出去不算，同候选窗；
/// 按中心挑显示器，跨屏拖时过半才换屏。返回夹好的内容左上角。
fn clamp_anchor(anchor: (i32, i32), content: (i32, i32)) -> (i32, i32) {
    let work = monitor::work_area_near(POINT {
        x: anchor.0 + content.0 / 2,
        y: anchor.1 + content.1 / 2,
    });
    (
        anchor
            .0
            .clamp(work.left, (work.right - content.0).max(work.left)),
        anchor
            .1
            .clamp(work.top, (work.bottom - content.1).max(work.top)),
    )
}

fn placement_of(hwnd: HWND) -> Option<Rc<Placement>> {
    // clone 出来放开借用，再调回调。
    PLACEMENTS.with(|map| map.borrow().get(&(hwnd.0 as isize)).cloned())
}

/// 按下：拖动交给系统移动循环，没拖就是点击；点击不激活；拖动结束报位置。
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    qingjian_platform::ffi::guard(LRESULT(0), || {
        match msg {
            WM_NCHITTEST => LRESULT(HTCLIENT as isize),
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_LBUTTONDOWN => {
                let mut point = POINT::default();
                let _ = unsafe { GetCursorPos(&mut point) };
                if unsafe { DragDetect(hwnd, point) }.as_bool() {
                    let _ = unsafe { ReleaseCapture() };
                    unsafe {
                        SendMessageW(
                            hwnd,
                            WM_NCLBUTTONDOWN,
                            Some(WPARAM(HTCAPTION as usize)),
                            Some(LPARAM(0)),
                        )
                    };
                } else if let Some(placement) = placement_of(hwnd) {
                    // lparam 低 16 位是客户区 x（有符号）。
                    placement.on_click((lparam.0 & 0xFFFF) as i16 as i32);
                }
                LRESULT(0)
            }
            WM_TIMER if wparam.0 == fullscreen::TIMER_ID => {
                if let Some(placement) = placement_of(hwnd) {
                    let restored = fullscreen::on_timer(hwnd, &placement.fullscreen_hidden);
                    if restored
                        && let Some(window) = WINDOWS
                            .with_borrow(|map| map.get(&(hwnd.0 as isize)).and_then(Weak::upgrade))
                    {
                        window.refresh_if_dpi_dirty();
                    }
                }
                LRESULT(0)
            }
            WM_ENTERSIZEMOVE => {
                if let Some(placement) = placement_of(hwnd) {
                    placement.moving.set(true);
                }
                LRESULT(0)
            }
            WM_MOVING => {
                let bounds = lparam.0 as *mut RECT;
                if bounds.is_null() || !bounds.is_aligned() {
                    return LRESULT(0);
                }
                if let Some(placement) = placement_of(hwnd) {
                    // lparam 指向系统移动循环这一步算出的窗口矩形，改它就改了落点。
                    placement.on_moving(unsafe { &mut *bounds });
                }
                LRESULT(1)
            }
            windows::Win32::UI::WindowsAndMessaging::WM_DPICHANGED => {
                let bounds = lparam.0 as *const RECT;
                if !bounds.is_null()
                    && bounds.is_aligned()
                    && let Some(window) = WINDOWS
                        .with_borrow(|map| map.get(&(hwnd.0 as isize)).and_then(Weak::upgrade))
                {
                    let dpi = (wparam.0 & 0xffff) as u32;
                    let visible =
                        unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd) }
                            .as_bool();
                    if window.placement.moving.get() || !visible || window.data.borrow().is_none() {
                        // 拖动中建议矩形会随拖动过时，隐藏时也画不出去：只记一笔，
                        // 松手 / 重新可见时按最新 DPI 重画，别用旧矩形挪窗口。
                        window.pending_dpi.set(None);
                        window.dpi_dirty.set(true);
                    } else {
                        let pending = window.pending_dpi.replace(Some((dpi, unsafe { *bounds })));
                        if pending.is_none()
                            && unsafe {
                                windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                                    Some(hwnd),
                                    DPI_REDRAW,
                                    WPARAM(0),
                                    LPARAM(0),
                                )
                            }
                            .is_err()
                        {
                            window.pending_dpi.set(None);
                        }
                    }
                }
                LRESULT(0)
            }
            DPI_REDRAW => {
                if let Some(window) =
                    WINDOWS.with_borrow(|map| map.get(&(hwnd.0 as isize)).and_then(Weak::upgrade))
                {
                    window.redraw_dpi();
                }
                LRESULT(0)
            }
            WM_EXITSIZEMOVE => {
                if let Some(placement) = placement_of(hwnd) {
                    placement.moving.set(false);
                    placement.on_moved();
                }
                if let Some(window) =
                    WINDOWS.with_borrow(|map| map.get(&(hwnd.0 as isize)).and_then(Weak::upgrade))
                {
                    // 拖动期间排队的 DPI 重画作废：旧建议矩形不再用来挪窗口，按松手后的新位置重画。
                    if window.pending_dpi.take().is_some() {
                        window.dpi_dirty.set(true);
                    }
                    window.refresh_if_dpi_dirty();
                }
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    })
}
