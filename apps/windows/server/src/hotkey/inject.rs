use std::sync::{OnceLock, mpsc::Sender};
use std::time::Duration;

use qingjian_platform::foreground::InputFocus;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP,
    KEYEVENTF_UNICODE, SendInput, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};

use crate::dispatch::VoiceInsertResult;

pub(super) const VOICE_SEND_CHUNK: usize = 64;
const VOICE_CHUNK_GAP: Duration = Duration::from_millis(1);

pub(super) fn encode_unicode_inputs(text: &str) -> Vec<INPUT> {
    text.encode_utf16()
        .flat_map(|unit| {
            [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP].map(|flags| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: unit,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            })
        })
        .collect()
}

fn voice_sender() -> &'static Sender<(InputFocus, Vec<INPUT>)> {
    static SENDER: OnceLock<Sender<(InputFocus, Vec<INPUT>)>> = OnceLock::new();
    SENDER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<(InputFocus, Vec<INPUT>)>();
        if let Err(error) = std::thread::Builder::new()
            .name("qingjian-voice-send".to_owned())
            .spawn(move || {
                for (target, keys) in rx {
                    send_chunked(target, &keys);
                }
            })
        {
            tracing::warn!(%error, "cannot spawn voice send worker");
        }
        tx
    })
}

fn send_chunked(target: InputFocus, keys: &[INPUT]) {
    deliver_chunks_with(
        keys,
        || InputFocus::current() == Some(target),
        |chunk| {
            let written = unsafe { SendInput(chunk, size_of::<INPUT>() as i32) };
            if written as usize != chunk.len() {
                tracing::warn!(
                    written,
                    expected = chunk.len(),
                    "Unicode input chunk delivery failed"
                );
                return false;
            }
            true
        },
        || std::thread::sleep(VOICE_CHUNK_GAP),
    );
}

pub(super) fn deliver_chunks_with(
    keys: &[INPUT],
    mut focus_matches: impl FnMut() -> bool,
    mut send_batch: impl FnMut(&[INPUT]) -> bool,
    mut pause: impl FnMut(),
) -> bool {
    let mut chunks = keys.chunks(VOICE_SEND_CHUNK).peekable();
    while let Some(chunk) = chunks.next() {
        if !focus_matches() {
            return false;
        }
        if !send_batch(chunk) {
            return false;
        }
        if chunks.peek().is_some() {
            pause();
        }
    }
    true
}

pub fn insert_voice(target: InputFocus, text: &str) -> VoiceInsertResult {
    if [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
        .iter()
        .any(|key| unsafe { GetAsyncKeyState(key.0.into()) } < 0)
    {
        return VoiceInsertResult::Busy;
    }
    let keys = encode_unicode_inputs(text);
    if InputFocus::current() != Some(target) {
        return VoiceInsertResult::Failed;
    }
    if keys.len() <= VOICE_SEND_CHUNK {
        let written = unsafe { SendInput(&keys, size_of::<INPUT>() as i32) };
        if written as usize == keys.len() {
            VoiceInsertResult::Sent
        } else {
            tracing::warn!(
                written,
                expected = keys.len(),
                "Unicode input delivery failed"
            );
            VoiceInsertResult::Failed
        }
    } else if voice_sender().send((target, keys)).is_ok() {
        VoiceInsertResult::Sent
    } else {
        VoiceInsertResult::Failed
    }
}
