//! 本机真实 Qwen3-ASR-0.6B 模型基准与流式断句/热词回声对照集成测试。
//! 需本机已安装 Qwen3-ASR-0.6B 模型及 `sherpa-onnx-c-api.dll`，默认 `#[ignore]`。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use qingjian_core::{Transcriber, TranscriptEvent};
use qingjian_voice_offline::{
    OfflineConfig, OfflineModelKind, OfflineTranscriber, SpeechModel, test_recognizer, transcribe,
};

const TARGET_RATE: u32 = 16_000;

const HOTWORDS_16: &[&str] = &[
    "中证1000股指期货",
    "币安",
    "OKX",
    "UU远程",
    "猛人交易",
    "金荣中国",
    "GitHub",
    "ChatGPT",
    "Claude",
    "FinalShell",
    "猛人输入法",
    "自定义短语",
    "微信输入法",
    "讯飞输入法",
    "剪贴板同步",
    "Rust",
];

fn locate_model_and_library() -> (OfflineConfig, PathBuf) {
    let appdata = std::env::var("APPDATA").expect("APPDATA env missing");
    let model_root = PathBuf::from(&appdata).join("Qingjian").join("voice-model");
    let model = SpeechModel::with_kind(&model_root, OfflineModelKind::Qwen3Asr0_6B);
    assert!(
        model.installed(),
        "Qwen3-ASR-0.6B model not installed under {}",
        model_root.display()
    );

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf();
    let mut candidates = Vec::new();
    if let Ok(env_dir) = std::env::var("SHERPA_LIB_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            candidates.push(PathBuf::from(trimmed));
        }
    }
    candidates.push(repo_root.join("target").join("installer").join("sherpa"));
    let library_dir = candidates
        .into_iter()
        .find(|dir| dir.join("sherpa-onnx-c-api.dll").is_file())
        .expect(
            "sherpa-onnx-c-api.dll not found; set SHERPA_LIB_DIR or place it under target/installer/sherpa",
        );

    let test_wavs = model_root
        .join("qwen3-asr-0.6b-int8-2026-03-25")
        .join("test_wavs");
    assert!(
        test_wavs.is_dir(),
        "test_wavs dir missing: {}",
        test_wavs.display()
    );

    (OfflineConfig::new(model, Some(library_dir)), test_wavs)
}

/// 读取 16 位 PCM WAV 并线性重采样到 16 kHz 单声道。
fn load_wav_16k(path: &Path) -> Vec<i16> {
    let bytes = std::fs::read(path).expect("read wav");
    let mut at = 12usize;
    let (mut rate, mut channels) = (TARGET_RATE, 1usize);
    let mut raw_samples = Vec::new();
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        let body = &bytes[at + 8..(at + 8 + size).min(bytes.len())];
        if id == b"fmt " {
            channels = usize::from(u16::from_le_bytes([body[2], body[3]]));
            rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
        } else if id == b"data" {
            raw_samples = body
                .chunks_exact(2 * channels)
                .map(|frame| i16::from_le_bytes([frame[0], frame[1]]))
                .collect();
            break;
        }
        at += 8 + size + (size % 2);
    }
    assert!(!raw_samples.is_empty(), "empty wav: {}", path.display());
    if rate == TARGET_RATE {
        return raw_samples;
    }
    let out_len = ((raw_samples.len() as u64) * u64::from(TARGET_RATE) / u64::from(rate)) as usize;
    let ratio = rate as f64 / f64::from(TARGET_RATE);
    let last_idx = raw_samples.len().saturating_sub(1);
    (0..out_len)
        .map(|i| {
            let pos = i as f64 * ratio;
            let idx = (pos as usize).min(last_idx);
            let next = (idx + 1).min(last_idx);
            let frac = pos - idx as f64;
            let v =
                f64::from(raw_samples[idx]) * (1.0 - frac) + f64::from(raw_samples[next]) * frac;
            v.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
        })
        .collect()
}

fn slice_secs(samples: &[i16], start_s: f32, end_s: f32) -> &[i16] {
    let s = ((start_s * TARGET_RATE as f32) as usize).min(samples.len());
    let e = ((end_s * TARGET_RATE as f32) as usize).min(samples.len());
    &samples[s..e.max(s)]
}

fn silence_ms(ms: usize) -> Vec<i16> {
    vec![0i16; (TARGET_RATE as usize * ms) / 1000]
}

fn concat_with_pauses(parts: &[&[i16]], pause_ms: usize) -> Vec<i16> {
    let pause = silence_ms(pause_ms);
    let mut out = Vec::new();
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            out.extend_from_slice(&pause);
        }
        out.extend_from_slice(part);
    }
    out
}

struct StreamRunReport {
    audio_secs: f32,
    partials: Vec<String>,
    final_text: String,
    finish_wait_ms: u128,
    total_wall_ms: u128,
}

/// 按真实 100ms 帧节奏喂入 `OfflineTranscriber`，收集全部 Partial 与 Final 事件。
fn run_realtime_stream(
    config: &OfflineConfig,
    samples: &[i16],
    hotwords: &[String],
) -> StreamRunReport {
    let mut transcriber = OfflineTranscriber::new(config.clone());
    assert!(transcriber.available(), "transcriber unavailable");
    if !hotwords.is_empty() {
        transcriber.set_hotwords(hotwords);
    }
    transcriber.start(TARGET_RATE);

    let chunk_samples = (TARGET_RATE as usize) / 10;
    let started = Instant::now();
    let mut partials = Vec::new();

    for chunk in samples.chunks(chunk_samples) {
        let step_start = Instant::now();
        transcriber.feed(chunk);
        while let Some(ev) = transcriber.poll() {
            match ev {
                TranscriptEvent::Partial(t) => partials.push(t),
                TranscriptEvent::Final(t) => {
                    return StreamRunReport {
                        audio_secs: samples.len() as f32 / TARGET_RATE as f32,
                        partials,
                        final_text: t,
                        finish_wait_ms: 0,
                        total_wall_ms: started.elapsed().as_millis(),
                    };
                }
                TranscriptEvent::Error(e) => panic!("stream error during feed: {e}"),
            }
        }
        let target_sleep = Duration::from_millis(105);
        if let Some(rem) = target_sleep.checked_sub(step_start.elapsed()) {
            std::thread::sleep(rem);
        }
    }

    let finish_at = Instant::now();
    transcriber.finish();
    let deadline = finish_at + Duration::from_secs(90);
    while Instant::now() < deadline {
        if let Some(ev) = transcriber.poll() {
            match ev {
                TranscriptEvent::Partial(t) => partials.push(t),
                TranscriptEvent::Final(t) => {
                    return StreamRunReport {
                        audio_secs: samples.len() as f32 / TARGET_RATE as f32,
                        partials,
                        final_text: t,
                        finish_wait_ms: finish_at.elapsed().as_millis(),
                        total_wall_ms: started.elapsed().as_millis(),
                    };
                }
                TranscriptEvent::Error(e) => panic!("stream error after finish: {e}"),
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timeout waiting for Final event");
}

#[test]
#[ignore = "需要本机 Qwen3-ASR-0.6B 模型与 sherpa-onnx-c-api.dll"]
fn qwen3_asr_oneshot_window_scaling() {
    let (config, test_wavs) = locate_model_and_library();
    let warmup = test_recognizer(&config).expect("warmup Qwen3-ASR");
    println!(
        "warmup: {} ms (threads={})",
        warmup.as_millis(),
        config.threads
    );

    let fast1 = load_wav_16k(&test_wavs.join("fast1.wav"));
    let raokouling = load_wav_16k(&test_wavs.join("raokouling.wav"));

    let mut padded_2_8s = silence_ms(1500);
    padded_2_8s.extend_from_slice(slice_secs(&fast1, 0.0, 2.8));
    padded_2_8s.extend_from_slice(&silence_ms(1500));
    let mut trimmed_2_8s = silence_ms(140);
    trimmed_2_8s.extend_from_slice(slice_secs(&fast1, 0.0, 2.8));
    trimmed_2_8s.extend_from_slice(&silence_ms(140));

    let cases: Vec<(&str, &[i16])> = vec![
        ("fast1_6s", slice_secs(&fast1, 0.0, 6.0)),
        ("fast1_11.4s", &fast1),
        ("raokouling_6s", slice_secs(&raokouling, 0.0, 6.0)),
        ("raokouling_12s", slice_secs(&raokouling, 0.0, 12.0)),
        ("raokouling_16s", slice_secs(&raokouling, 0.0, 16.0)),
        ("raokouling_18s", slice_secs(&raokouling, 0.0, 18.0)),
        ("raokouling_20.7s", &raokouling),
        ("pad1.5s_speech2.8s", &padded_2_8s),
        ("trim140ms_2.8s", &trimmed_2_8s),
    ];

    for (name, clip) in cases {
        let dur_s = clip.len() as f32 / TARGET_RATE as f32;
        let t0 = Instant::now();
        let text = transcribe(&config, TARGET_RATE, clip).expect("oneshot transcribe");
        let ms = t0.elapsed().as_millis();
        let rtf = (ms as f32 / 1000.0) / dur_s;
        println!(
            "[ONESHOT] {name:<16} | dur={dur_s:>5.2}s | decode={ms:>5} ms | RTF={rtf:.3} | chars={:<3} | text={text}",
            text.chars().count()
        );
    }
}

#[test]
#[ignore = "需要本机 Qwen3-ASR-0.6B 模型与 sherpa-onnx-c-api.dll"]
fn qwen3_asr_streaming_pause_and_hotwords_benchmark() {
    let (config, test_wavs) = locate_model_and_library();
    let warmup = test_recognizer(&config).expect("warmup Qwen3-ASR");
    println!(
        "warmup: {} ms (threads={})",
        warmup.as_millis(),
        config.threads
    );

    let fast1 = load_wav_16k(&test_wavs.join("fast1.wav"));
    let raokouling = load_wav_16k(&test_wavs.join("raokouling.wav"));
    let noise2 = load_wav_16k(&test_wavs.join("noise2.wav"));
    let hotwords: Vec<String> = HOTWORDS_16.iter().map(|s| (*s).to_owned()).collect();

    // Case 1: 6s 中文口语 + 1 次 350ms 换气停顿
    let case_6s = concat_with_pauses(
        &[slice_secs(&fast1, 0.0, 2.8), slice_secs(&fast1, 2.8, 5.7)],
        350,
    );
    // Case 2: 12s 中文口语 + 2 次 350ms 换气停顿
    let case_12s = concat_with_pauses(
        &[
            slice_secs(&fast1, 0.0, 3.5),
            slice_secs(&fast1, 3.5, 7.5),
            slice_secs(&fast1, 7.5, 11.38),
        ],
        350,
    );
    // Case 3: 16s 中文长句 + 3 次 350ms 换气停顿
    let case_16s = concat_with_pauses(
        &[
            slice_secs(&raokouling, 0.0, 3.8),
            slice_secs(&raokouling, 3.8, 7.6),
            slice_secs(&raokouling, 7.6, 11.4),
            slice_secs(&raokouling, 11.4, 15.0),
        ],
        350,
    );
    // Case 4: 20.8s 连续快语速无长停顿（验证超长强切与跨段标点衔接）
    let case_20s = raokouling.clone();

    // Case 5a: 1.5s 纯静音 + 16 热词
    let case_silence_hw = silence_ms(1500);
    // Case 5b: 1.5s 静音 + 0.5s 极短语音 + 1.5s 静音 + 16 热词
    let mut case_edge_short_hw = silence_ms(1500);
    case_edge_short_hw.extend_from_slice(slice_secs(&fast1, 0.4, 0.9));
    case_edge_short_hw.extend_from_slice(&silence_ms(1500));
    // Case 5c: 1.2s 前静音 + 2.8s 真实中文 + 1.2s 后静音 + 16 热词
    let mut case_edge_padded_hw = silence_ms(1200);
    case_edge_padded_hw.extend_from_slice(slice_secs(&fast1, 0.0, 2.8));
    case_edge_padded_hw.extend_from_slice(&silence_ms(1200));
    // Case 5d: noise2 前 4.5s + 16 热词
    let case_noise2_hw = slice_secs(&noise2, 0.0, 4.5).to_vec();
    // Case 5e: 1.5s 轻微低频呼吸/底噪（刚好越过 has_any_sound 门限）+ 16 热词，专测热词回声防护
    let case_breath_noise_hw: Vec<i16> = (0..(TARGET_RATE as usize * 3) / 2)
        .map(|i| {
            let phase = (i as f32 * 0.031).sin();
            (phase * 220.0) as i16
        })
        .collect();
    // Case 6: 16s 长句 + 16 热词，验证 max_total_len / max_new_tokens 完整输出不截断
    let case_16s_hw = case_16s.clone();

    let scenarios: Vec<(&str, &[i16], &[String])> = vec![
        ("stream_6s_350ms_pause", &case_6s, &[]),
        ("stream_12s_350ms_pause", &case_12s, &[]),
        ("stream_16s_350ms_pause", &case_16s, &[]),
        ("stream_20.8s_continuous", &case_20s, &[]),
        ("hw16_silence_1.5s", &case_silence_hw, &hotwords),
        ("hw16_padded_short_0.5s", &case_edge_short_hw, &hotwords),
        ("hw16_padded_speech_2.8s", &case_edge_padded_hw, &hotwords),
        ("hw16_noise2_4.5s", &case_noise2_hw, &hotwords),
        ("hw16_breath_noise_1.5s", &case_breath_noise_hw, &hotwords),
        ("hw16_stream_16s_350ms", &case_16s_hw, &hotwords),
    ];

    for (name, samples, hw) in scenarios {
        let rep = run_realtime_stream(&config, samples, hw);
        let periods = rep.final_text.matches('。').count();
        println!(
            "[STREAM] {name:<25} | dur={:>5.2}s | wall={:>5} ms | finish_wait={:>5} ms | partials={} | periods={} | final={}",
            rep.audio_secs,
            rep.total_wall_ms,
            rep.finish_wait_ms,
            rep.partials.len(),
            periods,
            rep.final_text
        );
        for (i, p) in rep.partials.iter().enumerate() {
            println!("         partial[{i}]: {p}");
        }
    }
}
