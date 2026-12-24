//! 语音设置页的后台活：豆包「测试连接」与离线「测试识别」都阻塞，放进自己的线程；
//! 离线模型下载带进度，同样在后台线程跑，进度从 [`DownloadProgress`] 读，叫醒窗口重画。
//! 结果放在共享槽里，`App::wake` 取走说成一句话。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bamboo_slip::Waker;
use qingjian_platform::VoiceConfig;
use qingjian_voice::{GeminiConfig, GeminiTranscriptionMode, VolcengineConfig, gemini, volcengine};
use qingjian_voice_offline::{
    DownloadProgress, OfflineConfig, OfflineError, OfflineModelKind, SpeechModel,
};

use crate::i18n::{tr, tr_args};

/// 一次测试的结果：`Ok` 是成功那句话，`Err` 是给用户看的失败原因。
type TestOutcome = Result<String, String>;

/// 豆包 / 离线测试连接共用的状态槽。
#[derive(Default)]
pub struct VoiceTest {
    result: Arc<Mutex<Option<TestOutcome>>>,
    running: bool,
}

impl VoiceTest {
    pub fn running(&self) -> bool {
        self.running
    }

    /// 豆包测试连接：用配置里的资源 ID 与密钥，识别半秒静音。
    pub fn start_volcengine(
        &mut self,
        config: &VoiceConfig,
        waker: Option<Waker>,
    ) -> Result<(), String> {
        let Some(key) = config.resolve_api_key() else {
            return Err(tr("voice.no_key").to_owned());
        };
        let volc = VolcengineConfig::new(key, &config.resource_id);
        self.launch(waker, move || {
            volcengine::test_connection(&volc)
                .map(|elapsed| tr_args("voice.test_ok", &[("ms", &elapsed.as_millis())]))
        });
        Ok(())
    }

    pub fn start_google(
        &mut self,
        config: &VoiceConfig,
        proxy: &str,
        waker: Option<Waker>,
    ) -> Result<(), String> {
        let Some(key) = config.resolve_gemini_api_key() else {
            return Err(tr("voice.gemini_no_key").to_owned());
        };
        let mode = if config.gemini_mode.trim().eq_ignore_ascii_case("smart") {
            GeminiTranscriptionMode::Smart
        } else {
            GeminiTranscriptionMode::Verbatim
        };
        let gemini_config = GeminiConfig::new(key)
            .with_model(&config.gemini_model)
            .with_base_url(&config.gemini_base_url)
            .with_proxy(proxy)
            .with_mode(mode);
        self.launch(waker, move || {
            gemini::test_connection(&gemini_config)
                .map(|elapsed| tr_args("voice.test_ok", &[("ms", &elapsed.as_millis())]))
        });
        Ok(())
    }

    /// 离线测试识别：加载模型并识别半秒静音；需要引擎库随程序安装。
    pub fn start_offline(
        &mut self,
        model_root: &std::path::Path,
        kind: OfflineModelKind,
        waker: Option<Waker>,
    ) -> Result<(), String> {
        let model = SpeechModel::with_kind(model_root, kind);
        if !model.installed() {
            return Err(tr("voice.offline_missing").to_owned());
        }
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(std::path::Path::to_path_buf));
        let offline = OfflineConfig::new(model, exe_dir);
        self.launch(waker, move || {
            qingjian_voice_offline::test_recognizer(&offline)
                .map(|elapsed| tr_args("voice.test_ok", &[("ms", &elapsed.as_millis())]))
                .map_err(|error| describe_offline(&error))
        });
        Ok(())
    }

    /// 起线程跑一次测试；结果写进共享槽并叫醒窗口。
    fn launch<F>(&mut self, waker: Option<Waker>, job: F)
    where
        F: FnOnce() -> TestOutcome + Send + 'static,
    {
        self.running = true;
        let result = Arc::clone(&self.result);
        let _ = std::thread::Builder::new()
            .name("qingjian-voice-test".to_owned())
            .spawn(move || {
                let outcome = job();
                if let Ok(mut slot) = result.lock() {
                    *slot = Some(outcome);
                }
                if let Some(waker) = waker {
                    waker.wake();
                }
            });
    }

    /// 结果到了就取走。
    pub fn finish(&mut self) -> Option<TestOutcome> {
        let outcome = self.result.lock().ok()?.take()?;
        self.running = false;
        Some(outcome)
    }
}

pub fn describe_offline(error: &OfflineError) -> String {
    error.describe()
}

/// 离线模型下载走到哪了。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage {
    Downloading { done: u64, total: u64 },
    Done,
    Failed(String),
    Cancelled,
}

/// 一次下载收尾通知。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadFinished {
    None,
    Done,
    Cancelled,
    Failed,
}

struct DownloadShared {
    progress: DownloadProgress,
    stage: Mutex<Stage>,
    done: AtomicBool,
    settled: AtomicBool,
    waker: Option<Waker>,
}

/// 离线模型下载后台任务。
#[derive(Default)]
pub struct VoiceDownload {
    current: Option<Arc<DownloadShared>>,
}

impl VoiceDownload {
    /// 正在下、或刚下完 / 刚失败的那一份进度。
    pub fn stage(&self) -> Option<Stage> {
        let shared = self.current.as_ref()?;
        Some(shared.stage.lock().ok()?.clone())
    }

    pub fn busy(&self) -> bool {
        matches!(self.stage(), Some(Stage::Downloading { .. }))
    }

    /// 开始下载到 `model_root`；`proxy` 可空。
    pub fn start(
        &mut self,
        model_root: &std::path::Path,
        kind: OfflineModelKind,
        proxy: &str,
        waker: Option<Waker>,
    ) -> Result<(), String> {
        if SpeechModel::downloading() {
            return Err(tr("voice.download_busy").to_owned());
        }
        let model = SpeechModel::with_kind(model_root, kind);
        let shared = Arc::new(DownloadShared {
            progress: DownloadProgress::new(),
            stage: Mutex::new(Stage::Downloading { done: 0, total: 0 }),
            done: AtomicBool::new(false),
            settled: AtomicBool::new(false),
            waker,
        });
        let worker = Arc::clone(&shared);
        let proxy = proxy.to_owned();
        let _ = std::thread::Builder::new()
            .name("qingjian-voice-download".to_owned())
            .spawn(move || {
                let outcome = model.download(&proxy, &worker.progress);
                let stage = match outcome {
                    Ok(()) => Stage::Done,
                    Err(OfflineError::Cancelled) => Stage::Cancelled,
                    Err(error) => Stage::Failed(describe_offline(&error)),
                };
                if let Ok(mut slot) = worker.stage.lock() {
                    *slot = stage;
                }
                worker.done.store(true, Ordering::Relaxed);
                if let Some(waker) = &worker.waker {
                    waker.wake();
                }
            })
            .map_err(|error| tr_args("voice.download_no_thread", &[("error", &error)]))?;
        let ticker = Arc::clone(&shared);
        let _ = std::thread::Builder::new()
            .name("qingjian-voice-download-tick".to_owned())
            .spawn(move || {
                while !ticker.done.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                    if let Some(waker) = &ticker.waker {
                        waker.wake();
                    }
                }
            });
        self.current = Some(shared);
        Ok(())
    }

    /// 取消正在进行的下载（留半截，下次续传）。
    pub fn cancel(&self) {
        if let Some(shared) = &self.current {
            shared.progress.cancel();
            if let Some(waker) = &shared.waker {
                waker.wake();
            }
        }
    }

    /// 下载中每报一次进度都叫醒窗口：由 `App::wake` 周期性调用（只刷新本帧，绝不自激唤醒）。
    pub fn tick(&mut self) -> bool {
        let Some(shared) = &self.current else {
            return false;
        };
        if shared.done.load(Ordering::Relaxed) {
            return false;
        }
        if shared.progress.total() > 0 {
            if let Ok(mut slot) = shared.stage.lock() {
                *slot = Stage::Downloading {
                    done: shared.progress.received(),
                    total: shared.progress.total(),
                };
            }
            return true;
        }
        false
    }

    /// 收掉结束的任务：`Done`/`Cancelled` 立即清掉，`Failed` 保留供界面展示错误与重试。
    pub fn finished(&mut self) -> DownloadFinished {
        let Some(shared) = &self.current else {
            return DownloadFinished::None;
        };
        if !shared.done.load(Ordering::Relaxed) {
            return DownloadFinished::None;
        }
        let stage = shared.stage.lock().ok().map(|guard| guard.clone());
        match stage {
            Some(Stage::Done) => {
                self.current = None;
                DownloadFinished::Done
            }
            Some(Stage::Cancelled) => {
                self.current = None;
                DownloadFinished::Cancelled
            }
            Some(Stage::Failed(_)) => {
                if !shared.settled.swap(true, Ordering::Relaxed) {
                    DownloadFinished::Failed
                } else {
                    DownloadFinished::None
                }
            }
            _ => DownloadFinished::None,
        }
    }

    /// 切换模型或删除模型时清掉已经结束的旧状态（如上一次失败提示）。
    pub fn clear_finished(&mut self) {
        if let Some(shared) = &self.current
            && shared.done.load(Ordering::Relaxed)
        {
            self.current = None;
        }
    }

    /// 下载进度供界面算百分比：返回 `(done, total)`。
    pub fn progress(&self) -> (u64, u64) {
        let Some(shared) = &self.current else {
            return (0, 0);
        };
        (shared.progress.received(), shared.progress.total())
    }

    /// 当前实时下载速度（字节/秒）。
    pub fn speed_bps(&self) -> u64 {
        let Some(shared) = &self.current else {
            return 0;
        };
        shared.progress.speed_bps()
    }
}

/// 删除离线模型：先放掉进程里加载着的识别器，再删当前模型目录。
pub fn remove_model(model_root: &std::path::Path, kind: OfflineModelKind) -> Result<(), String> {
    qingjian_voice_offline::release_shared();
    SpeechModel::with_kind(model_root, kind)
        .delete()
        .map_err(|error| error.to_string())
}

pub fn model_size(model_root: &std::path::Path, kind: OfflineModelKind) -> u64 {
    SpeechModel::with_kind(model_root, kind).size()
}

pub fn model_installed(model_root: &std::path::Path, kind: OfflineModelKind) -> bool {
    SpeechModel::with_kind(model_root, kind).installed()
}

pub fn model_total_bytes(model_root: &std::path::Path, kind: OfflineModelKind) -> u64 {
    SpeechModel::with_kind(model_root, kind).total_bytes()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use bamboo_slip::Waker;
    use qingjian_voice_offline::DownloadProgress;

    use super::{DownloadFinished, DownloadShared, Stage, VoiceDownload};

    #[test]
    fn tick_never_reinvokes_waker() {
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_clone = Arc::clone(&wakes);
        let progress = DownloadProgress::new();
        progress.set_test_progress(250, 1000);
        let mut download = VoiceDownload {
            current: Some(Arc::new(DownloadShared {
                progress,
                stage: Mutex::new(Stage::Downloading { done: 0, total: 0 }),
                done: AtomicBool::new(false),
                settled: AtomicBool::new(false),
                waker: Some(Waker::new(move || {
                    wakes_clone.fetch_add(1, Ordering::Relaxed);
                })),
            })),
        };
        for _ in 0..10 {
            assert!(download.tick());
        }
        assert_eq!(wakes.load(Ordering::Relaxed), 0);
        assert_eq!(
            download.stage(),
            Some(Stage::Downloading {
                done: 250,
                total: 1000
            })
        );
    }

    #[test]
    fn finished_keeps_failed_and_clears_done_or_cancelled() {
        let make = |stage: Stage| VoiceDownload {
            current: Some(Arc::new(DownloadShared {
                progress: DownloadProgress::new(),
                stage: Mutex::new(stage),
                done: AtomicBool::new(true),
                settled: AtomicBool::new(false),
                waker: None,
            })),
        };

        let mut failed = make(Stage::Failed("timeout".to_owned()));
        assert_eq!(failed.finished(), DownloadFinished::Failed);
        assert_eq!(failed.finished(), DownloadFinished::None);
        assert_eq!(failed.stage(), Some(Stage::Failed("timeout".to_owned())));
        failed.clear_finished();
        assert!(failed.stage().is_none());

        let mut done = make(Stage::Done);
        assert_eq!(done.finished(), DownloadFinished::Done);
        assert!(done.stage().is_none());

        let mut cancelled = make(Stage::Cancelled);
        assert_eq!(cancelled.finished(), DownloadFinished::Cancelled);
        assert!(cancelled.stage().is_none());
    }
}
