//! 用本地 HTTP 服务核验实际调用次数、间隔、取消与缓存；不消耗外部 API 用量。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use qingjian_core::{Prediction, PredictionKind, PredictionRequest};
use serde_json::Value;

use super::Worker;
use crate::chat_client::ChatClient;
use crate::config::PredictConfig;

fn request(sequence: u64, manual: bool) -> PredictionRequest {
    PredictionRequest {
        sequence,
        manual,
        kind: PredictionKind::Compose,
        before: String::new(),
        after: String::new(),
        pinyin: "kai'fa".into(),
        letters: "kaifa".into(),
        syllables: 2,
        candidates: Vec::new(),
        guess: String::new(),
        max_items: 2,
        want_sentence: false,
        text: String::new(),
        target_language: String::new(),
    }
}

fn with_worker(
    debounce_ms: u64,
    interval_ms: u64,
    status_code: u16,
    test: impl FnOnce(
        &tokio::sync::mpsc::UnboundedSender<Option<PredictionRequest>>,
        &mpsc::Receiver<Prediction>,
        &mpsc::Receiver<(Instant, Value)>,
    ),
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let stopped = Arc::new(AtomicBool::new(false));
    let stop = stopped.clone();
    let (calls_tx, calls) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let mut count = 0;
        while !stop.load(Ordering::Relaxed) {
            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(error) => panic!("accept: {error}"),
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            calls_tx
                .send((Instant::now(), serde_json::from_slice(&body).unwrap()))
                .unwrap();
            // 留出飞行窗口，让测试在首个请求返回前取消或替换排队的请求。
            std::thread::sleep(Duration::from_millis(40));
            count += 1;
            let status_code = if status_code == 400 && count > 1 {
                200
            } else {
                status_code
            };
            let (status, body) = if status_code == 200 {
                (
                    "200 OK",
                    serde_json::json!({
                        "id": "test", "object": "chat.completion", "created": 0,
                        "model": "test", "usage": {
                            "prompt_tokens": 678, "completion_tokens": 54, "total_tokens": 732,
                            "prompt_cache_hit_tokens": 384
                        }, "choices": [{"index": 0, "finish_reason": "stop",
                            "message": {"role": "assistant", "content":
                                r#"{"words":[{"text":"开发","pinyin":"kai fa"}],"sentence":"开发输入法"}"#}}]
                    }),
                )
            } else {
                (
                    if status_code == 400 {
                        "400 Bad Request"
                    } else if status_code == 401 {
                        "401 Unauthorized"
                    } else if status_code == 402 {
                        "402 Payment Required"
                    } else if status_code == 403 {
                        "403 Forbidden"
                    } else {
                        "500 Internal Server Error"
                    },
                    serde_json::json!({"error": {
                        "message": if status_code == 400 { "model always thinks; always think is required" } else { "test failure" }, "type": "invalid_request_error"
                    }}),
                )
            };
            let body = body.to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.shutdown(std::net::Shutdown::Write);
            let _ = stream.read(&mut [0u8; 1]);
        }
    });
    let config = PredictConfig {
        base_url: url,
        timeout_ms: 2000,
        ..PredictConfig::default()
    };
    let (requests, request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (response_tx, responses) = mpsc::channel();
    let worker = Worker::new(
        request_rx,
        response_tx,
        ChatClient::new(&config, "test".into()),
        Duration::from_millis(debounce_ms),
        Duration::from_millis(interval_ms),
    );
    let worker = std::thread::spawn(move || worker.run().unwrap());
    test(&requests, &responses, &calls);
    drop(requests);
    worker.join().unwrap();
    stopped.store(true, Ordering::Relaxed);
    server.join().unwrap();
}

#[test]
fn continued_typing_and_commit_cancel_pending_calls() {
    with_worker(150, 0, 200, |requests, _, calls| {
        for seq in 1..=10 {
            requests.send(Some(request(seq, false))).unwrap();
            std::thread::sleep(Duration::from_millis(10));
        }
        requests.send(None).unwrap();
        assert!(calls.recv_timeout(Duration::from_millis(200)).is_err());
        requests.send(Some(request(11, false))).unwrap();
        let (_, body) = calls.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(
            body["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains("kaifa")
        );
        requests.send(Some(request(12, false))).unwrap();
        requests.send(None).unwrap();
        assert!(calls.recv_timeout(Duration::from_millis(200)).is_err());
    });
}

#[test]
fn interval_keeps_only_latest_input_and_also_applies_after_failure() {
    for success in [true, false] {
        with_worker(
            30,
            300,
            if success { 200 } else { 500 },
            |requests, _, calls| {
                requests.send(Some(request(1, true))).unwrap();
                let (first, _) = calls.recv_timeout(Duration::from_secs(2)).unwrap();
                let mut newer = request(2, false);
                newer.letters = "ruanj".into();
                requests.send(Some(newer.clone())).unwrap();
                newer.sequence = 3;
                newer.letters = "ruanjian".into();
                newer.manual = true;
                requests.send(Some(newer)).unwrap();
                assert!(calls.recv_timeout(Duration::from_millis(150)).is_err());
                let (second, body) = calls.recv_timeout(Duration::from_secs(2)).unwrap();
                // worker 从发请求前计间隔，假服务器收到第一条可能晚几十毫秒（全量测试并行跑时更明显）
                assert!(second.duration_since(first) >= Duration::from_millis(200));
                let user = body["messages"][1]["content"].as_str().unwrap();
                assert!(user.contains("ruanjian"));
                assert_eq!(body["messages"].as_array().unwrap().len(), 2);
                assert!(calls.recv_timeout(Duration::from_millis(350)).is_err());
            },
        );
    }
}

#[test]
fn manual_request_skips_debounce_and_cached_reply_skips_interval() {
    with_worker(1000, 3000, 200, |requests, responses, calls| {
        requests.send(Some(request(1, true))).unwrap();
        calls.recv_timeout(Duration::from_millis(500)).unwrap();
        let first = responses.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!first.words.is_empty());
        requests.send(Some(request(2, true))).unwrap();
        let cached = responses.recv_timeout(Duration::from_millis(500)).unwrap();
        assert_eq!(cached.sequence, 2);
        assert_eq!(cached.words, first.words);
        assert!(calls.recv_timeout(Duration::from_millis(100)).is_err());
    });
}

#[test]
fn cancel_during_interval_prevents_a_second_network_call() {
    with_worker(0, 300, 200, |requests, responses, calls| {
        requests.send(Some(request(1, true))).unwrap();
        calls.recv_timeout(Duration::from_secs(2)).unwrap();
        let mut pending = request(2, true);
        pending.letters = "ruanjian".into();
        requests.send(Some(pending)).unwrap();
        responses.recv_timeout(Duration::from_secs(2)).unwrap();
        requests.send(None).unwrap();
        assert!(calls.recv_timeout(Duration::from_millis(400)).is_err());
    });
}

#[test]
fn account_failure_preserves_upstream_ten_minute_pause() {
    for status in [401, 402, 403] {
        with_worker(0, 0, status, |requests, _, calls| {
            requests.send(Some(request(1, true))).unwrap();
            calls.recv_timeout(Duration::from_secs(2)).unwrap();
            let mut next = request(2, true);
            next.letters = "ruanjian".into();
            requests.send(Some(next)).unwrap();
            assert!(calls.recv_timeout(Duration::from_millis(250)).is_err());
        });
    }
}

#[test]
fn thinking_rejection_keeps_the_explicit_single_fallback() {
    with_worker(0, 0, 400, |requests, responses, calls| {
        requests.send(Some(request(1, true))).unwrap();
        let (_, first) = calls.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(first.get("reasoning_effort").is_some());
        let (_, fallback) = calls.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(fallback.get("reasoning_effort").is_none());
        assert!(
            !responses
                .recv_timeout(Duration::from_secs(2))
                .unwrap()
                .words
                .is_empty()
        );
        assert!(calls.recv_timeout(Duration::from_millis(100)).is_err());
    });
}

#[test]
fn inflight_slow_request_aborts_under_50ms_on_cancel() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (in_flight_tx, in_flight_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 512];
        let _ = stream.read(&mut buf);
        in_flight_tx.send(()).unwrap();
        // 模拟半开慢响应：长久挂住连接
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
    });

    let config = PredictConfig {
        base_url: format!("http://{addr}"),
        timeout_ms: 5_000,
        ..PredictConfig::default()
    };
    let (requests, request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (response_tx, responses) = mpsc::channel();
    let worker = Worker::new(
        request_rx,
        response_tx,
        ChatClient::new(&config, "test".into()),
        Duration::ZERO,
        Duration::ZERO,
    );
    let worker_handle = std::thread::spawn(move || worker.run().unwrap());

    requests.send(Some(request(1, true))).unwrap();
    in_flight_rx.recv_timeout(Duration::from_secs(2)).unwrap();

    // 发出取消信号后，丢弃发送端并等待 worker 线程退出，验证 < 50ms 立即中止
    let started = Instant::now();
    requests.send(None).unwrap();
    drop(requests);
    worker_handle.join().unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(50),
        "cancel took {:?}",
        started.elapsed()
    );
    assert!(responses.try_recv().is_err());

    let _ = release_tx.send(());
    server.join().unwrap();
}

#[test]
fn newer_same_kind_request_preempts_half_open_slow_inflight_under_100ms() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (first_arrived_tx, first_arrived_rx) = mpsc::channel();
    let (release_hang_tx, release_hang_rx) = mpsc::channel();

    let server = std::thread::spawn(move || {
        // 第 1 条连接：正常秒回，完成首航验证
        {
            let (mut s0, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s0.read(&mut buf);
            let body = serde_json::json!({
                "id": "t0", "object": "chat.completion", "created": 0, "model": "test",
                "choices": [{"index": 0, "finish_reason": "stop",
                    "message": {"role": "assistant", "content":
                        r#"{"words":[{"text":"初始","pinyin":"chu shi"}]}"#}}]
            })
            .to_string();
            let _ = write!(
                s0,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = s0.shutdown(std::net::Shutdown::Write);
        }

        // 第 2 条连接：模拟半开慢服务挂死不回包（timeout_ms 高达 5000ms）
        let (mut hung_stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 1024];
        let _ = hung_stream.read(&mut buf);
        first_arrived_tx.send(()).unwrap();
        let hung_holder = std::thread::spawn(move || {
            let _ = release_hang_rx.recv_timeout(Duration::from_secs(5));
            drop(hung_stream);
        });

        // 第 3 条连接：被新请求抢占后立即发起的新连接，秒回最新候选
        let (mut fast_stream, _) = listener.accept().unwrap();
        fast_stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(&fast_stream);
        let mut length = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some((name, val)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = val.trim().parse().unwrap_or(0);
            }
        }
        let mut req_body = vec![0u8; length];
        reader.read_exact(&mut req_body).unwrap();
        let req_json: Value = serde_json::from_slice(&req_body).unwrap();
        assert!(
            req_json["messages"][1]["content"]
                .as_str()
                .unwrap()
                .contains("mengren")
        );

        let body = serde_json::json!({
            "id": "t2", "object": "chat.completion", "created": 0, "model": "test",
            "choices": [{"index": 0, "finish_reason": "stop",
                "message": {"role": "assistant", "content":
                    r#"{"words":[{"text":"猛人","pinyin":"meng ren"}]}"#}}]
        })
        .to_string();
        let _ = write!(
            fast_stream,
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = fast_stream.shutdown(std::net::Shutdown::Write);
        let _ = hung_holder.join();
    });

    let config = PredictConfig {
        base_url: format!("http://{addr}"),
        timeout_ms: 5_000,
        ..PredictConfig::default()
    };
    let (requests, request_rx) = tokio::sync::mpsc::unbounded_channel();
    let (response_tx, responses) = mpsc::channel();
    let worker = Worker::new(
        request_rx,
        response_tx,
        ChatClient::new(&config, "test".into()),
        Duration::ZERO,
        Duration::ZERO,
    );
    let worker_handle = std::thread::spawn(move || worker.run().unwrap());

    // 先完成首包
    let mut r0 = request(1, true);
    r0.letters = "chushi".into();
    r0.pinyin = "chu'shi".into();
    requests.send(Some(r0)).unwrap();
    assert_eq!(
        responses
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .sequence,
        1
    );

    // 发出请求 #2，落入半开慢连接
    let mut slow = request(2, true);
    slow.letters = "mengr".into();
    slow.pinyin = "meng'r".into();
    requests.send(Some(slow)).unwrap();
    first_arrived_rx
        .recv_timeout(Duration::from_secs(2))
        .unwrap();

    // 紧接着发出同类新请求 #3：必须立即抢占中止半开慢请求 #2，并在 < 100ms 内拿到 #3 的结果！
    let preempt_started = Instant::now();
    let mut newer = request(3, true);
    newer.letters = "mengren".into();
    newer.pinyin = "meng'ren".into();
    requests.send(Some(newer)).unwrap();

    let reply = responses
        .recv_timeout(Duration::from_secs(1))
        .expect("newer request must preempt hung request quickly");
    let elapsed = preempt_started.elapsed();
    assert!(
        elapsed < Duration::from_millis(100),
        "preemption took {elapsed:?}, expected < 100ms"
    );
    assert_eq!(reply.sequence, 3);
    assert_eq!(reply.words[0].text, "猛人");

    drop(requests);
    let _ = release_hang_tx.send(());
    worker_handle.join().unwrap();
    server.join().unwrap();
}
