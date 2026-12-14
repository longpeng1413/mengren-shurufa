//! 离线识别要用的：模型在哪、引擎库在哪、用几个线程。

use std::path::PathBuf;

use crate::{OfflineError, OfflineModelKind, SpeechModel, library};

#[derive(Debug, Clone)]
pub struct OfflineConfig {
    pub model: SpeechModel,

    /// 引擎库所在目录；`None` 时按库名交给系统找（安卓的库在 APK 里，按名字找即可）。
    pub library_dir: Option<PathBuf>,

    /// 解码线程数。
    pub threads: i32,
}

impl OfflineConfig {
    /// 手机端上限 4 线程；桌面端 Qwen3-ASR / FireRed2 解锁至 4~8 线程加速解码。
    pub fn new(model: SpeechModel, library_dir: Option<PathBuf>) -> Self {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        let threads = default_threads(model.kind(), cores);
        Self {
            model,
            library_dir,
            threads,
        }
    }

    /// 不能识别的原因：模型没装好或引擎库载不进来；能用时回 `None`。壳据此给用户具体提示。
    pub fn problem(&self) -> Option<OfflineError> {
        if !self.model.installed() {
            return Some(OfflineError::ModelMissing);
        }
        library::api(self.library_dir.as_deref()).err()
    }
}

fn default_threads(kind: OfflineModelKind, cores: usize) -> i32 {
    if cfg!(target_os = "android") {
        return cores.clamp(1, 4) as i32;
    }
    match kind {
        OfflineModelKind::SenseVoice => cores.clamp(1, 4) as i32,
        OfflineModelKind::Qwen3Asr0_6B | OfflineModelKind::FireRedAsr2Ctc => {
            (cores / 2).clamp(4, 8).min(cores.max(1)) as i32
        }
    }
}

#[cfg(test)]
mod tests {
    use super::default_threads;
    use crate::OfflineModelKind;

    #[test]
    fn thread_mapping_scales_on_desktop() {
        if cfg!(target_os = "android") {
            return;
        }
        assert_eq!(default_threads(OfflineModelKind::SenseVoice, 20), 4);
        assert_eq!(default_threads(OfflineModelKind::Qwen3Asr0_6B, 20), 8);
        assert_eq!(default_threads(OfflineModelKind::Qwen3Asr0_6B, 16), 8);
        assert_eq!(default_threads(OfflineModelKind::Qwen3Asr0_6B, 12), 6);
        assert_eq!(default_threads(OfflineModelKind::Qwen3Asr0_6B, 8), 4);
        assert_eq!(default_threads(OfflineModelKind::Qwen3Asr0_6B, 2), 2);
    }
}
