//! 事件驱动 I/O 封装：5 秒总截止时间握手流与严格先注销再释放句柄的 `PollerGuard`。

use polling::{Event, Events, Poller};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

fn timed_out() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "handshake deadline exceeded")
}

fn closed_target() -> std::io::Error {
    std::io::Error::other("poller guard source already extracted")
}

fn event_for(key: usize, readable: bool, writable: bool) -> Event {
    match (readable, writable) {
        (true, true) => Event::all(key),
        (true, false) => Event::readable(key),
        (false, true) => Event::writable(key),
        (false, false) => Event::none(key),
    }
}

pub(super) fn new_events(capacity: usize) -> Events {
    match NonZeroUsize::new(capacity) {
        Some(cap) => Events::with_capacity(cap),
        None => Events::new(),
    }
}

/// 分配避开 `0`（监听键）与 `usize::MAX`（`polling` 内部唤醒键）且未发生表内碰撞的唯一标识。
pub(super) fn alloc_unique_key(
    counter: &mut usize,
    mut in_use: impl FnMut(usize) -> bool,
) -> usize {
    loop {
        let candidate = *counter;
        *counter = match candidate.wrapping_add(1) {
            0 | usize::MAX => 1,
            next => next,
        };
        if candidate != 0 && candidate != usize::MAX && !in_use(candidate) {
            return candidate;
        }
    }
}

pub(super) fn would_block(error: &tungstenite::Error) -> bool {
    matches!(
        error,
        tungstenite::Error::Io(io_err)
            if matches!(
                io_err.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            )
    )
}

/// 握手期在每次读写前按固定总截止时刻动态裁剪超时，进入 Reactor 后切换为纯非阻塞流。
pub(super) struct DeadlineStream {
    tcp: TcpStream,

    deadline: Option<Instant>,

    prefetched: Vec<u8>,

    offset: usize,
}

impl DeadlineStream {
    pub fn with_prefetched(
        tcp: TcpStream,
        deadline: Instant,
        prefetched: Vec<u8>,
    ) -> std::io::Result<Self> {
        // Windows 接受的 socket 可能继承 listener 的非阻塞状态；同步 HTTP/WS 握手阶段先切回阻塞并交由截止时间控制。
        tcp.set_nonblocking(false)?;
        let _ = tcp.set_nodelay(true);
        Ok(Self {
            tcp,
            deadline: Some(deadline),
            prefetched,
            offset: 0,
        })
    }

    pub fn enter_nonblocking(&mut self) -> std::io::Result<()> {
        self.deadline = None;
        self.tcp.set_read_timeout(None)?;
        self.tcp.set_write_timeout(None)?;
        self.tcp.set_nonblocking(true)
    }

    pub fn tcp(&self) -> &TcpStream {
        &self.tcp
    }

    pub fn prefetched_bytes(&self) -> &[u8] {
        &self.prefetched[self.offset..]
    }

    pub fn remaining(&self) -> std::io::Result<Option<Duration>> {
        match self.deadline {
            Some(at) => {
                let rem = at
                    .checked_duration_since(Instant::now())
                    .filter(|d| !d.is_zero())
                    .ok_or_else(timed_out)?;
                Ok(Some(rem))
            }
            None => Ok(None),
        }
    }

    pub fn shutdown_write(&self) {
        let _ = self.tcp.shutdown(Shutdown::Write);
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.offset < self.prefetched.len() {
            self.remaining()?;
            let available = &self.prefetched[self.offset..];
            let count = available.len().min(buf.len());
            buf[..count].copy_from_slice(&available[..count]);
            self.offset += count;
            if self.offset >= self.prefetched.len() {
                self.prefetched = Vec::new();
                self.offset = 0;
            }
            return Ok(count);
        }
        loop {
            if let Some(timeout) = self.remaining()? {
                self.tcp.set_read_timeout(Some(timeout))?;
            }
            match self.tcp.read(buf) {
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        loop {
            if let Some(timeout) = self.remaining()? {
                self.tcp.set_write_timeout(Some(timeout))?;
            }
            match self.tcp.write(buf) {
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        loop {
            if let Some(timeout) = self.remaining()? {
                self.tcp.set_write_timeout(Some(timeout))?;
            }
            match self.tcp.flush() {
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }
}

/// # Safety
/// 实现者必须保证只要 `self` 存活，底层 OS socket 句柄保持有效且不可被外部偷换或提前关闭。
pub(super) unsafe trait PollTarget {
    fn add_to(&self, poller: &Poller, event: Event) -> std::io::Result<()>;

    fn modify_in(&self, poller: &Poller, event: Event) -> std::io::Result<()>;

    fn delete_from(&self, poller: &Poller) -> std::io::Result<()>;
}

// SAFETY: `TcpListener` 直接持有底层监听句柄，`PollerGuard` 不暴露 `&mut TcpListener`，且在销毁前调用 `delete`。
unsafe impl PollTarget for TcpListener {
    fn add_to(&self, poller: &Poller, event: Event) -> std::io::Result<()> {
        // SAFETY: `PollerGuard` 保证 `self` 在 `poller.delete(self)` 完成之后才会被 drop。
        unsafe { poller.add(self, event) }
    }

    fn modify_in(&self, poller: &Poller, event: Event) -> std::io::Result<()> {
        poller.modify(self, event)
    }

    fn delete_from(&self, poller: &Poller) -> std::io::Result<()> {
        poller.delete(self)
    }
}

// SAFETY: `TcpStream` 直接持有底层连接句柄，`PollerGuard` 不暴露 `&mut TcpStream`，且在交出或销毁前调用 `delete`。
unsafe impl PollTarget for TcpStream {
    fn add_to(&self, poller: &Poller, event: Event) -> std::io::Result<()> {
        // SAFETY: `PollerGuard` 在 `into_inner` 或 `Drop` 中先执行 `poller.delete(self)` 再移动或释放 `self`。
        unsafe { poller.add(self, event) }
    }

    fn modify_in(&self, poller: &Poller, event: Event) -> std::io::Result<()> {
        poller.modify(self, event)
    }

    fn delete_from(&self, poller: &Poller) -> std::io::Result<()> {
        poller.delete(self)
    }
}

// SAFETY: `WebSocket<DeadlineStream>` 内含唯一的 `TcpStream`，`PollerGuard` 不暴露 `&mut WebSocket` 防止替换底层句柄，且在 drop 前调用 `delete`。
unsafe impl PollTarget for WebSocket<DeadlineStream> {
    fn add_to(&self, poller: &Poller, event: Event) -> std::io::Result<()> {
        // SAFETY: `PollerGuard` 独占持有该 `WebSocket`，在 `Drop` 中严格先 `poller.delete` 底层 `TcpStream` 再释放它。
        unsafe { poller.add(self.get_ref().tcp(), event) }
    }

    fn modify_in(&self, poller: &Poller, event: Event) -> std::io::Result<()> {
        poller.modify(self.get_ref().tcp(), event)
    }

    fn delete_from(&self, poller: &Poller) -> std::io::Result<()> {
        poller.delete(self.get_ref().tcp())
    }
}

/// RAII 守卫：强制维护 Oneshot 重新武装状态，并在释放底层 socket 前从 `Poller` 注销。
pub(super) struct PollerGuard<S: PollTarget> {
    poller: Arc<Poller>,

    source: Option<S>,

    key: usize,

    armed: Option<(bool, bool)>,
}

impl<S: PollTarget> PollerGuard<S> {
    pub fn new(
        poller: Arc<Poller>,
        source: S,
        key: usize,
        readable: bool,
        writable: bool,
    ) -> std::io::Result<Self> {
        if key == usize::MAX {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "reserved poller notify key",
            ));
        }
        source.add_to(&poller, event_for(key, readable, writable))?;
        Ok(Self {
            poller,
            source: Some(source),
            key,
            armed: Some((readable, writable)),
        })
    }

    pub fn key(&self) -> usize {
        self.key
    }

    pub fn disarm(&mut self) {
        self.armed = None;
    }

    pub fn ensure_interest(&mut self, readable: bool, writable: bool) -> std::io::Result<()> {
        if self.armed == Some((readable, writable)) {
            return Ok(());
        }
        let Some(source) = &self.source else {
            return Err(closed_target());
        };
        source.modify_in(&self.poller, event_for(self.key, readable, writable))?;
        self.armed = Some((readable, writable));
        Ok(())
    }

    pub fn into_inner(mut self) -> Option<S> {
        let source = self.source.take()?;
        let _ = source.delete_from(&self.poller);
        Some(source)
    }
}

impl<S: PollTarget> Drop for PollerGuard<S> {
    fn drop(&mut self) {
        if let Some(source) = &self.source {
            let _ = source.delete_from(&self.poller);
        }
    }
}

impl PollerGuard<TcpListener> {
    pub fn accept(&self) -> std::io::Result<(TcpStream, SocketAddr)> {
        let Some(listener) = &self.source else {
            return Err(closed_target());
        };
        listener.accept()
    }
}

impl PollerGuard<TcpStream> {
    pub fn read_bytes(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Some(stream) = &mut self.source else {
            return Err(closed_target());
        };
        stream.read(buf)
    }
}

impl PollerGuard<WebSocket<DeadlineStream>> {
    pub fn read_message(&mut self) -> tungstenite::Result<Message> {
        let Some(ws) = &mut self.source else {
            return Err(tungstenite::Error::Io(closed_target()));
        };
        ws.read()
    }

    pub fn send_message(&mut self, message: Message) -> tungstenite::Result<()> {
        let Some(ws) = &mut self.source else {
            return Err(tungstenite::Error::Io(closed_target()));
        };
        ws.send(message)
    }

    pub fn flush_ws(&mut self) -> tungstenite::Result<()> {
        let Some(ws) = &mut self.source else {
            return Err(tungstenite::Error::Io(closed_target()));
        };
        ws.flush()
    }

    pub fn close_ws(&mut self) -> tungstenite::Result<()> {
        let Some(ws) = &mut self.source else {
            return Err(tungstenite::Error::Io(closed_target()));
        };
        ws.close(None)
    }

    pub fn shutdown_write(&self) {
        if let Some(ws) = &self.source {
            ws.get_ref().shutdown_write();
        }
    }

    pub fn discard_incoming(&mut self) -> std::io::Result<usize> {
        let Some(ws) = &mut self.source else {
            return Err(closed_target());
        };
        let mut scratch = [0u8; 1024];
        ws.get_mut().read(&mut scratch)
    }
}
