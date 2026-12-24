//! 语音运行态结构与通用小工具：保存当前进行中的录音会话与待兜底上屏的识别结果。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use qingjian_core::{NoTranscriber, Transcriber};
use qingjian_platform::VoiceConfig;
use qingjian_platform::foreground::InputFocus;
use qingjian_platform::protocol::SessionId;
use qingjian_platform::windows_text::tr;

use super::{ConfigureKeys, InsertText, NoopVoiceSink};

/// 语音面板输出端：中间文字 / 音量 / 出错提示，以及收起。窗口在 UI 线程自绘。
pub trait VoiceSink: Send {
    /// 正在听：显示中间结果（可以是空串）与音量。
    fn listening(&self, text: &str, level: f32, hint: &str);
    /// 松手后还在等最终结果：面板停留，文字不变。
    fn recognizing(&self, text: &str, hint: &str);
    /// 出错提示。
    fn error(&self, message: &str);
    /// 收起面板。
    fn hide(&self);
}

pub(super) struct PendingCommit {
    pub session: SessionId,
    pub focus: Option<InputFocus>,
    pub fallback_at: Instant,
    pub expires: Instant,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureStatus {
    Started,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CaptureStartup {
    Ready,
    Starting { deadline: Instant },
}

pub struct Capture {
    pub pcm: Receiver<Vec<i16>>,
    pub level: Option<Receiver<f32>>,
    pub stop: Arc<AtomicBool>,
    pub status: Option<Receiver<CaptureStatus>>,
}

/// 录音源工厂：开一段新录音，返回通道。注入的闭包在 Router 线程调用，不能阻塞太久。
pub type CaptureFactory = Arc<dyn Fn() -> Result<Capture, String> + Send + Sync>;

/// 远程语音投递钩子（测试注入用；生产为 `None` 时走真实 `WM_COPYDATA` 通道）。
pub(super) type CastSender = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// 进行中的一段语音。
pub(super) struct Active {
    /// 哪个会话发起的；失焦 / 换会话时作废。
    pub session: SessionId,
    pub focus: Option<InputFocus>,
    pub capture: Capture,
    pub startup: CaptureStartup,
    pub partial: String,
    /// 说完后还在等最终结果的起点，用于 UI 状态切换。
    pub finished_at: Option<Instant>,
    pub started: Instant,
    /// 这段录音的原始峰值（0..1），判断是不是整段没声音。
    pub peak: f32,
    /// 录音线程报的每 20 ms 原始峰值，用来数真正有声音的时长（按键脉冲与说话的区别）。
    pub levels: Vec<f32>,
    /// 收到过电平：录音线程收到包就报，纯静音也报 0。测试里的假录音源没有电平通道。
    pub level_seen: bool,
    pub finish_sent: bool,
    /// 焦点不在本机 TSF 会话时（例如在 UU远程 远控画面内），将识别结果经剪贴板长连接直输给在线设备。
    pub remote_cast: bool,
}

/// 语音运行状态：识别方常驻，一段录音的进行态在其下。
pub struct VoiceRuntime {
    pub(super) transcriber: Box<dyn Transcriber>,
    pub(super) offline: bool,
    pub(super) provider: &'static str,
    pub(super) capture_factory: Option<CaptureFactory>,
    pub(super) sink: Box<dyn VoiceSink>,
    pub(super) active: Option<Active>,
    pub(super) foreground: Option<fn() -> Option<InputFocus>>,
    pub(super) pending: Option<PendingCommit>,
    pub(super) insert_text: Option<InsertText>,
    pub(super) cast_sender: Option<CastSender>,
    pub(super) last_level: f32,
    pub(super) notice_until: Option<Instant>,
    pub(super) from_status: bool,
    pub(super) configure_keys: ConfigureKeys,
    pub(super) listening_changed: fn(bool),
}

impl Default for VoiceRuntime {
    fn default() -> Self {
        Self {
            transcriber: Box::new(NoTranscriber),
            offline: false,
            provider: "none",
            capture_factory: None,
            sink: Box::new(NoopVoiceSink),
            active: None,
            foreground: None,
            pending: None,
            insert_text: None,
            cast_sender: None,
            last_level: 0.0,
            notice_until: None,
            from_status: false,
            configure_keys: |_, _| {},
            listening_changed: |_| {},
        }
    }
}

impl VoiceRuntime {
    pub(super) fn focus_matches(&self, focus: Option<InputFocus>) -> bool {
        self.foreground
            .is_none_or(|current| focus.is_some() && current() == focus)
    }

    pub(super) fn hint(&self) -> &'static str {
        tr(if self.from_status { "click" } else { "hold" })
    }

    pub(super) fn notice(&mut self, message: &str) {
        self.sink.error(message);
        self.notice_until = Some(Instant::now() + Duration::from_millis(2500));
    }

    /// 当前是否离线识别：私密输入的判断用。
    pub(super) fn transcriber_is_offline(&self) -> bool {
        self.offline
    }

    /// 收掉进行中的一段：停录音、取消识别、清状态、收面板。
    pub(super) fn cancel_active(&mut self, _reason: &str) {
        if let Some(active) = self.active.take() {
            active.capture.stop.store(true, Ordering::Relaxed);
        }
        (self.listening_changed)(false);
        self.notice_until = None;
        self.transcriber.cancel();
        self.last_level = 0.0;
        self.sink.hide();
    }
}

pub(super) fn old_provider_changed(
    old: &VoiceConfig,
    old_proxy: &str,
    new: &VoiceConfig,
    new_proxy: &str,
) -> bool {
    old.provider != new.provider
        || old.offline_model != new.offline_model
        || old.model_root != new.model_root
        || old.resource_id != new.resource_id
        || old.api_key != new.api_key
        || old.api_key_env != new.api_key_env
        || old.gemini_api_key != new.gemini_api_key
        || old.gemini_api_key_env != new.gemini_api_key_env
        || old.gemini_model != new.gemini_model
        || old.gemini_base_url != new.gemini_base_url
        || old.gemini_mode != new.gemini_mode
        || old_proxy != new_proxy
}
