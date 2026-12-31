use std::sync::Arc;
use std::sync::mpsc::{self, Sender, SyncSender, TrySendError};
use std::thread;
use std::time::Instant;

use base64::Engine as _;
use qingjian_platform::protocol::{
    MAX_REMOTE_VOICE_HOTWORDS, MAX_REMOTE_VOICE_WAV_B64, RemoteVoiceStatusInfo, ServerMessage,
};
use qingjian_platform::windows_text::tr;
use qingjian_voice_offline::{OfflineConfig, OfflineError};

use super::super::Router;
use super::{exe_dir, transcriber};

const QUEUE_CAPACITY: usize = 2;
const BUSY_ERROR: &str = "电脑端语音识别正忙，请稍后重试";

pub(crate) type RemoteVoiceDecoder =
    Arc<dyn Fn(&OfflineConfig, u32, &[i16], &[String]) -> Result<String, String> + Send + Sync>;

pub(crate) struct RemoteVoiceSubmit {
    pub(crate) config: OfflineConfig,
    pub(crate) wav_base64: String,
    pub(crate) hotwords: Vec<String>,
    pub(crate) encoding: Option<String>,
    pub(crate) sample_rate: Option<u32>,
    pub(crate) trace_id: Option<String>,
}

struct RemoteVoiceTask {
    config: OfflineConfig,
    wav_base64: String,
    hotwords: Vec<String>,
    encoding: Option<String>,
    sample_rate: Option<u32>,
    trace_id: Option<String>,
    enqueued_at: Instant,
    reply: Sender<Option<ServerMessage>>,
}

#[derive(Default)]
pub(crate) struct RemoteVoiceWorker {
    tx: Option<SyncSender<RemoteVoiceTask>>,
    decoder: Option<RemoteVoiceDecoder>,
}

impl RemoteVoiceWorker {
    #[cfg(test)]
    pub(crate) fn set_decoder(&mut self, decoder: RemoteVoiceDecoder) {
        self.tx = None;
        self.decoder = Some(decoder);
    }

    pub(crate) fn has_custom_decoder(&self) -> bool {
        self.decoder.is_some()
    }

    pub(crate) fn try_submit(
        &mut self,
        request: RemoteVoiceSubmit,
        reply: Sender<Option<ServerMessage>>,
    ) {
        let tx = match self.ensure_worker() {
            Ok(tx) => tx,
            Err(error) => {
                let _ = reply.send(Some(error_result(error)));
                return;
            }
        };
        let task = RemoteVoiceTask {
            config: request.config,
            wav_base64: request.wav_base64,
            hotwords: request.hotwords,
            encoding: request.encoding,
            sample_rate: request.sample_rate,
            trace_id: request.trace_id,
            enqueued_at: Instant::now(),
            reply,
        };
        match tx.try_send(task) {
            Ok(()) => {}
            Err(TrySendError::Full(task)) => {
                let _ = task.reply.send(Some(error_result(BUSY_ERROR.to_owned())));
            }
            Err(TrySendError::Disconnected(task)) => {
                self.tx = None;
                let _ = task
                    .reply
                    .send(Some(error_result("电脑端语音识别线程已停止".to_owned())));
            }
        }
    }

    fn ensure_worker(&mut self) -> Result<&SyncSender<RemoteVoiceTask>, String> {
        if self.tx.is_none() {
            let (tx, rx) = mpsc::sync_channel::<RemoteVoiceTask>(QUEUE_CAPACITY);
            let decoder = self.decoder.clone();
            thread::Builder::new()
                .name("mengren-remote-voice".to_owned())
                .spawn(move || {
                    while let Ok(task) = rx.recv() {
                        let (reply, response) = execute_task(task, decoder.as_ref());
                        let _ = reply.send(Some(response));
                    }
                })
                .map_err(|error| format!("无法启动电脑端语音识别线程：{error}"))?;
            self.tx = Some(tx);
        }
        self.tx
            .as_ref()
            .ok_or_else(|| "电脑端语音识别线程未初始化".to_owned())
    }
}

fn execute_task(
    task: RemoteVoiceTask,
    decoder: Option<&RemoteVoiceDecoder>,
) -> (Sender<Option<ServerMessage>>, ServerMessage) {
    let queue_ms = Some(elapsed_ms(task.enqueued_at));
    let model_loaded_before = Some(qingjian_voice_offline::model_loaded());

    let decode_started = Instant::now();
    let decoded = decode_audio(task.encoding.as_deref(), &task.wav_base64);
    let decode_ms = Some(elapsed_ms(decode_started));

    let (ok, text, error, infer_ms, resolved_rate) = match decoded {
        Ok((sample_rate, pcm)) => {
            let infer_started = Instant::now();
            let outcome = match decoder {
                Some(custom) => custom(&task.config, sample_rate, &pcm, &task.hotwords),
                None => qingjian_voice_offline::transcribe_with_hotwords(
                    &task.config,
                    sample_rate,
                    &pcm,
                    &task.hotwords,
                )
                .map_err(|error| error.describe()),
            };
            let infer_ms = Some(elapsed_ms(infer_started));
            match outcome {
                Ok(text) => (true, text, None, infer_ms, Some(sample_rate)),
                Err(error) => (
                    false,
                    String::new(),
                    Some(error),
                    infer_ms,
                    Some(sample_rate),
                ),
            }
        }
        Err(error) => (false, String::new(), Some(error), None, task.sample_rate),
    };

    let chars = text.chars().count();
    tracing::info!(
        trace_id = task.trace_id.as_deref().unwrap_or(""),
        encoding = task.encoding.as_deref().unwrap_or("wav"),
        sample_rate = resolved_rate.or(task.sample_rate).unwrap_or(0),
        ok,
        chars,
        queue_ms,
        decode_ms,
        infer_ms,
        model_loaded_before,
        "remote voice transcribe completed"
    );

    let response = ServerMessage::RemoteVoiceResult {
        ok,
        text,
        error,
        queue_ms,
        decode_ms,
        infer_ms,
        model_loaded_before,
    };
    (task.reply, response)
}

fn decode_audio(encoding: Option<&str>, wav_base64: &str) -> Result<(u32, Vec<i16>), String> {
    let raw_bytes = base64::engine::general_purpose::STANDARD
        .decode(wav_base64.trim())
        .map_err(|_| "音频 Base64 解码失败".to_owned())?;
    qingjian_voice::decode_audio_pcm16(encoding, &raw_bytes).map_err(|error| error.describe())
}

fn elapsed_ms(started: Instant) -> u32 {
    started.elapsed().as_millis().min(u32::MAX as u128) as u32
}

fn error_result(error: String) -> ServerMessage {
    ServerMessage::RemoteVoiceResult {
        ok: false,
        text: String::new(),
        error: Some(error),
        queue_ms: None,
        decode_ms: None,
        infer_ms: None,
        model_loaded_before: None,
    }
}

fn remote_offline_problem(error: &OfflineError) -> String {
    match error {
        OfflineError::ModelMissing => tr("voice_model").to_owned(),
        OfflineError::Library(_) => tr("voice_engine").to_owned(),
        other => other.describe(),
    }
}

impl Router {
    #[cfg(test)]
    pub(in crate::dispatch) fn set_remote_voice_decoder(&mut self, decoder: RemoteVoiceDecoder) {
        self.remote_voice.set_decoder(decoder);
    }

    pub(in crate::dispatch) fn remote_voice_status(&self) -> ServerMessage {
        let user_dir = self.user_dir_or_global();
        let offline = transcriber::offline_config_for_remote(
            &self.config.voice,
            user_dir.as_deref(),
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
            let _ = reply.send(Some(error_result(
                "录音超过电脑端处理上限，请缩短说话时长".to_owned(),
            )));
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
        let user_dir = self.user_dir_or_global();
        let offline = transcriber::offline_config_for_remote(
            &self.config.voice,
            user_dir.as_deref(),
            exe_dir().as_deref(),
        );
        if !self.remote_voice.has_custom_decoder()
            && let Some(problem) = offline.problem()
        {
            let _ = reply.send(Some(error_result(remote_offline_problem(&problem))));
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
}
