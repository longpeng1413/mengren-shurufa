use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use qingjian_clipboard_sync::service::voice_bench::append_record;
use qingjian_clipboard_sync::{
    VOICE_BENCH_FILE_NAME, VoiceAsrEncoding, VoiceAsrHandler, VoiceAsrOp, VoiceAsrRequest,
    VoiceAsrResponse, VoiceAsrServerTiming, VoiceBenchRecord,
};
use qingjian_ipc::protocol::{
    ClientMessage, DEFAULT_PIPE_NAME, ServerMessage, read_message, write_message,
};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_PIPE_BUSY,
    ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, ReadFile, WriteFile,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows::core::{HRESULT, HSTRING};

const CONNECT_RETRY_BUDGET: Duration = Duration::from_secs(2);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const TRANSCRIBE_TIMEOUT: Duration = Duration::from_secs(30);
const SERVER_NOT_RUNNING: &str = "电脑端猛人输入法未运行";

pub fn handler() -> VoiceAsrHandler {
    Arc::new(|request| {
        let bench_path = default_bench_path();
        handle_on_pipe(DEFAULT_PIPE_NAME, bench_path.as_deref(), request)
    })
}

fn default_bench_path() -> Option<PathBuf> {
    qingjian_ipc::dirs::log_dir().map(|dir| dir.join(VOICE_BENCH_FILE_NAME))
}

fn handle_on_pipe(
    pipe_name: &str,
    bench_path: Option<&Path>,
    request: VoiceAsrRequest,
) -> VoiceAsrResponse {
    match request.header.op {
        VoiceAsrOp::Probe => handle_probe(pipe_name),
        VoiceAsrOp::Transcribe => handle_transcribe(pipe_name, bench_path, request),
    }
}

fn handle_probe(pipe_name: &str) -> VoiceAsrResponse {
    let mut stream = match connect_pipe(pipe_name, PROBE_TIMEOUT) {
        Ok(stream) => stream,
        Err(error) => {
            tracing::debug!(%error, pipe = pipe_name, "remote voice pipe unavailable");
            return error_response(SERVER_NOT_RUNNING);
        }
    };
    if let Err(error) = write_message(&mut stream, &ClientMessage::RemoteVoiceStatus) {
        tracing::warn!(%error, "remote voice pipe write failed");
        return error_response(format!("向电脑端发送语音请求失败：{error}"));
    }
    match read_message::<_, ServerMessage>(&mut stream) {
        Ok(Some(ServerMessage::RemoteVoiceStatusResult(info))) => VoiceAsrResponse {
            ok: info.ready,
            ready: info.ready,
            loaded: info.loaded,
            model: info.model,
            text: String::new(),
            error: info.reason,
            timing: None,
        },
        Ok(Some(_)) => error_response("电脑端返回了无法识别的语音响应"),
        Ok(None) => error_response("电脑端语音服务已断开连接"),
        Err(error) => {
            tracing::warn!(%error, "remote voice pipe read failed");
            error_response(format!("读取电脑端语音识别结果失败：{error}"))
        }
    }
}

fn handle_transcribe(
    pipe_name: &str,
    bench_path: Option<&Path>,
    request: VoiceAsrRequest,
) -> VoiceAsrResponse {
    let total_started = Instant::now();
    let route = request.meta.route;
    let wire_bytes = request.audio.len();
    let raw_bytes = request
        .header
        .raw_bytes
        .map_or(wire_bytes, |bytes| bytes as usize);
    let audio_ms = request.header.audio_ms.unwrap_or(0);
    let trace_id = request.header.trace_id.clone();
    let encoding_kind = request.header.encoding_kind();

    let (codec, response) = if encoding_kind == VoiceAsrEncoding::Unsupported {
        let raw_enc = request.header.encoding.trim();
        let detail = if raw_enc.is_empty() {
            "不支持的音频编码格式".to_owned()
        } else {
            format!("不支持的音频编码格式：{raw_enc}")
        };
        ("unsupported", error_response(detail))
    } else {
        let codec = encoding_kind.as_wire();
        let message = ClientMessage::RemoteVoiceTranscribe {
            wav_base64: base64::engine::general_purpose::STANDARD.encode(&request.audio),
            hotwords: request.header.hotwords,
            encoding: Some(codec.to_owned()),
            sample_rate: Some(request.header.sample_rate),
            trace_id: trace_id.clone(),
        };
        let pipe_started = Instant::now();
        let response = roundtrip_transcribe(pipe_name, &message, pipe_started);
        (codec, response)
    };

    let total_ms = elapsed_ms(total_started);
    let timing = response.timing;
    tracing::info!(
        trace_id = trace_id.as_deref().unwrap_or(""),
        route = ?route,
        codec,
        wire_bytes,
        pipe_ms = timing.and_then(|t| t.pipe_ms),
        infer_ms = timing.and_then(|t| t.infer_ms),
        chars = response.text.chars().count(),
        ok = response.ok,
        "remote voice asr completed"
    );

    if let Some(path) = bench_path {
        let record = VoiceBenchRecord {
            ts_ms: now_epoch_ms(),
            side: "windows".to_owned(),
            trace_id: trace_id.unwrap_or_default(),
            ok: response.ok,
            route,
            encoding: codec.to_owned(),
            audio_ms,
            raw_bytes,
            wire_bytes,
            pipe_ms: timing.and_then(|t| t.pipe_ms),
            queue_ms: timing.and_then(|t| t.queue_ms),
            decode_ms: timing.and_then(|t| t.decode_ms),
            infer_ms: timing.and_then(|t| t.infer_ms),
            total_ms,
            model_loaded_before: timing.and_then(|t| t.model_loaded_before),
            error: response.error.clone(),
            ..VoiceBenchRecord::default()
        };
        if let Err(error) = append_record(path, &record) {
            tracing::warn!(%error, "write voice bench log failed");
        }
    }

    response
}

fn roundtrip_transcribe(
    pipe_name: &str,
    message: &ClientMessage,
    pipe_started: Instant,
) -> VoiceAsrResponse {
    let mut stream = match connect_pipe(pipe_name, TRANSCRIBE_TIMEOUT) {
        Ok(stream) => stream,
        Err(error) => {
            tracing::debug!(%error, pipe = pipe_name, "remote voice pipe unavailable");
            return error_response_with_pipe(SERVER_NOT_RUNNING, elapsed_ms(pipe_started));
        }
    };
    if let Err(error) = write_message(&mut stream, message) {
        tracing::warn!(%error, "remote voice pipe write failed");
        return error_response_with_pipe(
            format!("向电脑端发送语音请求失败：{error}"),
            elapsed_ms(pipe_started),
        );
    }
    match read_message::<_, ServerMessage>(&mut stream) {
        Ok(Some(ServerMessage::RemoteVoiceResult {
            ok,
            text,
            error,
            queue_ms,
            decode_ms,
            infer_ms,
            model_loaded_before,
        })) => VoiceAsrResponse {
            ok,
            ready: ok,
            loaded: ok,
            model: String::new(),
            text,
            error,
            timing: Some(VoiceAsrServerTiming {
                pipe_ms: Some(elapsed_ms(pipe_started)),
                queue_ms,
                decode_ms,
                infer_ms,
                model_loaded_before,
            }),
        },
        Ok(Some(_)) => {
            error_response_with_pipe("电脑端返回了无法识别的语音响应", elapsed_ms(pipe_started))
        }
        Ok(None) => error_response_with_pipe("电脑端语音服务已断开连接", elapsed_ms(pipe_started)),
        Err(error) => {
            tracing::warn!(%error, "remote voice pipe read failed");
            error_response_with_pipe(
                format!("读取电脑端语音识别结果失败：{error}"),
                elapsed_ms(pipe_started),
            )
        }
    }
}

fn elapsed_ms(started: Instant) -> u32 {
    started.elapsed().as_millis().min(u32::MAX as u128) as u32
}

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

fn error_response_with_pipe(message: impl Into<String>, pipe_ms: u32) -> VoiceAsrResponse {
    VoiceAsrResponse {
        timing: Some(VoiceAsrServerTiming {
            pipe_ms: Some(pipe_ms),
            ..VoiceAsrServerTiming::default()
        }),
        ..error_response(message)
    }
}

fn error_response(message: impl Into<String>) -> VoiceAsrResponse {
    VoiceAsrResponse {
        ok: false,
        ready: false,
        loaded: false,
        model: String::new(),
        text: String::new(),
        error: Some(message.into()),
        timing: None,
    }
}

struct OverlappedPipe {
    handle: HANDLE,
    event: HANDLE,
    deadline: Instant,
    aborted: bool,
}

impl OverlappedPipe {
    fn from_raw(handle: HANDLE, timeout: Duration) -> io::Result<Self> {
        let event = match unsafe { CreateEventW(None, true, false, None) } {
            Ok(event) if !event.is_invalid() => event,
            Ok(_) => {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Err(io::Error::last_os_error());
            }
            Err(error) => {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return Err(io::Error::from_raw_os_error(error.code().0));
            }
        };
        Ok(Self {
            handle,
            event,
            deadline: Instant::now() + timeout,
            aborted: false,
        })
    }

    fn remaining_wait_ms(&self) -> io::Result<u32> {
        if self.aborted {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "named pipe aborted after timeout",
            ));
        }
        let Some(remaining) = self.deadline.checked_duration_since(Instant::now()) else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "named pipe request timed out",
            ));
        };
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "named pipe request timed out",
            ));
        }
        Ok(u32::try_from(remaining.as_millis())
            .unwrap_or(u32::MAX)
            .max(1))
    }

    fn transfer(&mut self, mut op: IoOp<'_>) -> io::Result<usize> {
        let is_read = matches!(op, IoOp::Read(_));
        if match &op {
            IoOp::Read(buf) => buf.is_empty(),
            IoOp::Write(buf) => buf.is_empty(),
        } {
            return Ok(0);
        }
        let wait_ms = self.remaining_wait_ms()?;
        unsafe {
            ResetEvent(self.event).map_err(|error| io::Error::from_raw_os_error(error.code().0))?;
        }
        let mut overlapped = OVERLAPPED {
            hEvent: self.event,
            ..Default::default()
        };
        let started = unsafe {
            match &mut op {
                IoOp::Read(buf) => ReadFile(self.handle, Some(*buf), None, Some(&mut overlapped)),
                IoOp::Write(buf) => WriteFile(self.handle, Some(*buf), None, Some(&mut overlapped)),
            }
        };
        match started {
            Ok(()) => {
                let mut transferred = 0u32;
                let res = unsafe {
                    GetOverlappedResult(self.handle, &overlapped, &mut transferred, false)
                };
                match res {
                    Ok(()) => Ok(transferred as usize),
                    Err(err) if is_read && is_pipe_eof(&err) => Ok(0),
                    Err(err) => Err(io::Error::from_raw_os_error(err.code().0)),
                }
            }
            Err(error) if error.code() == HRESULT::from_win32(ERROR_IO_PENDING.0) => {
                let mut guard = PendingIoGuard {
                    handle: self.handle,
                    overlapped: &overlapped,
                    settled: false,
                };
                let waited = unsafe { WaitForSingleObject(self.event, wait_ms) };
                if waited == WAIT_OBJECT_0 {
                    let mut transferred = 0u32;
                    let res = unsafe {
                        GetOverlappedResult(self.handle, &overlapped, &mut transferred, true)
                    };
                    guard.settled = true;
                    match res {
                        Ok(()) => Ok(transferred as usize),
                        Err(err) if is_read && is_pipe_eof(&err) => Ok(0),
                        Err(err) => Err(io::Error::from_raw_os_error(err.code().0)),
                    }
                } else {
                    unsafe {
                        let _ = CancelIoEx(self.handle, Some(&overlapped));
                        let mut transferred = 0u32;
                        let _ =
                            GetOverlappedResult(self.handle, &overlapped, &mut transferred, true);
                    }
                    guard.settled = true;
                    self.aborted = true;
                    let reason = if waited == WAIT_TIMEOUT {
                        "named pipe I/O timed out"
                    } else {
                        "named pipe overlapped wait failed"
                    };
                    Err(io::Error::new(io::ErrorKind::TimedOut, reason))
                }
            }
            Err(error) if is_read && is_pipe_eof(&error) => Ok(0),
            Err(error) => Err(io::Error::from_raw_os_error(error.code().0)),
        }
    }
}

enum IoOp<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

// Win32 异步 I/O 退栈前须取消并等归还
struct PendingIoGuard<'a> {
    handle: HANDLE,
    overlapped: &'a OVERLAPPED,
    settled: bool,
}

impl Drop for PendingIoGuard<'_> {
    fn drop(&mut self) {
        if !self.settled {
            unsafe {
                let _ = CancelIoEx(self.handle, Some(self.overlapped));
                let mut transferred = 0u32;
                let _ = GetOverlappedResult(self.handle, self.overlapped, &mut transferred, true);
            }
        }
    }
}

impl Read for OverlappedPipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.transfer(IoOp::Read(buf))
    }
}

impl Write for OverlappedPipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.transfer(IoOp::Write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for OverlappedPipe {
    fn drop(&mut self) {
        unsafe {
            if !self.event.is_invalid() {
                let _ = CloseHandle(self.event);
            }
            if !self.handle.is_invalid() {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

fn is_pipe_eof(error: &windows::core::Error) -> bool {
    let code = error.code();
    code == HRESULT::from_win32(ERROR_BROKEN_PIPE.0)
        || code == HRESULT::from_win32(ERROR_PIPE_NOT_CONNECTED.0)
        || code == HRESULT::from_win32(ERROR_NO_DATA.0)
}

fn connect_pipe(name: &str, timeout: Duration) -> io::Result<OverlappedPipe> {
    let wide = HSTRING::from(name);
    let retry_deadline = Instant::now() + CONNECT_RETRY_BUDGET;
    loop {
        let opened = unsafe {
            CreateFileW(
                &wide,
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                None,
            )
        };
        match opened {
            Ok(handle) if !handle.is_invalid() => return OverlappedPipe::from_raw(handle, timeout),
            Ok(_) => return Err(io::Error::last_os_error()),
            Err(error) if error.code() == HRESULT::from_win32(ERROR_PIPE_BUSY.0) => {
                let Some(remaining) = retry_deadline.checked_duration_since(Instant::now()) else {
                    return Err(io::Error::from_raw_os_error(error.code().0));
                };
                if remaining.is_zero() {
                    return Err(io::Error::from_raw_os_error(error.code().0));
                }
                let wait_ms = u32::try_from(remaining.as_millis())
                    .unwrap_or(2000)
                    .clamp(1, 2000);
                if !unsafe { WaitNamedPipeW(&wide, wait_ms) }.as_bool() {
                    return Err(io::Error::last_os_error());
                }
            }
            Err(error) => return Err(io::Error::from_raw_os_error(error.code().0)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::os::windows::io::FromRawHandle;
    use std::path::PathBuf;
    use std::thread;

    use qingjian_clipboard_sync::{
        VOICE_BENCH_FILE_NAME, VoiceAsrHeader, VoiceAsrOp, VoiceAsrRequest, VoiceAsrTransportMeta,
        VoiceRouteKind,
    };
    use qingjian_ipc::protocol::{
        ClientMessage, RemoteVoiceStatusInfo, ServerMessage, read_message, write_message,
    };
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_TYPE_BYTE, PIPE_WAIT,
    };
    use windows::core::HSTRING;

    use super::{SERVER_NOT_RUNNING, handle_on_pipe};

    struct TempBenchDir(PathBuf);

    impl TempBenchDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "qingjian-voice-asr-bench-{tag}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn bench_file(&self) -> PathBuf {
            self.0.join(VOICE_BENCH_FILE_NAME)
        }
    }

    impl Drop for TempBenchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn unique_pipe(tag: &str) -> String {
        format!(
            r"\\.\pipe\qingjian-clipboard-voice-asr-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        )
    }

    fn spawn_mock_server(pipe: String, reply: ServerMessage) -> thread::JoinHandle<ClientMessage> {
        let wide = HSTRING::from(pipe.as_str());
        let handle = unsafe {
            CreateNamedPipeW(
                &wide,
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                64 * 1024,
                64 * 1024,
                0,
                None,
            )
        };
        assert!(!handle.is_invalid());
        let raw = handle.0 as usize;
        thread::spawn(move || {
            let handle = HANDLE(raw as *mut core::ffi::c_void);
            let _ = unsafe { ConnectNamedPipe(handle, None) };
            let mut file = unsafe { File::from_raw_handle(handle.0) };
            let received: ClientMessage = read_message(&mut file).unwrap().unwrap();
            write_message(&mut file, &reply).unwrap();
            let _ = read_message::<_, ClientMessage>(&mut file);
            let _ = unsafe { DisconnectNamedPipe(HANDLE(raw as *mut core::ffi::c_void)) };
            received
        })
    }

    #[test]
    fn missing_pipe_returns_not_running_error() {
        let response = handle_on_pipe(
            &unique_pipe("missing"),
            None,
            VoiceAsrRequest {
                header: VoiceAsrHeader {
                    op: VoiceAsrOp::Probe,
                    encoding: "wav".to_owned(),
                    sample_rate: 16_000,
                    hotwords: Vec::new(),
                    trace_id: None,
                    raw_bytes: None,
                    audio_ms: None,
                },
                audio: Vec::new(),
                meta: Default::default(),
            },
        );
        assert!(!response.ok);
        assert!(!response.ready);
        assert!(!response.loaded);
        assert_eq!(response.error.as_deref(), Some(SERVER_NOT_RUNNING));
    }

    #[test]
    fn probe_and_transcribe_roundtrip_without_open_session() {
        let temp = TempBenchDir::new("roundtrip");
        let bench_path = temp.bench_file();

        let probe_pipe = unique_pipe("probe");
        let server = spawn_mock_server(
            probe_pipe.clone(),
            ServerMessage::RemoteVoiceStatusResult(RemoteVoiceStatusInfo {
                ready: true,
                loaded: true,
                model: "qwen3-asr-0.6b".to_owned(),
                reason: None,
            }),
        );
        let probe_resp = handle_on_pipe(
            &probe_pipe,
            Some(&bench_path),
            VoiceAsrRequest {
                header: VoiceAsrHeader {
                    op: VoiceAsrOp::Probe,
                    encoding: "wav".to_owned(),
                    sample_rate: 16_000,
                    hotwords: Vec::new(),
                    trace_id: None,
                    raw_bytes: None,
                    audio_ms: None,
                },
                audio: Vec::new(),
                meta: Default::default(),
            },
        );
        assert_eq!(server.join().unwrap(), ClientMessage::RemoteVoiceStatus);
        assert!(probe_resp.ok);
        assert!(probe_resp.ready);
        assert!(probe_resp.loaded);
        assert_eq!(probe_resp.model, "qwen3-asr-0.6b");
        assert!(!bench_path.exists());

        let transcribe_pipe = unique_pipe("transcribe");
        let server = spawn_mock_server(
            transcribe_pipe.clone(),
            ServerMessage::RemoteVoiceResult {
                ok: true,
                text: "电脑识别成功".to_owned(),
                error: None,
                queue_ms: Some(2),
                decode_ms: Some(5),
                infer_ms: Some(120),
                model_loaded_before: Some(true),
            },
        );
        let transcribe_resp = handle_on_pipe(
            &transcribe_pipe,
            Some(&bench_path),
            VoiceAsrRequest {
                header: VoiceAsrHeader {
                    op: VoiceAsrOp::Transcribe,
                    encoding: "wav".to_owned(),
                    sample_rate: 16_000,
                    hotwords: vec!["猛人".to_owned()],
                    trace_id: Some("trace-wav-1".to_owned()),
                    raw_bytes: Some(4),
                    audio_ms: Some(500),
                },
                audio: b"RIFF".to_vec(),
                meta: VoiceAsrTransportMeta {
                    route: VoiceRouteKind::Lan,
                },
            },
        );
        assert_eq!(
            server.join().unwrap(),
            ClientMessage::RemoteVoiceTranscribe {
                wav_base64: "UklGRg==".to_owned(),
                hotwords: vec!["猛人".to_owned()],
                encoding: Some("wav".to_owned()),
                sample_rate: Some(16_000),
                trace_id: Some("trace-wav-1".to_owned()),
            }
        );
        assert!(transcribe_resp.ok);
        assert_eq!(transcribe_resp.text, "电脑识别成功");
        assert!(transcribe_resp.error.is_none());
        let timing = transcribe_resp.timing.expect("server timing populated");
        assert!(timing.pipe_ms.is_some());
        assert_eq!(timing.queue_ms, Some(2));
        assert_eq!(timing.decode_ms, Some(5));
        assert_eq!(timing.infer_ms, Some(120));
        assert_eq!(timing.model_loaded_before, Some(true));
    }

    #[test]
    fn transcribe_forwards_dpcm_encoding_and_writes_bench_without_transcript() {
        let temp = TempBenchDir::new("dpcm");
        let bench_path = temp.bench_file();
        let secret_transcript = "私有语音正文绝不能写入测速日志";

        let pipe = unique_pipe("dpcm");
        let server = spawn_mock_server(
            pipe.clone(),
            ServerMessage::RemoteVoiceResult {
                ok: true,
                text: secret_transcript.to_owned(),
                error: None,
                queue_ms: Some(4),
                decode_ms: Some(9),
                infer_ms: Some(210),
                model_loaded_before: Some(false),
            },
        );

        let payload = b"QJA1fakecompressed".to_vec();
        let resp = handle_on_pipe(
            &pipe,
            Some(&bench_path),
            VoiceAsrRequest {
                header: VoiceAsrHeader {
                    op: VoiceAsrOp::Transcribe,
                    encoding: "pcm16_dpcm_deflate".to_owned(),
                    sample_rate: 16_000,
                    hotwords: vec!["币安".to_owned()],
                    trace_id: Some("trace-dpcm-42".to_owned()),
                    raw_bytes: Some(32_044),
                    audio_ms: Some(1_000),
                },
                audio: payload.clone(),
                meta: VoiceAsrTransportMeta {
                    route: VoiceRouteKind::Relay,
                },
            },
        );

        match server.join().unwrap() {
            ClientMessage::RemoteVoiceTranscribe {
                encoding,
                sample_rate,
                trace_id,
                hotwords,
                ..
            } => {
                assert_eq!(encoding.as_deref(), Some("pcm16_dpcm_deflate"));
                assert_eq!(sample_rate, Some(16_000));
                assert_eq!(trace_id.as_deref(), Some("trace-dpcm-42"));
                assert_eq!(hotwords, vec!["币安".to_owned()]);
            }
            other => panic!("unexpected client message: {other:?}"),
        }

        assert!(resp.ok);
        assert_eq!(resp.text, secret_transcript);
        let timing = resp.timing.expect("server timing populated");
        assert!(timing.pipe_ms.is_some());
        assert_eq!(timing.queue_ms, Some(4));
        assert_eq!(timing.decode_ms, Some(9));
        assert_eq!(timing.infer_ms, Some(210));
        assert_eq!(timing.model_loaded_before, Some(false));

        let content = fs::read_to_string(&bench_path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1);
        let line = lines[0];
        assert!(line.contains("\"side\":\"windows\""));
        assert!(line.contains("\"trace_id\":\"trace-dpcm-42\""));
        assert!(line.contains("\"route\":\"relay\""));
        assert!(line.contains("\"encoding\":\"pcm16_dpcm_deflate\""));
        assert!(line.contains("\"raw_bytes\":32044"));
        assert!(line.contains(&format!("\"wire_bytes\":{}", payload.len())));
        assert!(line.contains("\"audio_ms\":1000"));
        assert!(line.contains("\"pipe_ms\":"));
        assert!(line.contains("\"queue_ms\":4"));
        assert!(line.contains("\"decode_ms\":9"));
        assert!(line.contains("\"infer_ms\":210"));
        assert!(line.contains("\"model_loaded_before\":false"));
        assert!(line.contains("\"ok\":true"));
        assert!(!line.contains(secret_transcript));
    }

    #[test]
    fn unsupported_encoding_returns_error_without_opening_pipe() {
        let temp = TempBenchDir::new("unsupported");
        let bench_path = temp.bench_file();

        let resp = handle_on_pipe(
            &unique_pipe("never-opened"),
            Some(&bench_path),
            VoiceAsrRequest {
                header: VoiceAsrHeader {
                    op: VoiceAsrOp::Transcribe,
                    encoding: "opus".to_owned(),
                    sample_rate: 16_000,
                    hotwords: Vec::new(),
                    trace_id: Some("trace-opus".to_owned()),
                    raw_bytes: None,
                    audio_ms: Some(400),
                },
                audio: b"OggS".to_vec(),
                meta: VoiceAsrTransportMeta {
                    route: VoiceRouteKind::Lan,
                },
            },
        );
        assert!(!resp.ok);
        assert!(resp.timing.is_none());
        let err = resp.error.as_deref().unwrap_or_default();
        assert!(err.contains("opus"), "unexpected error: {err}");
        assert_ne!(err, SERVER_NOT_RUNNING);

        let content = fs::read_to_string(&bench_path).unwrap();
        assert!(content.contains("\"trace_id\":\"trace-opus\""));
        assert!(content.contains("\"ok\":false"));
        assert!(content.contains("\"encoding\":\"unsupported\""));
    }
}
