//! 有界短握手池（8 线程，`256 KiB` 栈）：在 5 秒总截止时间内完成 `/healthz` 或 WebSocket 握手与路由移交。

use super::bridge::{BridgeHandle, BridgePair};
use super::broker::{
    Broker, MAX_BRIDGE_PAIRS, MAX_PENDING, PENDING_TTL, PendingSession, SlotGuard,
    THREAD_STACK_BYTES,
};
use super::io_wait::DeadlineStream;
use super::register::RegisterHandle;
use crate::service::lock;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};

const HANDSHAKE_WORKERS: usize = 8;
const HANDSHAKE_QUEUE_LIMIT: usize = 32;
const MAX_HEALTH_REQUEST_BYTES: usize = 8192;

pub(super) fn token_matches(actual: &str, expected: &str) -> bool {
    use sha2::{Digest, Sha256};
    let a = Sha256::digest(actual.as_bytes());
    let b = Sha256::digest(expected.as_bytes());
    a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (*x ^ y)) == 0
}

fn error_response(status: u16, body: &str) -> ErrorResponse {
    let mut res = tungstenite::http::Response::new(Some(body.to_owned()));
    *res.status_mut() = tungstenite::http::StatusCode::from_u16(status)
        .unwrap_or(tungstenite::http::StatusCode::INTERNAL_SERVER_ERROR);
    res.headers_mut().insert(
        tungstenite::http::header::CONTENT_TYPE,
        tungstenite::http::HeaderValue::from_static("application/json"),
    );
    res
}

struct QueueState {
    jobs: VecDeque<DeadlineStream>,

    closed: bool,
}

#[derive(Clone)]
struct HandshakeContext {
    token: Arc<str>,

    broker: Arc<Broker>,

    register: RegisterHandle,

    bridge: BridgeHandle,
}

pub(super) struct HandshakePool {
    queue: Arc<(Mutex<QueueState>, Condvar)>,

    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl HandshakePool {
    pub fn spawn(
        token: String,
        broker: Arc<Broker>,
        register: RegisterHandle,
        bridge: BridgeHandle,
    ) -> std::io::Result<Self> {
        let queue = Arc::new((
            Mutex::new(QueueState {
                jobs: VecDeque::with_capacity(HANDSHAKE_QUEUE_LIMIT),
                closed: false,
            }),
            Condvar::new(),
        ));
        let context = HandshakeContext {
            token: Arc::from(token),
            broker,
            register,
            bridge,
        };
        let mut workers = Vec::with_capacity(HANDSHAKE_WORKERS);
        for index in 0..HANDSHAKE_WORKERS {
            let shared_queue = queue.clone();
            let ctx = context.clone();
            match std::thread::Builder::new()
                .name(format!("relay-hs-{index}"))
                .stack_size(THREAD_STACK_BYTES)
                .spawn(move || worker_loop(&shared_queue, &ctx))
            {
                Ok(handle) => workers.push(handle),
                Err(err) => {
                    let (mutex, cvar) = &*queue;
                    lock(mutex).closed = true;
                    cvar.notify_all();
                    for worker in workers {
                        let _ = worker.join();
                    }
                    return Err(err);
                }
            }
        }
        Ok(Self {
            queue,
            workers: Mutex::new(workers),
        })
    }

    pub fn submit(&self, stream: DeadlineStream) -> bool {
        let (mutex, cvar) = &*self.queue;
        let mut state = lock(mutex);
        if state.closed || state.jobs.len() >= HANDSHAKE_QUEUE_LIMIT {
            return false;
        }
        state.jobs.push_back(stream);
        drop(state);
        cvar.notify_one();
        true
    }

    pub fn shutdown(&self) {
        let (mutex, cvar) = &*self.queue;
        {
            let mut state = lock(mutex);
            state.closed = true;
            state.jobs.clear();
        }
        cvar.notify_all();
        let handles: Vec<_> = lock(&self.workers).drain(..).collect();
        for worker in handles {
            let _ = worker.join();
        }
    }
}

fn worker_loop(queue: &(Mutex<QueueState>, Condvar), ctx: &HandshakeContext) {
    let (mutex, cvar) = queue;
    loop {
        let job = {
            let mut state = lock(mutex);
            while state.jobs.is_empty() && !state.closed {
                state = match cvar.wait(state) {
                    Ok(guard) => guard,
                    Err(poisoned) => poisoned.into_inner(),
                };
            }
            if state.closed {
                return;
            }
            state.jobs.pop_front()
        };
        if let Some(stream) = job {
            handle_connection(stream, ctx);
        }
    }
}

enum Route {
    Register(String),

    Connect { source: String, target: String },

    Accept { target: String, session: String },
}

fn parse_route(raw: &str) -> Option<Route> {
    let parts: Vec<&str> = raw.split('/').collect();
    match parts.as_slice() {
        ["register", id] if crate::relay::valid_id(id) => Some(Route::Register((*id).to_owned())),
        ["connect", source, target]
            if crate::relay::valid_id(source)
                && crate::relay::valid_id(target)
                && source != target =>
        {
            Some(Route::Connect {
                source: (*source).to_owned(),
                target: (*target).to_owned(),
            })
        }
        ["accept", target, session]
            if crate::relay::valid_id(target) && crate::relay::valid_id(session) =>
        {
            Some(Route::Accept {
                target: (*target).to_owned(),
                session: (*session).to_owned(),
            })
        }
        _ => None,
    }
}

fn serve_plain_healthz(mut stream: DeadlineStream, broker: &Broker) {
    let mut request = Vec::with_capacity(256);
    while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
        let mut chunk = [0u8; 1024];
        let Ok(count) = stream.read(&mut chunk) else {
            return;
        };
        if count == 0 || request.len() + count > MAX_HEALTH_REQUEST_BYTES {
            return;
        }
        request.extend_from_slice(&chunk[..count]);
    }
    let body = format!("{{\"ok\":true,\"online\":{}}}", broker.online_count());
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    if stream.write_all(reply.as_bytes()).is_err() || stream.flush().is_err() {
        return;
    }
    stream.shutdown_write();
    #[cfg(windows)]
    if let Ok(Some(rem)) = stream.remaining() {
        // Windows 立即 close 可能在客户端尚未读完时发送 TCP RST；在剩余截止时间内做一次短促 EOF 等待。
        let wait = rem.min(std::time::Duration::from_millis(200));
        let _ = stream.tcp().set_read_timeout(Some(wait));
        let mut sink = [0u8; 1];
        let _ = Read::read(&mut stream.tcp(), &mut sink);
    }
}

// tungstenite 的握手回调签名规定直接按值返回 HTTP `ErrorResponse`，无法在此处装箱。
#[allow(clippy::result_large_err)]
fn handle_connection(stream: DeadlineStream, ctx: &HandshakeContext) {
    if stream.prefetched_bytes().starts_with(b"GET /healthz ") {
        serve_plain_healthz(stream, &ctx.broker);
        return;
    }
    let limits = tungstenite::protocol::WebSocketConfig::default()
        .write_buffer_size(0)
        .max_write_buffer_size(2 * crate::relay::MAX_FRAME + 1024)
        .max_message_size(Some(crate::relay::MAX_FRAME))
        .max_frame_size(Some(crate::relay::MAX_FRAME));
    let expected_bearer = format!("Bearer {}", ctx.token);
    let mut parsed_route: Option<Route> = None;
    let accepted = tungstenite::accept_hdr_with_config(
        stream,
        |request: &Request, reply: Response| {
            if request.uri().path() == "/healthz" {
                return Err(error_response(
                    200,
                    &format!("{{\"ok\":true,\"online\":{}}}", ctx.broker.online_count()),
                ));
            }
            let auth = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            if !token_matches(auth, &expected_bearer) {
                return Err(error_response(401, "{\"error\":\"unauthorized\"}"));
            }
            if request.uri().query().is_some() {
                return Err(error_response(400, "{}"));
            }
            let suffix = request
                .uri()
                .path()
                .strip_prefix("/v1/clipboard/")
                .unwrap_or_default();
            let Some(route) = parse_route(suffix) else {
                return Err(error_response(404, "{}"));
            };
            parsed_route = Some(route);
            Ok(reply)
        },
        Some(limits),
    );
    let Ok(socket) = accepted else {
        return;
    };
    let Some(route) = parsed_route else {
        return;
    };
    dispatch_route(route, socket, ctx);
}

fn dispatch_route(
    route: Route,
    socket: tungstenite::WebSocket<DeadlineStream>,
    ctx: &HandshakeContext,
) {
    match route {
        Route::Register(id) => {
            let _ = ctx.register.register(id, socket);
        }
        Route::Connect { source, target } => {
            let now = Instant::now();
            ctx.broker.sweep_expired_pending(now);
            if !ctx.broker.are_both_online(&source, &target) {
                return;
            }
            let Some(slot) = SlotGuard::try_acquire(&ctx.broker.pending_slots, MAX_PENDING) else {
                return;
            };
            let Ok(identity) = crate::Identity::generate() else {
                return;
            };
            let session = identity.device_id();
            let staged = ctx.broker.stage_pending(
                session.clone(),
                PendingSession {
                    target: target.clone(),
                    caller: socket,
                    expires_at: now + PENDING_TTL,
                    _slot: slot,
                },
            );
            if ctx.register.notify_incoming(target, session) {
                staged.commit();
            }
        }
        Route::Accept { target, session } => {
            let now = Instant::now();
            let Some(pending) = ctx.broker.take_matching_pending(&session, &target, now) else {
                return;
            };
            let Some(slot) = SlotGuard::try_acquire(&ctx.broker.bridge_slots, MAX_BRIDGE_PAIRS)
            else {
                return;
            };
            let _ = ctx.bridge.bridge(BridgePair {
                caller: pending.caller,
                callee: socket,
                slot,
            });
        }
    }
}
