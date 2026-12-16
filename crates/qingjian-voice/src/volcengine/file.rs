//! 录音文件识别 2.0：录音留在内存，说完后上传，按任务编号查询结果。

use super::{VolcengineConfig, command::Command};
use crate::VoiceError;
use base64::{Engine, engine::general_purpose::STANDARD};
use qingjian_core::TranscriptEvent;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{Receiver, RecvTimeoutError, Sender},
};
use std::time::{Duration, Instant};

pub fn run(
    config: VolcengineConfig,
    rate: u32,
    commands: Receiver<Command>,
    events: Sender<TranscriptEvent>,
    cancelled: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
) {
    let result = recognize_with_endpoint(
        config,
        rate,
        commands,
        &cancelled,
        &finished,
        "https://openspeech.bytedance.com/api/v3/auc/bigmodel",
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

async fn run_until_cancelled<T, F>(cancelled: &AtomicBool, fut: F) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    let mut fut = std::pin::pin!(fut);
    let mut tick = std::pin::pin!(tokio::time::sleep(Duration::from_millis(15)));
    std::future::poll_fn(|cx| {
        if cancelled.load(Ordering::Relaxed) {
            return std::task::Poll::Ready(None);
        }
        if let std::task::Poll::Ready(val) = fut.as_mut().poll(cx) {
            return std::task::Poll::Ready(Some(val));
        }
        while tick.as_mut().poll(cx).is_ready() {
            if cancelled.load(Ordering::Relaxed) {
                return std::task::Poll::Ready(None);
            }
            tick.as_mut()
                .reset(tokio::time::Instant::now() + Duration::from_millis(15));
        }
        std::task::Poll::Pending
    })
    .await
}

fn recognize_with_endpoint(
    config: VolcengineConfig,
    rate: u32,
    commands: Receiver<Command>,
    cancelled: &AtomicBool,
    finished: &AtomicBool,
    base_url: &str,
) -> Result<String, VoiceError> {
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
        let id = uuid::Uuid::new_v4().to_string();
        let body = json!({"user":{"uid":"mengren"},"audio":{"data": STANDARD.encode(wav(&samples, rate)), "format":"wav", "rate":rate, "bits":16, "channel":1},"request":{"model_name":"bigmodel", "enable_itn":true,"enable_punc":config.punctuation}});
        let Some(submit_res) = run_until_cancelled(
            cancelled,
            request(&client, base_url, "submit", &config, &id)
                .header("X-Api-Sequence", "-1")
                .json(&body)
                .send(),
        )
        .await
        else {
            return Ok(String::new());
        };
        let submit = submit_res.map_err(|_| VoiceError::Connect("submission failed".to_owned()))?;
        check(&submit)?;
        let started = Instant::now();
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return Ok(String::new());
            }
            if started.elapsed() > Duration::from_secs(180) {
                return Err(VoiceError::Timeout(180_000));
            }
            if run_until_cancelled(cancelled, tokio::time::sleep(Duration::from_secs(2)))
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
                    let Some(body_res) = run_until_cancelled(cancelled, reply.json::<Value>()).await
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

fn wav(samples: &[i16], rate: u32) -> Vec<u8> {
    let length = (samples.len() * 2) as u32;
    let mut bytes = Vec::with_capacity(length as usize + 44);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(length + 36).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 2).to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&length.to_le_bytes());
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;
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
        let bytes = super::wav(&[1, -2], 16000);
        assert_eq!(&bytes[..4], b"RIFF");
        assert_eq!(&bytes[24..28], &16000u32.to_le_bytes());
        assert_eq!(&bytes[40..44], &4u32.to_le_bytes());
        assert_eq!(&bytes[44..], &[1, 0, 254, 255]);
    }

    #[test]
    fn file_mode_cancellation_prevents_and_aborts_upload() {
        use std::io::Read;
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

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

        // 场景 1：Finish 前已取消 -> 绝不发起 submit 上传
        let (tx1, rx1) = std::sync::mpsc::channel();
        tx1.send(super::Command::Audio(vec![100i16; 1600])).unwrap();
        tx1.send(super::Command::Finish).unwrap();
        let cancelled1 = AtomicBool::new(true);
        let finished1 = AtomicBool::new(true);
        let out1 = super::recognize_with_endpoint(
            super::VolcengineConfig::new("k", super::VolcengineConfig::FILE_2),
            16_000,
            rx1,
            &cancelled1,
            &finished1,
            &format!("http://{addr}"),
        )
        .unwrap();
        assert!(out1.is_empty());
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // 场景 2：submit 飞行中途取消 -> 立即中止退出且不再发 query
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
                rx2,
                &c2,
                &f2,
                &url,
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
