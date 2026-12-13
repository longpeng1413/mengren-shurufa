//! 离线识别模型（SenseVoice Small int8，k2-fsa/sherpa-onnx 转换的 2024-07-17 官方版）在本机的那份：
//! 装没装好、占多大、删除，以及启动时清掉过期的半截下载与别的版本。下载在 [`download`]。
//! 模型与猛人快传同一份，放在快传 GitHub 的预发布页；换模型要换文件夹名与下面的哈希。

mod download;
mod file;

pub use download::DownloadProgress;
pub use file::ModelFile;

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// 离线语音识别模型种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OfflineModelKind {
    /// SenseVoice Small int8（轻量旧版 / Android 默认，约 229 MB）。
    #[default]
    SenseVoice,
    /// Qwen3-ASR 0.6B int8（高精度中英混说 + 原生热词，约 838 MB）。
    Qwen3Asr0_6B,
    /// FireRedASR2-CTC int8（中英极速，约 496 MB）。
    FireRedAsr2Ctc,
}

impl OfflineModelKind {
    pub fn id(self) -> &'static str {
        match self {
            Self::SenseVoice => "sensevoice",
            Self::Qwen3Asr0_6B => "qwen3-asr-0.6b",
            Self::FireRedAsr2Ctc => "firered-asr2",
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id.trim() {
            "qwen3-asr-0.6b" => Self::Qwen3Asr0_6B,
            "firered-asr2" => Self::FireRedAsr2Ctc,
            _ => Self::SenseVoice,
        }
    }

    pub fn folder(self) -> &'static str {
        match self {
            Self::SenseVoice => "sensevoice-int8-2024-07-17",
            Self::Qwen3Asr0_6B => "qwen3-asr-0.6b-int8-2026-03-25",
            Self::FireRedAsr2Ctc => "firered-asr2-ctc-zh_en-int8-2026-02-25",
        }
    }

    pub fn supports_hotwords(self) -> bool {
        matches!(self, Self::Qwen3Asr0_6B)
    }

    pub fn is_autoregressive(self) -> bool {
        matches!(self, Self::Qwen3Asr0_6B)
    }

    pub(crate) fn archive_source(self) -> Option<ArchiveSource> {
        match self {
            Self::SenseVoice => None,
            Self::Qwen3Asr0_6B => Some(ArchiveSource {
                url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-qwen3-asr-0.6B-int8-2026-03-25.tar.bz2",
                file_name: "sherpa-onnx-qwen3-asr-0.6B-int8-2026-03-25.tar.bz2",
                size: 878_702_423,
                sha256: "393f8a14e2f5fb96746aaab342997a40641001fbd5bf9592a080a8329178ee96",
            }),
            Self::FireRedAsr2Ctc => Some(ArchiveSource {
                url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-fire-red-asr2-ctc-zh_en-int8-2026-02-25.tar.bz2",
                file_name: "sherpa-onnx-fire-red-asr2-ctc-zh_en-int8-2026-02-25.tar.bz2",
                size: 520_516_278,
                sha256: "1da8b737ecc5e29f36759a4460c754863e7c919a4ba325aea187331fbfc83274",
            }),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ArchiveSource {
    pub url: &'static str,
    pub file_name: &'static str,
    pub size: u64,
    pub sha256: &'static str,
}

/// 本机的模型目录：`root/<FOLDER>/` 下放模型文件与校验通过的标记。
#[derive(Debug, Clone)]
pub struct SpeechModel {
    root: PathBuf,

    kind: OfflineModelKind,

    base_url: String,

    files: Vec<ModelFile>,

    archive: Option<ArchiveSource>,
}

impl SpeechModel {
    /// 这一版模型的文件夹名；`root` 下别的文件夹是旧版本，启动时删掉。
    pub const FOLDER: &'static str = "sensevoice-int8-2024-07-17";

    /// 半截下载超过这么久不再续传，直接删掉。
    pub const PARTIAL_RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);

    const BASE_URL: &'static str = "https://github.com/longpeng1413/mengren-kuaichuan/releases/download/asr-model-sensevoice-2024-07-17/";

    const VERIFIED: &'static str = ".verified";

    const FILES: [ModelFile; 2] = [
        ModelFile {
            name: "model.int8.onnx",
            size: 239_233_841,
            sha256: "c71f0ce00bec95b07744e116345e33d8cbbe08cef896382cf907bf4b51a2cd51",
        },
        ModelFile {
            name: "tokens.txt",
            size: 315_894,
            sha256: "f449eb28dc567533d7fa59be34e2abca8784f771850c78a47fb731a31429a1dc",
        },
    ];

    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_kind(root, OfflineModelKind::SenseVoice)
    }

    pub fn with_kind(root: impl Into<PathBuf>, kind: OfflineModelKind) -> Self {
        let files = match kind {
            OfflineModelKind::SenseVoice => Self::FILES.to_vec(),
            OfflineModelKind::Qwen3Asr0_6B | OfflineModelKind::FireRedAsr2Ctc => Vec::new(),
        };
        Self {
            root: root.into(),
            kind,
            base_url: Self::BASE_URL.to_owned(),
            files,
            archive: kind.archive_source(),
        }
    }

    /// 测试用：换下载地址与文件表。
    pub fn with_source(root: impl Into<PathBuf>, base_url: &str, files: Vec<ModelFile>) -> Self {
        Self {
            root: root.into(),
            kind: OfflineModelKind::SenseVoice,
            base_url: base_url.to_owned(),
            files,
            archive: None,
        }
    }

    /// 进程里是不是正有一份在下载。
    pub fn downloading() -> bool {
        download::running()
    }

    pub fn kind(&self) -> OfflineModelKind {
        self.kind
    }

    /// 要下载的总字节数。
    pub fn total_bytes(&self) -> u64 {
        if let Some(archive) = self.archive {
            archive.size
        } else {
            self.files.iter().map(|file| file.size).sum()
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn dir(&self) -> PathBuf {
        self.root.join(self.kind.folder())
    }

    pub fn model_path(&self) -> PathBuf {
        let name = self
            .files
            .first()
            .map_or("model.int8.onnx", |file| file.name);
        self.dir().join(name)
    }

    pub fn tokens_path(&self) -> PathBuf {
        let name = self.files.get(1).map_or("tokens.txt", |file| file.name);
        self.dir().join(name)
    }

    pub fn conv_frontend_path(&self) -> PathBuf {
        self.dir().join("conv_frontend.onnx")
    }

    pub fn encoder_path(&self) -> PathBuf {
        self.dir().join("encoder.int8.onnx")
    }

    pub fn decoder_path(&self) -> PathBuf {
        self.dir().join("decoder.int8.onnx")
    }

    pub fn tokenizer_dir(&self) -> PathBuf {
        self.dir().join("tokenizer")
    }

    /// 下载完并校验过（有标记、关键文件都在）。不重算哈希：标记只在核对通过后写。
    pub fn installed(&self) -> bool {
        let dir = self.dir();
        if !dir.join(Self::VERIFIED).is_file() {
            return false;
        }
        match self.kind {
            OfflineModelKind::SenseVoice => self.files.iter().all(|file| {
                std::fs::metadata(dir.join(file.name)).is_ok_and(|meta| meta.len() == file.size)
            }),
            OfflineModelKind::Qwen3Asr0_6B => {
                non_empty_file(&self.conv_frontend_path())
                    && non_empty_file(&self.encoder_path())
                    && non_empty_file(&self.decoder_path())
                    && non_empty_file(&self.tokenizer_dir().join("vocab.json"))
            }
            OfflineModelKind::FireRedAsr2Ctc => {
                non_empty_file(&self.model_path()) && non_empty_file(&self.tokens_path())
            }
        }
    }

    /// 占用的磁盘空间，含半截下载与旧版本。
    pub fn size(&self) -> u64 {
        dir_size(&self.dir())
    }

    /// 删掉当前选中模型的目录。调用前要先 [`crate::release_shared`]，否则 Windows 上文件还被占着。
    pub fn delete(&self) -> std::io::Result<()> {
        match std::fs::remove_dir_all(self.dir()) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        if std::fs::read_dir(&self.root).is_ok_and(|mut it| it.next().is_none()) {
            let _ = std::fs::remove_dir(&self.root);
        }
        Ok(())
    }

    /// 启动时：删掉未知旧版本文件夹、超过 [`Self::PARTIAL_RETENTION`] 的半截下载；正在下载时不动。
    pub fn cleanup(&self, now: SystemTime) {
        if download::running() {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return;
        };
        let known = [
            OfflineModelKind::SenseVoice.folder(),
            OfflineModelKind::Qwen3Asr0_6B.folder(),
            OfflineModelKind::FireRedAsr2Ctc.folder(),
        ];
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            if known.iter().any(|folder| name == *folder) {
                continue;
            }
            let removed = if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            if let Err(error) = removed {
                tracing::warn!(%error, path = %path.display(), "cannot remove stale speech model entry");
            }
        }
        let Ok(entries) = std::fs::read_dir(self.dir()) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let partial = path.extension().is_some_and(|ext| ext == "part");
            let stale = entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|modified| {
                    now.duration_since(modified)
                        .is_ok_and(|age| age > Self::PARTIAL_RETENTION)
                });
            if partial && stale {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .map(|entry| match entry.metadata() {
            Ok(meta) if meta.is_dir() => dir_size(&entry.path()),
            Ok(meta) => meta.len(),
            Err(_) => 0,
        })
        .sum()
}

fn non_empty_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

#[cfg(test)]
mod tests;
