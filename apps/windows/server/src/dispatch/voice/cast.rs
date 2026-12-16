//! 语音识别结果跨设备远程投送：当焦点不在本机 TSF 会话或前景为远控客户端时，经剪贴板长连接直输给在线设备。

use std::path::Path;

/// 常见远程控制与串流客户端进程名（不含 `.exe`，全小写）。
const REMOTE_DESKTOP_CLIENTS: [&str; 20] = [
    "uuremote",
    "uu_remote",
    "uuremotedesktop",
    "gameviewer",
    "gameviewerapp",
    "gameviewerclient",
    "mstsc",
    "msrdc",
    "vmconnect",
    "todesk",
    "sunloginclient",
    "awareremote",
    "rustdesk",
    "parsec",
    "parsecd",
    "moonlight",
    "anydesk",
    "teamviewer",
    "vncviewer",
    "tvnviewer",
];

/// 判断进程路径或 exe 名是否属于常见远程桌面 / 远控客户端（大小写不敏感）。
pub(super) fn is_remote_desktop_process(name: &str) -> bool {
    let trimmed = name.trim().trim_matches('"');
    let file_name = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed);
    if file_name.is_empty() {
        return false;
    }
    let lower = file_name.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    REMOTE_DESKTOP_CLIENTS.contains(&stem)
}

#[cfg(windows)]
pub(super) fn foreground_remote_desktop() -> bool {
    crate::selection::foreground_process_name().is_some_and(|name| is_remote_desktop_process(&name))
}

#[cfg(not(windows))]
pub(super) fn foreground_remote_desktop() -> bool {
    false
}

#[derive(serde::Deserialize)]
struct PairedPeerEntry {
    device_id: String,
}

fn parse_has_valid_peer(bytes: &[u8]) -> Result<bool, serde_json::Error> {
    let peers: Vec<PairedPeerEntry> = serde_json::from_slice(bytes)?;
    Ok(peers.iter().any(|peer| {
        let id = peer.device_id.trim();
        !id.is_empty() && id.bytes().any(|byte| byte != b'0')
    }))
}

pub(super) fn has_paired_sync_peer(local_data_dir: Option<&Path>) -> bool {
    let Some(dir) = local_data_dir else {
        return false;
    };
    let path = qingjian_platform::dirs::clipboard_sync_peers_path_in(dir);
    match std::fs::read(&path) {
        Ok(bytes) => match parse_has_valid_peer(&bytes) {
            Ok(has_peer) => has_peer,
            Err(_) => {
                let mut backup = path.into_os_string();
                backup.push(".bak");
                std::fs::read(backup)
                    .ok()
                    .and_then(|bak| parse_has_valid_peer(&bak).ok())
                    .unwrap_or(false)
            }
        },
        Err(_) => false,
    }
}

#[cfg(windows)]
fn find_clipboard_listener_window() -> Option<windows::Win32::Foundation::HWND> {
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, HWND_MESSAGE};
    use windows::core::{PCWSTR, w};
    let hwnd = unsafe {
        FindWindowExW(
            Some(HWND_MESSAGE),
            None,
            w!("QingjianClipboardListener"),
            PCWSTR::null(),
        )
    }
    .ok()?;
    if hwnd.0.is_null() { None } else { Some(hwnd) }
}

#[cfg(windows)]
pub(super) fn voice_cast_available() -> bool {
    find_clipboard_listener_window().is_some()
}

#[cfg(not(windows))]
pub(super) fn voice_cast_available() -> bool {
    false
}

#[cfg(windows)]
pub(super) fn send_voice_cast(text: &str) -> bool {
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::System::DataExchange::COPYDATASTRUCT;
    use windows::Win32::UI::WindowsAndMessaging::{
        SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_COPYDATA,
    };
    const VOICE_CAST_MAGIC: usize = 0x514A_5643;
    let Some(hwnd) = find_clipboard_listener_window() else {
        return false;
    };
    let bytes = text.as_bytes();
    let mut cds = COPYDATASTRUCT {
        dwData: VOICE_CAST_MAGIC,
        cbData: u32::try_from(bytes.len()).unwrap_or(0),
        lpData: bytes.as_ptr() as *mut std::ffi::c_void,
    };
    if cds.cbData == 0 {
        return false;
    }
    let mut result = 0usize;
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            WPARAM(0),
            LPARAM(&raw mut cds as isize),
            SMTO_ABORTIFHUNG,
            1000,
            Some(&raw mut result),
        )
    };
    ok.0 != 0 && result == 1
}

#[cfg(not(windows))]
pub(super) fn send_voice_cast(_text: &str) -> bool {
    false
}
