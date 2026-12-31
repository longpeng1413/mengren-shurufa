//! `cfg(windows)`：以 `FILE_FLAG_OVERLAPPED` 打开 Server 命名管道，封装严格 80ms 读写超时的双工通道。
//!
//! Windows Overlapped 铁律：一旦 `ReadFile` / `WriteFile` 返回 `ERROR_IO_PENDING`，内核即持有
//! `OVERLAPPED` 与用户缓冲指针；超时或任何退栈路径必须先 `CancelIoEx` 再 `GetOverlappedResult(..., TRUE)`
//! 等待内核彻底归还缓冲后才允许函数返回或释放内存。

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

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

use qingjian_ipc::protocol::DEFAULT_PIPE_NAME;

use super::TimedStream;

/// 单次 IPC 请求或单次管道读写的硬上限超时（毫秒）。
pub const PIPE_IO_TIMEOUT_MS: u32 = 80;
pub const PIPE_IO_TIMEOUT: Duration = Duration::from_millis(PIPE_IO_TIMEOUT_MS as u64);

/// 管道实例全忙时等待可用实例的超时（毫秒，严格 <= 80ms）与重试次数。
pub const BUSY_WAIT_MS: u32 = 50;
const BUSY_RETRIES: u32 = 1;

/// 带严格 Overlapped 超时保护的命名管道双工流。
pub struct PipeStream {
    handle: HANDLE,

    event: HANDLE,

    timeout: Duration,

    deadline: Option<Instant>,

    aborted: bool,
}

impl PipeStream {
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
                return Err(io_error_from_windows(&error));
            }
        };
        Ok(Self {
            handle,
            event,
            timeout,
            deadline: None,
            aborted: false,
        })
    }

    fn remaining_wait_ms(&self) -> io::Result<u32> {
        if self.aborted {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "named pipe channel aborted after previous timeout",
            ));
        }
        let budget = match self.deadline {
            Some(deadline) => match deadline.checked_duration_since(Instant::now()) {
                Some(rem) if !rem.is_zero() => rem.min(self.timeout),
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "named pipe request exceeded 80ms budget",
                    ));
                }
            },
            None => self.timeout,
        };
        let ms = u32::try_from(budget.as_millis())
            .unwrap_or(PIPE_IO_TIMEOUT_MS)
            .clamp(1, PIPE_IO_TIMEOUT_MS);
        Ok(ms)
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
            ResetEvent(self.event).map_err(|error| io_error_from_windows(&error))?;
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
                    Err(err) => Err(io_error_from_windows(&err)),
                }
            }
            Err(error) if error.code() == HRESULT::from_win32(ERROR_IO_PENDING.0) => {
                // 内核已持有 overlapped 与调用方缓冲区指针，挂上强安全守卫直到内核彻底归还控制权。
                let mut pending = PendingIoGuard {
                    handle: self.handle,
                    overlapped: &overlapped,
                    settled: false,
                };
                let waited = unsafe { WaitForSingleObject(self.event, wait_ms) };
                if waited == WAIT_OBJECT_0 {
                    let mut transferred = 0u32;
                    let result = unsafe {
                        GetOverlappedResult(self.handle, &overlapped, &mut transferred, true)
                    };
                    pending.settled = true;
                    match result {
                        Ok(()) => Ok(transferred as usize),
                        Err(err) if is_read && is_pipe_eof(&err) => Ok(0),
                        Err(err) => Err(io_error_from_windows(&err)),
                    }
                } else {
                    // 超时（WAIT_TIMEOUT）或等待异常：严格先 CancelIoEx 再阻塞 GetOverlappedResult(..., TRUE)。
                    unsafe {
                        let _ = CancelIoEx(self.handle, Some(&overlapped));
                        let mut transferred = 0u32;
                        let _ =
                            GetOverlappedResult(self.handle, &overlapped, &mut transferred, true);
                    }
                    pending.settled = true;
                    self.aborted = true;
                    let reason = if waited == WAIT_TIMEOUT {
                        "named pipe I/O timed out after 80ms"
                    } else {
                        "named pipe overlapped wait failed"
                    };
                    Err(io::Error::new(io::ErrorKind::TimedOut, reason))
                }
            }
            Err(error) if is_read && is_pipe_eof(&error) => Ok(0),
            Err(error) => Err(io_error_from_windows(&error)),
        }
    }
}

enum IoOp<'a> {
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

/// 挂起 Overlapped I/O 的退栈安全守卫：若任何路径（含提前返回或 unwind）未显式落定，
/// `Drop` 中强制执行 `CancelIoEx` + `GetOverlappedResult(..., TRUE)` 等待内核归还缓冲。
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

impl TimedStream for PipeStream {
    fn begin_exchange(&mut self) {
        self.deadline = Some(Instant::now() + self.timeout);
    }

    fn finish_exchange(&mut self) {
        self.deadline = None;
    }
}

impl Read for PipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.transfer(IoOp::Read(buf))
    }
}

impl Write for PipeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.transfer(IoOp::Write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        // 命名管道上 FlushFileBuffers 会无限阻塞等待对端读空，必须保持空操作。
        Ok(())
    }
}

impl Drop for PipeStream {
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

/// 解包 Win32 `FACILITY_WIN32` (`0x8007xxxx`) HRESULT 为真实 Win32 错误码，保留 `ErrorKind` 与管道忙/超时判定。
pub(crate) fn io_error_from_windows(error: &windows::core::Error) -> io::Error {
    const FACILITY_WIN32_PREFIX: u32 = 0x8007_0000;
    let raw = error.code().0 as u32;
    if raw & 0xFFFF_0000 == FACILITY_WIN32_PREFIX {
        io::Error::from_raw_os_error((raw & 0xFFFF) as i32)
    } else {
        io::Error::from_raw_os_error(error.code().0)
    }
}

fn is_pipe_eof(error: &windows::core::Error) -> bool {
    let code = error.code();
    code == HRESULT::from_win32(ERROR_BROKEN_PIPE.0)
        || code == HRESULT::from_win32(ERROR_PIPE_NOT_CONNECTED.0)
        || code == HRESULT::from_win32(ERROR_NO_DATA.0)
}

pub fn connect_default() -> io::Result<PipeStream> {
    connect(DEFAULT_PIPE_NAME)
}

pub fn connect(name: &str) -> io::Result<PipeStream> {
    connect_with_timeout(name, PIPE_IO_TIMEOUT)
}

pub fn connect_with_timeout(name: &str, timeout: Duration) -> io::Result<PipeStream> {
    let wide = HSTRING::from(name);
    let mut attempts = 0;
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
            Ok(handle) if !handle.is_invalid() => return PipeStream::from_raw(handle, timeout),
            Ok(_) => return Err(io::Error::last_os_error()),
            Err(error)
                if error.code() == HRESULT::from_win32(ERROR_PIPE_BUSY.0)
                    && attempts < BUSY_RETRIES =>
            {
                attempts += 1;
                let _ = unsafe { WaitNamedPipeW(&wide, BUSY_WAIT_MS) };
            }
            Err(error) => return Err(io_error_from_windows(&error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::thread;

    use qingjian_ipc::protocol::{
        InputSettings, KeyEvent, ServerMessage, SessionId, read_message, write_message,
    };
    use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE,
        PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    use super::*;
    use crate::client::EngineClient;
    use crate::error::ClientError;

    #[test]
    fn busy_wait_budget_is_at_most_80ms() {
        const { assert!(BUSY_WAIT_MS <= 80) };
        const { assert!(PIPE_IO_TIMEOUT_MS == 80) };
    }

    #[test]
    fn windows_hresult_unwraps_win32_error_codes_for_io_classification() {
        use windows::Win32::Foundation::{
            E_FAIL, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_SEM_TIMEOUT,
        };

        let busy = io_error_from_windows(&windows::core::Error::from(HRESULT::from_win32(
            ERROR_PIPE_BUSY.0,
        )));
        assert_eq!(busy.raw_os_error(), Some(ERROR_PIPE_BUSY.0 as i32));

        let sem_timeout = io_error_from_windows(&windows::core::Error::from(HRESULT::from_win32(
            ERROR_SEM_TIMEOUT.0,
        )));
        assert_eq!(sem_timeout.raw_os_error(), Some(ERROR_SEM_TIMEOUT.0 as i32));

        let not_found = io_error_from_windows(&windows::core::Error::from(HRESULT::from_win32(
            ERROR_FILE_NOT_FOUND.0,
        )));
        assert_eq!(not_found.kind(), io::ErrorKind::NotFound);

        let generic = io_error_from_windows(&windows::core::Error::from(E_FAIL));
        assert_eq!(generic.raw_os_error(), Some(E_FAIL.0));
    }

    #[test]
    fn overlapped_pipe_aborts_cleanly_within_80ms_when_server_stalls() {
        let pipe_name = format!(
            r"\\.\pipe\qingjian-tsf-timeout-test-{}-{}",
            std::process::id(),
            Instant::now().elapsed().as_nanos()
        );
        let wide = HSTRING::from(pipe_name.as_str());
        let server_handle = unsafe {
            CreateNamedPipeW(
                &wide,
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                16 * 1024,
                16 * 1024,
                0,
                None,
            )
        };
        assert!(!server_handle.is_invalid());
        let raw_server = server_handle.0 as usize;
        let (release_tx, release_rx) = mpsc::channel::<()>();

        let server_thread = thread::spawn(move || {
            let handle = HANDLE(raw_server as *mut core::ffi::c_void);
            let _ = unsafe { ConnectNamedPipe(handle, None) };
            let mut file = unsafe {
                use std::os::windows::io::FromRawHandle;
                std::fs::File::from_raw_handle(handle.0)
            };
            // 正常响应 OpenSession，随后在下一条 Key 请求上故意卡住不回复。
            let _open: Option<qingjian_ipc::protocol::ClientMessage> =
                read_message(&mut file).unwrap();
            write_message(
                &mut file,
                &ServerMessage::SessionOpened {
                    session: SessionId(7),
                    input: InputSettings::default(),
                },
            )
            .unwrap();
            let _stalled_req: Option<qingjian_ipc::protocol::ClientMessage> =
                read_message(&mut file).unwrap();
            let _ = release_rx.recv_timeout(Duration::from_millis(600));
            let _ = unsafe { DisconnectNamedPipe(HANDLE(raw_server as *mut core::ffi::c_void)) };
        });

        let stream = connect(&pipe_name).expect("connect overlapped pipe");
        let (mut client, _) =
            EngineClient::open(stream, SessionId(7), None).expect("open session succeeds");

        let started = Instant::now();
        let Err(err) = client.key(KeyEvent::new(0x41, Some('a'), Default::default())) else {
            panic!("stalled server must time out");
        };
        let elapsed = started.elapsed();

        assert!(
            elapsed >= Duration::from_millis(65) && elapsed < Duration::from_millis(220),
            "expected ~80ms timeout, actual elapsed: {elapsed:?}"
        );
        match err {
            ClientError::Codec(qingjian_ipc::protocol::CodecError::Io(io_err)) => {
                assert_eq!(io_err.kind(), io::ErrorKind::TimedOut);
            }
            other => panic!("expected TimedOut Io error, got: {other:?}"),
        }

        drop(client);
        let _ = release_tx.send(());
        server_thread.join().unwrap();
    }
}
