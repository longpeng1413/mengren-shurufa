//! 联网朗读：百度翻译网页的发音（`fanyi.baidu.com/gettts`，不要密钥），本机没有这门语言的声音时用。
//!
//! 这不是百度公开的接口，随时可能失效；实测只给中、英、日、韩出声，法德西俄越回 403（2026-11-20）。
//! 文字按句切成小段，后台线程逐段下载，下好一段就投递给窗口；播放走 MCI（`mpegvideo`），
//! 可直接设倍速，与系统朗读共用一个档位。音频在两个临时文件间轮换，播完、停止、退出与下次启动时都删掉。
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Media::Multimedia::{
    MCI_NOTIFY_ABORTED, MCI_NOTIFY_FAILURE, MCI_NOTIFY_SUCCESSFUL,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use super::mci::{DeviceState, Playback, remove_stale_files};

/// 后台线程下好一段（或失败、结束）时投递给窗口的消息，见窗口的 `VOICE_IN`。
pub const VOICE_IN: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 3;

/// MCI 播完一段后发给窗口的通知。
pub const MM_MCINOTIFY: u32 = 0x3B9;

/// 每段最多多少字（按句切，太长的句子硬切）。
const CHUNK_CHARS: usize = 150;

/// 每段下载失败时的重试次数。
const RETRIES: usize = 2;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// 覆盖当前段的全部请求尝试，加上后台线程调度余量。
const FETCH_STALL: Duration = Duration::from_secs(35);

/// 驱动长时间不播放且没有结束通知，即放弃当前播放。
const DEVICE_IDLE_TIMEOUT: Duration = Duration::from_secs(6);

/// 小段音频的最后一道保险，防止有问题的驱动永远报告播放中。
const DEVICE_MAX_DURATION: Duration = Duration::from_secs(5 * 60);

/// 后台线程交回的一段结果。
enum Piece {
    Audio(Vec<u8>),
    Failed,
    End,
}

/// 后台线程与窗口之间的信箱：代次 + 结果。
type Inbox = Arc<Mutex<VecDeque<(u64, Piece)>>>;

/// 联网朗读的结果，窗口据此改状态行。
pub enum Outcome {
    /// 本轮在播放任何音频之前失败。
    Failed,
}

pub struct Online {
    /// 窗口句柄（数值），后台线程用来投递消息。
    hwnd: isize,

    /// 当前这次朗读的代次；停止或重读时加一，旧线程交回的结果作废。
    generation: Arc<AtomicU64>,

    inbox: Inbox,

    /// 已下好、等着播的段。
    queue: VecDeque<Vec<u8>>,

    /// 接受当前播放命令的 MCI 设备，通知按设备编号核对。
    device: Option<u32>,

    /// 后台线程已下完（或失败）。
    fetched: bool,

    /// 这次朗读是否播出过声音。
    played_any: bool,

    /// 这次朗读还没结束。
    active: bool,

    /// MCI 倍速，1000 为原速。
    speed: u32,

    next_slot: usize,

    playback: Playback,

    pending_outcome: Option<Outcome>,

    last_fetch_progress: Instant,

    device_idle_since: Option<Instant>,

    segment_started: Instant,
}

/// 百度能读的语言及其语言参数。
pub fn code(lang: &str) -> Option<&'static str> {
    match lang {
        "zh" => Some("zh"),
        "en" => Some("en"),
        "ja" => Some("jp"),
        "ko" => Some("kor"),
        _ => None,
    }
}

impl Online {
    pub fn new(hwnd: HWND) -> Self {
        remove_stale_files();
        Self::with_playback(hwnd, Playback::native(), Instant::now())
    }

    fn with_playback(hwnd: HWND, playback: Playback, now: Instant) -> Self {
        Self {
            hwnd: hwnd.0 as isize,
            generation: Arc::new(AtomicU64::new(0)),
            inbox: Arc::default(),
            queue: VecDeque::new(),
            device: None,
            fetched: false,
            played_any: false,
            active: false,
            speed: 1000,
            next_slot: 0,
            playback,
            pending_outcome: None,
            last_fetch_progress: now,
            device_idle_since: None,
            segment_started: now,
        }
    }

    pub fn active(&self) -> bool {
        self.active
    }

    pub fn started_playback(&self) -> bool {
        self.played_any
    }

    /// 换倍速；正在播的这一段也跟着变。
    pub fn set_speed(&mut self, speed: u32) {
        self.speed = speed;
        if self.device.is_some() {
            (self.playback.speed)(speed);
        }
    }

    /// 开始联网朗读 `text`（`lang` 须是 [`code`] 认得的语言）。
    pub fn start(&mut self, text: &str, lang: &str) {
        self.stop();
        let Some(lan) = code(lang) else {
            return;
        };
        let chunks = chunks(text);
        if chunks.is_empty() {
            return;
        }
        self.active = true;
        self.last_fetch_progress = Instant::now();
        let generation = self.generation.load(Ordering::SeqCst);
        let current = self.generation.clone();
        let inbox = self.inbox.clone();
        let hwnd = self.hwnd;
        let spawned = std::thread::Builder::new()
            .name("translator-online-voice".to_owned())
            .spawn(move || fetch(&chunks, lan, generation, &current, &inbox, hwnd));
        if let Err(error) = spawned {
            tracing::warn!(%error, "online voice thread could not start");
            self.fail();
        }
    }

    /// 窗口收到 `VOICE_IN`：取走本次的结果，没在播就开播。
    pub fn ready(&mut self) -> Option<Outcome> {
        self.drain_inbox(Instant::now());
        self.pending_outcome.take()
    }

    fn drain_inbox(&mut self, now: Instant) {
        let generation = self.generation.load(Ordering::SeqCst);
        let pieces = {
            let mut inbox = self.inbox.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *inbox)
        };
        for (_, piece) in pieces.into_iter().filter(|(at, _)| *at == generation) {
            self.last_fetch_progress = now;
            match piece {
                Piece::Audio(bytes) => self.queue.push_back(bytes),
                Piece::Failed => {
                    self.fetched = true;
                    if !self.played_any && self.queue.is_empty() && self.device.is_none() {
                        self.pending_outcome = Some(Outcome::Failed);
                    }
                }
                Piece::End => self.fetched = true,
            }
        }
        if self.active && self.device.is_none() && (self.fetched || !self.queue.is_empty()) {
            self.play_next(now);
        }
    }

    /// 窗口收到当前设备的通知，成功时无需等待驱动更新 mode。
    pub fn notify(&mut self, flag: u32, device: u32) -> Option<Outcome> {
        if self.device != Some(device) {
            return None;
        }
        match flag {
            MCI_NOTIFY_SUCCESSFUL => {
                self.played_any = true;
                self.device = None;
                (self.playback.close)();
                self.play_next(Instant::now());
            }
            MCI_NOTIFY_ABORTED | MCI_NOTIFY_FAILURE => self.fail(),
            unexpected => {
                tracing::debug!(
                    flag = unexpected,
                    "Unexpected online voice device notification"
                );
                self.fail();
            }
        }
        self.pending_outcome.take()
    }

    /// 即使通知丢失或没开循环，也能从下载停滞及设备退出中恢复。
    pub fn poll_health(&mut self, now: Instant) -> Option<Outcome> {
        if self.active {
            self.drain_inbox(now);
        }
        if let Some(device) = self.device {
            let state = (self.playback.probe)(device);
            let interrupted = match state {
                DeviceState::Playing => {
                    self.played_any = true;
                    self.device_idle_since = None;
                    false
                }
                DeviceState::Idle => {
                    let since = *self.device_idle_since.get_or_insert(now);
                    now.saturating_duration_since(since) >= DEVICE_IDLE_TIMEOUT
                }
                DeviceState::Lost => true,
            };
            if interrupted
                || now.saturating_duration_since(self.segment_started) >= DEVICE_MAX_DURATION
            {
                self.fail();
            }
        } else if self.active
            && now.saturating_duration_since(self.last_fetch_progress) >= FETCH_STALL
        {
            self.fail();
        }
        self.pending_outcome.take()
    }

    pub fn stop(&mut self) {
        self.finish();
        self.played_any = false;
        self.pending_outcome = None;
    }

    fn fail(&mut self) {
        if !self.played_any {
            self.pending_outcome = Some(Outcome::Failed);
        }
        self.finish();
    }

    fn finish(&mut self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if self.device.take().is_some() || self.active {
            (self.playback.close)();
        }
        self.queue.clear();
        self.inbox.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.fetched = false;
        self.active = false;
        (self.playback.cleanup)();
    }

    fn play_next(&mut self, now: Instant) {
        let Some(bytes) = self.queue.pop_front() else {
            if self.fetched {
                self.finish();
            }
            return;
        };
        let slot = self.next_slot;
        self.next_slot ^= 1;
        let opened = (self.playback.play)(HWND(self.hwnd as _), slot, self.speed, &bytes);
        if let Some(device) = opened {
            self.device = Some(device);
            self.device_idle_since = None;
            self.segment_started = now;
        } else {
            self.fail();
        }
    }
}

impl Drop for Online {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 后台线程：逐段下载，下好一段投递一次；停止或重读后（代次变了）不再继续。
fn fetch(
    chunks: &[String],
    lan: &str,
    generation: u64,
    current: &AtomicU64,
    inbox: &Inbox,
    hwnd: isize,
) {
    let deliver = |piece: Piece| {
        let mut queue = inbox.lock().unwrap_or_else(|e| e.into_inner());
        if current.load(Ordering::SeqCst) != generation {
            return;
        }
        queue.push_back((generation, piece));
        drop(queue);
        let _ = unsafe { PostMessageW(Some(HWND(hwnd as _)), VOICE_IN, WPARAM(0), LPARAM(0)) };
    };
    let client = match reqwest::blocking::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent("Mozilla/5.0")
        .build()
    {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!(%error, "online voice client could not be built");
            deliver(Piece::Failed);
            return;
        }
    };
    for chunk in chunks {
        if current.load(Ordering::SeqCst) != generation {
            return;
        }
        let url = format!(
            "https://fanyi.baidu.com/gettts?lan={lan}&text={}&spd=5&source=web",
            encode(chunk)
        );
        let audio = (0..=RETRIES)
            .take_while(|_| current.load(Ordering::SeqCst) == generation)
            .find_map(|_| download(&client, &url));
        match audio {
            Some(bytes) => deliver(Piece::Audio(bytes)),
            None => {
                tracing::warn!(lan, "online voice returned no audio");
                deliver(Piece::Failed);
                return;
            }
        }
    }
    deliver(Piece::End);
}

/// 下一段音频；不是音频（403 网页等）回 `None`。
fn download(client: &reqwest::blocking::Client, url: &str) -> Option<Vec<u8>> {
    let response = client.get(url).send().ok()?;
    let audio = response.status().is_success()
        && response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("audio/"));
    if !audio {
        return None;
    }
    let bytes = response.bytes().ok()?;
    (!bytes.is_empty()).then(|| bytes.to_vec())
}

/// 网址参数编码（UTF-8 字节，保留字母数字与 `-_.~`）。
fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 3);
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// 按句切段：遇到句末标点或换行断开，单句超过 [`CHUNK_CHARS`] 再硬切；空白段丢掉。
fn chunks(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for c in text.chars() {
        current.push(c);
        let end = matches!(c, '。' | '！' | '？' | '；' | '.' | '!' | '?' | ';' | '\n');
        if end || current.chars().count() >= CHUNK_CHARS {
            out.push(std::mem::take(&mut current));
        }
    }
    out.push(current);
    out.into_iter()
        .map(|chunk| chunk.trim().to_owned())
        .filter(|chunk| !chunk.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{
        CHUNK_CHARS, DEVICE_IDLE_TIMEOUT, FETCH_STALL, Online, Outcome, Piece, chunks, code, encode,
    };
    use crate::window::speech::mci::{DeviceState, Playback};
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Media::Multimedia::{MCI_NOTIFY_ABORTED, MCI_NOTIFY_SUCCESSFUL};

    fn active(now: Instant, probe: fn(u32) -> DeviceState) -> Online {
        let playback = Playback {
            play: |_, _, _, sound| sound.first().copied().filter(|&id| id != 0).map(u32::from),
            probe,
            speed: |_| {},
            close: || {},
            cleanup: || {},
        };
        let mut online = Online::with_playback(HWND::default(), playback, now);
        online.active = true;
        online
    }

    fn deliver(online: &Online, piece: Piece) {
        online
            .inbox
            .lock()
            .expect("test inbox")
            .push_back((0, piece));
    }

    #[test]
    fn a_matching_success_completes_even_if_mode_still_indicates_playing() {
        let mut online = active(Instant::now(), |_| DeviceState::Playing);
        deliver(&online, Piece::Audio(vec![7]));
        deliver(&online, Piece::Audio(vec![8]));
        deliver(&online, Piece::End);
        assert!(online.ready().is_none());
        assert!(online.notify(MCI_NOTIFY_SUCCESSFUL, 99).is_none());
        assert_eq!(online.device, Some(7));
        assert!(online.notify(MCI_NOTIFY_SUCCESSFUL, 7).is_none());
        assert_eq!(online.device, Some(8));
        assert!(online.notify(MCI_NOTIFY_SUCCESSFUL, 8).is_none());
        assert!(online.started_playback());
        assert!(!online.active());
    }

    #[test]
    fn aborted_and_unknown_notifications_discard_the_current_device() {
        for flag in [MCI_NOTIFY_ABORTED, 999] {
            let mut online = active(Instant::now(), |_| DeviceState::Idle);
            deliver(&online, Piece::Audio(vec![7]));
            assert!(online.ready().is_none());
            assert!(matches!(online.notify(flag, 7), Some(Outcome::Failed)));
            assert!(online.device.is_none());
            assert!(!online.active());
        }
    }

    #[test]
    fn playback_errors_surface_once_and_failures_after_a_segment_started_do_not_false_alarm() {
        let now = Instant::now();
        let mut failing = active(now, |_| DeviceState::Idle);
        deliver(&failing, Piece::Audio(vec![0]));
        assert!(matches!(failing.ready(), Some(Outcome::Failed)));
        assert!(failing.poll_health(now).is_none());
        assert!(!failing.active());

        let mut playing = active(now, |_| DeviceState::Playing);
        deliver(&playing, Piece::Audio(vec![7]));
        assert!(playing.ready().is_none());
        deliver(&playing, Piece::Failed);
        assert!(playing.ready().is_none());
        assert!(!playing.started_playback());
        assert!(playing.notify(MCI_NOTIFY_SUCCESSFUL, 7).is_none());
        assert!(!playing.active());
    }

    #[test]
    fn health_recovers_idle_or_lost_devices_with_or_without_earlier_audio() {
        let now = Instant::now();
        for heard in [false, true] {
            let mut stuck = active(now, |_| DeviceState::Idle);
            deliver(&stuck, Piece::Audio(vec![7]));
            stuck.drain_inbox(now);
            stuck.played_any = heard;
            assert!(stuck.poll_health(now).is_none());
            assert_eq!(
                stuck.poll_health(now + DEVICE_IDLE_TIMEOUT).is_some(),
                !heard
            );
            assert!(stuck.device.is_none());
            assert!(!stuck.active());
        }
        let mut lost = active(now, |_| DeviceState::Lost);
        deliver(&lost, Piece::Audio(vec![7]));
        assert!(matches!(lost.poll_health(now), Some(Outcome::Failed)));
        assert!(!lost.active());
    }

    #[test]
    fn slow_first_download_survives_six_seconds_but_stalled_download_times_out() {
        let now = Instant::now();
        let mut online = active(now, |_| DeviceState::Playing);
        assert!(online.poll_health(now + Duration::from_secs(8)).is_none());
        assert!(online.active());
        assert!(!online.started_playback());
        deliver(&online, Piece::Audio(vec![7]));
        assert!(online.poll_health(now + Duration::from_secs(9)).is_none());
        assert!(online.started_playback());
        assert!(online.notify(MCI_NOTIFY_SUCCESSFUL, 7).is_none());

        assert!(
            online
                .poll_health(now + Duration::from_secs(9) + FETCH_STALL)
                .is_none()
        );
        assert!(
            !online.active(),
            "stalled later download releases the speaking state"
        );
        let mut no_audio = active(now, |_| DeviceState::Idle);
        assert!(matches!(
            no_audio.poll_health(now + FETCH_STALL),
            Some(Outcome::Failed)
        ));
        assert!(!no_audio.active());
    }

    #[test]
    fn splits_sentences_and_long_runs() {
        assert_eq!(chunks("你好。今天好！\n  "), ["你好。", "今天好！"]);
        let long = "字".repeat(CHUNK_CHARS + 10);
        let parts = chunks(&long);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].chars().count(), CHUNK_CHARS);
    }

    #[test]
    fn encodes_utf8_and_reserved_characters() {
        assert_eq!(encode("a b&你"), "a%20b%26%E4%BD%A0");
    }

    #[test]
    fn only_languages_baidu_reads() {
        assert_eq!(code("ja"), Some("jp"));
        assert_eq!(code("ko"), Some("kor"));
        assert_eq!(code("fr"), None);
        assert_eq!(code("vi"), None);
    }
}
