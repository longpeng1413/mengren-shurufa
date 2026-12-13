//! 语音识别会话（Windows Server）：持有识别方、录音流与进行态，挂在下发消息 / tick 节拍上。
//!
//! 分工与安卓一致（docs/design/voice-and-swipe.md）：录音线程把单声道 16 位 PCM 放进通道，
//! 这里在 Router 线程上 `feed` 给识别方、定时 `poll` 事件；中间结果在自绘语音面板上显示，
//! 最终结果经 `Engine::commit_voice` 处理，再由发起会话取回。
//!
//! 录音源用 [`CaptureFactory`] 注入，保持本模块平台无关：Windows 的 `main` 注入 WASAPI 工厂，
//! 测试注入假工厂。识别方由 [`transcriber::build`] 按 `[voice]` 配置装配。

mod transcriber;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use qingjian_core::{NoTranscriber, Transcriber, TranscriptEvent};
use qingjian_platform::protocol::SessionId;
use qingjian_platform::{VoiceConfig, dirs, foreground::InputFocus};

use super::Router;
use qingjian_platform::windows_text::tr;
type ConfigureKeys = fn(&VoiceConfig, super::TranslatorKeys);
type InsertText = fn(InputFocus, &str) -> VoiceInsertResult;

#[derive(Debug, PartialEq, Eq)]
pub enum VoiceInsertResult {
    Sent,
    Busy,
    Failed,
}

struct PendingCommit {
    session: SessionId,
    focus: Option<InputFocus>,
    fallback_at: Instant,
    expires: Instant,
    text: String,
}

/// 一段录音的采样率；豆包与 SenseVoice 都按 16 kHz 单声道。
pub const SAMPLE_RATE: u32 = 16_000;

/// 正常采集在下一次轮询就收尾。若驱动卡住，限制等尾包的时间。
const CAPTURE_DRAIN_TIMEOUT: Duration = Duration::from_millis(60);

/// 等不到 DLL 主动取走语音上屏时，兜底直接发送 Unicode 输入的等待时长。
const VOICE_FALLBACK_DELAY: Duration = Duration::from_millis(180);

/// 整段原始峰值低于它（约 -50 dBFS）又没识别出字：麦克风多半被静音或被隐私设置挡住。
const SILENT_PEAK: f32 = 0.003;

/// 整段原始峰值低于它（约 -66 dBFS，呼吸声都比它大）：麦克风交出的是数字静音，识别出什么都丢掉。
/// 2026-11-20 笔记本日志：英特尔智音数字麦克风被挡住时整段峰值只有 1 个最小刻度，模型猜出「ㄱ.」。
const DEAD_PEAK: f32 = 0.0005;

/// 整段原始峰值低于它（约 -34 dBFS）就按「没说话」处理，模型给的字一律不写。
/// SenseVoice 对近乎无声的片段会猜出完整单词：2026-11-29 用 0.5 秒轻碰麦克风的录音实测为
/// 「Yeah.」，同等底噪的 1.3 秒录音为「그.」；用户日志里粘密码时被追加的「Okay.」也是这类
/// 0.3～1.3 秒、峰值 -44～-40 dBFS 的片段。之前只挡 -66 dBFS 的数字静音，挡不住这些。
const SPEECH_PEAK: f32 = 0.02;

/// 录音线程大约每 20 ms 报一次整段原始峰值（见 `audio::POLL_INTERVAL`）。
const LEVEL_BLOCK: Duration = Duration::from_millis(20);

/// 20 ms 电平块里峰值不低于整段峰值这个比例的算「有声音」：真人说话是连续几百毫秒，
/// 敲一下键、碰一下麦克风只有一个脉冲（20～40 ms），后者不是听写。
const VOICED_RATIO: f32 = 0.1;

/// 「有声音」的时长至少要有这么多：低于它的整段都是按键 / 碰撞的脉冲。
const MIN_VOICED: Duration = Duration::from_millis(120);

/// 电平块少于这么久就不判「没说话」：松手过快的极短录音样本太少，不据此丢字。
const MIN_SPEECH_CHECK: Duration = Duration::from_millis(300);

/// 最多留多少块电平（10 分钟）；再长的会话早已不是普通听写，超出后不再增长。
const MAX_LEVELS: usize = 30_000;

/// 一次录音会话里，录音线程 -> Router 的东西。
pub struct Capture {
    /// 单声道 16 位 PCM 块。
    pub pcm: Receiver<Vec<i16>>,
    /// 音量电平（0..1），画话筒波形；没有就忽略。
    pub level: Option<Receiver<f32>>,
    /// 置 true 让录音线程停下；线程自行收尾并关闭发送端。
    pub stop: Arc<AtomicBool>,

    /// 录到一半出错时收到 `Err(给用户看的原因)`；线程正常结束只是断开。没有就忽略。
    pub failure: Option<Receiver<Result<(), String>>>,
}

/// 录音源工厂：开一段新录音，返回通道。注入的闭包在 Router 线程调用，不能阻塞太久。
pub type CaptureFactory = Arc<dyn Fn() -> Result<Capture, String> + Send + Sync>;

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

/// 没有面板时（测试 / UI 起不来）的空实现。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopVoiceSink;
impl VoiceSink for NoopVoiceSink {
    fn listening(&self, _text: &str, _level: f32, _hint: &str) {}
    fn recognizing(&self, _text: &str, _hint: &str) {}
    fn error(&self, _message: &str) {}
    fn hide(&self) {}
}

/// 进行中的一段语音。
struct Active {
    /// 哪个会话发起的；失焦 / 换会话时作废。
    session: SessionId,
    focus: Option<InputFocus>,
    /// 录音流；`stop` 置位后录音线程会收尾。
    capture: Capture,
    /// 最近一次中间结果（整段，不是增量）。
    partial: String,
    /// 说完后还在等最终结果的起点，用于 UI 状态切换。
    finished_at: Option<Instant>,

    started: Instant,

    /// 这段录音的原始峰值（0..1），判断是不是整段没声音。
    peak: f32,

    /// 录音线程报的每 20 ms 原始峰值，用来数真正有声音的时长（按键脉冲与说话的区别）。
    levels: Vec<f32>,

    /// 收到过电平：录音线程收到包就报，纯静音也报 0。测试里的假录音源没有电平通道。
    level_seen: bool,

    finish_sent: bool,

    /// 焦点不在本机 TSF 会话时（例如在 UU远程 远控画面内），将识别结果经剪贴板长连接直输给在线设备。
    remote_cast: bool,
}

/// 语音运行状态：识别方常驻，一段录音的进行态在其下。
pub struct VoiceRuntime {
    transcriber: Box<dyn Transcriber>,
    /// 当前装配的是不是本机离线：私密输入的判断用（云端在私密框里不发声）。
    offline: bool,

    /// 识别方类型，写日志用。
    provider: &'static str,
    capture_factory: Option<CaptureFactory>,
    sink: Box<dyn VoiceSink>,
    active: Option<Active>,
    foreground: Option<fn() -> Option<InputFocus>>,
    pending: Option<PendingCommit>,
    insert_text: Option<InsertText>,
    /// 最近一次给面板的音量（平滑用）。
    last_level: f32,
    notice_until: Option<Instant>,
    from_status: bool,
    configure_keys: ConfigureKeys,
    listening_changed: fn(bool),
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
            last_level: 0.0,
            notice_until: None,
            from_status: false,
            configure_keys: |_, _| {},
            listening_changed: |_| {},
        }
    }
}

impl Router {
    pub fn set_voice_callbacks(&mut self, keys: ConfigureKeys, listening: fn(bool)) {
        self.voice.configure_keys = keys;
        self.voice.listening_changed = listening;
    }
    pub fn set_voice_foreground(&mut self, current: fn() -> Option<InputFocus>) {
        self.voice.foreground = Some(current);
    }

    pub fn set_voice_insertion(&mut self, insert: InsertText) {
        self.voice.insert_text = Some(insert);
    }

    pub(super) fn reload_voice(&mut self, next: &super::RouterConfig) {
        let old = &self.config.voice;
        let new = &next.voice;
        if (
            old.trigger(),
            old.shortcut,
            old.hold_ms,
            self.config.translator,
        ) != (new.trigger(), new.shortcut, new.hold_ms, next.translator)
        {
            self.cancel_hotkey_voice();
            (self.voice.configure_keys)(new, next.translator);
        }
        if old_provider_changed(&self.config.voice, new) {
            self.configure_voice(new);
        }
    }
    /// 借语音面板显示一句短提示（约 2.5 秒后收起），原地翻译没取到文字等情况用。
    pub(in crate::dispatch) fn flash_notice(&mut self, message: &str) {
        self.voice.notice(message);
    }

    pub(super) fn recording(&self) -> bool {
        self.voice
            .active
            .as_ref()
            .is_some_and(|a| a.finished_at.is_none())
    }
    /// 现在有键盘焦点的会话：有前台查询（Windows）就当场问系统，否则用最近来取模式 / 聚焦的会话。
    pub(super) fn foreground_session(&self) -> Option<SessionId> {
        match self.voice.foreground {
            Some(current) => current().map(|focus| focus.session),
            None => self.mode_session.or(self.focused),
        }
    }
    pub fn cancel_hotkey_voice(&mut self) {
        if let Some(a) = &self.voice.active {
            self.handle_voice_cancel(a.session);
        }
    }
    pub(super) fn toggle_status_voice(&mut self) {
        if self.recording() {
            self.handle_hotkey_voice(false);
        } else if self.voice.active.is_none() {
            self.start_from_focus(true);
        }
    }
    fn start_from_focus(&mut self, from_status: bool) {
        if self.voice.active.is_some() {
            return;
        }
        self.voice.from_status = from_status;
        if !self.voice_available() {
            let reason = if self.voice.capture_factory.is_none() {
                tr("mic").to_owned()
            } else {
                transcriber::unavailable_reason(
                    &self.config.voice,
                    dirs::user_dir().as_deref(),
                    exe_dir().as_deref(),
                )
            };
            tracing::info!(provider = self.voice.provider, %reason, "voice unavailable");
            self.voice.notice(&reason);
            return;
        }
        let session = self.foreground_session();
        if let Some(session) = session.filter(|id| self.sessions.contains_key(id)) {
            self.handle_voice_start(session);
        } else if voice_cast_available() && has_paired_sync_peer(dirs::user_dir().as_deref()) {
            self.handle_remote_voice_start();
        } else {
            tracing::info!(?session, "voice trigger without a Mengren input session");
            self.voice.notice(tr("voice_focus"));
        }
    }

    /// 按配置重建识别方；启动时与配置热加载（换了服务 / 密钥）都走这里。
    pub fn configure_voice(&mut self, config: &VoiceConfig) {
        let user_dir = dirs::user_dir();
        let exe_dir = exe_dir();
        self.voice.cancel_active("配置已更新");
        self.voice.offline = config.is_offline();
        self.voice.provider = if config.is_offline() {
            "offline"
        } else if config.is_volcengine() {
            "volcengine"
        } else {
            "none"
        };
        self.voice.transcriber =
            transcriber::build(config, user_dir.as_deref(), exe_dir.as_deref());
    }

    /// 注入录音源工厂。Windows 的 `main` 传 WASAPI 工厂；`None` 表示没有录音（入口提示不可用）。
    pub fn set_voice_capture(&mut self, factory: Option<CaptureFactory>) {
        self.voice.capture_factory = factory;
    }

    /// 注入语音面板输出端。
    pub fn set_voice_sink(&mut self, sink: Box<dyn VoiceSink>) {
        self.voice.sink = sink;
    }

    /// 语音入口能不能用：识别方就绪 + 有录音源。DLL 下发的 `InputSettings.voice` 也据此决定。
    pub fn voice_available(&self) -> bool {
        self.voice.transcriber.available() && self.voice.capture_factory.is_some()
    }

    fn prepare_offline_hotwords(&mut self) {
        if self.voice.transcriber_is_offline() {
            let mut lex = dirs::user_dir()
                .map(|dir| qingjian_learning::load_voice_lexicon(&dir))
                .unwrap_or_default();
            for phrase in self.configured_phrases() {
                if phrase.enabled {
                    lex.extend_from_phrase_text(&phrase.text);
                }
            }
            let hotwords = lex.prompt_hotwords(40);
            self.voice.transcriber.set_hotwords(&hotwords);
        }
    }

    fn handle_remote_voice_start(&mut self) {
        if self.voice.active.is_some() || !self.voice_available() {
            return;
        }
        self.voice.pending = None;
        let factory = match &self.voice.capture_factory {
            Some(factory) => Arc::clone(factory),
            None => return,
        };
        let capture = match factory() {
            Ok(capture) => capture,
            Err(error) => {
                tracing::warn!(%error, "remote voice capture could not start");
                self.voice.notice(&error);
                return;
            }
        };
        self.end_translation();
        self.prepare_offline_hotwords();
        self.voice.transcriber.start(SAMPLE_RATE);
        self.voice.active = Some(Active {
            session: SessionId(0),
            focus: None,
            capture,
            partial: String::new(),
            finished_at: None,
            started: Instant::now(),
            peak: 0.0,
            levels: Vec::new(),
            level_seen: false,
            finish_sent: false,
            remote_cast: true,
        });
        self.voice.last_level = 0.0;
        self.voice.notice_until = None;
        (self.voice.listening_changed)(true);
        self.voice.sink.listening("", 0.0, self.voice.hint());
        self.reconcile_status();
        tracing::info!(provider = self.voice.provider, "remote voice cast started");
    }

    /// 开始一段语音：开录音、起识别方。已经在听或入口不可用时什么都不做。
    pub(in crate::dispatch) fn handle_voice_start(&mut self, session: SessionId) {
        if self.voice.active.is_some() || !self.voice_available() {
            return;
        }
        let focus = self.voice.foreground.and_then(|current| current());
        if self.voice.foreground.is_some() && focus.is_none_or(|target| target.session != session) {
            return;
        }
        self.voice.pending = None;
        let factory = match &self.voice.capture_factory {
            Some(factory) => Arc::clone(factory),
            None => return,
        };
        let private = self.sessions.get(&session).is_some_and(|info| info.private);
        // 私密输入不把声音送去云端：离线可用，豆包则直接拒绝（提示走面板）
        if private && !self.voice.transcriber_is_offline() {
            self.voice.notice(tr("private"));
            return;
        }
        let capture = match factory() {
            Ok(capture) => capture,
            Err(error) => {
                tracing::warn!(%error, "voice capture could not start");
                self.voice.notice(&error);
                return;
            }
        };
        self.ensure_focus(session);
        self.end_translation();
        self.prepare_offline_hotwords();
        self.voice.transcriber.start(SAMPLE_RATE);
        self.voice.active = Some(Active {
            session,
            focus,
            capture,
            partial: String::new(),
            finished_at: None,
            started: Instant::now(),
            peak: 0.0,
            levels: Vec::new(),
            level_seen: false,
            finish_sent: false,
            remote_cast: false,
        });
        self.voice.last_level = 0.0;
        self.voice.notice_until = None;
        (self.voice.listening_changed)(true);
        self.voice.sink.listening("", 0.0, self.voice.hint());
        self.reconcile_status();
        tracing::info!(
            ?session,
            private,
            provider = self.voice.provider,
            "voice started"
        );
    }

    /// 全局热键触发（长按 Win / 自定义键）：用当前聚焦会话开始 / 结束一段语音。
    /// 没有聚焦会话时开始无效（没有地方上屏）；结束则按正在录音的那段收尾。
    pub fn handle_hotkey_voice(&mut self, down: bool) {
        if down {
            self.start_from_focus(false);
        } else if let Some(session) = self.voice.active.as_ref().map(|a| a.session) {
            self.handle_voice_stop(session);
        }
    }

    /// 说完（按键松开）：停录音、收尾识别方，等最终结果。
    pub(in crate::dispatch) fn handle_voice_stop(&mut self, session: SessionId) {
        if self
            .voice
            .active
            .as_ref()
            .is_none_or(|a| a.session != session || a.finished_at.is_some())
        {
            return;
        }
        if let Some(active) = &mut self.voice.active {
            active.capture.stop.store(true, Ordering::Relaxed);
            active.finished_at = Some(Instant::now());
        }
        self.reconcile_status();
        let partial = self
            .voice
            .active
            .as_ref()
            .map(|a| a.partial.clone())
            .unwrap_or_default();
        self.voice.sink.recognizing(&partial, self.voice.hint());
        tracing::debug!(?session, "语音说完，等最终结果");
    }

    /// 取消：丢掉这段、撤掉中间结果、收起面板。
    pub(in crate::dispatch) fn handle_voice_cancel(&mut self, session: SessionId) {
        if self
            .voice
            .active
            .as_ref()
            .is_some_and(|a| a.session == session)
        {
            self.voice.cancel_active("取消");
            self.reconcile_status();
        }
    }

    /// 输入框刚变成密码框：正在录的、在等上屏的都作废。
    /// 听写结果是冲着原来的输入框来的；焦点换到密码框后不能再落进去（用户粘密码时曾把
    /// 一句误识别的「Okay.」跟到密码尾部）。
    pub(super) fn voice_field_became_private(&mut self, session: SessionId) {
        if self
            .voice
            .pending
            .as_ref()
            .is_some_and(|pending| pending.session == session)
        {
            self.voice.pending = None;
            tracing::info!(?session, "voice final dropped: field became private");
        }
        if self
            .voice
            .active
            .as_ref()
            .is_some_and(|active| active.session == session)
        {
            tracing::info!(?session, "voice cancelled: field became private");
            self.voice.cancel_active("输入框变成私密");
            self.reconcile_status();
        }
    }

    /// 会话关闭 / 失焦时兜底收掉语音，避免录音线程悬着。
    pub(in crate::dispatch) fn voice_abort_session(&mut self, session: SessionId) {
        if self
            .voice
            .pending
            .as_ref()
            .is_some_and(|pending| pending.session == session)
        {
            self.voice.pending = None;
        }
        if self
            .voice
            .active
            .as_ref()
            .is_some_and(|a| a.session == session)
        {
            self.voice.cancel_active("会话结束");
            self.reconcile_status();
        }
    }

    /// 有没有一段语音在进行中（`next_tick` 据此缩短节拍）。
    pub(in crate::dispatch) fn voice_active(&self) -> bool {
        self.voice.active.is_some()
            || self.voice.notice_until.is_some()
            || self.voice.pending.is_some()
    }

    /// 语音和鼠标点选分别排队，避免在切窗口时把听写写入其他编辑框。
    pub(super) fn take_async_commit(&mut self, session: SessionId) -> Option<String> {
        let clicked = self.take_clicked(session);
        if let Some(pending) = &self.voice.pending {
            if Instant::now() >= pending.expires || !self.voice.focus_matches(pending.focus) {
                self.voice.pending = None;
            } else if pending.session == session {
                let voice = self.voice.pending.take()?.text;
                tracing::info!(?session, "voice final delivered to input thread");
                return Some(clicked.unwrap_or_default() + &voice);
            }
        }
        clicked
    }

    fn deliver_voice_fallback(&mut self, now: Instant) {
        let Some(pending) = self.voice.pending.take() else {
            return;
        };
        if !self.voice.focus_matches(pending.focus) {
            tracing::info!(session = ?pending.session, "voice final dropped: focus changed");
            return;
        }
        if now >= pending.expires {
            // 走到这里多半是修饰键一直按着（兜底要等它们松开）或输入框没来取
            tracing::info!(session = ?pending.session, "voice final expired before delivery");
            self.voice.notice(tr("voice_insert_failed"));
            return;
        }
        if let (Some(insert), Some(focus)) = (self.voice.insert_text, pending.focus)
            && now >= pending.fallback_at
        {
            match insert(focus, &pending.text) {
                VoiceInsertResult::Sent => {
                    tracing::info!(session=?pending.session, "voice final sent as Unicode input");
                    return;
                }
                VoiceInsertResult::Failed => {
                    self.voice.notice(tr("voice_insert_failed"));
                    return;
                }
                VoiceInsertResult::Busy => {}
            }
        }
        self.voice.pending = Some(pending);
    }

    /// tick 里驱动一次语音（rescore 的 tick 调它）。
    pub(in crate::dispatch) fn voice_advance(&mut self) {
        self.advance_voice();
    }

    /// tick 节拍里驱动：喂录音、取事件、给面板、上屏。返回是否这一拍动了语音状态
    /// （用来缩短下个 tick 间隔——识别结果是异步来的，要尽快取）。
    pub(in crate::dispatch) fn advance_voice(&mut self) -> bool {
        if self.voice.notice_until.is_some_and(|d| Instant::now() >= d) {
            self.voice.notice_until = None;
            self.voice.sink.hide();
        }
        self.deliver_voice_fallback(Instant::now());
        if self
            .voice
            .active
            .as_ref()
            .is_some_and(|active| !self.voice.focus_matches(active.focus))
        {
            self.voice.cancel_active("焦点改变");
            self.reconcile_status();
            return true;
        }
        let hint = self.voice.hint();
        let Some(active) = self.voice.active.as_mut() else {
            return false;
        };
        // 录音线程中途出错（麦克风被拔、被独占）：这段到此为止，面板说明原因
        if let Some(message) = capture_failure(active) {
            tracing::warn!(%message, "voice capture ended unexpectedly");
            self.voice.cancel_active("录音中断");
            self.voice.notice(&message);
            self.reconcile_status();
            return true;
        }
        // 先看音量（可能没有通道）
        let mut level = self.voice.last_level;
        if let Some(receiver) = &active.capture.level {
            while let Ok(value) = receiver.try_recv() {
                level = value.clamp(0.0, 1.0);
                if active.levels.len() < MAX_LEVELS {
                    active.levels.push(level);
                }
                active.peak = active.peak.max(level);
                active.level_seen = true;
            }
        }
        self.voice.last_level = level * 0.8 + self.voice.last_level * 0.2;

        // 收尾信号发给录音线程后，它仍可能交出最后一包。先喂完再结束识别。
        if !active.finish_sent {
            let disconnected = loop {
                match active.capture.pcm.try_recv() {
                    Ok(chunk) => self.voice.transcriber.feed(&chunk),
                    Err(TryRecvError::Disconnected) => break true,
                    Err(TryRecvError::Empty) => break false,
                }
            };
            if active
                .finished_at
                .is_some_and(|at| disconnected || at.elapsed() >= CAPTURE_DRAIN_TIMEOUT)
            {
                active.finish_sent = true;
                self.voice.transcriber.finish();
            }
        }

        // 取事件（一次 tick 取完）
        let mut events = Vec::new();
        while let Some(event) = self.voice.transcriber.poll() {
            events.push(event);
        }
        if events.is_empty() {
            if active.finished_at.is_none() {
                self.voice
                    .sink
                    .listening(&active.partial, self.voice.last_level, hint);
            }
            return false;
        }

        let session = active.session;
        let focus = active.focus;
        let remote_cast = active.remote_cast;
        let peak = active.peak;
        // 整段几乎是数字静音（隐私设置挡住、静音键、输入音量为 0）：模型给出的任何文字都是瞎猜
        let dead_silence = active.level_seen && peak < DEAD_PEAK;
        // 有波形通道时再看「真的说过话没有」：峰值太低或只有一两个 20 ms 脉冲（按键、碰麦）
        // 都算没说话，模型对这类片段会猜出「Okay.」「Yeah.」或假名这类完整的词。
        // 峰值检查对任何长度都做：0.26 秒、峰值 −63 dBFS 的一段曾猜出「う。」写进 ChatGPT；
        // 「有声音」的时长检查只在电平块够多时才做，免得松手过快的极短录音被误丢。
        let (peak, voiced) = speech_level(&active.levels);
        let observed = LEVEL_BLOCK * u32::try_from(active.levels.len()).unwrap_or(u32::MAX);
        let checked = active.level_seen && observed >= MIN_SPEECH_CHECK;
        let no_speech =
            (active.level_seen && peak < SPEECH_PEAK) || (checked && voiced < MIN_VOICED);
        let peak = if active.level_seen { peak } else { active.peak };
        let spoken = active
            .finished_at
            .unwrap_or_else(Instant::now)
            .duration_since(active.started);
        let mut done = false;
        for event in events {
            match event {
                TranscriptEvent::Partial(text) => {
                    let preview = self.engine.preview_voice(&text);
                    if let Some(active) = self.voice.active.as_mut() {
                        active.partial = preview;
                    }
                }
                TranscriptEvent::Final(text) => {
                    let text = text.trim().to_owned();
                    tracing::info!(
                        provider = self.voice.provider,
                        chars = text.chars().count(),
                        peak = format!("{peak:.4}"),
                        voiced_ms = voiced.as_millis() as u64,
                        seconds = format!("{:.2}", spoken.as_secs_f32()),
                        "voice final"
                    );
                    if dead_silence || no_speech || !meaningful(&text) {
                        if !text.is_empty() {
                            tracing::info!(
                                chars = text.chars().count(),
                                dead_silence,
                                no_speech,
                                peak = format!("{peak:.4}"),
                                voiced_ms = voiced.as_millis() as u64,
                                "voice final discarded as noise"
                            );
                        }
                        self.voice.notice(tr(if peak < SILENT_PEAK {
                            "mic_silent"
                        } else {
                            "voice_empty"
                        }));
                    } else {
                        let commit = self.engine.commit_voice(&text);
                        if remote_cast {
                            let ok = send_voice_cast(&commit);
                            tracing::info!(
                                chars = commit.chars().count(),
                                ok,
                                "remote voice cast dispatched"
                            );
                            if !ok {
                                self.voice.notice(tr("voice_insert_failed"));
                            }
                        } else if self.voice.focus_matches(focus) {
                            tracing::debug!(
                                ?session,
                                chars = commit.chars().count(),
                                "voice final ready"
                            );
                            let now = Instant::now();
                            self.voice.pending = Some(PendingCommit {
                                session,
                                focus,
                                fallback_at: now + VOICE_FALLBACK_DELAY,
                                expires: now + Duration::from_secs(5),
                                text: commit,
                            });
                        }
                    }
                    done = true;
                }
                TranscriptEvent::Error(message) => {
                    tracing::warn!(provider = self.voice.provider, %message, "voice recognition error");
                    self.voice.notice(&message);
                    done = true;
                }
            }
        }
        if done {
            if let Some(active) = self.voice.active.take() {
                active.capture.stop.store(true, Ordering::Relaxed);
            }
            if self.voice.notice_until.is_none() {
                self.voice.sink.hide();
            }
            (self.voice.listening_changed)(false);
            self.reconcile_status();
        } else if let Some(active) = self.voice.active.as_ref() {
            // 中间结果更新面板
            if active.finished_at.is_some() {
                self.voice.sink.recognizing(&active.partial, hint);
            } else {
                self.voice
                    .sink
                    .listening(&active.partial, self.voice.last_level, hint);
            }
        }
        true
    }
}

/// 这一段的原始峰值，以及「有声音」的时长：20 ms 电平块里峰值不低于整段峰值
/// [`VOICED_RATIO`] 的算有声音。敲一下键只有一个脉冲，连续说话有几百毫秒。
fn speech_level(levels: &[f32]) -> (f32, Duration) {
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
fn meaningful(text: &str) -> bool {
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

fn exe_dir() -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
}

fn has_paired_sync_peer(user_dir: Option<&Path>) -> bool {
    let Some(dir) = user_dir else {
        return false;
    };
    let path = dir.join("clipboard-sync").join("peers.json");
    std::fs::read_to_string(path).is_ok_and(|raw| raw.contains("\"device_id\""))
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
fn voice_cast_available() -> bool {
    find_clipboard_listener_window().is_some()
}

#[cfg(not(windows))]
fn voice_cast_available() -> bool {
    false
}

#[cfg(windows)]
fn send_voice_cast(text: &str) -> bool {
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
fn send_voice_cast(_text: &str) -> bool {
    false
}

/// 录音线程报的中途错误；还没松手线程就退了却没留原因（不该发生）时同样按中断处理。
fn capture_failure(active: &Active) -> Option<String> {
    match active.capture.failure.as_ref()?.try_recv() {
        Ok(Err(message)) => Some(message),
        // 线程退出就会关掉这个通道；松手前就断开说明线程意外结束
        Err(TryRecvError::Disconnected) if active.finished_at.is_none() => {
            Some(tr("mic_lost").to_owned())
        }
        _ => None,
    }
}

fn old_provider_changed(old: &VoiceConfig, new: &VoiceConfig) -> bool {
    old.provider != new.provider
        || old.offline_model != new.offline_model
        || old.model_root != new.model_root
        || old.resource_id != new.resource_id
        || old.api_key != new.api_key
        || old.api_key_env != new.api_key_env
}
impl VoiceRuntime {
    fn focus_matches(&self, focus: Option<InputFocus>) -> bool {
        self.foreground
            .is_none_or(|current| focus.is_some() && current() == focus)
    }

    fn hint(&self) -> &'static str {
        tr(if self.from_status { "click" } else { "hold" })
    }
    fn notice(&mut self, message: &str) {
        self.sink.error(message);
        self.notice_until = Some(Instant::now() + std::time::Duration::from_millis(2500));
    }

    /// 当前是否离线识别：私密输入的判断用。
    fn transcriber_is_offline(&self) -> bool {
        // 装配时按配置记一份比探测 transcriber 类型可靠；这里用 capture 之外的标记。
        self.offline
    }

    /// 收掉进行中的一段：停录音、取消识别、清状态、收面板。
    fn cancel_active(&mut self, _reason: &str) {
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

#[cfg(test)]
mod tests;
