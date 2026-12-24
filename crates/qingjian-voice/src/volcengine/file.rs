//! 录音文件识别 2.0：录音留在内存，说完后上传，按任务编号查询结果。

use super::hotwords::{HotwordCorpus, is_corpus_param_rejection};
use super::{VolcengineConfig, command::Command};
use crate::VoiceError;
use crate::audio::write_wav_pcm16;
use crate::cancel::run_until_cancelled;
use base64::{Engine, engine::general_purpose::STANDARD};
use qingjian_core::TranscriptEvent;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{Receiver, RecvTimeoutError, Sender},
};
use std::time::{Duration, Instant};

const QUERY_POLL_INTERVAL: Duration = Duration::from_secs(2);

struct FileEndpoint<'a> {
    base_url: &'a str,
    query_interval: Duration,
}

pub fn run(
    config: VolcengineConfig,
    rate: u32,
    corpus: Option<HotwordCorpus>,
    commands: Receiver<Command>,
    events: Sender<TranscriptEvent>,
    cancelled: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
) {
    let result = recognize_with_endpoint(
        config,
        rate,
        corpus,
        commands,
        &cancelled,
        &finished,
        FileEndpoint {
            base_url: "https://openspeech.bytedance.com/api/v3/auc/bigmodel",
            query_interval: QUERY_POLL_INTERVAL,
        },
    );
    if cancelled.load(Ordering::Relaxed) {
        return;
    }
    let event = match result {
        Ok(text) => TranscriptEvent::Final(text),
        Err(error) => TranscriptEvent::Error(error.describe()),
    };
    let _ = events.send(event);
}

fn build_submit_body(
    config: &VolcengineConfig,
    rate: u32,
    wav_b64: &str,
    corpus: Option<&HotwordCorpus>,
) -> Value {
    let mut request = json!({
        "model_name": "bigmodel",
        "enable_itn": true,
        "enable_punc": config.punctuation,
    });
    if let Some(corpus) = corpus
        && let Some(map) = request.as_object_mut()
    {
        map.insert("corpus".to_owned(), corpus.to_corpus_value());
    }
    json!({
        "user": { "uid": "mengren" },
        "audio": {
            "data": wav_b64,
            "format": "wav",
            "rate": rate,
            "bits": 16,
            "channel": 1,
        },
        "request": request,
    })
}

async fn submit_once(
    client: &reqwest::Client,
    base_url: &str,
    config: &VolcengineConfig,
    id: &str,
    body: &Value,
    cancelled: &AtomicBool,
) -> Result<Option<()>, VoiceError> {
    let Some(submit_res) = run_until_cancelled(
        cancelled,
        request(client, base_url, "submit", config, id)
            .header("X-Api-Sequence", "-1")
            .json(body)
            .send(),
    )
    .await
    else {
        return Ok(None);
    };
    let submit = submit_res.map_err(|_| VoiceError::Connect("submission failed".to_owned()))?;
    check(&submit)?;
    Ok(Some(()))
}

fn recognize_with_endpoint(
    config: VolcengineConfig,
    rate: u32,
    corpus: Option<HotwordCorpus>,
    commands: Receiver<Command>,
    cancelled: &AtomicBool,
    finished: &AtomicBool,
    endpoint: FileEndpoint<'_>,
) -> Result<String, VoiceError> {
    let FileEndpoint {
        base_url,
        query_interval,
    } = endpoint;
    super::stream::validate_sample_rate(rate)?;
    let mut samples = Vec::new();
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(String::new());
        }
        match commands.recv_timeout(Duration::from_millis(100)) {
            Ok(Command::Audio(audio)) => {
                if samples.len().saturating_add(audio.len()) > rate as usize * 300 {
                    return Err(VoiceError::Protocol("recording exceeds five minutes"));
                }
                samples.extend(audio);
            }
            Ok(Command::Finish) => break,
            Err(RecvTimeoutError::Timeout) => {
                if finished.load(Ordering::Acquire) {
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => return Ok(String::new()),
        }
    }
    if cancelled.load(Ordering::Relaxed) {
        return Ok(String::new());
    }
    let _ = rustls::crypto::ring::default_provider().install_default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| VoiceError::Connect("cannot start request runtime".to_owned()))?;
    runtime.block_on(async {
        let client = crate::tls::http_client()?;
        let wav_bytes = write_wav_pcm16(&samples, rate)?;
        let wav_b64 = STANDARD.encode(wav_bytes);
        let mut id = uuid::Uuid::new_v4().to_string();
        let initial_body = build_submit_body(&config, rate, &wav_b64, corpus.as_ref());
        match submit_once(&client, base_url, &config, &id, &initial_body, cancelled).await {
            Ok(Some(())) => {}
            Ok(None) => return Ok(String::new()),
            Err(error)
                if corpus.is_some()
                    && is_corpus_param_rejection(&error)
                    && !cancelled.load(Ordering::Relaxed) =>
            {
                tracing::warn!(
                    %error,
                    "volcengine file submit rejected hotword corpus, retrying without hotwords"
                );
                id = uuid::Uuid::new_v4().to_string();
                let fallback_body = build_submit_body(&config, rate, &wav_b64, None);
                if submit_once(&client, base_url, &config, &id, &fallback_body, cancelled)
                    .await?
                    .is_none()
                {
                    return Ok(String::new());
                }
            }
            Err(error) => return Err(error),
        }
        let started = Instant::now();
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return Ok(String::new());
            }
            if started.elapsed() > Duration::from_secs(180) {
                return Err(VoiceError::Timeout(180_000));
            }
            if run_until_cancelled(cancelled, tokio::time::sleep(query_interval))
                .await
                .is_none()
            {
                return Ok(String::new());
            }
            let Some(reply_res) = run_until_cancelled(
                cancelled,
                request(&client, base_url, "query", &config, &id)
                    .json(&json!({}))
                    .send(),
            )
            .await
            else {
                return Ok(String::new());
            };
            let reply = reply_res.map_err(|_| VoiceError::Connect("query failed".to_owned()))?;
            let code = check(&reply)?;
            match code.as_str() {
                "20000000" => {
                    let Some(body_res) =
                        run_until_cancelled(cancelled, reply.json::<Value>()).await
                    else {
                        return Ok(String::new());
                    };
                    let body = body_res
                        .map_err(|_| VoiceError::Protocol("invalid recognition response"))?;
                    return body
                        .pointer("/result/text")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .ok_or(VoiceError::Protocol("missing recognized text"));
                }
                "20000003" => return Ok(String::new()),
                _ => {}
            }
        }
    })
}

fn request(
    client: &reqwest::Client,
    base_url: &str,
    action: &str,
    config: &VolcengineConfig,
    id: &str,
) -> reqwest::RequestBuilder {
    client
        .post(format!("{base_url}/{action}"))
        .header("X-Api-Key", &config.api_key)
        .header("X-Api-Resource-Id", VolcengineConfig::FILE_2)
        .header("X-Api-Request-Id", id)
}

fn check(reply: &reqwest::Response) -> Result<String, VoiceError> {
    if !reply.status().is_success() {
        return Err(VoiceError::Rejected(reply.status().as_u16()));
    }
    let code = reply
        .headers()
        .get("X-Api-Status-Code")
        .and_then(|v| v.to_str().ok())
        .ok_or(VoiceError::Protocol("missing recognition status"))?;
    if !matches!(code, "20000000" | "20000001" | "20000002" | "20000003") {
        return Err(VoiceError::Server {
            code: code.parse().unwrap_or(0),
            message: "recognition request rejected".to_owned(),
        });
    }
    Ok(code.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicUsize;

    struct CapturedRequest {
        path: String,
        request_id: String,
        body: Value,
    }

    fn read_http_request(stream: &mut TcpStream) -> CapturedRequest {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        let header_end = loop {
            let n = stream.read(&mut chunk).unwrap();
            assert!(n > 0, "unexpected EOF reading headers");
            buf.extend_from_slice(&chunk[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut lines = header_text.lines();
        let request_line = lines.next().unwrap();
        let path = request_line.split_whitespace().nth(1).unwrap().to_owned();
        let mut content_length = 0usize;
        let mut request_id = String::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.trim().parse().unwrap();
                } else if name.eq_ignore_ascii_case("x-api-request-id") {
                    request_id = value.trim().to_owned();
                }
            }
        }
        while buf.len() < header_end + content_length {
            let n = stream.read(&mut chunk).unwrap();
            assert!(n > 0, "unexpected EOF reading body");
            buf.extend_from_slice(&chunk[..n]);
        }
        let body: Value =
            serde_json::from_slice(&buf[header_end..header_end + content_length]).unwrap();
        CapturedRequest {
            path,
            request_id,
            body,
        }
    }

    fn write_http_response(stream: &mut TcpStream, status: u16, api_code: &str, body: &str) {
        let reason = match status {
            200 => "OK",
            400 => "Bad Request",
            401 => "Unauthorized",
            _ => "Error",
        };
        let response = format!(
            "HTTP/1.1 {status} {reason}\r\nX-Api-Status-Code: {api_code}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(response.as_bytes()).unwrap();
    }

    fn sample_corpus() -> HotwordCorpus {
        HotwordCorpus::from_raw(&["猛人输入法".to_owned(), "SeedASR".to_owned()]).unwrap()
    }

    #[test]
    fn status_distinguishes_pending_auth_failure_and_completion() {
        let response = |status, code| {
            reqwest::Response::from(
                tungstenite::http::Response::builder()
                    .status(status)
                    .header("X-Api-Status-Code", code)
                    .body(Vec::<u8>::new())
                    .unwrap(),
            )
        };
        assert_eq!(
            super::check(&response(200, "20000001")).unwrap(),
            "20000001"
        );
        assert_eq!(
            super::check(&response(200, "20000000")).unwrap(),
            "20000000"
        );
        assert!(super::check(&response(401, "45000001")).is_err());
        assert!(super::check(&response(200, "45000001")).is_err());
    }

    #[test]
    fn wav_contains_rate_length_and_pcm() {
        let bytes = write_wav_pcm16(&[1, -2], 16000).unwrap();
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[24..28], &16000u32.to_le_bytes());
        assert_eq!(&bytes[40..44], &4u32.to_le_bytes());
        assert_eq!(&bytes[44..], &[1, 0, 254, 255]);
    }

    #[test]
    fn build_submit_body_omits_corpus_when_none_and_includes_when_some() {
        let config = VolcengineConfig::new("k", VolcengineConfig::FILE_2);
        let without = build_submit_body(&config, 16_000, "AA==", None);
        assert!(without["request"].get("corpus").is_none());
        assert_eq!(without["audio"]["data"].as_str(), Some("AA=="));

        let corpus = sample_corpus();
        let with = build_submit_body(&config, 16_000, "AA==", Some(&corpus));
        assert_eq!(
            with["request"]["corpus"]["context"].as_str(),
            Some(corpus.as_context_json())
        );
    }

    #[test]
    fn submit_45000001_and_http_400_retry_with_new_request_id_without_corpus() {
        for (first_status, first_code) in [(200u16, "45000001"), (400u16, "45000001")] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let captured = Arc::new(Mutex::new(Vec::<CapturedRequest>::new()));
            let captured_srv = Arc::clone(&captured);

            let server = std::thread::spawn(move || {
                for step in 0..3 {
                    let (mut stream, _) = listener.accept().unwrap();
                    let req = read_http_request(&mut stream);
                    captured_srv.lock().unwrap().push(req);
                    match step {
                        0 => write_http_response(&mut stream, first_status, first_code, "{}"),
                        1 => write_http_response(&mut stream, 200, "20000000", "{}"),
                        _ => write_http_response(
                            &mut stream,
                            200,
                            "20000000",
                            r#"{"result":{"text":"文件识别成功"}}"#,
                        ),
                    }
                }
            });

            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(Command::Audio(vec![42i16; 1600])).unwrap();
            tx.send(Command::Finish).unwrap();
            let out = recognize_with_endpoint(
                VolcengineConfig::new("k", VolcengineConfig::FILE_2),
                16_000,
                Some(sample_corpus()),
                rx,
                &AtomicBool::new(false),
                &AtomicBool::new(true),
                FileEndpoint {
                    base_url: &format!("http://{addr}"),
                    query_interval: Duration::from_millis(10),
                },
            )
            .unwrap();
            server.join().unwrap();

            assert_eq!(out, "文件识别成功");
            let reqs = captured.lock().unwrap();
            assert_eq!(reqs.len(), 3);
            assert_eq!(reqs[0].path, "/submit");
            assert_eq!(reqs[1].path, "/submit");
            assert_eq!(reqs[2].path, "/query");
            assert!(reqs[0].body["request"].get("corpus").is_some());
            assert!(reqs[1].body["request"].get("corpus").is_none());
            assert_eq!(reqs[0].body["audio"]["data"], reqs[1].body["audio"]["data"]);
            assert_ne!(reqs[0].request_id, reqs[1].request_id);
            assert_eq!(reqs[2].request_id, reqs[1].request_id);
        }
    }

    #[test]
    fn submit_401_and_query_failure_never_resubmit() {
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let hits = Arc::new(AtomicUsize::new(0));
            let hits_srv = Arc::clone(&hits);
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                hits_srv.fetch_add(1, Ordering::SeqCst);
                let _ = read_http_request(&mut stream);
                write_http_response(&mut stream, 401, "45000001", "{}");
            });

            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(Command::Audio(vec![1i16; 1600])).unwrap();
            tx.send(Command::Finish).unwrap();
            let err = recognize_with_endpoint(
                VolcengineConfig::new("k", VolcengineConfig::FILE_2),
                16_000,
                Some(sample_corpus()),
                rx,
                &AtomicBool::new(false),
                &AtomicBool::new(true),
                FileEndpoint {
                    base_url: &format!("http://{addr}"),
                    query_interval: Duration::from_millis(10),
                },
            )
            .unwrap_err();
            server.join().unwrap();
            assert!(matches!(err, VoiceError::Rejected(401)));
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        }

        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let submit_hits = Arc::new(AtomicUsize::new(0));
            let submit_hits_srv = Arc::clone(&submit_hits);
            let server = std::thread::spawn(move || {
                for step in 0..2 {
                    let (mut stream, _) = listener.accept().unwrap();
                    let req = read_http_request(&mut stream);
                    if req.path == "/submit" {
                        submit_hits_srv.fetch_add(1, Ordering::SeqCst);
                    }
                    if step == 0 {
                        write_http_response(&mut stream, 200, "20000000", "{}");
                    } else {
                        write_http_response(&mut stream, 200, "45000001", "{}");
                    }
                }
            });

            let (tx, rx) = std::sync::mpsc::channel();
            tx.send(Command::Audio(vec![1i16; 1600])).unwrap();
            tx.send(Command::Finish).unwrap();
            let err = recognize_with_endpoint(
                VolcengineConfig::new("k", VolcengineConfig::FILE_2),
                16_000,
                Some(sample_corpus()),
                rx,
                &AtomicBool::new(false),
                &AtomicBool::new(true),
                FileEndpoint {
                    base_url: &format!("http://{addr}"),
                    query_interval: Duration::from_millis(10),
                },
            )
            .unwrap_err();
            server.join().unwrap();
            assert!(matches!(
                err,
                VoiceError::Server {
                    code: 45_000_001,
                    ..
                }
            ));
            assert_eq!(submit_hits.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn file_mode_cancellation_prevents_and_aborts_upload() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let (in_flight_tx, in_flight_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 512];
            let _ = stream.read(&mut buf);
            in_flight_tx.send(()).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });

        let (tx1, rx1) = std::sync::mpsc::channel();
        tx1.send(super::Command::Audio(vec![100i16; 1600])).unwrap();
        tx1.send(super::Command::Finish).unwrap();
        let cancelled1 = AtomicBool::new(true);
        let finished1 = AtomicBool::new(true);
        let out1 = super::recognize_with_endpoint(
            super::VolcengineConfig::new("k", super::VolcengineConfig::FILE_2),
            16_000,
            None,
            rx1,
            &cancelled1,
            &finished1,
            FileEndpoint {
                base_url: &format!("http://{addr}"),
                query_interval: Duration::from_millis(10),
            },
        )
        .unwrap();
        assert!(out1.is_empty());
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let (tx2, rx2) = std::sync::mpsc::channel();
        tx2.send(super::Command::Audio(vec![100i16; 1600])).unwrap();
        tx2.send(super::Command::Finish).unwrap();
        let cancelled2 = Arc::new(AtomicBool::new(false));
        let finished2 = Arc::new(AtomicBool::new(true));
        let c2 = Arc::clone(&cancelled2);
        let f2 = Arc::clone(&finished2);
        let url = format!("http://{addr}");
        let worker = std::thread::spawn(move || {
            super::recognize_with_endpoint(
                super::VolcengineConfig::new("k", super::VolcengineConfig::FILE_2),
                16_000,
                None,
                rx2,
                &c2,
                &f2,
                FileEndpoint {
                    base_url: &url,
                    query_interval: Duration::from_millis(10),
                },
            )
        });
        in_flight_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let t0 = Instant::now();
        cancelled2.store(true, Ordering::Relaxed);
        let res2 = worker.join().unwrap().unwrap();
        assert!(res2.is_empty());
        assert!(t0.elapsed() < Duration::from_millis(150));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let _ = release_tx.send(());
        server.join().unwrap();
    }
}
