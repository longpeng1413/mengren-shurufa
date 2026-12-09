//! 用户显式开启的密码框自动填入；普通输入只消费已经收到的内容。

use super::super::{key_down, listener};
use super::{com::Com, focus::Focus};
use qingjian_clipboard_sync::private::PrivateVault;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static GENERATION: AtomicU64 = AtomicU64::new(0);
const AUTO_FILL_WINDOW: Duration = Duration::from_secs(15);
const POLL_STEP: Duration = Duration::from_millis(120);

pub(super) fn cancel() {
    GENERATION.fetch_add(1, Ordering::SeqCst);
}

pub(super) fn generation() -> u64 {
    GENERATION.load(Ordering::SeqCst)
}

pub(super) fn received(automatic: bool) {
    let current_gen = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    if !automatic {
        listener::notice("private.received");
        return;
    }
    let Some(vault) = super::current() else {
        return;
    };
    std::thread::spawn(move || {
        let Some(_com) = Com::new() else {
            listener::notice("private.received");
            return;
        };
        let deadline = Instant::now() + AUTO_FILL_WINDOW;
        let mut notified = false;
        while Instant::now() < deadline {
            if GENERATION.load(Ordering::SeqCst) != current_gen
                || super::blocked()
                || !vault.pending()
            {
                return;
            }
            if let Some(focus) = Focus::capture(true) {
                // 仅在真正准备填入时占用 INPUT_GATE，保证用户在 15 秒等待期间随时可按快捷键手动粘贴
                if let Some(_permit) = super::INPUT_GATE.acquire()
                    && try_fill(&focus, &vault, current_gen)
                {
                    return;
                }
            } else if !notified {
                listener::notice("private.received");
                notified = true;
            }
            std::thread::sleep(POLL_STEP);
        }
    });
}

fn try_fill(focus: &Focus, vault: &PrivateVault, generation: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    while [0x10, 0x11, 0x12, 0x5B, 0x5C]
        .iter()
        .any(|key| key_down(*key))
    {
        if Instant::now() >= deadline
            || super::blocked()
            || !focus.unchanged()
            || self::generation() != generation
        {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if super::blocked() || !focus.unchanged() || self::generation() != generation {
        return false;
    }
    let Some((id, secret)) = vault.peek() else {
        return true;
    };
    let committed = super::inject(&secret, focus.password());
    if committed {
        vault.consume(id);
    }
    committed
}
