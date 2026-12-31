//! 线上帧格式：4 字节小端长度前缀 + JSON 消息体。

use std::io::{self, Read, Write};

use serde::Serialize;
use serde::de::DeserializeOwned;

/// 缺省命名管道名。
pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\qingjian";

/// 单帧上限，挡住坏长度前缀导致的巨量分配。
const MAX_FRAME: u32 = 16 * 1024 * 1024;

/// 编解码错误。
#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("io: {0}")]
    Io(#[from] io::Error),

    #[error("json: {0}")]
    Json(#[from] serde_json::Error),

    #[error("frame too large: {0} bytes")]
    TooLarge(usize),
}

/// 写一帧：长度前缀 + JSON，然后 flush。
pub fn write_message<W: Write, T: Serialize>(writer: &mut W, value: &T) -> Result<(), CodecError> {
    let mut frame = Vec::with_capacity(64);
    frame.extend_from_slice(&[0u8; 4]);
    serde_json::to_writer(&mut frame, value)?;
    let body_len = frame.len() - 4;
    let len = u32::try_from(body_len).map_err(|_| CodecError::TooLarge(body_len))?;
    if len > MAX_FRAME {
        return Err(CodecError::TooLarge(body_len));
    }
    frame[..4].copy_from_slice(&len.to_le_bytes());
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

/// 读一帧。对端在帧边界干净关闭返回 `Ok(None)`。
pub fn read_message<R: Read, T: DeserializeOwned>(reader: &mut R) -> Result<Option<T>, CodecError> {
    let mut len_buf = [0u8; 4];
    if !read_fully_or_eof(reader, &mut len_buf)? {
        return Ok(None);
    }
    let len = u32::from_le_bytes(len_buf);
    if len > MAX_FRAME {
        return Err(CodecError::TooLarge(len as usize));
    }
    let mut body = vec![0u8; len as usize];
    reader.read_exact(&mut body)?;
    Ok(Some(serde_json::from_slice(&body)?))
}

fn read_fully_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..])? {
            0 if filled == 0 => return Ok(false),
            0 => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed mid-frame",
                ));
            }
            read => filled += read,
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::io::{self, Cursor, Write};

    use super::{read_message, write_message};

    struct CountingWriter {
        writes: usize,
        buf: Vec<u8>,
    }

    impl Write for CountingWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.writes += 1;
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn write_message_emits_length_and_payload_in_a_single_write() {
        let mut writer = CountingWriter {
            writes: 0,
            buf: Vec::new(),
        };
        let payload = ("ping".to_owned(), 42u32);
        write_message(&mut writer, &payload).expect("write single frame");
        assert_eq!(writer.writes, 1, "frame must be written in one syscall");
        let mut cursor = Cursor::new(writer.buf);
        let decoded: Option<(String, u32)> = read_message(&mut cursor).expect("read single frame");
        assert_eq!(decoded, Some(payload));
        let eof: Option<(String, u32)> = read_message(&mut cursor).expect("eof");
        assert_eq!(eof, None);
    }
}
