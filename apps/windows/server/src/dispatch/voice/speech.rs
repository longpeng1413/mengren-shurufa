//! 语音活动电平、静音过滤与识别结果有效性判断。

use std::sync::mpsc::TryRecvError;
use std::time::{Duration, Instant};

use qingjian_platform::windows_text::tr;

use super::runtime::{Active, CaptureStartup, CaptureStatus};

/// 录音线程大约每 20 ms 报一次整段原始峰值（见 `audio::POLL_INTERVAL`）。
pub(super) const LEVEL_BLOCK: Duration = Duration::from_millis(20);

/// 20 ms 电平块里峰值不低于整段峰值这个比例的算「有声音」：真人说话是连续几百毫秒，
/// 敲一下键、碰一下麦克风只有一个脉冲（20～40 ms），后者不是听写。
const VOICED_RATIO: f32 = 0.1;

/// 这一段的原始峰值，以及「有声音」的时长：20 ms 电平块里峰值不低于整段峰值
/// [`VOICED_RATIO`] 的算有声音。敲一下键只有一个脉冲，连续说话有几百毫秒。
pub(super) fn speech_level(levels: &[f32]) -> (f32, Duration) {
    let peak = levels.iter().copied().fold(0.0, f32::max);
    if peak <= 0.0 {
        return (0.0, Duration::ZERO);
    }
    let floor = peak * VOICED_RATIO;
    let blocks = levels.iter().filter(|level| **level >= floor).count();
    (
        peak,
        LEVEL_BLOCK * u32::try_from(blocks).unwrap_or(u32::MAX),
    )
}

/// 识别结果里有没有真正的文字：转调 Core 共享判定，双端同口径拦截孤立标点与底噪符号。
pub(super) fn meaningful(text: &str) -> bool {
    qingjian_core::is_meaningful_voice_text(text)
}

pub(super) fn poll_capture_status(active: &mut Active, now: Instant) -> Option<String> {
    let receiver = active.capture.status.as_ref()?;
    loop {
        match receiver.try_recv() {
            Ok(CaptureStatus::Started) => {
                active.startup = CaptureStartup::Ready;
            }
            Ok(CaptureStatus::Failed(message)) => {
                return Some(message);
            }
            Err(TryRecvError::Empty) => {
                if let CaptureStartup::Starting { deadline } = active.startup
                    && active.finished_at.is_none()
                    && now >= deadline
                {
                    return Some(tr("mic_timeout").to_owned());
                }
                return None;
            }
            Err(TryRecvError::Disconnected) => {
                if active.finished_at.is_some() {
                    return None;
                }
                return Some(match active.startup {
                    CaptureStartup::Starting { .. } => tr("mic").to_owned(),
                    CaptureStartup::Ready => tr("mic_lost").to_owned(),
                });
            }
        }
    }
}
