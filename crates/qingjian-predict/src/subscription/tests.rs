//! 会员订阅流式请求与增量响应解析测试。

use super::{SubscriptionError, parse_stream, request, text_delta};

#[test]
fn subscription_request_is_streaming_and_stateless() {
    let body = request("model", "translate", "你好");
    assert_eq!(body["stream"], true);
    assert_eq!(body["store"], false);
    assert_eq!(body["instructions"], "translate");
    assert_eq!(body["input"][0]["role"], "user");
    assert_eq!(body["input"][0]["content"], "你好");
    for field in ["temperature", "max_output_tokens", "background"] {
        assert!(body.get(field).is_none());
    }
}

#[test]
fn extracts_only_text_deltas() {
    assert_eq!(
        text_delta(r#"{"type":"response.output_text.delta","delta":"你好"}"#).unwrap(),
        Some("你好".to_owned())
    );
    assert_eq!(
        text_delta(r#"{"type":"response.completed"}"#).unwrap(),
        None
    );
    assert!(text_delta("not json").is_err());
}

#[test]
fn requires_completion_and_preserves_failure_code() {
    let delta = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"你好\"}\r\n\r\n";
    assert!(matches!(
        parse_stream(delta.as_bytes()),
        Err(SubscriptionError::Incomplete)
    ));
    let success = format!("{delta}data: {{\"type\":\"response.completed\"}}\n\n");
    assert_eq!(parse_stream(success.as_bytes()).unwrap(), "你好");
    let fail = format!(
        "{delta}data: {{\"type\":\"response.failed\",\"response\":{{\"error\":{{\"code\":\"subscription_sharing_usage_limit_exceeded\"}}}}}}\n\n"
    );
    assert!(
        matches!(parse_stream(fail.as_bytes()), Err(SubscriptionError::ResponseFailed(code)) if code == "subscription_sharing_usage_limit_exceeded")
    );
}

#[test]
fn access_token_refresh_does_not_hold_store_lock_and_coalesces_concurrent_waiters() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct MemStore {
        account: Mutex<super::Account>,
        locked: Arc<std::sync::atomic::AtomicBool>,
    }

    struct FlagGuard(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for FlagGuard {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }

    impl super::CredentialStore for MemStore {
        fn lock(&self) -> Result<Box<dyn Send>, String> {
            assert!(!self.locked.swap(true, Ordering::SeqCst));
            Ok(Box::new(FlagGuard(Arc::clone(&self.locked))))
        }

        fn load(&self) -> Result<super::Account, String> {
            let a = self.account.lock().unwrap();
            Ok(super::Account {
                client_id: a.client_id.clone(),
                subject: a.subject.clone(),
                email: a.email.clone(),
                access_token: a.access_token.clone(),
                refresh_token: a.refresh_token.clone(),
                id_token: a.id_token.clone(),
                expires_at: a.expires_at,
                scope: a.scope.clone(),
            })
        }

        fn save(&self, account: &super::Account) -> Result<(), String> {
            let mut a = self.account.lock().unwrap();
            a.access_token = account.access_token.clone();
            a.refresh_token = account.refresh_token.clone();
            a.id_token = account.id_token.clone();
            a.expires_at = account.expires_at;
            a.scope = account.scope.clone();
            Ok(())
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (gate_tx, gate_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        use std::io::BufRead;
        let (mut stream, _) = listener.accept().unwrap();
        hits_srv.fetch_add(1, Ordering::SeqCst);
        let mut reader = std::io::BufReader::new(&stream);
        let mut content_len = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some((name, val)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_len = val.trim().parse().unwrap_or(0);
            }
        }
        if content_len > 0 {
            let mut body_buf = vec![0u8; content_len];
            let _ = reader.read_exact(&mut body_buf);
        }
        entered_tx.send(()).unwrap();
        gate_rx.recv().unwrap();
        let body = serde_json::json!({
            "access_token": "new-access",
            "refresh_token": "new-refresh",
            "id_token": "id",
            "token_type": "Bearer",
            "expires_in": 3600,
            "scope": "openid chatgpt.tokens.use.direct"
        })
        .to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let _ = stream.flush();
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let _ = stream.read(&mut [0u8; 1]);
    });

    let store = Arc::new(MemStore {
        account: Mutex::new(super::Account {
            client_id: "cid".into(),
            subject: "sub".into(),
            email: None,
            access_token: "old".into(),
            refresh_token: "old-refresh".into(),
            id_token: "id".into(),
            expires_at: 0,
            scope: "chatgpt.tokens.use.direct".into(),
        }),
        locked: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let endpoint = format!("http://{addr}/token");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let f1 = super::access_token_from(store.as_ref(), &client, &endpoint);
        let f2 = super::access_token_from(store.as_ref(), &client, &endpoint);
        tokio::pin!(f1, f2);
        let mut res1 = None;
        let mut res2 = None;
        let mut released = false;
        loop {
            tokio::select! {
                r = &mut f1, if res1.is_none() => { res1 = Some(r); }
                r = &mut f2, if res2.is_none() => { res2 = Some(r); }
                _ = tokio::time::sleep(std::time::Duration::from_millis(5)), if !released => {
                    if entered_rx.try_recv().is_ok() {
                        // 刷新网络请求挂起期间，store 锁必须完全可用（绝不持锁 I/O）
                        assert!(!store.locked.load(Ordering::SeqCst));
                        gate_tx.send(()).unwrap();
                        released = true;
                    }
                }
            }
            if res1.is_some() && res2.is_some() {
                break;
            }
        }
        assert_eq!(res1.unwrap().unwrap(), "new-access");
        assert_eq!(res2.unwrap().unwrap(), "new-access");
    });
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    server.join().unwrap();
}

#[test]
fn waiter_detects_aba_inflight_replacement_and_rebinds_to_new_flight() {
    use std::io::{BufRead, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct SimpleStore(Mutex<super::Account>);
    impl super::CredentialStore for SimpleStore {
        fn load(&self) -> Result<super::Account, String> {
            let a = self.0.lock().unwrap();
            Ok(super::Account {
                client_id: a.client_id.clone(),
                subject: a.subject.clone(),
                email: a.email.clone(),
                access_token: a.access_token.clone(),
                refresh_token: a.refresh_token.clone(),
                id_token: a.id_token.clone(),
                expires_at: a.expires_at,
                scope: a.scope.clone(),
            })
        }

        fn save(&self, account: &super::Account) -> Result<(), String> {
            let mut a = self.0.lock().unwrap();
            a.access_token = account.access_token.clone();
            a.refresh_token = account.refresh_token.clone();
            a.expires_at = account.expires_at;
            Ok(())
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (b_release_tx, b_release_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = std::io::BufReader::new(&stream);
        let mut content_len = 0usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some((name, val)) = line.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_len = val.trim().parse().unwrap_or(0);
            }
        }
        if content_len > 0 {
            let mut body_buf = vec![0u8; content_len];
            let _ = reader.read_exact(&mut body_buf);
        }
        b_release_rx.recv().unwrap();
        let body = serde_json::json!({
            "access_token": "aba-recovered-token",
            "refresh_token": "new-refresh",
            "id_token": "id",
            "token_type": "Bearer",
            "expires_in": 3600,
            "scope": "openid chatgpt.tokens.use.direct"
        })
        .to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let _ = stream.flush();
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let _ = stream.read(&mut [0u8; 1]);
    });

    let store = SimpleStore(Mutex::new(super::Account {
        client_id: "cid".into(),
        subject: "sub".into(),
        email: None,
        access_token: "expired".into(),
        refresh_token: "old-refresh".into(),
        id_token: "id".into(),
        expires_at: 0,
        scope: "chatgpt.tokens.use.direct".into(),
    }));
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let endpoint = format!("http://{addr}/token");

    // 构造 ABA 现场：先放入旧飞行实例 notify_a（模拟 Waiter 刚读到 notify_a），
    // 但在 Waiter enable/check 前，旧飞行已结束唤醒过一次并被新飞行 notify_b 替换。
    let stale_notify_a = Arc::new(tokio::sync::Notify::new());
    let state = Mutex::new(super::RefreshState::InFlight(Arc::clone(&stale_notify_a)));

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let waiter = super::access_token_with_state(&store, &client, &endpoint, &state, true);
        tokio::pin!(waiter);

        // 1. 让 waiter 真正执行到锁内拿到 stale_notify_a，并停在 enable() 之前的 yield 点
        assert!(futures_poll_once(waiter.as_mut()).is_none());

        // 2. 在 waiter 尚未 enable() 的窗口内完成 ABA 切换：notify_a 结束退场 -> leader_b 进场换成 notify_b
        stale_notify_a.notify_waiters();
        *state.lock().unwrap() = super::RefreshState::Idle;

        let leader_b =
            super::access_token_with_state(&store, &client, &endpoint, &state, false);
        tokio::pin!(leader_b);
        assert!(futures_poll_once(leader_b.as_mut()).is_none());

        let notify_b = match &*state.lock().unwrap() {
            super::RefreshState::InFlight(n) => Arc::clone(n),
            super::RefreshState::Idle => panic!("expected leader_b in flight"),
        };
        assert!(!Arc::ptr_eq(&stale_notify_a, &notify_b));

        // 3. 推进 waiter：它必须通过 Arc::ptr_eq 发现 stale_notify_a != notify_b 并重绑到 notify_b（旧代码在此永久死锁）
        assert!(futures_poll_once(waiter.as_mut()).is_none());

        // 4. 放行服务端，验证 leader_b 与 waiter 双双唤醒拿到新 token
        b_release_tx.send(()).unwrap();
        let (rb, rw) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(&mut leader_b, &mut waiter)
        })
        .await
        .expect("waiter must not lose wakeup across ABA flight replacement");
        assert_eq!(rb.unwrap(), "aba-recovered-token");
        assert_eq!(rw.unwrap(), "aba-recovered-token");
    });
    server.join().unwrap();
}

fn futures_poll_once<F: std::future::Future>(
    mut fut: std::pin::Pin<&mut F>,
) -> Option<F::Output> {
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    match fut.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(val) => Some(val),
        std::task::Poll::Pending => None,
    }
}
