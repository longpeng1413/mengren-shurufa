//! 加载好的 SenseVoice 识别器：一次把一整段录音转成文字（非流式）。

use std::ffi::{CStr, CString, c_char, c_void};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::Mutex;

use crate::OfflineError;
use crate::library::SherpaApi;
use crate::library::config::{PaddedConfig, RecognizerConfig};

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
}

impl Recognizer {
    /// 按指定离线模型规格建识别器，默认使用 CPU provider。
    pub fn from_model(
        api: &'static SherpaApi,
        spec: RecognizerModel<'_>,
        threads: i32,
    ) -> Result<Self, OfflineError> {
        Self::from_model_with_provider(api, spec, threads, c"cpu")
    }

    /// 按指定 provider 建识别器；非 CPU provider 创建失败时自动安全降级回 `cpu`。
    pub fn from_model_with_provider(
        api: &'static SherpaApi,
        spec: RecognizerModel<'_>,
        threads: i32,
        provider: &CStr,
    ) -> Result<Self, OfflineError> {
        let mut padded = PaddedConfig::zeroed();
        let config = &mut padded.config;
        config.feat.sample_rate = SAMPLE_RATE as i32;
        config.model.num_threads = threads.max(1);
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
                config.model.qwen3_asr.max_total_len = QWEN3_MAX_TOTAL_LEN;
                config.model.qwen3_asr.max_new_tokens = QWEN3_MAX_NEW_TOKENS;
                config.model.qwen3_asr.temperature = 1e-6;
                config.model.qwen3_asr.top_p = 0.8;
                config.model.qwen3_asr.seed = 42;
                _keep.push(conv_frontend);
                _keep.push(encoder);
                _keep.push(decoder);
                _keep.push(tokenizer);
            }
        }
        create_with_provider(api, &mut padded.config, provider)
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
        validate_sample_rate(sample_rate)?;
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
            let raw = NonNull::new((self.api.create_stream)(self.raw.as_ptr()))
                .ok_or_else(|| OfflineError::Decode("cannot create stream".to_owned()))?;
            let stream = Stream { api: self.api, raw };
            (self.api.accept_waveform)(
                stream.raw.as_ptr(),
                sample_rate as i32,
                samples.as_ptr(),
                length,
            );
            if let Some(csv) = hotwords_csv
                && !csv.to_bytes().is_empty()
            {
                (self.api.set_stream_option)(
                    stream.raw.as_ptr(),
                    c"hotwords".as_ptr(),
                    csv.as_ptr(),
                );
            }
            (self.api.decode)(self.raw.as_ptr(), stream.raw.as_ptr());
            let raw = (self.api.result_json)(stream.raw.as_ptr());
            if raw.is_null() {
                return Err(OfflineError::Decode("no result".to_owned()));
            }
            let json = ResultJson { api: self.api, raw };
            text_of(CStr::from_ptr(json.raw).to_bytes())
        }
    }
}

impl Drop for Recognizer {
    fn drop(&mut self) {
        // SAFETY: raw 由 create_recognizer 返回，只在这里销毁一次
        unsafe { (self.api.destroy_recognizer)(self.raw.as_ptr()) }
    }
}

struct Stream {
    api: &'static SherpaApi,

    raw: NonNull<c_void>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: create_stream 移交的流由该 guard 独占。
        unsafe { (self.api.destroy_stream)(self.raw.as_ptr()) };
    }
}

struct ResultJson {
    api: &'static SherpaApi,

    raw: *const c_char,
}

impl Drop for ResultJson {
    fn drop(&mut self) {
        // SAFETY: result_json 移交的缓冲由该 guard 独占。
        unsafe { (self.api.destroy_result_json)(self.raw) };
    }
}

fn create_with_provider(
    api: &'static SherpaApi,
    config: &mut RecognizerConfig,
    provider: &CStr,
) -> Option<NonNull<c_void>> {
    create_with_provider_fn(api.create_recognizer, config, provider)
}

fn create_with_provider_fn(
    create_fn: unsafe extern "C" fn(*const RecognizerConfig) -> *mut c_void,
    config: &mut RecognizerConfig,
    provider: &CStr,
) -> Option<NonNull<c_void>> {
    config.model.provider = provider.as_ptr();
    // SAFETY: 配置里的字符串在调用期间活着（库会自己拷一份）；返回空指针表示失败。
    if let Some(raw) = NonNull::new(unsafe { create_fn(config) }) {
        return Some(raw);
    }
    if provider.to_bytes() != b"cpu" {
        tracing::warn!(
            provider = %provider.to_string_lossy(),
            "offline recognizer provider unavailable, falling back to cpu"
        );
        config.model.provider = c"cpu".as_ptr();
        // SAFETY: 同上，降级回内置 cpu provider 再试一次。
        return NonNull::new(unsafe { create_fn(config) });
    }
    None
}

pub(crate) fn validate_sample_rate(rate: u32) -> Result<(), OfflineError> {
    if !(8_000..=192_000).contains(&rate) {
        return Err(OfflineError::Decode(
            "sample rate must be between 8000 and 192000 Hz".to_owned(),
        ));
    }
    Ok(())
}

/// 结果 JSON 里的 `text`（SenseVoice 的语种、情绪标签已由库去掉）。
fn text_of(json: &[u8]) -> Result<String, OfflineError> {
    match serde_json::from_slice::<serde_json::Value>(json) {
        Ok(value) => Ok(extract_json_text(&value)),
        Err(first_err) => {
            let lossy = String::from_utf8_lossy(json);
            let sanitized = sanitize_json_surrogates(&lossy);
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&sanitized) {
                let rescued = clean_rescued_text(&extract_json_text(&value));
                if !rescued.is_empty() {
                    tracing::warn!(
                        error = %first_err,
                        "rescued offline recognizer result after sanitizing invalid unicode"
                    );
                    return Ok(rescued);
                }
            }
            if let Some(fallback) = extract_text_field_fallback(&sanitized) {
                let rescued = clean_rescued_text(&fallback);
                if !rescued.is_empty() {
                    tracing::warn!(
                        error = %first_err,
                        "rescued offline recognizer result via fallback text scan"
                    );
                    return Ok(rescued);
                }
            }
            Err(OfflineError::Decode(first_err.to_string()))
        }
    }
}

fn extract_json_text(value: &serde_json::Value) -> String {
    value
        .get("text")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned()
}

fn clean_rescued_text(text: &str) -> String {
    text.replace('\u{FFFD}', "").trim().to_owned()
}

fn parse_hex4(bytes: &[u8]) -> Option<u16> {
    if bytes.len() < 4 {
        return None;
    }
    let mut val = 0u16;
    for &b in &bytes[..4] {
        let digit = match b {
            b'0'..=b'9' => (b - b'0') as u16,
            b'a'..=b'f' => (b - b'a' + 10) as u16,
            b'A'..=b'F' => (b - b'A' + 10) as u16,
            _ => return None,
        };
        val = (val << 4) | digit;
    }
    Some(val)
}

fn is_high_surrogate(code: u16) -> bool {
    (0xD800..=0xDBFF).contains(&code)
}

fn is_low_surrogate(code: u16) -> bool {
    (0xDC00..=0xDFFF).contains(&code)
}

fn sanitize_json_surrogates(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_string = false;

    while i < bytes.len() {
        let b = bytes[i];
        if !in_string {
            if b == b'"' {
                in_string = true;
                out.push('"');
                i += 1;
            } else if let Some(ch) = input[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }

        if b == b'"' {
            in_string = false;
            out.push('"');
            i += 1;
            continue;
        }

        if b == b'\\' {
            if i + 6 <= bytes.len()
                && bytes[i + 1] == b'u'
                && let Some(code) = parse_hex4(&bytes[i + 2..i + 6])
            {
                if is_high_surrogate(code) {
                    if i + 12 <= bytes.len()
                        && bytes[i + 6] == b'\\'
                        && bytes[i + 7] == b'u'
                        && let Some(low) = parse_hex4(&bytes[i + 8..i + 12])
                        && is_low_surrogate(low)
                    {
                        out.push_str(&input[i..i + 12]);
                        i += 12;
                    } else {
                        i += 6;
                    }
                    continue;
                }
                if is_low_surrogate(code) {
                    i += 6;
                    continue;
                }
                out.push_str(&input[i..i + 6]);
                i += 6;
                continue;
            }
            out.push('\\');
            i += 1;
            if i < bytes.len()
                && let Some(next_ch) = input[i..].chars().next()
            {
                out.push(next_ch);
                i += next_ch.len_utf8();
            }
            continue;
        }

        if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn extract_text_field_fallback(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut search_from = 0;
    while let Some(rel) = input[search_from..].find("\"text\"") {
        let mut i = search_from + rel + "\"text\"".len();
        search_from = i;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b':' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'"' {
            continue;
        }
        i += 1;

        let mut decoded = String::new();
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'"' {
                break;
            }
            if b == b'\\' {
                i += 1;
                if i >= bytes.len() {
                    break;
                }
                match bytes[i] {
                    b'"' => {
                        decoded.push('"');
                        i += 1;
                    }
                    b'\\' => {
                        decoded.push('\\');
                        i += 1;
                    }
                    b'/' => {
                        decoded.push('/');
                        i += 1;
                    }
                    b'b' => {
                        decoded.push('\u{0008}');
                        i += 1;
                    }
                    b'f' => {
                        decoded.push('\u{000C}');
                        i += 1;
                    }
                    b'n' => {
                        decoded.push('\n');
                        i += 1;
                    }
                    b'r' => {
                        decoded.push('\r');
                        i += 1;
                    }
                    b't' => {
                        decoded.push('\t');
                        i += 1;
                    }
                    b'u' if i + 5 <= bytes.len() => {
                        if let Some(code) = parse_hex4(&bytes[i + 1..i + 5]) {
                            i += 5;
                            if is_high_surrogate(code) {
                                if i + 6 <= bytes.len()
                                    && bytes[i] == b'\\'
                                    && bytes[i + 1] == b'u'
                                    && let Some(low) = parse_hex4(&bytes[i + 2..i + 6])
                                    && is_low_surrogate(low)
                                {
                                    let combined = 0x10000
                                        + (((u32::from(code) - 0xD800) << 10)
                                            | (u32::from(low) - 0xDC00));
                                    if let Some(ch) = char::from_u32(combined) {
                                        decoded.push(ch);
                                    }
                                    i += 6;
                                }
                            } else if !is_low_surrogate(code)
                                && let Some(ch) = char::from_u32(u32::from(code))
                            {
                                decoded.push(ch);
                            }
                        } else {
                            i += 1;
                        }
                    }
                    _ => {
                        if let Some(ch) = input[i..].chars().next() {
                            decoded.push(ch);
                            i += ch.len_utf8();
                        } else {
                            break;
                        }
                    }
                }
                continue;
            }
            if let Some(ch) = input[i..].chars().next() {
                decoded.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        return Some(decoded);
    }
    None
}

fn path_string(path: &Path) -> Result<CString, OfflineError> {
    let text = path.to_str().ok_or(OfflineError::ModelMissing)?;
    CString::new(text).map_err(|_| OfflineError::ModelMissing)
}

/// SenseVoice 的特征按 16 kHz 算；别的采样率的录音由库内部重采样。
pub const SAMPLE_RATE: u32 = 16_000;

/// Qwen3-ASR 桌面端支持 18s 长窗与热词；安卓端保守控内存防 OOM。
#[cfg(target_os = "android")]
const QWEN3_MAX_TOTAL_LEN: i32 = 512;
#[cfg(not(target_os = "android"))]
const QWEN3_MAX_TOTAL_LEN: i32 = 768;

#[cfg(target_os = "android")]
const QWEN3_MAX_NEW_TOKENS: i32 = 160;
#[cfg(not(target_os = "android"))]
const QWEN3_MAX_NEW_TOKENS: i32 = 256;

#[cfg(test)]
mod tests {
    use std::ffi::{CStr, c_void};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{create_with_provider_fn, text_of};
    use crate::library::config::{PaddedConfig, RecognizerConfig};

    static CREATE_CALLS: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "C" fn fake_create(config: *const RecognizerConfig) -> *mut c_void {
        CREATE_CALLS.fetch_add(1, Ordering::SeqCst);
        let provider = unsafe { CStr::from_ptr((*config).model.provider) };
        if provider.to_bytes() == b"cpu" {
            std::ptr::dangling_mut::<c_void>()
        } else {
            std::ptr::null_mut()
        }
    }

    #[test]
    fn reads_text_from_result_json() {
        let json = r#"{"lang":"<|zh|>","emotion":"<|NEUTRAL|>","text":" 你好。 ","tokens":[]}"#;
        assert_eq!(text_of(json.as_bytes()).unwrap(), "你好。");
        assert_eq!(text_of(b"{}").unwrap(), "");
        assert!(text_of(b"not json").is_err());
    }

    #[test]
    fn rescues_lone_surrogates_and_preserves_valid_surrogate_pair() {
        let lone_high = r#"{"text":"你好\uD83D世界"}"#.as_bytes();
        assert_eq!(text_of(lone_high).unwrap(), "你好世界");

        let lone_low = r#"{"text":"你好\uDE00世界"}"#.as_bytes();
        assert_eq!(text_of(lone_low).unwrap(), "你好世界");

        let valid_pair = r#"{"text":"你好\uD83D\uDE00世界"}"#.as_bytes();
        assert_eq!(text_of(valid_pair).unwrap(), "你好😀世界");

        let mixed = r#"{"text":"A\uD83D\uD83D\uDE00B\uDC00C"}"#.as_bytes();
        assert_eq!(text_of(mixed).unwrap(), "A😀BC");

        let only_lone_surrogate = r#"{"text":"\uD83D"}"#.as_bytes();
        assert!(text_of(only_lone_surrogate).is_err());
    }

    #[test]
    fn rescues_invalid_utf8_and_truncated_json() {
        let mut invalid_utf8 = Vec::new();
        invalid_utf8.extend_from_slice(br#"{"text":""#);
        invalid_utf8.extend_from_slice(&[0xFF, 0xFE]);
        invalid_utf8.extend_from_slice("猛人输入法".as_bytes());
        invalid_utf8.extend_from_slice(br#"\uD83D\uDE00"}"#);
        assert_eq!(text_of(&invalid_utf8).unwrap(), "猛人输入法😀");

        let truncated = r#"{"lang":"zh","text":"离线语音\uD83D恢复测试"#.as_bytes();
        assert_eq!(text_of(truncated).unwrap(), "离线语音恢复测试");

        let truncated_with_pair = r#"{"text":"笑脸\uD83D\uDE00\uDE00"#.as_bytes();
        assert_eq!(text_of(truncated_with_pair).unwrap(), "笑脸😀");
    }

    #[test]
    fn non_cpu_provider_falls_back_to_cpu_safely() {
        CREATE_CALLS.store(0, Ordering::SeqCst);
        let mut padded = PaddedConfig::zeroed();
        let ptr = create_with_provider_fn(fake_create, &mut padded.config, c"nnapi")
            .expect("should fall back to cpu");
        assert_eq!(ptr.as_ptr(), std::ptr::dangling_mut::<c_void>());
        assert_eq!(CREATE_CALLS.load(Ordering::SeqCst), 2);
        let final_provider = unsafe { CStr::from_ptr(padded.config.model.provider) };
        assert_eq!(final_provider.to_bytes(), b"cpu");
    }
}
