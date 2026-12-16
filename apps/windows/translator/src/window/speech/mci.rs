//! MCI 播放设备、状态查询与临时音频文件。

use std::path::PathBuf;

use windows::Win32::Foundation::HWND;
use windows::Win32::Media::Multimedia::{mciGetDeviceIDW, mciSendStringW};
use windows::core::{HSTRING, w};

const ALIAS: &str = "mengren_translator_voice";

pub(super) enum DeviceState {
    Playing,
    Idle,
    Lost,
}

pub(super) struct Playback {
    pub(super) play: fn(HWND, usize, u32, &[u8]) -> Option<u32>,

    pub(super) probe: fn(u32) -> DeviceState,

    pub(super) speed: fn(u32),

    pub(super) close: fn(),

    pub(super) cleanup: fn(),
}

impl Playback {
    pub(super) fn native() -> Self {
        Self {
            play,
            probe,
            speed,
            close: || {
                send(&format!("close {ALIAS}"));
            },
            cleanup: remove_files,
        }
    }
}

pub(super) fn remove_stale_files() {
    remove_files();
    if let Some(path) = file_path(0) {
        drop(std::fs::remove_file(
            path.with_file_name("translator-voice.mp3"),
        ));
    }
}

fn play(hwnd: HWND, slot: usize, rate: u32, audio: &[u8]) -> Option<u32> {
    let path = file_path(slot)?;
    send(&format!("close {ALIAS}"));
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&path, audio));
    if let Err(error) = written {
        tracing::warn!(kind = ?error.kind(), "Could not write online voice audio");
        return None;
    }
    if !send(&format!(
        "open \"{}\" type mpegvideo alias {ALIAS}",
        path.display()
    )) {
        tracing::warn!("Could not open the online voice playback device");
        return None;
    }
    let device = device_id();
    if device == 0 {
        tracing::warn!("Could not obtain the online voice playback device ID");
        return None;
    }
    speed(rate);
    let command = HSTRING::from(format!("play {ALIAS} notify"));
    let error = unsafe { mciSendStringW(&command, None, Some(hwnd)) };
    if error != 0 {
        tracing::warn!(error, "Online voice playback failed");
        return None;
    }
    Some(device)
}

fn probe(device: u32) -> DeviceState {
    if device_id() != device {
        return DeviceState::Lost;
    }
    let mut mode = [0u16; 32];
    let error = unsafe {
        mciSendStringW(
            w!("status mengren_translator_voice mode"),
            Some(&mut mode),
            None,
        )
    };
    if error == 0
        && mode
            .into_iter()
            .take_while(|&unit| unit != 0)
            .eq("playing".encode_utf16())
    {
        DeviceState::Playing
    } else {
        DeviceState::Idle
    }
}

fn device_id() -> u32 {
    unsafe { mciGetDeviceIDW(w!("mengren_translator_voice")) }
}

fn speed(speed: u32) {
    send(&format!("set {ALIAS} speed {speed}"));
}

fn send(command: &str) -> bool {
    unsafe { mciSendStringW(&HSTRING::from(command), None, None) == 0 }
}

/// 同一代次的相邻音频段也轮换文件，避免刚关闭的文件还被 MCI 占用。
fn file_path(slot: usize) -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|base| {
        PathBuf::from(base)
            .join("Qingjian")
            .join("cache")
            .join(format!("translator-voice-{slot}.mp3"))
    })
}

fn remove_files() {
    for slot in 0..2 {
        if let Some(path) = file_path(slot) {
            drop(std::fs::remove_file(path));
        }
    }
}
