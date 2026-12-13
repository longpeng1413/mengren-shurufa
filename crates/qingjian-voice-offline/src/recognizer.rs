//! 加载好的 SenseVoice 识别器：一次把一整段录音转成文字（非流式）。

use std::ffi::{CStr, CString, c_void};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::Mutex;

use crate::OfflineError;
use crate::library::SherpaApi;
use crate::library::config::PaddedConfig;

pub struct Recognizer {
    api: &'static SherpaApi,

    raw: NonNull<c_void>,

    /// 同一个识别器不并发解码。
    lock: Mutex<()>,
}

// SAFETY: sherpa-onnx 的识别器对象不绑定线程；并发解码由 `lock` 串行化
unsafe impl Send for Recognizer {}
// SAFETY: 同上，所有经 `&self` 的调用都先拿 `lock`
unsafe impl Sync for Recognizer {}

/// 传给 [`Recognizer::from_model`] 的模型文件规格。
pub enum RecognizerModel<'a> {
    SenseVoice {
        model: &'a Path,
        tokens: &'a Path,
    },
    Qwen3Asr {
        conv_frontend: &'a Path,
        encoder: &'a Path,
        decoder: &'a Path,
        tokenizer: &'a Path,
    },
    FireRedAsr2Ctc {
        model: &'a Path,
        tokens: &'a Path,
    },
}

impl Recognizer {
    /// 按指定离线模型规格建识别器。
    pub fn from_model(
        api: &'static SherpaApi,
        spec: RecognizerModel<'_>,
        threads: i32,
    ) -> Result<Self, OfflineError> {
        let mut padded = PaddedConfig::zeroed();
        let config = &mut padded.config;
        config.feat.sample_rate = SAMPLE_RATE as i32;
        config.model.num_threads = threads.max(1);
        config.model.provider = c"cpu".as_ptr();
        config.decoding_method = c"greedy_search".as_ptr();

        // 保持 CString 活着直到 create_recognizer 返回
        let mut _keep = Vec::<std::ffi::CString>::new();
        match spec {
            RecognizerModel::SenseVoice { model, tokens } => {
                let model = path_string(model)?;
                let tokens = path_string(tokens)?;
                config.feat.feature_dim = 80;
                config.model.sense_voice.model = model.as_ptr();
                config.model.sense_voice.language = c"zh".as_ptr();
                config.model.sense_voice.use_itn = 1;
                config.model.tokens = tokens.as_ptr();
                _keep.push(model);
                _keep.push(tokens);
            }
            RecognizerModel::Qwen3Asr {
                conv_frontend,
                encoder,
                decoder,
                tokenizer,
            } => {
                let conv_frontend = path_string(conv_frontend)?;
                let encoder = path_string(encoder)?;
                let decoder = path_string(decoder)?;
                let tokenizer = path_string(tokenizer)?;
                // Qwen3-ASR 内部使用 128 维特征，留 0 让 sherpa-onnx 自行决定
                config.model.qwen3_asr.conv_frontend = conv_frontend.as_ptr();
                config.model.qwen3_asr.encoder = encoder.as_ptr();
                config.model.qwen3_asr.decoder = decoder.as_ptr();
                config.model.qwen3_asr.tokenizer = tokenizer.as_ptr();
                config.model.qwen3_asr.max_total_len = 512;
                config.model.qwen3_asr.max_new_tokens = 160;
                config.model.qwen3_asr.temperature = 1e-6;
                config.model.qwen3_asr.top_p = 0.8;
                config.model.qwen3_asr.seed = 42;
                _keep.push(conv_frontend);
                _keep.push(encoder);
                _keep.push(decoder);
                _keep.push(tokenizer);
            }
            RecognizerModel::FireRedAsr2Ctc { model, tokens } => {
                let model = path_string(model)?;
                let tokens = path_string(tokens)?;
                config.feat.feature_dim = 80;
                config.model.fire_red_asr_ctc.model = model.as_ptr();
                config.model.tokens = tokens.as_ptr();
                _keep.push(model);
                _keep.push(tokens);
            }
        }
        // SAFETY: 配置里的字符串在调用期间活着（库会自己拷一份）；返回空指针表示失败
        let raw = unsafe { (api.create_recognizer)(&padded.config) };
        NonNull::new(raw)
            .map(|raw| Self {
                api,
                raw,
                lock: Mutex::new(()),
            })
            .ok_or(OfflineError::CreateFailed)
    }

    /// 识别一段（-1..1 的浮点采样）。
    pub fn decode(&self, sample_rate: u32, samples: &[f32]) -> Result<String, OfflineError> {
        self.decode_with_hotwords(sample_rate, samples, None)
    }

    /// 识别一段并可选注入逗号分隔的热词（仅支持原生热词的模型如 Qwen3-ASR 生效）。
    pub fn decode_with_hotwords(
        &self,
        sample_rate: u32,
        samples: &[f32],
        hotwords_csv: Option<&std::ffi::CStr>,
    ) -> Result<String, OfflineError> {
        if samples.is_empty() {
            return Ok(String::new());
        }
        let length = i32::try_from(samples.len())
            .map_err(|_| OfflineError::Decode("audio too long".to_owned()))?;
        let _guard = self
            .lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        // SAFETY: 流由这个识别器建、在本函数里销毁；采样切片在调用期间有效
        unsafe {
            let stream = (self.api.create_stream)(self.raw.as_ptr());
            if stream.is_null() {
                return Err(OfflineError::Decode("cannot create stream".to_owned()));
            }
            (self.api.accept_waveform)(stream, sample_rate as i32, samples.as_ptr(), length);
            if let Some(csv) = hotwords_csv
                && !csv.to_bytes().is_empty()
            {
                (self.api.set_stream_option)(stream, c"hotwords".as_ptr(), csv.as_ptr());
            }
            (self.api.decode)(self.raw.as_ptr(), stream);
            let json = (self.api.result_json)(stream);
            let text = if json.is_null() {
                Err(OfflineError::Decode("no result".to_owned()))
            } else {
                let text = text_of(CStr::from_ptr(json).to_bytes());
                (self.api.destroy_result_json)(json);
                text
            };
            (self.api.destroy_stream)(stream);
            text
        }
    }
}

impl Drop for Recognizer {
    fn drop(&mut self) {
        // SAFETY: raw 由 create_recognizer 返回，只在这里销毁一次
        unsafe { (self.api.destroy_recognizer)(self.raw.as_ptr()) }
    }
}

/// 结果 JSON 里的 `text`（SenseVoice 的语种、情绪标签已由库去掉）。
fn text_of(json: &[u8]) -> Result<String, OfflineError> {
    let value: serde_json::Value =
        serde_json::from_slice(json).map_err(|error| OfflineError::Decode(error.to_string()))?;
    Ok(value
        .get("text")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned())
}

fn path_string(path: &Path) -> Result<CString, OfflineError> {
    let text = path.to_str().ok_or(OfflineError::ModelMissing)?;
    CString::new(text).map_err(|_| OfflineError::ModelMissing)
}

/// SenseVoice 的特征按 16 kHz 算；别的采样率的录音由库内部重采样。
pub const SAMPLE_RATE: u32 = 16_000;

#[cfg(test)]
mod tests {
    use super::text_of;

    #[test]
    fn reads_text_from_result_json() {
        let json = r#"{"lang":"<|zh|>","emotion":"<|NEUTRAL|>","text":" 你好。 ","tokens":[]}"#;
        assert_eq!(text_of(json.as_bytes()).unwrap(), "你好。");
        assert_eq!(text_of(b"{}").unwrap(), "");
        assert!(text_of(b"not json").is_err());
    }
}
