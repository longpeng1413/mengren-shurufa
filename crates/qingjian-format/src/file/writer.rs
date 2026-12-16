use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use zerocopy::IntoBytes;

use crate::{
    FORMAT_VERSION, FormatError, Header, Kind, MAGIC, META_TAG, Metadata, SECTION_ALIGN,
    SectionEntry,
};

/// 攒分节、写文件。分节按加入顺序落盘，`META` 自动排第一。
pub struct Writer {
    /// 数据种类。
    kind: Kind,

    /// (标签, 正文)。
    sections: Vec<([u8; 4], Vec<u8>)>,
}

impl Writer {
    pub fn new(kind: Kind, metadata: &Metadata) -> Result<Self, FormatError> {
        Ok(Self {
            kind,
            sections: vec![(META_TAG, metadata.to_toml()?.into_bytes())],
        })
    }

    /// 加一节。标签在同一文件里不能重复。
    pub fn section(mut self, tag: [u8; 4], bytes: &[u8]) -> Self {
        debug_assert!(
            !self.sections.iter().any(|(t, _)| *t == tag),
            "duplicate section tag"
        );
        self.sections.push((tag, bytes.to_vec()));
        self
    }

    /// 写到 `path`：先写同目录临时文件再改名，读的一方永远看不到半个文件。
    pub fn write_to(self, path: &Path) -> Result<(), FormatError> {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let (temp, file) = loop {
            let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let mut name = path.as_os_str().to_owned();
            name.push(format!(".{}.{sequence}.tmp", std::process::id()));
            let temp = std::path::PathBuf::from(name);
            match File::create_new(&temp) {
                Ok(file) => break (temp, file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        };
        let mut out = BufWriter::new(file);
        let written = self
            .write(&mut out)
            .and_then(|()| out.flush().map_err(FormatError::from))
            .and_then(|()| out.get_ref().sync_all().map_err(FormatError::from));
        drop(out);
        let result = written.and_then(|()| std::fs::rename(&temp, path).map_err(FormatError::from));
        if result.is_err() {
            drop(std::fs::remove_file(&temp));
        }
        result
    }

    /// 写到任意输出。
    pub fn write(self, out: &mut impl Write) -> Result<(), FormatError> {
        let count = self.sections.len();
        let header = Header {
            magic: MAGIC,
            version: FORMAT_VERSION,
            kind: self.kind.code(),
            section_count: u32::try_from(count).map_err(|_| FormatError::Truncated)?,
            reserved: [0; 16],
        };
        let table_end = count
            .checked_mul(SectionEntry::SIZE)
            .and_then(|bytes| Header::SIZE.checked_add(bytes))
            .ok_or(FormatError::Truncated)?;
        let mut offset = align_up(table_end)?;
        let mut entries = Vec::with_capacity(count);
        for (tag, bytes) in &self.sections {
            entries.push(SectionEntry {
                tag: *tag,
                reserved: 0,
                offset: offset as u64,
                length: u64::try_from(bytes.len())
                    .map_err(|_| FormatError::SectionTooLarge(*tag))?,
            });
            let end = offset
                .checked_add(bytes.len())
                .ok_or(FormatError::SectionTooLarge(*tag))?;
            offset = align_up(end)?;
        }
        out.write_all(header.as_bytes())?;
        for entry in &entries {
            out.write_all(entry.as_bytes())?;
        }
        write_padding(out, table_end)?;
        let mut position = align_up(table_end)?;
        for (_, bytes) in &self.sections {
            out.write_all(bytes)?;
            position += bytes.len();
            write_padding(out, position)?;
            position = align_up(position)?;
        }
        Ok(())
    }
}

/// 向上对齐到 [`SECTION_ALIGN`]。
fn align_up(offset: usize) -> Result<usize, FormatError> {
    offset
        .div_ceil(SECTION_ALIGN)
        .checked_mul(SECTION_ALIGN)
        .ok_or(FormatError::Truncated)
}

fn write_padding(out: &mut impl Write, position: usize) -> Result<(), FormatError> {
    let padding = align_up(position)? - position;
    if padding > 0 {
        out.write_all(&[0u8; SECTION_ALIGN][..padding])?;
    }
    Ok(())
}
