//! 日志文件写入掩码包装器。

use std::borrow::Cow;
use std::io::{self, Write};

use super::mask;

/// 包在日志文件外面的写入器：每次写入先过一遍 [`mask`]。
pub struct MaskingWriter<W> {
    inner: W,
}

impl<W> MaskingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self { inner }
    }

    pub fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: Write> Write for MaskingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match mask(&String::from_utf8_lossy(buf)) {
            Cow::Borrowed(_) => self.inner.write_all(buf)?,
            Cow::Owned(masked) => self.inner.write_all(masked.as_bytes())?,
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
