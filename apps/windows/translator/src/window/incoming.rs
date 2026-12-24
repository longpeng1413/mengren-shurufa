//! Server 带进来的选中文字：`--stdin` 启动时从管道读（不放命令行，别的进程看得见命令行）；
//! 窗口已开时新实例用 `WM_COPYDATA` 转给它后退出。划词卡片另用一个标记，内容是「`x,y`、换行、原文」。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::Read;

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_COPYDATA};

/// `WM_COPYDATA` 的标记，认出是猛人 Server 转来的原文（"MRTX"）。
pub(super) const COPY_TEXT: usize = 0x4D52_5458;

/// 划词卡片的 `WM_COPYDATA` 标记（"MRCD"）。
pub(super) const COPY_CARD: usize = 0x4D52_4344;

/// 读进来的原文上限（字节）；DLL 那边最多 4000 字。
const MAX_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CardTrigger {
    Selection,
    Hover { epoch: u32 },
}

impl CardTrigger {
    pub(super) fn is_hover(self) -> bool {
        matches!(self, Self::Hover { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CardRequest {
    pub(super) x: i32,

    pub(super) y: i32,

    pub(super) text: String,

    pub(super) trigger: CardTrigger,
}

thread_local! {
    /// 窗口过程收到、还没交给窗口的原文。
    static INCOMING: RefCell<Option<String>> = const { RefCell::new(None) };

    /// 收到、还没弹的划词或悬停卡片请求队列。
    static CARD: RefCell<VecDeque<CardRequest>> = const { RefCell::new(VecDeque::new()) };
}

/// `--card x,y`：把原文弹成划词卡片，`x,y` 是屏幕上的位置（物理像素）；带 `--hover` 是悬停卡片。
pub(super) fn card_point() -> Option<(i32, i32, CardTrigger)> {
    let args: Vec<String> = std::env::args().collect();
    parse_cli_card(&args)
}

fn parse_cli_card(args: &[String]) -> Option<(i32, i32, CardTrigger)> {
    let card_index = args.iter().position(|arg| arg == "--card")?;
    let point_arg = args.get(card_index + 1)?;
    let (x, y, mut trigger) = parse_point(point_arg)?;
    let has_hover = args.iter().any(|arg| arg == "--hover");
    let hover_epoch = args
        .iter()
        .position(|arg| arg == "--hover-epoch")
        .and_then(|idx| args.get(idx + 1))
        .and_then(|raw| raw.trim().parse::<u32>().ok());
    if has_hover || hover_epoch.is_some() {
        let epoch = match (hover_epoch, trigger) {
            (Some(epoch), _) => epoch,
            (None, CardTrigger::Hover { epoch }) => epoch,
            (None, CardTrigger::Selection) => 0,
        };
        trigger = CardTrigger::Hover { epoch };
    }
    Some((x, y, trigger))
}

/// `--background`：只在后台起好进程，不显示窗口。
pub(super) fn background() -> bool {
    std::env::args().any(|arg| arg == "--background")
}

/// `x,y`、`x,y,h` 或 `x,y,h,epoch`（`h` 表示悬停卡片，`epoch` 为代次）。
fn parse_point(text: &str) -> Option<(i32, i32, CardTrigger)> {
    let mut parts = text.split(',');
    let x = parts.next()?.trim().parse().ok()?;
    let y = parts.next()?.trim().parse().ok()?;
    let trigger = match parts.next().map(str::trim) {
        None => CardTrigger::Selection,
        Some("h") => {
            let epoch = match parts.next().map(str::trim) {
                None => 0,
                Some(raw) => raw.parse().ok()?,
            };
            CardTrigger::Hover { epoch }
        }
        Some(_) => return None,
    };
    Some((x, y, trigger))
}

/// 以 `--stdin` 启动时读管道里的原文；没有或为空回 `None`。
pub(super) fn stdin_text() -> Option<String> {
    if !std::env::args().any(|arg| arg == "--stdin") {
        return None;
    }
    let mut text = String::new();
    if let Err(error) = std::io::stdin().take(MAX_BYTES).read_to_string(&mut text) {
        tracing::warn!(%error, "cannot read the selection from stdin");
        return None;
    }
    // 有的写入端会在开头带 UTF-8 的 BOM，它不算空白，留着会粘在第一个词上
    let text = text.trim_start_matches('\u{feff}').trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// 把原文转给已开着的窗口（同步发送，返回时对方已收下）。
pub(super) fn forward(hwnd: HWND, text: &str) {
    send(hwnd, COPY_TEXT, text);
}

/// 把划词卡片请求转给已开着的窗口。
pub(super) fn forward_card(hwnd: HWND, x: i32, y: i32, trigger: CardTrigger, text: &str) {
    let payload = match trigger {
        CardTrigger::Selection => format!("{x},{y}\n{text}"),
        CardTrigger::Hover { epoch: 0 } => format!("{x},{y},h\n{text}"),
        CardTrigger::Hover { epoch } => format!("{x},{y},h,{epoch}\n{text}"),
    };
    send(hwnd, COPY_CARD, &payload);
}

fn send(hwnd: HWND, tag: usize, text: &str) {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    let data = COPYDATASTRUCT {
        dwData: tag,
        cbData: (units.len() * 2) as u32,
        lpData: units.as_mut_ptr().cast(),
    };
    unsafe {
        SendMessageW(
            hwnd,
            WM_COPYDATA,
            Some(WPARAM(0)),
            Some(LPARAM(&data as *const COPYDATASTRUCT as isize)),
        );
    }
}

/// 窗口过程收到 `WM_COPYDATA`：是猛人的原文或划词卡片就收下，回收下的标记（[`COPY_TEXT`] / [`COPY_CARD`]）。
///
/// # Safety
/// `l` 必须是系统交来的 `WM_COPYDATA` 参数，数据只在本次消息处理期间有效。
pub(super) unsafe fn receive(l: LPARAM) -> Option<usize> {
    let data = l.0 as *const COPYDATASTRUCT;
    if data.is_null() || !data.is_aligned() {
        return None;
    }
    let data = unsafe { &*data };
    let len = data.cbData as usize;
    if !matches!(data.dwData, COPY_TEXT | COPY_CARD)
        || data.lpData.is_null()
        || len > (MAX_BYTES as usize) * 2
        || !len.is_multiple_of(2)
    {
        return None;
    }
    let bytes = unsafe { std::slice::from_raw_parts(data.lpData.cast::<u8>(), len) };
    let units = bytes
        .chunks_exact(2)
        .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]));
    let text: String = char::decode_utf16(units)
        .map(|unit| unit.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect();
    if data.dwData == COPY_TEXT {
        INCOMING.with_borrow_mut(|slot| *slot = Some(text));
    } else {
        let (point, text) = text.split_once('\n')?;
        let (x, y, trigger) = parse_point(point)?;
        CARD.with_borrow_mut(|queue| {
            queue.push_back(CardRequest {
                x,
                y,
                text: text.to_owned(),
                trigger,
            });
        });
    }
    Some(data.dwData)
}

pub(super) fn take() -> Option<String> {
    INCOMING.with_borrow_mut(Option::take)
}

pub(super) fn take_card() -> Option<CardRequest> {
    CARD.with_borrow_mut(VecDeque::pop_front)
}

pub(super) fn discard_pending_hover(cancelled_epoch: u32) {
    CARD.with_borrow_mut(|queue| {
        queue.retain(|request| match request.trigger {
            CardTrigger::Selection => true,
            CardTrigger::Hover { epoch } => epoch != 0 && epoch > cancelled_epoch,
        });
    });
}

#[cfg(test)]
mod tests {
    use super::{
        COPY_CARD, COPY_TEXT, CardRequest, CardTrigger, MAX_BYTES, discard_pending_hover,
        parse_cli_card, parse_point, receive, take, take_card,
    };
    use windows::Win32::Foundation::LPARAM;
    use windows::Win32::System::DataExchange::COPYDATASTRUCT;

    fn push_copy_card(payload: &str) {
        let mut units: Vec<u16> = payload.encode_utf16().collect();
        let data = COPYDATASTRUCT {
            dwData: COPY_CARD,
            cbData: (units.len() * 2) as u32,
            lpData: units.as_mut_ptr().cast(),
        };
        assert_eq!(
            unsafe { receive(LPARAM((&raw const data) as isize)) },
            Some(COPY_CARD)
        );
    }

    fn drain_cards() {
        while take_card().is_some() {}
    }

    #[test]
    fn only_tagged_copydata_is_taken() {
        drain_cards();
        let mut units: Vec<u16> = "你好 world".encode_utf16().collect();
        let mut data = COPYDATASTRUCT {
            dwData: 7,
            cbData: (units.len() * 2) as u32,
            lpData: units.as_mut_ptr().cast(),
        };
        let param = LPARAM(&data as *const COPYDATASTRUCT as isize);
        assert_eq!(unsafe { receive(param) }, None);
        assert_eq!(take(), None);
        data.dwData = COPY_TEXT;
        let param = LPARAM(&data as *const COPYDATASTRUCT as isize);
        assert_eq!(unsafe { receive(param) }, Some(COPY_TEXT));
        assert_eq!(take().as_deref(), Some("你好 world"));
        assert_eq!(take(), None);
    }

    #[test]
    fn rejects_copydata_above_the_utf16_limit() {
        drain_cards();
        let len = (MAX_BYTES as usize) * 2;
        let mut buffer = vec![u16::from(b'x'); len / 2 + 1];
        for tag in [COPY_TEXT, COPY_CARD] {
            let data = COPYDATASTRUCT {
                dwData: tag,
                cbData: (len + 2) as u32,
                lpData: buffer.as_mut_ptr().cast(),
            };
            let param = LPARAM((&raw const data) as isize);
            assert_eq!(unsafe { receive(param) }, None);
            assert!(take().is_none());
            assert!(take_card().is_none());
        }
        let data = COPYDATASTRUCT {
            dwData: COPY_TEXT,
            cbData: len as u32,
            lpData: buffer.as_mut_ptr().cast(),
        };
        assert_eq!(
            unsafe { receive(LPARAM((&raw const data) as isize)) },
            Some(COPY_TEXT)
        );
        assert_eq!(take().expect("message at the limit").len(), len / 2);
    }

    #[test]
    fn card_requests_support_all_three_wire_formats() {
        drain_cards();
        push_copy_card("-1280,640\nrun\nfast");
        push_copy_card("10,20,h\nlegacy");
        push_copy_card("30,40,h,9\nmodern");
        assert_eq!(
            take_card(),
            Some(CardRequest {
                x: -1280,
                y: 640,
                text: "run\nfast".to_owned(),
                trigger: CardTrigger::Selection,
            })
        );
        assert_eq!(
            take_card(),
            Some(CardRequest {
                x: 10,
                y: 20,
                text: "legacy".to_owned(),
                trigger: CardTrigger::Hover { epoch: 0 },
            })
        );
        assert_eq!(
            take_card(),
            Some(CardRequest {
                x: 30,
                y: 40,
                text: "modern".to_owned(),
                trigger: CardTrigger::Hover { epoch: 9 },
            })
        );
        assert_eq!(take_card(), None);
        assert_eq!(take(), None);
        assert_eq!(
            parse_point(" 10 , 20"),
            Some((10, 20, CardTrigger::Selection))
        );
        assert_eq!(
            parse_point("10,20,h"),
            Some((10, 20, CardTrigger::Hover { epoch: 0 }))
        );
        assert_eq!(
            parse_point("10,20,h,42"),
            Some((10, 20, CardTrigger::Hover { epoch: 42 }))
        );
        assert_eq!(parse_point("10"), None);
        assert_eq!(parse_point("10,20,h,bad"), None);
        assert_eq!(parse_point("10,20,x"), None);
    }

    #[test]
    fn cli_card_args_parse_hover_epoch() {
        let args = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            parse_cli_card(&args(&["exe", "--card", "10,20"])),
            Some((10, 20, CardTrigger::Selection))
        );
        assert_eq!(
            parse_cli_card(&args(&["exe", "--card", "10,20", "--hover"])),
            Some((10, 20, CardTrigger::Hover { epoch: 0 }))
        );
        assert_eq!(
            parse_cli_card(&args(&[
                "exe",
                "--card",
                "10,20",
                "--hover",
                "--hover-epoch",
                "7"
            ])),
            Some((10, 20, CardTrigger::Hover { epoch: 7 }))
        );
    }

    #[test]
    fn discard_pending_hover_clears_stale_hover_without_dropping_selection() {
        drain_cards();
        push_copy_card("1,2,h,5\nstale");
        push_copy_card("3,4\nkeep selection");
        push_copy_card("5,6,h,6\nnewer hover");
        push_copy_card("7,8,h\nlegacy hover");

        discard_pending_hover(5);

        assert_eq!(
            take_card(),
            Some(CardRequest {
                x: 3,
                y: 4,
                text: "keep selection".to_owned(),
                trigger: CardTrigger::Selection,
            })
        );
        assert_eq!(
            take_card(),
            Some(CardRequest {
                x: 5,
                y: 6,
                text: "newer hover".to_owned(),
                trigger: CardTrigger::Hover { epoch: 6 },
            })
        );
        assert_eq!(take_card(), None);
    }
}
