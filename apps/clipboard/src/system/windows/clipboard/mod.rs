//! 系统剪贴板的读写：HTML、RTF、文件列表按原始字节存，写回去时一字不差，粘贴才能保留格式。

use std::borrow::Cow;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::time::Duration;

use qingjian_clipboard::{
    Capture, ClipFormat, ClipKind, FORMAT_FILES, FORMAT_HTML, FORMAT_PNG, FORMAT_RTF,
    MAX_FILE_LIST_BYTES, MAX_FORMAT_BYTES, MAX_TEXT_CHARS,
};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
    VK_A, VK_CONTROL, VK_V,
};
use windows::core::{PCWSTR, w};
use zeroize::Zeroizing;

use super::source::{clipboard_source, total_size};
use crate::picture;
use crate::system::Payload;

const CF_UNICODETEXT: u32 = 13;

const CF_HDROP: u32 = 15;

const CF_DIB: u32 = 8;

/// 未压缩的图最多多大（字节）：再大的连读都不读，取出来就要占这么多内存。
const MAX_RAW_IMAGE_BYTES: usize = 200 * 1024 * 1024;

/// UTF-16 一个字符最多 4 字节。
const MAX_TEXT_BYTES: usize = MAX_TEXT_CHARS * 4;

/// 密码管理器等标记「别记录」用的剪贴板格式。
const SENSITIVE_FORMATS: [PCWSTR; 2] = [
    w!("ExcludeClipboardContentFromMonitorProcessing"),
    w!("Clipboard Viewer Ignore"),
];

/// Win32 官方防剪贴板历史与云同步排除格式（值必须为 DWORD 0）。
const CLIPBOARD_HISTORY_EXCLUSION_FORMATS: [PCWSTR; 2] = [
    w!("CanIncludeInClipboardHistory"),
    w!("CanUploadToCloudClipboard"),
];

const TRANSIENT_EXCLUSION_DWORD_ZERO: [u8; 4] = 0u32.to_le_bytes();

fn write_transient_exclusion_formats(opened: &Opened) -> usize {
    let mut written = 0usize;
    for name in CLIPBOARD_HISTORY_EXCLUSION_FORMATS {
        let fmt = unsafe { RegisterClipboardFormatW(name) };
        if fmt != 0 && opened.write(fmt, &TRANSIENT_EXCLUSION_DWORD_ZERO) {
            written += 1;
        }
    }
    for name in SENSITIVE_FORMATS {
        let fmt = unsafe { RegisterClipboardFormatW(name) };
        if fmt != 0 && opened.write(fmt, &TRANSIENT_EXCLUSION_DWORD_ZERO) {
            written += 1;
        }
    }
    if written == 0 {
        tracing::warn!("failed to write any transient clipboard exclusion format");
    }
    written
}

/// 别的程序可能正占着剪贴板，打不开时重试这么多次。
const OPEN_ATTEMPTS: u32 = 10;

const OPEN_RETRY: Duration = Duration::from_millis(20);

static SELF_WRITE: AtomicBool = AtomicBool::new(false);

/// 记录最近一次自写剪贴板后的系统序号，零阻塞识别自己写入的通知。
static SELF_WRITE_SEQ: AtomicU32 = AtomicU32::new(0);

static TRANSIENT_PASTE_LOCK: Mutex<()> = Mutex::new(());

fn is_self_write() -> bool {
    if SELF_WRITE.load(Ordering::Acquire) {
        return true;
    }
    let seq = SELF_WRITE_SEQ.load(Ordering::Acquire);
    seq != 0 && unsafe { GetClipboardSequenceNumber() } == seq
}

/// 监听线程的消息窗口：`SetClipboardData` 要求剪贴板有主人，否则系统可以让它失败。
static OWNER: AtomicIsize = AtomicIsize::new(0);

pub fn set_owner(window: HWND) {
    OWNER.store(window.0 as isize, Ordering::Relaxed);
}

/// 开着剪贴板的期间；离开作用域就关。
struct Opened;

impl Opened {
    fn new() -> Option<Self> {
        let owner = HWND(OWNER.load(Ordering::Relaxed) as *mut _);
        for attempt in 0..OPEN_ATTEMPTS {
            if unsafe { OpenClipboard(Some(owner)) }.is_ok() {
                return Some(Self);
            }
            if attempt + 1 < OPEN_ATTEMPTS {
                std::thread::sleep(OPEN_RETRY);
            }
        }
        tracing::warn!("cannot open the clipboard");
        None
    }

    /// 这种格式有多大（字节），没有为 0。
    fn size(&self, format: u32) -> usize {
        unsafe {
            GetClipboardData(format)
                .map(|handle| GlobalSize(HGLOBAL(handle.0)))
                .unwrap_or(0)
        }
    }

    /// 比 `limit` 大的不读，免得一次复制就占掉几百 MB。
    fn read(&self, format: u32, limit: usize) -> Option<Vec<u8>> {
        unsafe {
            let handle = GetClipboardData(format).ok()?;
            let global = HGLOBAL(handle.0);
            let size = GlobalSize(global);
            if size > limit {
                tracing::info!(format, size, "clipboard format too large to record");
                return None;
            }
            let pointer = GlobalLock(global);
            if pointer.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(pointer.cast::<u8>(), size).to_vec();
            let _ = GlobalUnlock(global);
            Some(bytes)
        }
    }

    fn write(&self, format: u32, bytes: &[u8]) -> bool {
        unsafe {
            let Ok(global) = GlobalAlloc(
                GMEM_MOVEABLE | windows::Win32::System::Memory::GMEM_ZEROINIT,
                bytes.len().max(1),
            ) else {
                tracing::warn!(format, "clipboard allocation failed");
                return false;
            };
            let allocation = ClipboardMemory(global);
            let pointer = GlobalLock(global);
            if pointer.is_null() {
                tracing::warn!(format, "clipboard lock failed");
                return false;
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len());
            let _ = GlobalUnlock(global);
            // 成功后这块内存归系统
            match SetClipboardData(format, Some(HANDLE(global.0))) {
                Ok(_) => {
                    std::mem::forget(allocation);
                    true
                }
                Err(error) => {
                    tracing::warn!(%error, format, "clipboard write failed");
                    false
                }
            }
        }
    }
}

struct ClipboardMemory(HGLOBAL);

impl Drop for ClipboardMemory {
    fn drop(&mut self) {
        if let Err(error) = unsafe { GlobalFree(Some(self.0)) } {
            tracing::debug!(code = error.code().0, "Could not free clipboard memory");
        }
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

fn html_format() -> u32 {
    unsafe { RegisterClipboardFormatW(w!("HTML Format")) }
}

fn rtf_format() -> u32 {
    unsafe { RegisterClipboardFormatW(w!("Rich Text Format")) }
}

fn sensitive() -> bool {
    let Some(opened) = Opened::new() else {
        return true;
    };
    marked_sensitive(&opened)
}

fn marked_sensitive(opened: &Opened) -> bool {
    for name in [
        w!("CanIncludeInClipboardHistory"),
        w!("CanUploadToCloudClipboard"),
    ] {
        let format = unsafe { RegisterClipboardFormatW(name) };
        if let Some(bytes) = opened.read(format, 4)
            && bytes.as_slice() == 0u32.to_le_bytes()
        {
            return true;
        }
    }
    SENSITIVE_FORMATS.iter().any(|&name| unsafe {
        let format = RegisterClipboardFormatW(name);
        format != 0 && IsClipboardFormatAvailable(format).is_ok()
    })
}

/// 私密发送读取原始 Unicode 文字，受控副本覆盖清理，不生成 Capture 或历史格式。
pub(crate) fn read_private(
    only_sensitive: bool,
) -> Option<qingjian_clipboard_sync::private::Secret> {
    if is_self_write() {
        return None;
    }
    let opened = Opened::new()?;
    if unsafe { IsClipboardFormatAvailable(CF_HDROP) }.is_ok()
        || (only_sensitive && !marked_sensitive(&opened))
    {
        return None;
    }
    let bytes = zeroize::Zeroizing::new(opened.read(
        CF_UNICODETEXT,
        qingjian_clipboard_sync::private::MAX_SECRET_BYTES * 2 + 2,
    )?);
    let units = zeroize::Zeroizing::new(
        bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect::<Vec<_>>(),
    );
    let end = units
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(units.len());
    qingjian_clipboard_sync::private::Secret::new(String::from_utf16(&units[..end]).ok()?)
}

/// 读这次复制的内容。文件优先，其次文字（网页、Office 同时给文字和图片时用户多半要文字），最后才是图片。
/// `records` 按来源程序判断要不要记，不记的内容根本不读。
pub fn read_capture(
    records: impl Fn(&str) -> bool,
    copied_files: impl FnOnce(Vec<String>),
) -> Option<Capture> {
    if is_self_write() || sensitive() {
        return None;
    }
    let source = clipboard_source();
    if !records(&source) {
        return None;
    }
    let (files, text, html, rtf) = {
        let opened = Opened::new()?;
        // 文件列表、文字超限时整条不记，不能往下落到别的格式上，记成另一样东西
        let has_files = opened.size(CF_HDROP) > 0;
        let image_size = opened.size(CF_DIB);
        // 有文件列表时图太大不算超限：退回只记路径
        if opened.size(CF_HDROP) > MAX_FILE_LIST_BYTES
            || opened.size(CF_UNICODETEXT) > MAX_TEXT_BYTES
            || (!has_files && image_size > MAX_RAW_IMAGE_BYTES)
        {
            tracing::info!("clipboard content too large to record");
            return None;
        }
        if has_files && marked_sensitive(&opened) {
            return None;
        }
        (
            opened.read(CF_HDROP, MAX_FILE_LIST_BYTES),
            opened.read(CF_UNICODETEXT, MAX_TEXT_BYTES),
            opened.read(html_format(), MAX_FORMAT_BYTES),
            opened.read(rtf_format(), MAX_FORMAT_BYTES),
        )
    };
    if let Some(raw) = files {
        let paths = parse_file_list(&raw).unwrap_or_default();
        copied_files(paths.clone());
        if paths.is_empty() {
            return None;
        }
        let size = total_size(&paths);
        return Some(Capture::files(&paths, raw, source, size));
    }
    if let Some(text) = text.map(|bytes| decode_text(&bytes))
        && !text.trim().is_empty()
    {
        if super::private::is_recent_secret(&text) {
            tracing::info!("skipped clipboard capture matching recent private secret");
            return None;
        }
        let mut formats = Vec::new();
        if let Some(data) = html {
            formats.push(ClipFormat::new(FORMAT_HTML, data));
        }
        if let Some(data) = rtf {
            formats.push(ClipFormat::new(FORMAT_RTF, data));
        }
        return Some(Capture::text(text, source, formats));
    }
    let (png, thumbnail) = read_image()?;
    Some(Capture::image(png, thumbnail, source))
}

pub(crate) fn publish_file(path: &Path, stamp: i64) {
    let Some(path) = path.to_str() else { return };
    let mut raw = vec![0u8; 20];
    raw[0] = 20;
    raw[16] = 1;
    raw.extend(encode_text(path));
    raw.extend([0, 0]);
    SELF_WRITE.store(true, Ordering::SeqCst);
    if let Some(opened) = Opened::new()
        && i64::from(unsafe { GetClipboardSequenceNumber() }) == stamp
        && unsafe { EmptyClipboard() }.is_ok()
    {
        opened.write(
            unsafe { RegisterClipboardFormatW(w!("CanUploadToCloudClipboard")) },
            &0u32.to_le_bytes(),
        );
        opened.write(
            unsafe { RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory")) },
            &0u32.to_le_bytes(),
        );
        opened.write(CF_HDROP, &raw);
        drop(opened);
        SELF_WRITE_SEQ.store(unsafe { GetClipboardSequenceNumber() }, Ordering::Release);
    }
    SELF_WRITE.store(false, Ordering::Release);
}

fn read_image() -> Option<(Vec<u8>, Vec<u8>)> {
    let image = arboard::Clipboard::new().ok()?.get_image().ok()?;
    picture::encode(image.width as u32, image.height as u32, &image.bytes)
}

/// 写回系统剪贴板，通过剪贴板序号零阻塞去重，不再固定休眠等待。
pub fn write_payload(payload: &Payload) {
    SELF_WRITE.store(true, Ordering::Release);
    if payload.kind == ClipKind::Image {
        write_image(payload);
    } else if let Some(opened) = Opened::new()
        && unsafe { EmptyClipboard() }.is_ok()
    {
        if payload.kind != ClipKind::Files {
            opened.write(CF_UNICODETEXT, &encode_text(&payload.text));
        }
        for format in &payload.formats {
            let id = match format.name.as_str() {
                FORMAT_HTML => html_format(),
                FORMAT_RTF => rtf_format(),
                FORMAT_FILES => CF_HDROP,
                _ => continue,
            };
            opened.write(id, &format.data);
        }
    }
    SELF_WRITE_SEQ.store(unsafe { GetClipboardSequenceNumber() }, Ordering::Release);
    SELF_WRITE.store(false, Ordering::Release);
}

fn should_cleanup_transient(
    current_seq: u32,
    written_seq: u32,
    current_text_matches_secret: bool,
) -> bool {
    current_seq == written_seq || current_text_matches_secret
}

fn clipboard_text_matches(opened: &Opened, expected: &str) -> bool {
    let Some(raw) = opened
        .read(
            CF_UNICODETEXT,
            qingjian_clipboard_sync::private::MAX_SECRET_BYTES * 2 + 2,
        )
        .map(Zeroizing::new)
    else {
        return false;
    };
    let decoded = Zeroizing::new(decode_text(&raw));
    decoded.as_str() == expected
}

/// 兼容瞬时粘贴：在单次剪贴板事务内写入防监控/防历史/防云同步排除格式与临时文本并发送 Ctrl+V，300ms 后自动擦除并还原。
pub(crate) fn paste_secret_transient(
    secret: &qingjian_clipboard_sync::private::Secret,
    replace: bool,
) -> bool {
    let _guard = TRANSIENT_PASTE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    SELF_WRITE.store(true, Ordering::SeqCst);

    let encoded = Zeroizing::new(encode_text(secret.as_str()));
    let (wrote, backup, written_seq) = {
        let Some(opened) = Opened::new() else {
            SELF_WRITE.store(false, Ordering::Release);
            return false;
        };
        let backup = if marked_sensitive(&opened) {
            None
        } else {
            opened.read(CF_UNICODETEXT, 1024 * 1024).map(Zeroizing::new)
        };
        let text_ok = if unsafe { EmptyClipboard() }.is_ok() {
            let guards_written = write_transient_exclusion_formats(&opened);
            let ok = guards_written > 0 && opened.write(CF_UNICODETEXT, &encoded);
            if !ok {
                tracing::warn!(
                    guards_written,
                    "transient private paste aborted: clipboard text or exclusion write failed"
                );
            }
            ok
        } else {
            tracing::warn!("transient private paste aborted: EmptyClipboard failed");
            false
        };
        drop(opened);
        let seq = if text_ok {
            let seq = unsafe { GetClipboardSequenceNumber() };
            SELF_WRITE_SEQ.store(seq, Ordering::Release);
            seq
        } else {
            0
        };
        (text_ok, backup, seq)
    };
    SELF_WRITE.store(false, Ordering::Release);
    if !wrote {
        return false;
    }

    let mut keys = Vec::with_capacity(if replace { 8 } else { 4 });
    let push_combo = |keys: &mut Vec<INPUT>, key| {
        for (vk, up) in [
            (VK_CONTROL, false),
            (key, false),
            (key, true),
            (VK_CONTROL, true),
        ] {
            keys.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: vk,
                        dwFlags: if up {
                            KEYEVENTF_KEYUP
                        } else {
                            KEYBD_EVENT_FLAGS(0)
                        },
                        ..KEYBDINPUT::default()
                    },
                },
            });
        }
    };
    if replace {
        push_combo(&mut keys, VK_A);
    }
    push_combo(&mut keys, VK_V);
    let sent = unsafe { SendInput(&keys, size_of::<INPUT>() as i32) } as usize == keys.len();

    std::thread::sleep(Duration::from_millis(300));
    SELF_WRITE.store(true, Ordering::SeqCst);
    match Opened::new() {
        Some(opened) => {
            let current_seq = unsafe { GetClipboardSequenceNumber() };
            let matches_secret =
                current_seq != written_seq && clipboard_text_matches(&opened, secret.as_str());
            if should_cleanup_transient(current_seq, written_seq, matches_secret) {
                if unsafe { EmptyClipboard() }.is_ok() {
                    if let Some(prev) = backup {
                        write_transient_exclusion_formats(&opened);
                        opened.write(CF_UNICODETEXT, &prev);
                    }
                    drop(opened);
                    SELF_WRITE_SEQ
                        .store(unsafe { GetClipboardSequenceNumber() }, Ordering::Release);
                } else {
                    drop(opened);
                    tracing::warn!("transient private cleanup failed: EmptyClipboard failed");
                }
            }
        }
        None => {
            tracing::warn!("transient private cleanup failed: cannot open clipboard");
        }
    }
    SELF_WRITE.store(false, Ordering::Release);
    sent
}

fn write_image(payload: &Payload) {
    let decoded = payload
        .formats
        .iter()
        .find(|format| format.name == FORMAT_PNG)
        .and_then(|format| picture::decode(&format.data));
    let Some((width, height, rgba)) = decoded else {
        tracing::warn!("clipboard image missing or unreadable");
        return;
    };
    let image = arboard::ImageData {
        width: width as usize,
        height: height as usize,
        bytes: Cow::Owned(rgba),
    };
    if let Err(error) = arboard::Clipboard::new().and_then(|mut board| board.set_image(image)) {
        tracing::warn!(%error, "clipboard image write failed");
        return;
    }
    // 文件还在才加上：目标程序可能优先读文件，读到失效的路径就什么都粘贴不了。这里不清空，图片留着
    let files = payload
        .formats
        .iter()
        .find(|format| format.name == FORMAT_FILES)
        .filter(|format| {
            parse_file_list(&format.data)
                .is_some_and(|paths| paths.iter().all(|path| Path::new(path).exists()))
        });
    if let Some(files) = files
        && let Some(opened) = Opened::new()
    {
        opened.write(CF_HDROP, &files.data);
    }
}

fn decode_text(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|&unit| unit != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

fn encode_text(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect()
}

/// 解 `DROPFILES`：头 20 字节，`pFiles` 在 0、`fWide` 在 16，之后是 NUL 分隔、双 NUL 结尾的路径。只认宽字符。
fn parse_file_list(raw: &[u8]) -> Option<Vec<String>> {
    let offset = u32::from_le_bytes(raw.get(0..4)?.try_into().ok()?) as usize;
    let wide = u32::from_le_bytes(raw.get(16..20)?.try_into().ok()?) != 0;
    if !wide {
        return None;
    }
    let units: Vec<u16> = raw
        .get(offset..)?
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let paths: Vec<String> = units
        .split(|&unit| unit == 0)
        .take_while(|path| !path.is_empty())
        .map(String::from_utf16_lossy)
        .collect();
    (!paths.is_empty()).then_some(paths)
}

#[cfg(test)]
mod tests {
    use super::{decode_text, encode_text, parse_file_list};

    fn drop_files(paths: &[&str], wide: u32) -> Vec<u8> {
        let mut raw = vec![0u8; 20];
        raw[0] = 20;
        raw[16..20].copy_from_slice(&wide.to_le_bytes());
        for path in paths {
            raw.extend(encode_text(path));
        }
        raw.extend([0, 0]);
        raw
    }

    #[test]
    fn file_list_is_split_into_paths() {
        let raw = drop_files(&["C:\\a b.txt", "D:\\文件.png"], 1);
        assert_eq!(
            parse_file_list(&raw).unwrap(),
            ["C:\\a b.txt", "D:\\文件.png"]
        );
    }

    #[test]
    fn narrow_or_broken_file_lists_are_rejected() {
        assert!(parse_file_list(&drop_files(&["C:\\a"], 0)).is_none());
        assert!(parse_file_list(&[1, 2, 3]).is_none());
        assert!(parse_file_list(&drop_files(&[], 1)).is_none());
    }

    #[test]
    fn text_round_trips_and_stops_at_the_terminator() {
        let mut bytes = encode_text("中文\r\n  code");
        bytes.extend([65, 0]);
        assert_eq!(decode_text(&bytes), "中文\r\n  code");
    }

    #[test]
    fn transient_exclusion_formats_include_official_win32_guards() {
        use super::{
            CLIPBOARD_HISTORY_EXCLUSION_FORMATS, SENSITIVE_FORMATS, TRANSIENT_EXCLUSION_DWORD_ZERO,
        };
        let history_names: Vec<String> = CLIPBOARD_HISTORY_EXCLUSION_FORMATS
            .iter()
            .map(|name| unsafe { name.to_string().unwrap() })
            .collect();
        let monitor_names: Vec<String> = SENSITIVE_FORMATS
            .iter()
            .map(|name| unsafe { name.to_string().unwrap() })
            .collect();
        assert_eq!(history_names.len(), 2);
        assert_eq!(monitor_names.len(), 2);
        assert!(
            history_names
                .iter()
                .any(|n| n == "CanIncludeInClipboardHistory")
        );
        assert!(
            history_names
                .iter()
                .any(|n| n == "CanUploadToCloudClipboard")
        );
        assert!(
            monitor_names
                .iter()
                .any(|n| n == "ExcludeClipboardContentFromMonitorProcessing")
        );
        assert!(monitor_names.iter().any(|n| n == "Clipboard Viewer Ignore"));
        assert_eq!(TRANSIENT_EXCLUSION_DWORD_ZERO, [0, 0, 0, 0]);
    }

    #[test]
    fn transient_cleanup_decision_handles_seq_match_remote_refresh_and_user_copy() {
        use super::should_cleanup_transient;

        assert!(should_cleanup_transient(42, 42, false));
        assert!(should_cleanup_transient(42, 42, true));
        assert!(should_cleanup_transient(43, 42, true));
        assert!(!should_cleanup_transient(43, 42, false));
    }
}
