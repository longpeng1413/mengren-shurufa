//! 一段识别的后台线程：连上、发配置、边收录音边发包、收结果交回去。

use std::io::{ErrorKind, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::{Duration, Instant};

use qingjian_core::TranscriptEvent;
use serde_json::json;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::{HandshakeError, Message, WebSocket};

use super::VolcengineConfig;
use super::command::Command;
use super::hotwords::{HotwordCorpus, is_corpus_param_rejection};
use super::protocol::{self, Incoming};
use super::reply::Reply;
use crate::VoiceError;
use crate::tls::{self, TlsStream};

/// 线程入口：出错时（不是被取消的）交回一句给用户看的话。
pub fn run(
    config: VolcengineConfig,
    sample_rate: u32,
    corpus: Option<HotwordCorpus>,
    commands: Receiver<Command>,
    events: Sender<TranscriptEvent>,
    cancelled: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
) {
    Stream::new(sample_rate, commands, events, cancelled, finished)
        .run_and_report(&config, corpus, connect);
}

trait StreamIo: Read + Write {
    fn set_poll_timeout(&self, timeout: Option<Duration>) -> Result<(), VoiceError>;
}

impl StreamIo for TlsStream {
    fn set_poll_timeout(&self, timeout: Option<Duration>) -> Result<(), VoiceError> {
        self.get_ref()
            .set_read_timeout(timeout)
            .map_err(|error| VoiceError::Connect(error.to_string()))
    }
}

#[cfg(test)]
impl StreamIo for std::net::TcpStream {
    fn set_poll_timeout(&self, timeout: Option<Duration>) -> Result<(), VoiceError> {
        self.set_read_timeout(timeout)
            .map_err(|error| VoiceError::Connect(error.to_string()))
    }
}

struct Stream {
    sample_rate: u32,

    commands: Receiver<Command>,

    events: Sender<TranscriptEvent>,

    cancelled: Arc<AtomicBool>,

    finished: Arc<AtomicBool>,

    last_text: String,
}

impl Stream {
    fn new(
        sample_rate: u32,
        commands: Receiver<Command>,
        events: Sender<TranscriptEvent>,
        cancelled: Arc<AtomicBool>,
        finished: Arc<AtomicBool>,
    ) -> Self {
        Self {
            sample_rate,
            commands,
            events,
            cancelled,
            finished,
            last_text: String::new(),
        }
    }

    fn run_and_report<S, F>(
        mut self,
        config: &VolcengineConfig,
        corpus: Option<HotwordCorpus>,
        connector: F,
    ) where
        S: StreamIo,
        F: FnMut(&VolcengineConfig) -> Result<WebSocket<S>, VoiceError>,
    {
        if let Err(error) = self.run(config, corpus, connector) {
            if self.cancelled.load(Ordering::Relaxed) {
                return;
            }
            tracing::warn!("Voice recognition request failed");
            let _ = self.events.send(TranscriptEvent::Error(error.describe()));
        }
    }
}

enum CorpusPhase {
    Confirmed,
    Probing {
        replay_buffer: Vec<i16>,
        replay_limit: usize,
    },
}

impl CorpusPhase {
    fn is_probing(&self) -> bool {
        matches!(self, Self::Probing { .. })
    }

    fn record_sent(&mut self, samples: &[i16]) {
        if let Self::Probing {
            replay_buffer,
            replay_limit,
        } = self
        {
            if replay_buffer.len().saturating_add(samples.len()) >= *replay_limit {
                *self = Self::Confirmed;
            } else {
                replay_buffer.extend_from_slice(samples);
            }
        }
    }

    fn confirm(&mut self) {
        *self = Self::Confirmed;
    }
}

struct SessionState {
    active_corpus: Option<HotwordCorpus>,
    pending: Vec<i16>,
    finish_received: bool,
    phase: CorpusPhase,
}

pub(super) fn validate_sample_rate(sample_rate: u32) -> Result<(), VoiceError> {
    if !(1_000..=192_000).contains(&sample_rate) {
        return Err(VoiceError::Protocol("sample rate out of range"));
    }
    Ok(())
}

pub(super) fn packet_samples(sample_rate: u32) -> usize {
    (sample_rate as usize * PACKET_MS / 1000).max(1)
}

impl Stream {
    fn run<S, F>(
        &mut self,
        config: &VolcengineConfig,
        corpus: Option<HotwordCorpus>,
        mut connector: F,
    ) -> Result<(), VoiceError>
    where
        S: StreamIo,
        F: FnMut(&VolcengineConfig) -> Result<WebSocket<S>, VoiceError>,
    {
        validate_sample_rate(self.sample_rate)?;
        let phase = if corpus.is_some() {
            CorpusPhase::Probing {
                replay_buffer: Vec::new(),
                replay_limit: self.sample_rate as usize * 2,
            }
        } else {
            CorpusPhase::Confirmed
        };
        let mut state = SessionState {
            active_corpus: corpus,
            pending: Vec::new(),
            finish_received: false,
            phase,
        };
        loop {
            if self.cancelled.load(Ordering::Relaxed) {
                return Ok(());
            }
            match self.run_connection(config, &mut connector, &mut state) {
                Ok(()) => return Ok(()),
                Err(error) => {
                    if self.cancelled.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    if state.active_corpus.is_some()
                        && is_corpus_param_rejection(&error)
                        && let CorpusPhase::Probing {
                            mut replay_buffer, ..
                        } = std::mem::replace(&mut state.phase, CorpusPhase::Confirmed)
                    {
                        tracing::warn!(
                            %error,
                            "volcengine stream rejected hotword corpus, retrying without hotwords"
                        );
                        state.active_corpus = None;
                        replay_buffer.append(&mut state.pending);
                        state.pending = replay_buffer;
                        continue;
                    }
                    return Err(error);
                }
            }
        }
    }

    fn run_connection<S, F>(
        &mut self,
        config: &VolcengineConfig,
        connector: &mut F,
        state: &mut SessionState,
    ) -> Result<(), VoiceError>
    where
        S: StreamIo,
        F: FnMut(&VolcengineConfig) -> Result<WebSocket<S>, VoiceError>,
    {
        let mut socket = connector(config)?;
        socket.get_ref().set_poll_timeout(Some(POLL))?;
        let request = build_request(config, self.sample_rate, state.active_corpus.as_ref());
        send_frame(
            &mut socket,
            Message::binary(protocol::full_request(request.as_bytes())),
            state.phase.is_probing(),
        )?;

        let packet = packet_samples(self.sample_rate);
        let max_pending = (self.sample_rate as usize * 4).max(packet * 2);
        let mut sequence = 2;
        let mut deadline: Option<Instant> = None;
        loop {
            if self.cancelled.load(Ordering::Relaxed) {
                let _ = socket.close(None);
                return Ok(());
            }
            if deadline.is_none() {
                if !state.finish_received {
                    loop {
                        match self.commands.try_recv() {
                            Ok(Command::Audio(samples)) => {
                                state.pending.extend_from_slice(&samples);
                                if state.pending.len() > max_pending {
                                    let drop_n = state.pending.len() - max_pending;
                                    state.pending.drain(..drop_n);
                                }
                            }
                            Ok(Command::Finish) => {
                                state.finish_received = true;
                                break;
                            }
                            Err(TryRecvError::Empty) => {
                                if self.finished.load(Ordering::Acquire) {
                                    state.finish_received = true;
                                }
                                break;
                            }
                            Err(TryRecvError::Disconnected) => return Ok(()),
                        }
                    }
                }
                while state.pending.len() >= packet {
                    let chunk: Vec<i16> = state.pending.drain(..packet).collect();
                    state.phase.record_sent(&chunk);
                    send_frame(
                        &mut socket,
                        Message::binary(protocol::audio(sequence, &pcm(&chunk), false)),
                        state.phase.is_probing(),
                    )?;
                    sequence += 1;
                }
                if state.finish_received {
                    let tail = std::mem::take(&mut state.pending);
                    state.phase.record_sent(&tail);
                    send_frame(
                        &mut socket,
                        Message::binary(protocol::audio(sequence, &pcm(&tail), true)),
                        state.phase.is_probing(),
                    )?;
                    deadline = Some(Instant::now() + FINAL_TIMEOUT);
                }
            }
            match socket.read() {
                Ok(Message::Binary(frame)) => match protocol::parse(&frame)? {
                    Incoming::Response { last, payload } => {
                        state.phase.confirm();
                        let reply: Reply = serde_json::from_slice(&payload).unwrap_or_default();
                        if last {
                            let text = reply.text().to_owned();
                            let _ = self.events.send(TranscriptEvent::Final(text));
                            let _ = socket.close(None);
                            return Ok(());
                        }
                        if reply.text() != self.last_text {
                            reply.text().clone_into(&mut self.last_text);
                            let text = self.last_text.clone();
                            let _ = self.events.send(TranscriptEvent::Partial(text));
                        }
                    }
                    Incoming::Error { code, message } => {
                        let _ = socket.close(None);
                        return Err(VoiceError::Server { code, message });
                    }
                    Incoming::Other => {}
                },
                Ok(Message::Close(_)) => return Err(VoiceError::Closed),
                Ok(_) => {}
                Err(tungstenite::Error::Io(error))
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                Err(error) => return Err(error.into()),
            }
            if deadline.is_some_and(|deadline| Instant::now() > deadline) {
                return Err(VoiceError::Timeout(FINAL_TIMEOUT.as_millis() as u64));
            }
        }
    }
}

fn send_frame<S: StreamIo>(
    socket: &mut WebSocket<S>,
    message: Message,
    probing: bool,
) -> Result<(), VoiceError> {
    match socket.send(message) {
        Ok(()) => Ok(()),
        Err(send_error) => {
            if probing {
                // 服务端可能先推 45000001 再断连，先读出错误帧。
                for _ in 0..4 {
                    match socket.read() {
                        Ok(Message::Binary(frame)) => {
                            if let Ok(Incoming::Error { code, message }) = protocol::parse(&frame) {
                                let _ = socket.close(None);
                                return Err(VoiceError::Server { code, message });
                            }
                        }
                        Ok(Message::Ping(_) | Message::Pong(_) | Message::Text(_)) => continue,
                        _ => break,
                    }
                }
            }
            Err(send_error.into())
        }
    }
}

fn build_ws_request(
    config: &VolcengineConfig,
) -> Result<(tungstenite::http::Request<()>, String, u16), VoiceError> {
    let mut request = config.endpoint.as_str().into_client_request()?;
    let host = request.uri().host().unwrap_or_default().to_owned();
    let default_port = if request.uri().scheme_str() == Some("ws") {
        80
    } else {
        443
    };
    let port = request.uri().port_u16().unwrap_or(default_port);
    let request_id = uuid::Uuid::new_v4().to_string();
    let headers = request.headers_mut();
    for (name, value) in [
        ("X-Api-Key", config.api_key.as_str()),
        ("X-Api-Resource-Id", config.resource_id.as_str()),
        ("X-Api-Request-Id", request_id.as_str()),
        ("X-Api-Connect-Id", request_id.as_str()),
        ("X-Api-Sequence", "-1"),
    ] {
        let value = HeaderValue::from_str(value)
            .map_err(|_| VoiceError::Connect(format!("{name} 里有不能放进请求头的字符")))?;
        headers.insert(name, value);
    }
    Ok((request, host, port))
}

fn finish_handshake<S: Read + Write>(
    request: tungstenite::http::Request<()>,
    stream: S,
) -> Result<WebSocket<S>, VoiceError> {
    match tungstenite::client(request, stream) {
        Ok((socket, response)) => {
            tracing::debug!(logid = logid(response.headers()), "语音识别连上了");
            Ok(socket)
        }
        Err(HandshakeError::Failure(tungstenite::Error::Http(response))) => {
            let status = response.status().as_u16();
            tracing::warn!(
                status,
                logid = logid(response.headers()),
                "语音识别握手被拒"
            );
            Err(VoiceError::Rejected(status))
        }
        Err(HandshakeError::Failure(error)) => Err(error.into()),
        Err(HandshakeError::Interrupted(_)) => Err(VoiceError::Connect("握手被打断".to_owned())),
    }
}

fn connect(config: &VolcengineConfig) -> Result<WebSocket<TlsStream>, VoiceError> {
    let (request, host, port) = build_ws_request(config)?;
    let stream = tls::connect(&host, port, CONNECT_TIMEOUT)?;
    finish_handshake(request, stream)
}

fn logid(headers: &tungstenite::http::HeaderMap) -> String {
    headers
        .get("X-Tt-Logid")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

fn build_request(
    config: &VolcengineConfig,
    sample_rate: u32,
    corpus: Option<&HotwordCorpus>,
) -> String {
    let mut request = json!({
        "model_name": "bigmodel",
        "enable_itn": true,
        "enable_punc": config.punctuation,
        "enable_nonstream": true,
        "result_type": "full",
    });
    if let Some(corpus) = corpus
        && let Some(map) = request.as_object_mut()
    {
        map.insert("corpus".to_owned(), corpus.to_corpus_value());
    }
    json!({
        "user": { "uid": "qingjian" },
        "audio": { "format": "pcm", "codec": "raw", "rate": sample_rate, "bits": 16, "channel": 1 },
        "request": request,
    })
    .to_string()
}

fn pcm(samples: &[i16]) -> Vec<u8> {
    samples
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect()
}

const PACKET_MS: usize = 200;

const POLL: Duration = Duration::from_millis(20);

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

const FINAL_TIMEOUT: Duration = Duration::from_secs(8);

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::read::GzDecoder;
    use flate2::write::GzEncoder;
    use serde_json::Value;
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Mutex, mpsc};
    use std::thread;

    fn gzip_bytes(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn gunzip_bytes(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        GzDecoder::new(bytes).read_to_end(&mut out).unwrap();
        out
    }

    fn server_response_frame(last: bool, text: &str) -> Vec<u8> {
        let body = json!({ "result": { "text": text } }).to_string();
        let payload = gzip_bytes(body.as_bytes());
        let flags = if last { 0b0011 } else { 0b0001 };
        let mut frame = vec![0x11, (0b1001 << 4) | flags, (0b0001 << 4) | 0b0001, 0];
        frame.extend_from_slice(&2i32.to_be_bytes());
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(&payload);
        frame
    }

    fn server_error_frame(code: u32, message: &str) -> Vec<u8> {
        let payload = gzip_bytes(message.as_bytes());
        let mut frame = vec![0x11, 0b1111 << 4, (0b0001 << 4) | 0b0001, 0];
        frame.extend_from_slice(&code.to_be_bytes());
        frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        frame.extend_from_slice(&payload);
        frame
    }

    enum ClientFrame {
        FullRequest(Value),
        Audio { pcm: Vec<u8>, last: bool },
    }

    fn parse_client_frame(frame: &[u8]) -> ClientFrame {
        let kind = frame[1] >> 4;
        let flags = frame[1] & 0x0f;
        let seq = i32::from_be_bytes(frame[4..8].try_into().unwrap());
        let size = u32::from_be_bytes(frame[8..12].try_into().unwrap()) as usize;
        let raw = gunzip_bytes(&frame[12..12 + size]);
        if kind == 0b0001 {
            ClientFrame::FullRequest(serde_json::from_slice(&raw).unwrap())
        } else {
            ClientFrame::Audio {
                pcm: raw,
                last: (flags & 0b0010) != 0 || seq < 0,
            }
        }
    }

    fn connect_plain(config: &VolcengineConfig) -> Result<WebSocket<TcpStream>, VoiceError> {
        let (request, host, port) = build_ws_request(config)?;
        let tcp = TcpStream::connect((host.as_str(), port))
            .map_err(|error| VoiceError::Connect(error.to_string()))?;
        tcp.set_nodelay(true)
            .and_then(|()| tcp.set_read_timeout(Some(CONNECT_TIMEOUT)))
            .and_then(|()| tcp.set_write_timeout(Some(CONNECT_TIMEOUT)))
            .map_err(|error| VoiceError::Connect(error.to_string()))?;
        finish_handshake(request, tcp)
    }

    fn sample_corpus() -> HotwordCorpus {
        HotwordCorpus::from_raw(&["猛人输入法".to_owned(), "Qwen3-ASR".to_owned()]).unwrap()
    }

    fn config_for(addr: std::net::SocketAddr) -> VolcengineConfig {
        let mut config = VolcengineConfig::new("test-key", VolcengineConfig::HOURLY);
        config.endpoint = format!("ws://{addr}/ws");
        config
    }

    fn close_gracefully(ws: &mut WebSocket<TcpStream>) {
        let _ = ws.close(None);
        let _ = ws
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(200)));
        while ws.read().is_ok() {}
    }

    #[test]
    fn packet_samples_never_zero_and_rejects_bad_rates() {
        assert_eq!(packet_samples(0), 1);
        assert_eq!(packet_samples(4), 1);
        assert_eq!(packet_samples(16_000), 3_200);
        assert!(validate_sample_rate(0).is_err());
        assert!(validate_sample_rate(999).is_err());
        assert!(validate_sample_rate(16_000).is_ok());
    }

    #[test]
    fn build_request_omits_corpus_when_none_and_includes_when_some() {
        let config = VolcengineConfig::new("k", VolcengineConfig::HOURLY);

        let without: Value = serde_json::from_str(&build_request(&config, 16_000, None)).unwrap();
        assert!(without["request"].get("corpus").is_none());

        let corpus = sample_corpus();
        let with: Value =
            serde_json::from_str(&build_request(&config, 16_000, Some(&corpus))).unwrap();
        let context = with["request"]["corpus"]["context"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(context).unwrap();
        let words: Vec<&str> = parsed["hotwords"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["word"].as_str().unwrap())
            .collect();
        assert_eq!(words, vec!["猛人输入法", "Qwen3-ASR"]);
    }

    #[test]
    fn initial_45000001_falls_back_losslessly_and_returns_final() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let received_requests = Arc::new(Mutex::new(Vec::<Value>::new()));
        let received_pcm = Arc::new(Mutex::new(Vec::<u8>::new()));
        let conns_srv = Arc::clone(&connections);
        let reqs_srv = Arc::clone(&received_requests);
        let pcm_srv = Arc::clone(&received_pcm);

        let server = thread::spawn(move || {
            for attempt in 0..2 {
                let (tcp, _) = listener.accept().unwrap();
                conns_srv.fetch_add(1, Ordering::SeqCst);
                let mut ws = tungstenite::accept(tcp).unwrap();
                let Message::Binary(first) = ws.read().unwrap() else {
                    panic!("expected binary full_request");
                };
                let ClientFrame::FullRequest(json) = parse_client_frame(&first) else {
                    panic!("expected full_request");
                };
                reqs_srv.lock().unwrap().push(json);

                if attempt == 0 {
                    let _ = ws.read();
                    ws.send(Message::binary(server_error_frame(
                        45_000_001,
                        "invalid corpus",
                    )))
                    .unwrap();
                    close_gracefully(&mut ws);
                } else {
                    loop {
                        let Message::Binary(frame) = ws.read().unwrap() else {
                            continue;
                        };
                        if let ClientFrame::Audio { pcm, last } = parse_client_frame(&frame) {
                            pcm_srv.lock().unwrap().extend_from_slice(&pcm);
                            if last {
                                ws.send(Message::binary(server_response_frame(
                                    true,
                                    "猛人输入法测试",
                                )))
                                .unwrap();
                                break;
                            }
                        }
                    }
                }
            }
        });

        let samples: Vec<i16> = (0..6400).map(|i| (i % 1000) as i16).collect();
        let expected_pcm = pcm(&samples);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        cmd_tx.send(Command::Audio(samples)).unwrap();
        cmd_tx.send(Command::Finish).unwrap();
        drop(cmd_tx);

        Stream::new(
            16_000,
            cmd_rx,
            ev_tx,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(true)),
        )
        .run_and_report(&config_for(addr), Some(sample_corpus()), connect_plain);
        server.join().unwrap();

        assert_eq!(connections.load(Ordering::SeqCst), 2);
        let reqs = received_requests.lock().unwrap();
        assert!(reqs[0]["request"].get("corpus").is_some());
        assert!(reqs[1]["request"].get("corpus").is_none());
        assert_eq!(*received_pcm.lock().unwrap(), expected_pcm);
        assert_eq!(
            ev_rx.try_recv().unwrap(),
            TranscriptEvent::Final("猛人输入法测试".to_owned())
        );
    }

    #[test]
    fn short_utterance_45000001_after_finish_replays_without_hanging() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let replayed_pcm = Arc::new(Mutex::new(Vec::<u8>::new()));
        let conns_srv = Arc::clone(&connections);
        let pcm_srv = Arc::clone(&replayed_pcm);

        let server = thread::spawn(move || {
            for attempt in 0..2 {
                let (tcp, _) = listener.accept().unwrap();
                conns_srv.fetch_add(1, Ordering::SeqCst);
                let mut ws = tungstenite::accept(tcp).unwrap();
                let _ = ws.read().unwrap();
                loop {
                    let Message::Binary(frame) = ws.read().unwrap() else {
                        continue;
                    };
                    if let ClientFrame::Audio { pcm, last } = parse_client_frame(&frame) {
                        if attempt == 1 {
                            pcm_srv.lock().unwrap().extend_from_slice(&pcm);
                        }
                        if last {
                            if attempt == 0 {
                                ws.send(Message::binary(server_error_frame(
                                    45_000_001,
                                    "bad corpus",
                                )))
                                .unwrap();
                                close_gracefully(&mut ws);
                            } else {
                                ws.send(Message::binary(server_response_frame(true, "短句")))
                                    .unwrap();
                                close_gracefully(&mut ws);
                            }
                            break;
                        }
                    }
                }
            }
        });

        let samples: Vec<i16> = (1..=800).collect();
        let expected_pcm = pcm(&samples);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        cmd_tx.send(Command::Audio(samples)).unwrap();
        cmd_tx.send(Command::Finish).unwrap();
        drop(cmd_tx);

        Stream::new(
            16_000,
            cmd_rx,
            ev_tx,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(true)),
        )
        .run_and_report(&config_for(addr), Some(sample_corpus()), connect_plain);
        server.join().unwrap();

        assert_eq!(connections.load(Ordering::SeqCst), 2);
        assert_eq!(*replayed_pcm.lock().unwrap(), expected_pcm);
        assert_eq!(
            ev_rx.try_recv().unwrap(),
            TranscriptEvent::Final("短句".to_owned())
        );
    }

    #[test]
    fn repeated_45000001_stops_after_single_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let conns_srv = Arc::clone(&connections);

        let server = thread::spawn(move || {
            for _ in 0..2 {
                let (tcp, _) = listener.accept().unwrap();
                conns_srv.fetch_add(1, Ordering::SeqCst);
                let mut ws = tungstenite::accept(tcp).unwrap();
                let _ = ws.read().unwrap();
                ws.send(Message::binary(server_error_frame(
                    45_000_001,
                    "still invalid",
                )))
                .unwrap();
                close_gracefully(&mut ws);
            }
        });

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        cmd_tx.send(Command::Audio(vec![1i16; 1600])).unwrap();
        cmd_tx.send(Command::Finish).unwrap();

        Stream::new(
            16_000,
            cmd_rx,
            ev_tx,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(true)),
        )
        .run_and_report(&config_for(addr), Some(sample_corpus()), connect_plain);
        server.join().unwrap();

        assert_eq!(connections.load(Ordering::SeqCst), 2);
        assert!(matches!(
            ev_rx.try_recv().unwrap(),
            TranscriptEvent::Error(_)
        ));
    }

    #[test]
    fn error_after_first_valid_response_never_retries() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let conns_srv = Arc::clone(&connections);

        let server = thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            conns_srv.fetch_add(1, Ordering::SeqCst);
            let mut ws = tungstenite::accept(tcp).unwrap();
            let _ = ws.read().unwrap();
            ws.send(Message::binary(server_response_frame(false, "猛人")))
                .unwrap();
            ws.send(Message::binary(server_error_frame(
                45_000_001,
                "late error",
            )))
            .unwrap();
            close_gracefully(&mut ws);
        });

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        cmd_tx.send(Command::Audio(vec![1i16; 1600])).unwrap();
        cmd_tx.send(Command::Finish).unwrap();

        Stream::new(
            16_000,
            cmd_rx,
            ev_tx,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(true)),
        )
        .run_and_report(&config_for(addr), Some(sample_corpus()), connect_plain);
        server.join().unwrap();

        assert_eq!(connections.load(Ordering::SeqCst), 1);
        let events: Vec<TranscriptEvent> = ev_rx.try_iter().collect();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], TranscriptEvent::Partial("猛人".to_owned()));
        assert!(matches!(events[1], TranscriptEvent::Error(_)));
    }

    #[test]
    fn non_corpus_errors_401_45000002_55000031_never_retry() {
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let connections = Arc::new(AtomicUsize::new(0));
            let conns_srv = Arc::clone(&connections);
            let server = thread::spawn(move || {
                let (mut tcp, _) = listener.accept().unwrap();
                conns_srv.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = tcp.read(&mut buf);
                let _ = tcp.write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            });
            let (cmd_tx, cmd_rx) = mpsc::channel();
            let (ev_tx, ev_rx) = mpsc::channel();
            cmd_tx.send(Command::Finish).unwrap();
            Stream::new(
                16_000,
                cmd_rx,
                ev_tx,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(true)),
            )
            .run_and_report(&config_for(addr), Some(sample_corpus()), connect_plain);
            server.join().unwrap();
            assert_eq!(connections.load(Ordering::SeqCst), 1);
            assert!(matches!(
                ev_rx.try_recv().unwrap(),
                TranscriptEvent::Error(_)
            ));
        }

        for code in [45_000_002u32, 55_000_031u32] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let connections = Arc::new(AtomicUsize::new(0));
            let conns_srv = Arc::clone(&connections);
            let server = thread::spawn(move || {
                let (tcp, _) = listener.accept().unwrap();
                conns_srv.fetch_add(1, Ordering::SeqCst);
                let mut ws = tungstenite::accept(tcp).unwrap();
                let _ = ws.read().unwrap();
                ws.send(Message::binary(server_error_frame(code, "server err")))
                    .unwrap();
                close_gracefully(&mut ws);
            });
            let (cmd_tx, cmd_rx) = mpsc::channel();
            let (ev_tx, ev_rx) = mpsc::channel();
            cmd_tx.send(Command::Audio(vec![1i16; 1600])).unwrap();
            cmd_tx.send(Command::Finish).unwrap();
            Stream::new(
                16_000,
                cmd_rx,
                ev_tx,
                Arc::new(AtomicBool::new(false)),
                Arc::new(AtomicBool::new(true)),
            )
            .run_and_report(&config_for(addr), Some(sample_corpus()), connect_plain);
            server.join().unwrap();
            assert_eq!(connections.load(Ordering::SeqCst), 1, "code {code}");
            assert!(matches!(
                ev_rx.try_recv().unwrap(),
                TranscriptEvent::Error(_)
            ));
        }
    }

    #[test]
    fn cancelled_session_never_retries_on_45000001() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let conns_srv = Arc::clone(&connections);
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_srv = Arc::clone(&cancelled);

        let server = thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            conns_srv.fetch_add(1, Ordering::SeqCst);
            let mut ws = tungstenite::accept(tcp).unwrap();
            let _ = ws.read().unwrap();
            cancelled_srv.store(true, Ordering::Relaxed);
            ws.send(Message::binary(server_error_frame(
                45_000_001,
                "invalid corpus",
            )))
            .unwrap();
            close_gracefully(&mut ws);
        });

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        cmd_tx.send(Command::Audio(vec![1i16; 1600])).unwrap();

        Stream::new(
            16_000,
            cmd_rx,
            ev_tx,
            cancelled,
            Arc::new(AtomicBool::new(false)),
        )
        .run_and_report(&config_for(addr), Some(sample_corpus()), connect_plain);
        server.join().unwrap();

        assert_eq!(connections.load(Ordering::SeqCst), 1);
        assert!(ev_rx.try_recv().is_err());
    }

    #[test]
    fn reaching_two_second_replay_limit_locks_confirmed_without_retry() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let conns_srv = Arc::clone(&connections);

        let server = thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            conns_srv.fetch_add(1, Ordering::SeqCst);
            let mut ws = tungstenite::accept(tcp).unwrap();
            let _ = ws.read().unwrap();
            loop {
                let Message::Binary(frame) = ws.read().unwrap() else {
                    continue;
                };
                if let ClientFrame::Audio { last: true, .. } = parse_client_frame(&frame) {
                    ws.send(Message::binary(server_error_frame(
                        45_000_001,
                        "too late to retry",
                    )))
                    .unwrap();
                    close_gracefully(&mut ws);
                    break;
                }
            }
        });

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (ev_tx, ev_rx) = mpsc::channel();
        cmd_tx.send(Command::Audio(vec![1i16; 32_000])).unwrap();
        cmd_tx.send(Command::Finish).unwrap();
        drop(cmd_tx);

        Stream::new(
            16_000,
            cmd_rx,
            ev_tx,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(true)),
        )
        .run_and_report(&config_for(addr), Some(sample_corpus()), connect_plain);
        server.join().unwrap();

        assert_eq!(connections.load(Ordering::SeqCst), 1);
        assert!(matches!(
            ev_rx.try_recv().unwrap(),
            TranscriptEvent::Error(_)
        ));
    }
}
