use std::sync::Arc;
use std::sync::mpsc::{self, Sender, SyncSender, TrySendError};
use std::thread;
use std::time::Instant;

use base64::Engine as _;
use qingjian_platform::protocol::ServerMessage;
use qingjian_voice_offline::OfflineConfig;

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
