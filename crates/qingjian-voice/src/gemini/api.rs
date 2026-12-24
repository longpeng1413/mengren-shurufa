use std::collections::HashSet;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Map, Value, json};

use super::{API_REVISION, GeminiConfig};
use crate::VoiceError;
use crate::cancel::run_until_cancelled;
use crate::tls;

pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const TEST_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HOTWORDS: usize = 100;

pub(crate) fn sanitize_hotwords(hotwords: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in hotwords {
        let word = raw.trim();
        if word.is_empty() || !seen.insert(word.to_owned()) {
            continue;
        }
        out.push(word.to_owned());
        if out.len() >= MAX_HOTWORDS {
            break;
        }
    }
    out
}

pub(crate) fn clean_model_id(raw: &str) -> Result<&str, VoiceError> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix("models/").unwrap_or(trimmed);
    if stripped.is_empty() || stripped.contains("..") {
        return Err(VoiceError::Protocol("invalid model name"));
    }
    if !stripped
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(VoiceError::Protocol("invalid model name"));
    }
    Ok(stripped)
}

pub(crate) fn build_interaction_body(
    config: &GeminiConfig,
    wav: &[u8],
    hotwords: &[String],
) -> Value {
    let audio_part = json!({
        "type": "audio",
        "data": STANDARD.encode(wav),
        "mime_type": "audio/wav"
    });
    let clean_hotwords = sanitize_hotwords(hotwords);
    let model = config.effective_model();

    if config.is_dedicated_transcribe() {
        let mut transcription_config = Map::new();
        transcription_config.insert("mode".to_owned(), json!(config.mode.as_str()));
        if !clean_hotwords.is_empty() {
            transcription_config.insert("custom_vocabulary".to_owned(), json!(clean_hotwords));
        }
        json!({
            "model": model,
            "input": [audio_part],
            "generation_config": {
                "transcription_config": transcription_config
            }
        })
    } else {
        let prompt = if clean_hotwords.is_empty() {
            "请逐字准确转写音频中的中文或英文语音内容，只输出转写文本不要解释。".to_owned()
        } else {
            format!(
                "请逐字准确转写音频中的中文或英文语音内容，只输出转写文本不要解释。参考词表：{}",
                clean_hotwords.join("、")
            )
        };
        json!({
            "model": model,
            "input": [
                {"type": "text", "text": prompt},
                audio_part
            ]
        })
    }
}

pub(crate) fn extract_transcript_text(body: &Value) -> Result<String, VoiceError> {
    let mut saw_empty = false;

    if let Some(steps) = body.get("steps").and_then(Value::as_array) {
        let mut text = String::new();
        let mut found_text = false;
        for step in steps {
            if step.get("type").and_then(Value::as_str) != Some("model_output") {
                continue;
            }
            if let Some(contents) = step.get("content").and_then(Value::as_array) {
                for item in contents {
                    let kind = item.get("type").and_then(Value::as_str);
                    if kind == Some("thought") || kind != Some("text") {
                        continue;
                    }
                    if let Some(part) = item.get("text").and_then(Value::as_str) {
                        found_text = true;
                        text.push_str(part);
                    }
                }
            }
        }
        if found_text {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
            }
            saw_empty = true;
        }
    }

    if let Some(outputs) = body.get("outputs").and_then(Value::as_array) {
        let mut text = String::new();
        let mut found_text = false;
        for item in outputs {
            let kind = item.get("type").and_then(Value::as_str);
            if kind == Some("thought") || kind != Some("text") {
                continue;
            }
            if let Some(part) = item.get("text").and_then(Value::as_str) {
                found_text = true;
                text.push_str(part);
            }
        }
        if found_text {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
            }
            saw_empty = true;
        }
    }

    if let Some(output_text) = body.get("output_text").and_then(Value::as_str) {
        let trimmed = output_text.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_owned());
        }
        saw_empty = true;
    }

    if let Some(parts) = body
        .pointer("/candidates/0/content/parts")
        .and_then(Value::as_array)
    {
        let mut text = String::new();
        let mut found_text = false;
        for part in parts {
            if part.get("thought").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if let Some(segment) = part.get("text").and_then(Value::as_str) {
                found_text = true;
                text.push_str(segment);
            }
        }
        if found_text {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
            }
            saw_empty = true;
        }
    }

    if saw_empty {
        Ok(String::new())
    } else {
        Err(VoiceError::Protocol("missing recognized text"))
    }
}

pub(crate) async fn transcribe_wav(
    config: &GeminiConfig,
    wav: &[u8],
    hotwords: &[String],
    cancelled: &AtomicBool,
    timeout: Duration,
) -> Result<Option<String>, VoiceError> {
    if !config.ready() {
        return Err(VoiceError::MissingApiKey);
    }
    let url = format!("{}/v1beta/interactions", config.effective_base_url());
    let client = tls::http_client_for_url(&url, config.effective_proxy(), timeout)?;
    let body = build_interaction_body(config, wav, hotwords);

    let req = client
        .post(&url)
        .header("x-goog-api-key", config.api_key.trim())
        .header("Content-Type", "application/json")
        .header("Api-Revision", API_REVISION)
        .json(&body);

    let Some(response_res) = run_until_cancelled(cancelled, req.send()).await else {
        return Ok(None);
    };
    let response = response_res.map_err(|error| map_reqwest_error(&error, timeout))?;
    if !response.status().is_success() {
        return Err(VoiceError::Rejected(response.status().as_u16()));
    }
    let Some(body_res) = run_until_cancelled(cancelled, response.json::<Value>()).await else {
        return Ok(None);
    };
    let payload = body_res.map_err(|_| VoiceError::Protocol("invalid recognition response"))?;
    extract_transcript_text(&payload).map(Some)
}

pub fn test_connection(config: &GeminiConfig) -> Result<Duration, String> {
    if !config.ready() {
        return Err(VoiceError::MissingApiKey.describe());
    }
    let clean_model = clean_model_id(config.effective_model())
        .map_err(|_| "语音识别模型名称不合法".to_owned())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| VoiceError::Connect("cannot start request runtime".to_owned()).describe())?;

    let started = Instant::now();
    let result = runtime.block_on(async {
        let url = format!(
            "{}/v1beta/models/{clean_model}",
            config.effective_base_url()
        );
        let client = tls::http_client_for_url(&url, config.effective_proxy(), TEST_TIMEOUT)?;
        let response = client
            .get(&url)
            .header("x-goog-api-key", config.api_key.trim())
            .send()
            .await
            .map_err(|error| map_reqwest_error(&error, TEST_TIMEOUT))?;
        if !response.status().is_success() {
            return Err(VoiceError::Rejected(response.status().as_u16()));
        }
        Ok(started.elapsed())
    });

    result.map_err(|error| error.describe())
}

fn map_reqwest_error(error: &reqwest::Error, timeout: Duration) -> VoiceError {
    if error.is_timeout() {
        VoiceError::Timeout(timeout.as_millis() as u64)
    } else {
        VoiceError::Connect("request failed".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    use super::*;
    use crate::audio::{decode_wav_pcm16, encode_wav_16k};
    use crate::gemini::GeminiTranscriptionMode;

    struct CapturedRequest {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    fn read_http_request(stream: &mut TcpStream) -> CapturedRequest {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0, "unexpected eof before http headers");
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };

        let header_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut lines = header_str.split("\r\n");
        let request_line = lines.next().unwrap();
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap().to_owned();
        let path = parts.next().unwrap().to_owned();

        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }

        let content_len = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(0);
        while buf.len() < header_end + content_len {
            let n = stream.read(&mut tmp).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }

        CapturedRequest {
            method,
            path,
            headers,
            body: buf[header_end..header_end + content_len].to_vec(),
        }
    }

    fn write_http_response(stream: &mut TcpStream, status: u16, body: &str) {
        let resp = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(resp.as_bytes()).unwrap();
        let _ = stream.flush();
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let _ = stream.read(&mut [0u8; 64]);
    }

    #[test]
    fn gemini_transcribe_model_builds_transcription_config_and_custom_vocab() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut s1, _) = listener.accept().unwrap();
            let req1 = read_http_request(&mut s1);
            write_http_response(
                &mut s1,
                200,
                r#"{"steps":[{"type":"model_output","content":[{"type":"text","text":"你好猛人"}]}]}"#,
            );

            let (mut s2, _) = listener.accept().unwrap();
            let req2 = read_http_request(&mut s2);
            write_http_response(
                &mut s2,
                200,
                r#"{"steps":[{"type":"model_output","content":[{"type":"text","text":"无热词"}]}]}"#,
            );
            (req1, req2)
        });

        let wav = encode_wav_16k(&[100, -200, 300, -400], 16_000).unwrap();
        let mut hotwords = vec![
            "  ".to_owned(),
            "猛人输入法".to_owned(),
            "猛人输入法".to_owned(),
        ];
        for i in 0..120 {
            hotwords.push(format!("词{i}"));
        }

        let cfg = GeminiConfig::new("secret-api-key-123")
            .with_base_url(format!("http://{addr}/"))
            .with_mode(GeminiTranscriptionMode::Smart);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cancelled = AtomicBool::new(false);
        let text1 = rt
            .block_on(transcribe_wav(
                &cfg,
                &wav,
                &hotwords,
                &cancelled,
                REQUEST_TIMEOUT,
            ))
            .unwrap()
            .unwrap();
        assert_eq!(text1, "你好猛人");

        let cfg_verbatim =
            GeminiConfig::new("secret-api-key-123").with_base_url(format!("http://{addr}"));
        let text2 = rt
            .block_on(transcribe_wav(
                &cfg_verbatim,
                &wav,
                &[],
                &cancelled,
                REQUEST_TIMEOUT,
            ))
            .unwrap()
            .unwrap();
        assert_eq!(text2, "无热词");

        let (req1, req2) = server.join().unwrap();
        assert_eq!(req1.method, "POST");
        assert_eq!(req1.path, "/v1beta/interactions");
        assert_eq!(
            req1.headers.get("x-goog-api-key").map(String::as_str),
            Some("secret-api-key-123")
        );
        assert_eq!(
            req1.headers.get("api-revision").map(String::as_str),
            Some(API_REVISION)
        );
        assert!(
            req1.headers
                .get("content-type")
                .is_some_and(|v| v.starts_with("application/json"))
        );

        let json1: Value = serde_json::from_slice(&req1.body).unwrap();
        assert_eq!(json1["model"], "gemini-3.5-transcribe");
        assert_eq!(json1["input"].as_array().unwrap().len(), 1);
        assert_eq!(json1["input"][0]["type"], "audio");
        assert_eq!(json1["input"][0]["mime_type"], "audio/wav");
        let audio_bytes = STANDARD
            .decode(json1["input"][0]["data"].as_str().unwrap())
            .unwrap();
        let (rate, pcm) = decode_wav_pcm16(&audio_bytes).unwrap();
        assert_eq!(rate, 16_000);
        assert_eq!(pcm, vec![100, -200, 300, -400]);

        assert_eq!(
            json1["generation_config"]["transcription_config"]["mode"],
            "smart"
        );
        let vocab = json1["generation_config"]["transcription_config"]["custom_vocabulary"]
            .as_array()
            .unwrap();
        assert_eq!(vocab.len(), 100);
        assert_eq!(vocab[0], "猛人输入法");
        assert_eq!(vocab[1], "词0");

        let json2: Value = serde_json::from_slice(&req2.body).unwrap();
        assert_eq!(
            json2["generation_config"]["transcription_config"]["mode"],
            "verbatim"
        );
        assert!(
            json2["generation_config"]["transcription_config"]
                .get("custom_vocabulary")
                .is_none()
        );
    }

    #[test]
    fn gemini_general_model_builds_text_prompt_and_audio() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let req = read_http_request(&mut stream);
            write_http_response(
                &mut stream,
                200,
                r#"{"steps":[{"type":"model_output","content":[{"type":"text","text":"通用模型结果"}]}]}"#,
            );
            req
        });

        let cfg = GeminiConfig::new("secret-general")
            .with_model("gemini-4-hydrogen")
            .with_base_url(format!("http://{addr}"));
        assert!(!cfg.is_dedicated_transcribe());

        let wav = encode_wav_16k(&[10, 20], 16_000).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cancelled = AtomicBool::new(false);
        let text = rt
            .block_on(transcribe_wav(
                &cfg,
                &wav,
                &["峰级线".to_owned(), "K线动能".to_owned()],
                &cancelled,
                REQUEST_TIMEOUT,
            ))
            .unwrap()
            .unwrap();
        assert_eq!(text, "通用模型结果");

        let req = server.join().unwrap();
        assert_eq!(req.path, "/v1beta/interactions");
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(body["model"], "gemini-4-hydrogen");
        assert!(body.get("generation_config").is_none());
        let inputs = body["input"].as_array().unwrap();
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[0]["type"], "text");
        let prompt = inputs[0]["text"].as_str().unwrap();
        assert!(prompt.contains("峰级线"));
        assert!(prompt.contains("K线动能"));
        assert_eq!(inputs[1]["type"], "audio");
        assert_eq!(inputs[1]["mime_type"], "audio/wav");
    }

    #[test]
    fn gemini_response_extracts_model_output_and_skips_thought_plus_legacy_fallback() {
        let steps_resp = json!({
            "steps": [
                {
                    "type": "tool_call",
                    "content": [{"type": "text", "text": "应被跳过"}]
                },
                {
                    "type": "model_output",
                    "content": [
                        {"type": "thought", "text": "内部思考绝不能输出"},
                        {"type": "text", "text": "第一段"},
                        {"type": "thought", "text": "再次思考"},
                        {"type": "text", "text": "第二段"}
                    ]
                }
            ]
        });
        assert_eq!(
            extract_transcript_text(&steps_resp).unwrap(),
            "第一段第二段"
        );

        let outputs_resp = json!({
            "outputs": [
                {"type": "thought", "text": "不要思考"},
                {"type": "text", "text": "来自 outputs"}
            ]
        });
        assert_eq!(
            extract_transcript_text(&outputs_resp).unwrap(),
            "来自 outputs"
        );

        let output_text_resp = json!({
            "output_text": "  来自顶层 output_text  "
        });
        assert_eq!(
            extract_transcript_text(&output_text_resp).unwrap(),
            "来自顶层 output_text"
        );

        let legacy_resp = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        {"thought": true, "text": "经典思考内容"},
                        {"text": "经典兼容结果"}
                    ]
                }
            }]
        });
        assert_eq!(
            extract_transcript_text(&legacy_resp).unwrap(),
            "经典兼容结果"
        );

        let thought_only = json!({
            "steps": [{
                "type": "model_output",
                "content": [{"type": "thought", "text": "只有思考"}]
            }]
        });
        assert!(extract_transcript_text(&thought_only).is_err());
    }

    #[test]
    fn gemini_error_mapping_401_403_404_429_timeout_and_no_key_leak() {
        let secret = "AIzaSy-VERY-SECRET-DO-NOT-LEAK";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let statuses = [401u16, 403, 404, 429, 503];
        let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();

        let server = thread::spawn(move || {
            for status in statuses {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = read_http_request(&mut stream);
                write_http_response(
                    &mut stream,
                    status,
                    r#"{"error":{"message":"AIzaSy-VERY-SECRET-DO-NOT-LEAK"}}"#,
                );
            }
            let (mut slow_stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut slow_stream);
            let _ = hold_rx.recv_timeout(Duration::from_secs(5));
        });

        let cfg = GeminiConfig::new(secret).with_base_url(format!("http://{addr}"));
        let wav = encode_wav_16k(&[1, 2, 3], 16_000).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let cancelled = AtomicBool::new(false);

        let expected = [
            (401, "密钥无效"),
            (403, "密钥无效"),
            (404, "模型不存在"),
            (429, "过于频繁"),
            (503, "暂时不可用"),
        ];
        for (code, keyword) in expected {
            let err = rt
                .block_on(transcribe_wav(&cfg, &wav, &[], &cancelled, REQUEST_TIMEOUT))
                .unwrap_err();
            assert!(matches!(err, VoiceError::Rejected(s) if s == code));
            let msg = err.describe();
            assert!(msg.contains(keyword), "status {code} got {msg}");
            assert!(!msg.contains(secret));
            assert!(!err.to_string().contains(secret));
        }

        let timeout_err = rt
            .block_on(transcribe_wav(
                &cfg,
                &wav,
                &[],
                &cancelled,
                Duration::from_millis(120),
            ))
            .unwrap_err();
        assert!(matches!(timeout_err, VoiceError::Timeout(_)));
        let timeout_msg = timeout_err.describe();
        assert!(timeout_msg.contains("没有回应"));
        assert!(!timeout_msg.contains(secret));

        let _ = hold_tx.send(());
        server.join().unwrap();
    }

    #[test]
    fn gemini_test_connection_uses_models_endpoint_and_rejects_bad_model_path() {
        let secret = "AIzaSy-CONN-TEST-SECRET";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let server = thread::spawn(move || {
            let mut captured = Vec::new();
            for status in [200u16, 200, 404, 401] {
                let (mut stream, _) = listener.accept().unwrap();
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let req = read_http_request(&mut stream);
                captured.push((req.method, req.path, req.headers));
                write_http_response(
                    &mut stream,
                    status,
                    r#"{"name":"models/gemini-3.5-transcribe"}"#,
                );
            }
            captured
        });

        for bad in [
            "../secret",
            "a/b",
            "m?key=1",
            "m#frag",
            "models/a/b",
            "models/..",
        ] {
            let cfg = GeminiConfig::new(secret)
                .with_model(bad)
                .with_base_url(format!("http://{addr}"));
            let err = test_connection(&cfg).unwrap_err();
            assert!(!err.contains(secret));
        }
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let missing_key = GeminiConfig::new("").with_base_url(format!("http://{addr}"));
        assert!(test_connection(&missing_key).is_err());
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let ok_cfg = GeminiConfig::new(secret)
            .with_model("gemini-3.5-transcribe")
            .with_base_url(format!("http://{addr}"));
        assert!(test_connection(&ok_cfg).is_ok());

        let prefixed_cfg = GeminiConfig::new(secret)
            .with_model("models/gemini-3.5-transcribe")
            .with_base_url(format!("http://{addr}"));
        assert!(test_connection(&prefixed_cfg).is_ok());

        let err_404 = test_connection(&ok_cfg).unwrap_err();
        assert!(err_404.contains("模型不存在"));
        assert!(!err_404.contains(secret));

        let err_401 = test_connection(&ok_cfg).unwrap_err();
        assert!(err_401.contains("密钥无效"));
        assert!(!err_401.contains(secret));

        let captured = server.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 4);
        assert_eq!(captured[0].0, "GET");
        assert_eq!(captured[0].1, "/v1beta/models/gemini-3.5-transcribe");
        assert_eq!(
            captured[0].2.get("x-goog-api-key").map(String::as_str),
            Some(secret)
        );
        assert_eq!(captured[1].1, "/v1beta/models/gemini-3.5-transcribe");
    }
}
