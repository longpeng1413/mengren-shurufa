//! 语音活动电平、静音过滤与识别结果有效性判断。

use std::sync::mpsc::TryRecvError;
use std::time::Duration;

use qingjian_platform::windows_text::tr;

use super::Active;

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

/// 识别结果里有没有真正的文字：汉字、假名、完整的韩文音节、字母或数字。
/// 模型自动判断语言时，噪音常被认成「ㄱ.」这类单独的韩文字母加标点，不能写进输入框。
pub(super) fn meaningful(text: &str) -> bool {
    text.chars().any(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c as u32,
                0x3040..=0x30FF            // 平假名、片假名
                | 0x3400..=0x4DBF          // 汉字扩展 A
                | 0x4E00..=0x9FFF          // 汉字
                | 0xAC00..=0xD7A3          // 韩文音节
                | 0xF900..=0xFAFF          // 兼容汉字
                | 0xFF10..=0xFF19          // 全角数字
                | 0xFF21..=0xFF3A
                | 0xFF41..=0xFF5A          // 全角字母
                | 0x20000..=0x323AF)       // 汉字扩展 B 以后
            || (c.is_alphabetic() && !matches!(c as u32, 0x1100..=0x11FF | 0x3130..=0x318F))
    })
}

/// 录音线程报的中途错误；还没松手线程就退了却没留原因（不该发生）时同样按中断处理。
pub(super) fn capture_failure(active: &Active) -> Option<String> {
    match active.capture.failure.as_ref()?.try_recv() {
        Ok(Err(message)) => Some(message),
        // 线程退出就会关掉这个通道；松手前就断开说明线程意外结束
        Err(TryRecvError::Disconnected) if active.finished_at.is_none() => {
            Some(tr("mic_lost").to_owned())
        }
        _ => None,
    }
}
