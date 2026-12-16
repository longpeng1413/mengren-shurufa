//! 一条 [`Record`] 的线上格式：4 字节头长度 + JSON 头 + 图片原始字节，图片不必转 base64 变大。

use std::io::{Read, Write};

use serde::{Deserialize, Serialize};

use crate::channel::{MAX_MESSAGE, NOT_PAIRED, NOT_PAIRED_ACK, SecureChannel};
use crate::error::SyncError;
use crate::record::{Record, RecordKind, Stamp};

const MAX_PREALLOC: usize = 256 * 1024;

#[derive(Serialize, Deserialize)]
struct Header {
    stamp: Stamp,

    kind: RecordKind,

    text: String,

    extension: String,
}

pub(crate) fn encode_record(record: &Record) -> Result<Vec<u8>, SyncError> {
    let header = header_of(record)?;
    let length = u32::try_from(header.len())
        .map_err(|_| SyncError::Protocol("record header too large".to_owned()))?;
    let mut message = Vec::with_capacity(4 + header.len() + record.image.len());
    message.extend_from_slice(&length.to_be_bytes());
    message.extend_from_slice(&header);
    message.extend_from_slice(&record.image);
    Ok(message)
}

/// 直接按 `[tag, 4B header_len, header_json, content_bytes]` 分段交给加密通道，避免整张图片先拼接、再复制。
pub(crate) fn send_record<S: Read + Write>(
    channel: &mut SecureChannel<S>,
    tag: u8,
    record: &Record,
) -> Result<(), SyncError> {
    let header = header_of(record)?;
    let length = u32::try_from(header.len())
        .map_err(|_| SyncError::Protocol("record header too large".to_owned()))?;
    let tag = [tag];
    let length = length.to_be_bytes();
    channel.send_parts(&[&tag, &length, &header, &record.image])
}

fn header_of(record: &Record) -> Result<Vec<u8>, SyncError> {
    Ok(serde_json::to_vec(&Header {
        stamp: record.stamp.clone(),
        kind: record.kind,
        text: record.text.clone(),
        extension: record.extension.clone(),
    })?)
}

pub(crate) fn decode_record(mut message: Vec<u8>) -> Result<Record, SyncError> {
    let truncated = || SyncError::Protocol("truncated record".to_owned());
    let (length, rest) = message.split_first_chunk::<4>().ok_or_else(truncated)?;
    let length = u32::from_be_bytes(*length) as usize;
    if length > rest.len() {
        return Err(truncated());
    }
    let (header, _) = rest.split_at(length);
    let header: Header = serde_json::from_slice(header)?;
    message.drain(..4 + length);
    Ok(Record {
        stamp: header.stamp,
        kind: header.kind,
        text: header.text,
        image: message,
        extension: header.extension,
    })
}

/// 越过加密通道的流式记录：`Record` 的图片直接收进最终缓冲，其余帧保持原样交给上层。
pub(crate) enum ReceivedFrame {
    Record(Record),

    Frame(Vec<u8>),
}

pub(crate) fn receive_frame<S: Read + Write>(
    channel: &mut SecureChannel<S>,
    record_tag: u8,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<ReceivedFrame, SyncError> {
    let total = channel.receive_start(MAX_MESSAGE)?;
    let mut decoder = Decoder::new(record_tag, total);
    channel.receive_body(total, progress, &mut |chunk| decoder.feed(chunk))?;
    let frame = decoder.finish()?;
    if let ReceivedFrame::Frame(bytes) = &frame
        && bytes.as_slice() == NOT_PAIRED
    {
        let _ = channel.send(NOT_PAIRED_ACK);
    }
    Ok(frame)
}

struct RecordParts {
    total: usize,

    header: Vec<u8>,

    header_len: Option<usize>,

    parsed: Option<Header>,

    image: Vec<u8>,
}

enum Mode {
    Frame(Vec<u8>),

    Record(RecordParts),
}

struct Decoder {
    record_tag: u8,

    total: usize,

    mode: Option<Mode>,
}

impl Decoder {
    fn new(record_tag: u8, total: usize) -> Self {
        Self {
            record_tag,
            total,
            mode: None,
        }
    }

    fn feed(&mut self, chunk: &[u8]) -> Result<(), SyncError> {
        if chunk.is_empty() {
            return Ok(());
        }
        if self.mode.is_none() {
            let tag = chunk[0];
            if tag != self.record_tag || self.total == 1 {
                let mut frame = Vec::with_capacity(self.total.min(MAX_PREALLOC));
                frame.extend_from_slice(chunk);
                self.mode = Some(Mode::Frame(frame));
                return Ok(());
            }
            self.mode = Some(Mode::Record(RecordParts {
                total: self.total,
                header: Vec::new(),
                header_len: None,
                parsed: None,
                image: Vec::new(),
            }));
            let Some(Mode::Record(parts)) = self.mode.as_mut() else {
                unreachable!();
            };
            return parts.feed(&chunk[1..]);
        }
        match self.mode.as_mut() {
            Some(Mode::Frame(frame)) => frame.extend_from_slice(chunk),
            Some(Mode::Record(parts)) => parts.feed(chunk)?,
            None => unreachable!(),
        }
        Ok(())
    }

    fn finish(self) -> Result<ReceivedFrame, SyncError> {
        match self.mode {
            Some(Mode::Frame(frame)) => Ok(ReceivedFrame::Frame(frame)),
            Some(Mode::Record(parts)) => {
                let header = parts
                    .parsed
                    .ok_or_else(|| SyncError::Protocol("truncated record".to_owned()))?;
                if parts.image.len() + parts.header.len() + 1 != parts.total {
                    return Err(SyncError::Protocol("truncated record".to_owned()));
                }
                Ok(ReceivedFrame::Record(Record {
                    stamp: header.stamp,
                    kind: header.kind,
                    text: header.text,
                    image: parts.image,
                    extension: header.extension,
                }))
            }
            None => Ok(ReceivedFrame::Frame(Vec::new())),
        }
    }
}

impl RecordParts {
    fn feed(&mut self, mut data: &[u8]) -> Result<(), SyncError> {
        if self.header_len.is_none() {
            let take = (4 - self.header.len()).min(data.len());
            self.header.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.header.len() < 4 {
                return Ok(());
            }
            let length = u32::from_be_bytes(
                self.header[..4]
                    .try_into()
                    .map_err(|_| SyncError::Protocol("truncated record".to_owned()))?,
            ) as usize;
            if 5_usize
                .checked_add(length)
                .is_none_or(|need| need > self.total)
            {
                return Err(SyncError::Protocol("truncated record".to_owned()));
            }
            self.header_len = Some(length);
        }
        let header_len = self.header_len.unwrap_or_default();
        if self.parsed.is_none() {
            let need = 4_usize
                .checked_add(header_len)
                .ok_or_else(|| SyncError::Protocol("record header too large".to_owned()))?;
            let take = (need - self.header.len()).min(data.len());
            self.header.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.header.len() < need {
                return Ok(());
            }
            let header: Header = serde_json::from_slice(&self.header[4..need])?;
            let content = self.total.saturating_sub(1 + need);
            self.image.reserve(content.min(MAX_PREALLOC));
            self.parsed = Some(header);
        }
        self.image.extend_from_slice(data);
        Ok(())
    }
}
