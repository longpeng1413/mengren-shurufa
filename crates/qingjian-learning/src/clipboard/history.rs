//! [`ClipboardHistory`]：读写、去重、限量，图片文件的存与删。

use std::collections::HashSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use qingjian_core::storage::{read_text_lossy, write_atomic, write_atomic_str};
use sha2::{Digest, Sha256};

use super::ClipboardEntry;
use crate::error::LearningError;

pub const CLIPBOARD_FILE: &str = "clipboard.jsonl";

/// 图片存放的子目录（数据目录下）。
pub const CLIPBOARD_IMAGE_DIR: &str = "clipboard-images";

/// 缺省最多存多少条，可在设置里改（[`ClipboardHistory::set_limit`]）。
pub const DEFAULT_CLIPBOARD_LIMIT: usize = 1000;

/// 剪贴板图片文件在磁盘上的总上限；超了先淘汰最旧的图片条目。
pub const MAX_CLIPBOARD_IMAGE_BYTES: u64 = 128 * 1024 * 1024;

/// 一条文字最多存多少字符；再长的截断（整篇文章复制进来不该撑大文件）。
pub const MAX_CLIPBOARD_TEXT_CHARS: usize = 1_000_000;

#[derive(Debug, Clone)]
pub struct ClipboardHistory {
    /// 新的在前。
    entries: Vec<ClipboardEntry>,

    limit: usize,

    /// 数据目录；`None` 只在内存里记（图片也不存）。
    dir: Option<PathBuf>,

    image_limit: u64,
}

impl Default for ClipboardHistory {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            limit: DEFAULT_CLIPBOARD_LIMIT,
            dir: None,
            image_limit: MAX_CLIPBOARD_IMAGE_BYTES,
        }
    }
}

impl ClipboardHistory {
    /// 读数据目录里的历史（不存在就从零开始）；读不了就退回只在内存里记。
    pub fn open(dir: &Path) -> Self {
        let path = dir.join(CLIPBOARD_FILE);
        match read_text_lossy(&path) {
            Ok(text) => {
                let mut history = Self {
                    entries: text.as_deref().map(parse).unwrap_or_default(),
                    limit: DEFAULT_CLIPBOARD_LIMIT,
                    dir: Some(dir.to_owned()),
                    image_limit: MAX_CLIPBOARD_IMAGE_BYTES,
                };
                if history.evict_images()
                    && let Err(error) = history.save()
                {
                    tracing::warn!(%error, "Clipboard image limit trim not saved");
                }
                history.remove_orphan_images();
                history
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "剪贴板历史读不了，本次只在内存里记");
                Self::default()
            }
        }
    }

    /// 新的在前。
    pub fn entries(&self) -> &[ClipboardEntry] {
        &self.entries
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    #[cfg(test)]
    fn set_image_limit_for_test(&mut self, bytes: u64) {
        self.image_limit = bytes;
    }

    /// 改最多存多少条（至少 1）；已有的超了就丢最旧的。
    pub fn set_limit(&mut self, limit: usize) -> Result<(), LearningError> {
        self.limit = limit.max(1);
        if self.entries.len() > self.limit {
            self.trim();
            self.save()?;
        }
        Ok(())
    }

    /// 图片文件的完整路径；不是图片条目或只在内存里时为 `None`。
    pub fn image_path(&self, entry: &ClipboardEntry) -> Option<PathBuf> {
        Some(
            self.dir
                .as_ref()?
                .join(CLIPBOARD_IMAGE_DIR)
                .join(entry.image.as_ref()?),
        )
    }

    /// 记一次复制文字（`at` 是 Unix 秒）：原样存，空白的不记；已有同样文字的挪到最前。返回有没有变。
    pub fn add_at(&mut self, text: &str, at: i64) -> Result<bool, LearningError> {
        if text.trim().is_empty() {
            return Ok(false);
        }
        let text: String = text.chars().take(MAX_CLIPBOARD_TEXT_CHARS).collect();
        self.push(ClipboardEntry {
            text,
            image: None,
            at,
        })
    }

    /// 记一次现在复制的文字。
    pub fn add(&mut self, text: &str) -> Result<bool, LearningError> {
        self.add_at(text, now())
    }

    /// 记一次复制图片：`bytes` 是图片文件内容，`extension` 是扩展名（`png`、`jpg`）。按内容取名，同一张挪到最前。
    /// 只在内存里记时不存图片。
    pub fn add_image_at(
        &mut self,
        bytes: &[u8],
        extension: &str,
        at: i64,
    ) -> Result<bool, LearningError> {
        let Some(name) = self.store_image(bytes, extension)? else {
            return Ok(false);
        };
        self.push(ClipboardEntry {
            text: String::new(),
            image: Some(name),
            at,
        })
    }

    /// 别的设备同步来的文字：按它的时刻排进去，不抢最前。存下了回真（空白的不存）。
    pub fn merge_text_at(&mut self, text: &str, at: i64) -> Result<bool, LearningError> {
        if text.trim().is_empty() {
            return Ok(false);
        }
        self.place(ClipboardEntry {
            text: text.to_owned(),
            image: None,
            at,
        })?;
        Ok(true)
    }

    /// 别的设备同步来的图片，同 [`Self::merge_text_at`]。
    pub fn merge_image_at(
        &mut self,
        bytes: &[u8],
        extension: &str,
        at: i64,
    ) -> Result<bool, LearningError> {
        let Some(name) = self.store_image(bytes, extension)? else {
            return Ok(false);
        };
        self.place(ClipboardEntry {
            text: String::new(),
            image: Some(name),
            at,
        })?;
        Ok(true)
    }

    /// 图片存成文件，回文件名；只在内存里记或内容为空时为 `None`。
    fn store_image(&self, bytes: &[u8], extension: &str) -> Result<Option<String>, LearningError> {
        let Some(dir) = &self.dir else {
            return Ok(None);
        };
        if bytes.is_empty() {
            return Ok(None);
        }
        let extension: String = extension
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(5)
            .collect();
        let digest = format!("{:x}", Sha256::digest(bytes));
        let name = format!(
            "{}.{}",
            digest,
            if extension.is_empty() {
                "png"
            } else {
                &extension
            }
        );
        let images = dir.join(CLIPBOARD_IMAGE_DIR);
        std::fs::create_dir_all(&images)?;
        let path = images.join(&name);
        if !image_file_matches(&path, bytes.len() as u64, &digest) {
            write_atomic(&path, |writer| writer.write_all(bytes))?;
        }
        Ok(Some(name))
    }

    pub fn add_image(&mut self, bytes: &[u8], extension: &str) -> Result<bool, LearningError> {
        self.add_image_at(bytes, extension, now())
    }

    /// 删掉第 `index` 条（新的在前数）；越界不动。
    pub fn remove(&mut self, index: usize) -> Result<(), LearningError> {
        if index >= self.entries.len() {
            return Ok(());
        }
        let removed = self.entries.remove(index);
        self.forget_image(&removed);
        self.save()
    }

    pub fn clear(&mut self) -> Result<(), LearningError> {
        for entry in std::mem::take(&mut self.entries) {
            self.forget_image(&entry);
        }
        self.save()
    }

    /// 放到最前：同一条（同样的文字或同一张图）先拿掉，再按上限丢最旧的。
    fn push(&mut self, entry: ClipboardEntry) -> Result<bool, LearningError> {
        let same = |other: &ClipboardEntry| other.text == entry.text && other.image == entry.image;
        if self.entries.first().is_some_and(same) {
            return Ok(false);
        }
        self.entries.retain(|other| !same(other));
        self.entries.insert(0, entry);
        self.trim();
        self.save()?;
        Ok(true)
    }

    /// 按时刻插进去：新的在前；同一条先拿掉。
    fn place(&mut self, entry: ClipboardEntry) -> Result<(), LearningError> {
        self.entries
            .retain(|other| other.text != entry.text || other.image != entry.image);
        let position = self
            .entries
            .iter()
            .position(|other| other.at <= entry.at)
            .unwrap_or(self.entries.len());
        self.entries.insert(position, entry);
        self.trim();
        self.save()
    }

    fn trim(&mut self) {
        while self.entries.len() > self.limit {
            if let Some(dropped) = self.entries.pop() {
                self.forget_image(&dropped);
            }
        }
        self.evict_images();
        self.remove_orphan_images();
    }

    /// 图片总字节超限时从最旧的图片条目开始丢，最新的一张不动。
    fn evict_images(&mut self) -> bool {
        let Some(dir) = &self.dir else {
            return false;
        };
        let images = dir.join(CLIPBOARD_IMAGE_DIR);
        let size_of = |name: &str| {
            std::fs::metadata(images.join(name))
                .map(|metadata| metadata.len())
                .unwrap_or(0)
        };
        let mut total: u64 = self
            .entries
            .iter()
            .filter_map(|entry| entry.image.as_deref())
            .map(size_of)
            .sum();
        let newest_image = self.entries.iter().position(|entry| entry.image.is_some());
        let mut changed = false;
        let mut index = self.entries.len();
        while total > self.image_limit && index > 0 {
            index -= 1;
            let Some(name) = self
                .entries
                .get(index)
                .and_then(|entry| entry.image.as_deref())
            else {
                continue;
            };
            // 最新的一张无论如何先留着，刚复制的不能一进来就丢。
            if Some(index) == newest_image {
                break;
            }
            let size = size_of(name);
            let removed = self.entries.remove(index);
            self.forget_image(&removed);
            total = total.saturating_sub(size);
            changed = true;
        }
        changed
    }

    /// 启动或裁剪时清掉没有任何条目引用的图片文件；临时文件留给原子写自己清理。
    fn remove_orphan_images(&self) {
        let Some(dir) = &self.dir else {
            return;
        };
        let images = dir.join(CLIPBOARD_IMAGE_DIR);
        let Ok(files) = std::fs::read_dir(&images) else {
            return;
        };
        let referenced: HashSet<&str> = self
            .entries
            .iter()
            .filter_map(|entry| entry.image.as_deref())
            .collect();
        for file in files.flatten() {
            let name = file.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.starts_with('.') || referenced.contains(name) {
                continue;
            }
            if file.file_type().map(|kind| kind.is_file()).unwrap_or(false)
                && let Err(error) = std::fs::remove_file(file.path())
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, "Clipboard orphan image not removed");
            }
        }
    }

    /// 条目拿掉之后，没别的条目用这张图就删文件（删不掉只记日志，留个孤儿文件不碍事）。
    fn forget_image(&self, removed: &ClipboardEntry) {
        let Some(name) = &removed.image else {
            return;
        };
        if self
            .entries
            .iter()
            .any(|entry| entry.image.as_ref() == Some(name))
        {
            return;
        }
        if let Some(path) = self.image_path(removed)
            && let Err(error) = std::fs::remove_file(&path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(path = %path.display(), %error, "剪贴板图片删不掉");
        }
    }

    fn save(&self) -> Result<(), LearningError> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        let text: String = self
            .entries
            .iter()
            .map(|entry| serde_json::to_string(entry).expect("剪贴板条目总能序列化") + "\n")
            .collect();
        write_atomic_str(&dir.join(CLIPBOARD_FILE), &text)?;
        Ok(())
    }
}

fn now() -> i64 {
    jiff::Timestamp::now().as_second()
}

fn image_file_matches(path: &Path, expected_len: u64, expected_digest: &str) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if metadata.len() != expected_len {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buffer[..read]),
            Err(_) => return false,
        }
    }
    format!("{:x}", hasher.finalize()) == expected_digest
}

/// 坏行跳过。
fn parse(text: &str) -> Vec<ClipboardEntry> {
    text.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("qj-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn texts(history: &ClipboardHistory) -> Vec<String> {
        history
            .entries()
            .iter()
            .map(|entry| entry.text.clone())
            .collect()
    }

    #[test]
    fn keeps_text_verbatim_newest_first_without_duplicates() {
        let dir = temp_dir("clipboard-order");
        let mut history = ClipboardHistory::open(&dir);
        let code = "fn main() {\n\tprintln!(\"hi\");\n}\n";
        assert!(history.add_at("一", 1).unwrap());
        assert!(history.add_at(code, 2).unwrap());
        assert!(!history.add_at(code, 3).unwrap());
        assert!(history.add_at("一", 4).unwrap());
        assert!(!history.add_at("  \n", 5).unwrap());
        assert_eq!(texts(&ClipboardHistory::open(&dir)), ["一", code]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn limit_drops_oldest() {
        let dir = temp_dir("clipboard-limit");
        let mut history = ClipboardHistory::open(&dir);
        for (i, text) in ["a", "b", "c"].into_iter().enumerate() {
            history.add_at(text, i as i64).unwrap();
        }
        history.set_limit(2).unwrap();
        assert_eq!(texts(&history), ["c", "b"]);
        history.add_at("d", 9).unwrap();
        assert_eq!(texts(&ClipboardHistory::open(&dir)), ["d", "c"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn images_are_stored_once_and_deleted_with_their_entry() {
        let dir = temp_dir("clipboard-image");
        let mut history = ClipboardHistory::open(&dir);
        assert!(history.add_image_at(b"\x89PNG fake", "png", 1).unwrap());
        history.add_at("文字", 2).unwrap();
        assert!(history.add_image_at(b"\x89PNG fake", "png", 3).unwrap());
        assert_eq!(history.entries().len(), 2);
        let path = history.image_path(&history.entries()[0]).unwrap();
        assert!(path.is_file());
        history.remove(0).unwrap();
        assert!(!path.exists());
        assert_eq!(texts(&ClipboardHistory::open(&dir)), ["文字"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn skips_bad_lines() {
        assert_eq!(parse("{\"text\":\"a\",\"at\":1}\nbroken\n").len(), 1);
    }

    #[test]
    fn image_files_use_sha256_names_and_atomic_repair() {
        let dir = temp_dir("clipboard-image-atomic");
        let mut history = ClipboardHistory::open(&dir);
        let bytes = b"\x89PNG native payload";
        assert!(history.add_image_at(bytes, "png", 1).unwrap());
        let name = history.entries()[0].image.clone().unwrap();
        assert_eq!(name.len(), 64 + 4);
        let path = dir.join(CLIPBOARD_IMAGE_DIR).join(&name);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        // 半截文件必须被识别并原子重写，不能留下损坏内容。
        std::fs::write(&path, &bytes[..4]).unwrap();
        assert!(!history.add_image_at(bytes, "png", 2).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn image_disk_limit_evicts_oldest_images_and_keeps_newest() {
        let dir = temp_dir("clipboard-image-limit");
        let mut history = ClipboardHistory::open(&dir);
        history.set_image_limit_for_test(10);
        assert!(history.add_image_at(b"111111", "png", 1).unwrap());
        assert!(history.add_image_at(b"222222", "png", 2).unwrap());
        assert!(history.add_image_at(b"333333", "png", 3).unwrap());
        let images: Vec<_> = history
            .entries()
            .iter()
            .filter_map(|entry| entry.image.clone())
            .collect();
        assert_eq!(images.len(), 1);
        let files = std::fs::read_dir(dir.join(CLIPBOARD_IMAGE_DIR))
            .unwrap()
            .count();
        assert_eq!(files, 1);
        // 单张超过总上限也保留，刚存下的图片不能凭空消失。
        assert!(history.add_image_at(b"123456789012", "png", 4).unwrap());
        assert_eq!(history.entries().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn image_disk_limit_keeps_newest_image_when_newest_entry_is_text() {
        let dir = temp_dir("clipboard-image-limit-text");
        let mut history = ClipboardHistory::open(&dir);
        history.set_image_limit_for_test(20);
        assert!(history.add_image_at(b"111111", "png", 1).unwrap());
        let old = history.entries()[0].image.clone().unwrap();
        assert!(history.add_image_at(b"222222", "png", 2).unwrap());
        let newest = history.entries()[0].image.clone().unwrap();
        history.add_at("文字", 3).unwrap();
        history.set_image_limit_for_test(6);
        history.add_at("再一条文字", 4).unwrap();
        assert_eq!(texts(&history), ["再一条文字", "文字", ""]);
        let images: Vec<_> = history
            .entries()
            .iter()
            .filter_map(|entry| entry.image.clone())
            .collect();
        assert_eq!(images, vec![newest.clone()]);
        let images_dir = dir.join(CLIPBOARD_IMAGE_DIR);
        assert!(images_dir.join(&newest).is_file());
        assert!(!images_dir.join(&old).exists());
        assert_eq!(std::fs::read_dir(images_dir).unwrap().count(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn opening_history_removes_orphan_images_but_keeps_referenced() {
        let dir = temp_dir("clipboard-image-orphan");
        let mut history = ClipboardHistory::open(&dir);
        assert!(history.add_image_at(b"kept", "png", 1).unwrap());
        let keep = history.entries()[0].image.clone().unwrap();
        let images = dir.join(CLIPBOARD_IMAGE_DIR);
        std::fs::write(images.join("orphan.png"), b"orphan").unwrap();
        std::fs::write(images.join(".partial.tmp-1"), b"partial").unwrap();
        let _reopened = ClipboardHistory::open(&dir);
        assert!(images.join(&keep).is_file());
        assert!(!images.join("orphan.png").exists());
        assert!(images.join(".partial.tmp-1").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
