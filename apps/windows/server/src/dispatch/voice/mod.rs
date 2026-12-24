//! 语音识别会话（Windows Server）：持有识别方、录音流与进行态，挂在下发消息 / tick 节拍上。
//!
//! 分工与安卓一致（docs/design/voice-and-swipe.md）：录音线程把单声道 16 位 PCM 放进通道，
//! 这里在 Router 线程上 `feed` 给识别方、定时 `poll` 事件；中间结果在自绘语音面板上显示，
//! 最终结果经 `Engine::commit_voice` 处理，再由发起会话取回。
//!
//! 录音源用 [`CaptureFactory`] 注入，保持本模块平台无关：Windows 的 `main` 注入 WASAPI 工厂，
//! 测试注入假工厂。识别方由 [`transcriber::build`] 按 `[voice]` 配置装配。

mod cast;
mod remote;
mod runtime;
mod speech;
mod transcriber;

#[cfg(test)]
pub(crate) use remote::RemoteVoiceDecoder;
pub(crate) use remote::{RemoteVoiceSubmit, RemoteVoiceWorker};
use runtime::{Active, CaptureStartup, PendingCommit, old_provider_changed};
pub use runtime::{Capture, CaptureFactory, CaptureStatus, VoiceRuntime, VoiceSink};

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Sender, TryRecvError};
use std::time::{Duration, Instant};

use qingjian_core::TranscriptEvent;
use qingjian_platform::protocol::{
    MAX_REMOTE_VOICE_HOTWORDS, MAX_REMOTE_VOICE_WAV_B64, RemoteVoiceStatusInfo, ServerMessage,
    SessionId,
};
use qingjian_platform::{VoiceConfig, dirs, foreground::InputFocus};
use qingjian_voice_offline::OfflineError;
#[cfg(test)]
use speech::meaningful;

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

/// 一段录音的采样率；豆包与 SenseVoice 都按 16 kHz 单声道。
pub const SAMPLE_RATE: u32 = 16_000;

const CAPTURE_START_TIMEOUT: Duration = Duration::from_millis(1500);

const CAPTURE_DRAIN_TIMEOUT: Duration = Duration::from_millis(35);

const VOICE_FALLBACK_DELAY: Duration = Duration::from_millis(420);

/// 整段原始峰值低于它（约 -50 dBFS）又没识别出字：麦克风多半被静音或被隐私设置挡住。
const SILENT_PEAK: f32 = 0.003;

/// -66 dBFS 以下为硬件静音底噪，直接丢弃
const DEAD_PEAK: f32 = 0.0005;

/// 整段原始峰值低于它（约 -34 dBFS）就按「没说话」处理，模型给的字一律不写。
const SPEECH_PEAK: f32 = 0.02;

/// 「有声音」的时长至少要有这么多：低于它的整段都是按键 / 碰撞的脉冲。
const MIN_VOICED: Duration = Duration::from_millis(120);

/// 电平块少于这么久就不判「没说话」：松手过快的极短录音样本太少，不据此丢字。
const MIN_SPEECH_CHECK: Duration = Duration::from_millis(300);

/// 最多留多少块电平（10 分钟）；再长的会话早已不是普通听写，超出后不再增长。
const MAX_LEVELS: usize = 30_000;

/// 没有面板时（测试 / UI 起不来）的空实现。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopVoiceSink;
impl VoiceSink for NoopVoiceSink {
    fn listening(&self, _text: &str, _level: f32, _hint: &str) {}
    fn recognizing(&self, _text: &str, _hint: &str) {}
    fn error(&self, _message: &str) {}
    fn hide(&self) {}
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
        if old_provider_changed(&self.config.voice, &self.config.proxy, new, &next.proxy) {
            self.configure_voice_with_proxy(new, &next.proxy);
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
        let matched_session = session.filter(|id| self.sessions.contains_key(id));
        let can_cast = self.remote_voice_cast_ready();
        if can_cast && self.foreground_is_remote_client(matched_session) {
            tracing::info!(
                ?matched_session,
                "remote desktop client in foreground, routing voice to remote cast"
            );
            self.handle_remote_voice_start();
        } else if let Some(session) = matched_session {
            self.handle_voice_start(session);
        } else if can_cast {
            self.handle_remote_voice_start();
        } else {
            tracing::info!(?session, "voice trigger without a Mengren input session");
            self.voice.notice(tr("voice_focus"));
        }
    }

    fn remote_voice_cast_ready(&self) -> bool {
        if self.voice.cast_sender.is_some() {
            return true;
        }
        cast::voice_cast_available()
            && cast::has_paired_sync_peer(dirs::local_data_dir().as_deref())
    }

    fn foreground_is_remote_client(&self, matched_session: Option<SessionId>) -> bool {
        if cast::foreground_remote_desktop() {
            return true;
        }
        matched_session
            .and_then(|id| self.sessions.get(&id))
            .and_then(|info| info.app.as_deref())
            .is_some_and(cast::is_remote_desktop_process)
    }

    pub fn configure_voice(&mut self, config: &VoiceConfig) {
        let proxy = self.config.proxy.clone();
        self.configure_voice_with_proxy(config, &proxy);
    }

    fn configure_voice_with_proxy(&mut self, config: &VoiceConfig, proxy: &str) {
        let user_dir = dirs::user_dir();
        let exe_dir = exe_dir();
        self.voice.cancel_active("配置已更新");
        self.voice.offline = config.is_offline();
        self.voice.provider = if config.is_offline() {
            "offline"
        } else if config.is_volcengine() {
            "volcengine"
        } else if config.is_google() {
            "google"
        } else {
            "none"
        };
        self.voice.transcriber =
            transcriber::build(config, proxy, user_dir.as_deref(), exe_dir.as_deref());
    }

    #[cfg(test)]
    pub(in crate::dispatch) fn set_remote_voice_decoder(&mut self, decoder: RemoteVoiceDecoder) {
        self.remote_voice.set_decoder(decoder);
    }

    pub(in crate::dispatch) fn remote_voice_status(&self) -> ServerMessage {
        let offline = transcriber::offline_config_for_remote(
            &self.config.voice,
            dirs::user_dir().as_deref(),
            exe_dir().as_deref(),
        );
        let problem = offline.problem();
        let ready = problem.is_none();
        let loaded = ready && qingjian_voice_offline::model_loaded();
        let model = if offline.model.installed() {
            offline.model.kind().id().to_owned()
        } else {
            String::new()
        };
        let reason = problem.as_ref().map(remote_offline_problem);
        ServerMessage::RemoteVoiceStatusResult(RemoteVoiceStatusInfo {
            ready,
            loaded,
            model,
            reason,
        })
    }

    pub(in crate::dispatch) fn submit_remote_voice_transcribe(
        &mut self,
        wav_base64: String,
        hotwords: Vec<String>,
        encoding: Option<String>,
        sample_rate: Option<u32>,
        trace_id: Option<String>,
        reply: Sender<Option<ServerMessage>>,
    ) {
        if wav_base64.len() > MAX_REMOTE_VOICE_WAV_B64 {
            let _ = reply.send(Some(ServerMessage::RemoteVoiceResult {
                ok: false,
                text: String::new(),
                error: Some("录音超过电脑端处理上限，请缩短说话时长".to_owned()),
                queue_ms: None,
                decode_ms: None,
                infer_ms: None,
                model_loaded_before: None,
            }));
            return;
        }
        let mut cleaned: Vec<String> = hotwords
            .into_iter()
            .map(|word| word.trim().to_owned())
            .filter(|word| !word.is_empty())
            .take(MAX_REMOTE_VOICE_HOTWORDS)
            .collect();
        if cleaned.is_empty() {
            cleaned = self
                .engine
                .voice_hotwords(qingjian_core::Engine::DEFAULT_VOICE_HOTWORDS)
                .into_iter()
                .take(MAX_REMOTE_VOICE_HOTWORDS)
                .collect();
        }
        let offline = transcriber::offline_config_for_remote(
            &self.config.voice,
            dirs::user_dir().as_deref(),
            exe_dir().as_deref(),
        );
        if !self.remote_voice.has_custom_decoder()
            && let Some(problem) = offline.problem()
        {
            let _ = reply.send(Some(ServerMessage::RemoteVoiceResult {
                ok: false,
                text: String::new(),
                error: Some(remote_offline_problem(&problem)),
                queue_ms: None,
                decode_ms: None,
                infer_ms: None,
                model_loaded_before: None,
            }));
            return;
        }
        self.remote_voice.try_submit(
            RemoteVoiceSubmit {
                config: offline,
                wav_base64,
                hotwords: cleaned,
                encoding,
                sample_rate,
                trace_id,
            },
            reply,
        );
    }

    /// 注入录音源工厂。Windows 的 `main` 传 WASAPI 工厂；`None` 表示没有录音（入口提示不可用）。
    pub fn set_voice_capture(&mut self, factory: Option<CaptureFactory>) {
        self.voice.capture_factory = factory;
    }

    /// 注入语音面板输出端。
    pub fn set_voice_sink(&mut self, sink: Box<dyn VoiceSink>) {
        self.voice.sink = sink;
    }

    #[cfg(test)]
    pub(in crate::dispatch) fn set_voice_transcriber(
        &mut self,
        transcriber: Box<dyn qingjian_core::Transcriber>,
    ) {
        self.voice.transcriber = transcriber;
    }

    /// 语音入口能不能用：识别方就绪 + 有录音源。DLL 下发的 `InputSettings.voice` 也据此决定。
    pub fn voice_available(&self) -> bool {
        self.voice.transcriber.available() && self.voice.capture_factory.is_some()
    }

    fn prepare_voice_hotwords(&mut self, private: bool) {
        if private {
            self.voice.transcriber.set_hotwords(&[]);
            return;
        }
        let hotwords = self
            .engine
            .voice_hotwords(qingjian_core::Engine::DEFAULT_VOICE_HOTWORDS);
        self.voice.transcriber.set_hotwords(&hotwords);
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
        self.prepare_voice_hotwords(false);
        self.voice.transcriber.start(SAMPLE_RATE);
        let started = Instant::now();
        let startup = if capture.status.is_some() {
            CaptureStartup::Starting {
                deadline: started + CAPTURE_START_TIMEOUT,
            }
        } else {
            CaptureStartup::Ready
        };
        self.voice.active = Some(Active {
            session: SessionId(0),
            focus: None,
            capture,
            startup,
            partial: String::new(),
            finished_at: None,
            started,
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
        self.prepare_voice_hotwords(private);
        self.voice.transcriber.start(SAMPLE_RATE);
        let started = Instant::now();
        let startup = if capture.status.is_some() {
            CaptureStartup::Starting {
                deadline: started + CAPTURE_START_TIMEOUT,
            }
        } else {
            CaptureStartup::Ready
        };
        self.voice.active = Some(Active {
            session,
            focus,
            capture,
            startup,
            partial: String::new(),
            finished_at: None,
            started,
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
            .is_some_and(|active| !active.remote_cast && active.session == session)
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
            .is_some_and(|a| !a.remote_cast && a.session == session)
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
            .is_some_and(|active| !active.remote_cast && !self.voice.focus_matches(active.focus))
        {
            self.voice.cancel_active("焦点改变");
            self.reconcile_status();
            return true;
        }
        let hint = self.voice.hint();
        let Some(active) = self.voice.active.as_mut() else {
            return false;
        };
        if let Some(message) = speech::poll_capture_status(active, Instant::now()) {
            tracing::warn!(%message, "voice capture ended unexpectedly");
            self.voice.cancel_active("录音中断");
            self.voice.notice(&message);
            self.reconcile_status();
            return true;
        }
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
        let dead_silence = active.level_seen && peak < DEAD_PEAK;
        let (peak, voiced) = speech::speech_level(&active.levels);
        let observed = speech::LEVEL_BLOCK * u32::try_from(active.levels.len()).unwrap_or(u32::MAX);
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
                    if dead_silence || no_speech || !speech::meaningful(&text) {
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
                    } else if remote_cast {
                        let commit = self.engine.preview_voice(&text);
                        if speech::meaningful(&commit) {
                            let ok = match &self.voice.cast_sender {
                                Some(sender) => sender(&commit),
                                None => cast::send_voice_cast(&commit),
                            };
                            tracing::info!(
                                chars = commit.chars().count(),
                                ok,
                                "remote voice cast dispatched"
                            );
                            if !ok {
                                self.voice.notice(tr("voice_insert_failed"));
                            }
                        } else {
                            self.voice.notice(tr("voice_empty"));
                        }
                    } else {
                        let commit = self.engine.commit_voice(&text);
                        if !speech::meaningful(&commit) {
                            self.voice.notice(tr("voice_empty"));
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

fn remote_offline_problem(error: &OfflineError) -> String {
    match error {
        OfflineError::ModelMissing => tr("voice_model").to_owned(),
        OfflineError::Library(_) => tr("voice_engine").to_owned(),
        other => other.describe(),
    }
}

fn exe_dir() -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
}

#[cfg(test)]
mod tests;
