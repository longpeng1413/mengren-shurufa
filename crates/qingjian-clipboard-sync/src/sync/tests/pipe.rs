//! 内存双向分片字节管道（支持 `fail_after_bytes` 精确字节流中途断链注入）与后台响应端工作线程。

use std::io::{Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

pub(super) struct DuplexPipe {
    tx: Option<Sender<Vec<u8>>>,

    rx: Receiver<Vec<u8>>,

    unread: Vec<u8>,

    offset: usize,

    chunk_cap: usize,

    pub fail_after_bytes: Option<usize>,
}

impl DuplexPipe {
    pub fn pair(chunk_a: usize, chunk_b: usize) -> (Self, Self) {
        Self::pair_with_fault(chunk_a, chunk_b, None, None)
    }

    pub fn pair_with_fault(
        chunk_a: usize,
        chunk_b: usize,
        fail_a: Option<usize>,
        fail_b: Option<usize>,
    ) -> (Self, Self) {
        let ((tx_ab, rx_ab), (tx_ba, rx_ba)) = (mpsc::channel(), mpsc::channel());
        let make = |tx, rx, cap: usize, fail_after_bytes| Self {
            tx: Some(tx),
            rx,
            unread: Vec::new(),
            offset: 0,
            chunk_cap: cap.max(1),
            fail_after_bytes,
        };
        (
            make(tx_ab, rx_ba, chunk_a, fail_a),
            make(tx_ba, rx_ab, chunk_b, fail_b),
        )
    }
}

impl Read for DuplexPipe {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.fail_after_bytes == Some(0) {
            self.tx.take();
            self.unread.clear();
            self.offset = 0;
            return Ok(0);
        }
        if self.offset >= self.unread.len() {
            match self.rx.recv_timeout(Duration::from_secs(5)) {
                Ok(data) => {
                    self.unread = data;
                    self.offset = 0;
                }
                Err(RecvTimeoutError::Disconnected) => return Ok(0),
                Err(RecvTimeoutError::Timeout) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "simulation duplex pipe watchdog timeout (potential deadlock)",
                    ));
                }
            }
        }
        let avail = &self.unread[self.offset..];
        let mut count = avail.len().min(buf.len()).min(self.chunk_cap);
        if let Some(rem) = self.fail_after_bytes {
            count = count.min(rem);
        }
        buf[..count].copy_from_slice(&avail[..count]);
        self.offset += count;
        if let Some(rem) = &mut self.fail_after_bytes {
            *rem -= count;
            if *rem == 0 {
                self.tx.take();
            }
        }
        Ok(count)
    }
}

impl Write for DuplexPipe {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.fail_after_bytes == Some(0) {
            self.tx.take();
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "injected mid-stream write disconnect",
            ));
        }
        let mut allowed = buf.len();
        if let Some(rem) = self.fail_after_bytes {
            allowed = allowed.min(rem);
        }
        let Some(tx) = &self.tx else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "pipe closed",
            ));
        };
        tx.send(buf[..allowed].to_vec())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe closed"))?;
        if let Some(rem) = &mut self.fail_after_bytes {
            *rem -= allowed;
            if *rem == 0 {
                self.tx.take();
            }
        }
        Ok(allowed)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

type ResponderJob = Box<dyn FnOnce() + Send>;

pub(super) struct ResponderWorker {
    tx: Option<Sender<ResponderJob>>,

    handle: Option<std::thread::JoinHandle<()>>,
}

impl ResponderWorker {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<ResponderJob>();
        let handle = std::thread::spawn(move || {
            while let Ok(job) = rx.recv() {
                job();
            }
        });
        Self {
            tx: Some(tx),
            handle: Some(handle),
        }
    }

    pub fn run<R: Send + 'static>(&self, f: impl FnOnce() -> R + Send + 'static) -> Receiver<R> {
        let (res_tx, res_rx) = mpsc::channel();
        let tx = self.tx.as_ref().unwrap();
        tx.send(Box::new(move || {
            let _ = res_tx.send(f());
        }))
        .unwrap();
        res_rx
    }
}

impl Drop for ResponderWorker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}
