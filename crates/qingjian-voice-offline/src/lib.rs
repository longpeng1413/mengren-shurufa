//! 本机离线语音识别：sherpa-onnx（Apache-2.0）跑 SenseVoice Small int8 模型，实现 Core 的 [`qingjian_core::Transcriber`]。
//! 不联网、不收费；引擎库运行时加载（`library` 模块），模型首次使用时下载到本机（[`SpeechModel`]）。
//! 与云端识别（`qingjian-voice`）分开成 crate：这里要调 C 接口，那边禁止 unsafe。设计见 `docs/design/voice-and-swipe.md`。

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::wildcard_imports)
)]

mod config;
mod error;
mod library;
mod model;
mod recognizer;
mod shared;
mod transcriber;

pub use config::OfflineConfig;
pub use error::OfflineError;
pub use model::{DownloadProgress, ModelFile, OfflineModelKind, SpeechModel};
pub use shared::TrimUrgency;
pub use transcriber::OfflineTranscriber;

use std::time::{Duration, Instant};

/// 删除模型、换模型前放掉进程里加载着的识别器。
pub fn release_shared() {
    shared::release();
}

pub fn trim_shared_async(urgency: TrimUrgency) -> bool {
    shared::trim_async(urgency)
}

/// 现在内存里有没有加载着模型。
pub fn model_loaded() -> bool {
    shared::loaded()
}

/// 在后台线程提前预热离线模型，消除首次语音识别冷启动延迟。
pub fn warmup_offline(config: OfflineConfig) {
    shared::warmup(config);
}

/// 设置页「测试识别」：加载模型（已加载就直接用）并识别半秒静音，阻塞到完成，回用时。
pub fn test_recognizer(config: &OfflineConfig) -> Result<Duration, OfflineError> {
    let started = Instant::now();
    let recognizer = shared::acquire(config)?;
    recognizer.decode(
        recognizer::SAMPLE_RATE,
        &[0.0; recognizer::SAMPLE_RATE as usize / 2],
    )?;
    shared::touch();
    drop(recognizer);
    Ok(started.elapsed())
}

/// 识别一整段录音（单声道 16 位 PCM），阻塞到完成；命令行验证与桌面端用。
pub fn transcribe(
    config: &OfflineConfig,
    sample_rate: u32,
    samples: &[i16],
) -> Result<String, OfflineError> {
    recognizer::validate_sample_rate(sample_rate)?;
    let recognizer = shared::acquire(config)?;
    let floats: Vec<f32> = samples
        .iter()
        .map(|&sample| f32::from(sample) / 32_768.0)
        .collect();
    let text = recognizer.decode(sample_rate, &floats);
    shared::touch();
    drop(recognizer);
    text
}

pub fn transcribe_with_hotwords(
    config: &OfflineConfig,
    sample_rate: u32,
    samples: &[i16],
    hotwords: &[String],
) -> Result<String, OfflineError> {
    transcriber::transcribe_blocking(config, sample_rate, samples, hotwords)
}

/// 引擎库报的版本（诊断用）。
pub fn library_version(config: &OfflineConfig) -> Result<String, OfflineError> {
    library::api(config.library_dir.as_deref()).map(|api| api.version.clone())
}

#[cfg(test)]
mod local_verify {
    use super::*;
    use qingjian_core::{Transcriber, TranscriptEvent};
    use std::path::PathBuf;

    #[test]
    #[ignore = "联网下载 Qwen3-ASR 0.6B (~838 MB) 到本机 %APPDATA% 并实测 sherpa-onnx 加载与热词解码"]
    fn verify_local_qwen3_asr_load_and_hotwords() {
        let appdata = std::env::var("APPDATA").expect("APPDATA env");
        let user_dir = PathBuf::from(&appdata).join("Qingjian");
        let root = user_dir.join("voice-model");
        let model = SpeechModel::with_kind(&root, OfflineModelKind::Qwen3Asr0_6B);
        let progress = DownloadProgress::new();
        if !model.installed() {
            model
                .download("http://127.0.0.1:7897", &progress)
                .expect("download Qwen3-ASR 0.6B");
        }
        assert!(model.installed(), "Qwen3-ASR 0.6B should be installed");

        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let sherpa_dir = repo_root.join("target").join("installer").join("sherpa");
        assert!(
            sherpa_dir.join("sherpa-onnx-c-api.dll").is_file(),
            "missing {}",
            sherpa_dir.display()
        );

        let config = OfflineConfig::new(model, Some(sherpa_dir));
        let elapsed = test_recognizer(&config).expect("test_recognizer Qwen3-ASR 0.6B");
        println!("Qwen3-ASR 0.6B test_recognizer ok in {:?}", elapsed);

        let mut transcriber = OfflineTranscriber::new(config);
        assert!(transcriber.available());
        transcriber.set_hotwords(&[
            "币安".to_owned(),
            "猛人输入法".to_owned(),
            "UU远程".to_owned(),
        ]);
        transcriber.start(16_000);
        transcriber.feed(&vec![0i16; 8_000]);
        transcriber.finish();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while std::time::Instant::now() < deadline {
            if let Some(ev) = transcriber.poll() {
                match ev {
                    TranscriptEvent::Final(text) => {
                        println!("Qwen3-ASR silent safety decode ok (no echo): {text:?}");
                        assert!(
                            text.is_empty(),
                            "pure silence must not echo hotwords: {text:?}"
                        );
                        return;
                    }
                    TranscriptEvent::Error(err) => panic!("transcriber error: {err}"),
                    TranscriptEvent::Partial(_) => {}
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("timeout waiting for Qwen3-ASR Final event");
    }
}

#[cfg(test)]
#[test]
fn rejects_bad_rates_before_loading_the_library() {
    for rate in [0, 7999, 192_001, u32::MAX] {
        assert!(recognizer::validate_sample_rate(rate).is_err());
    }
    assert!(recognizer::validate_sample_rate(8000).is_ok());
    assert!(recognizer::validate_sample_rate(192_000).is_ok());

    let model = SpeechModel::new(std::path::Path::new("missing-sample-rate-test-model"));
    let config = OfflineConfig::new(model, None);
    assert!(matches!(
        transcribe(&config, 0, &[]),
        Err(OfflineError::Decode(_))
    ));
}

#[cfg(test)]
#[test]
fn transcribe_with_hotwords_rejects_bad_rate_and_fast_returns_empty_audio() {
    let model = SpeechModel::new(std::path::Path::new("missing-hotwords-test-model"));
    let config = OfflineConfig::new(model, None);
    let hotwords = vec!["币安".to_owned(), "猛人输入法".to_owned()];

    for rate in [0, 7_999, 192_001, u32::MAX] {
        assert!(matches!(
            transcribe_with_hotwords(&config, rate, &[100i16; 160], &hotwords),
            Err(OfflineError::Decode(_))
        ));
        assert!(matches!(
            transcribe_with_hotwords(&config, rate, &[], &hotwords),
            Err(OfflineError::Decode(_))
        ));
    }

    assert_eq!(
        transcribe_with_hotwords(&config, 16_000, &[], &hotwords).unwrap(),
        ""
    );
}
