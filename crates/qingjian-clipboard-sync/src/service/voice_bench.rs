use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

pub const VOICE_BENCH_FILE_NAME: &str = "voice-remote-bench.jsonl";
pub const MAX_BENCH_RECORDS: usize = 500;
pub const KEEP_BENCH_RECORDS_AFTER_TRIM: usize = 400;
pub const MAX_BENCH_BYTES: u64 = 256 * 1024;
pub const TARGET_BENCH_BYTES_AFTER_TRIM: u64 = 192 * 1024;
pub const TRIM_CHECK_EVERY_WRITES: u64 = 32;

const MAX_ERROR_BYTES: usize = 120;

static WRITE_LOCK: Mutex<()> = Mutex::new(());
static WRITE_COUNT: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceRouteKind {
    Lan,
    Relay,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct VoiceBenchRecord {
    #[serde(default)]
    pub ts_ms: u64,
    #[serde(default)]
    pub side: String,
    #[serde(default)]
    pub trace_id: String,
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub route: VoiceRouteKind,
    #[serde(default)]
    pub encoding: String,
    #[serde(default)]
    pub audio_ms: u32,
    #[serde(default)]
    pub raw_bytes: usize,
    #[serde(default)]
    pub wire_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reused_conn: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retried: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encode_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dial_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exchange_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipe_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub infer_ms: Option<u32>,
    #[serde(default)]
    pub total_ms: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_loaded_before: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl VoiceBenchRecord {
    pub fn sanitized(&self) -> Self {
        let mut cloned = self.clone();
        cloned.error = cloned.error.as_deref().map(sanitize_error);
        cloned
    }
}

pub fn sanitize_error(raw: &str) -> String {
    let mut collapsed = String::with_capacity(raw.len().min(MAX_ERROR_BYTES));
    let mut prev_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space && !collapsed.is_empty() {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
    }
    let trimmed = collapsed.trim_end();
    if trimmed.len() <= MAX_ERROR_BYTES {
        return trimmed.to_owned();
    }
    let mut end = MAX_ERROR_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    trimmed[..end].to_owned()
}

pub fn append_record(path: &Path, record: &VoiceBenchRecord) -> std::io::Result<()> {
    let _guard = WRITE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let clean = record.sanitized();
    let line = serde_json::to_string(&clean)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;

    let file_len = {
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        file.flush()?;
        file.metadata()?.len()
    };

    let writes = WRITE_COUNT.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    if file_len > MAX_BENCH_BYTES || writes.is_multiple_of(TRIM_CHECK_EVERY_WRITES) {
        trim_if_needed(path, file_len)?;
    }
    Ok(())
}

fn trim_if_needed(path: &Path, current_bytes: u64) -> std::io::Result<()> {
    let content = fs::read_to_string(path)?;
    let lines: Vec<&str> = content.lines().filter(|line| !line.is_empty()).collect();
    if lines.len() <= MAX_BENCH_RECORDS && current_bytes <= MAX_BENCH_BYTES {
        return Ok(());
    }

    let mut kept = Vec::with_capacity(KEEP_BENCH_RECORDS_AFTER_TRIM.min(lines.len()));
    let mut kept_bytes: u64 = 0;
    for &line in lines.iter().rev() {
        let line_bytes = (line.len() as u64).saturating_add(1);
        if kept.len() >= KEEP_BENCH_RECORDS_AFTER_TRIM {
            break;
        }
        if !kept.is_empty() && kept_bytes.saturating_add(line_bytes) > TARGET_BENCH_BYTES_AFTER_TRIM
        {
            break;
        }
        kept.push(line);
        kept_bytes = kept_bytes.saturating_add(line_bytes);
    }
    kept.reverse();

    let tmp_path = temp_path_for(path);
    let write_res = (|| -> std::io::Result<()> {
        let mut tmp = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)?;
        for line in &kept {
            tmp.write_all(line.as_bytes())?;
            tmp.write_all(b"\n")?;
        }
        tmp.flush()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(first_err) = fs::rename(&tmp_path, path) {
        // Windows 覆盖重命名可能拒绝，退回先删后移。
        if fs::remove_file(path).is_ok() && fs::rename(&tmp_path, path).is_ok() {
            return Ok(());
        }
        let _ = fs::remove_file(&tmp_path);
        return Err(first_err);
    }
    Ok(())
}

fn temp_path_for(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_else(|| VOICE_BENCH_FILE_NAME.into());
    name.push(".tmp");
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record(idx: usize) -> VoiceBenchRecord {
        VoiceBenchRecord {
            ts_ms: 1_700_000_000_000 + idx as u64,
            side: "android".to_owned(),
            trace_id: format!("trace-{idx:04}"),
            ok: true,
            route: VoiceRouteKind::Lan,
            encoding: "pcm16_dpcm_deflate".to_owned(),
            audio_ms: 3_200,
            raw_bytes: 102_444,
            wire_bytes: 41_200,
            reused_conn: Some(true),
            retried: Some(false),
            encode_ms: Some(7),
            dial_ms: Some(0),
            exchange_ms: Some(380),
            pipe_ms: Some(15),
            queue_ms: Some(2),
            decode_ms: Some(9),
            infer_ms: Some(340),
            total_ms: 392,
            model_loaded_before: Some(true),
            error: None,
        }
    }

    #[test]
    fn bench_record_write_and_parse_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(VOICE_BENCH_FILE_NAME);
        let rec = sample_record(1);
        append_record(&path, &rec).unwrap();

        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1);
        let parsed: VoiceBenchRecord = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(parsed, rec);
        let raw_json: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(raw_json["route"], "lan");
        assert!(raw_json.get("text").is_none());
        assert!(raw_json.get("error").is_none());
    }

    #[test]
    fn bench_record_trims_when_exceeding_max_records_keeping_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(VOICE_BENCH_FILE_NAME);
        let total = MAX_BENCH_RECORDS + TRIM_CHECK_EVERY_WRITES as usize + 5;
        for i in 0..total {
            append_record(&path, &sample_record(i)).unwrap();
        }
        let content = fs::read_to_string(&path).unwrap();
        let records: Vec<VoiceBenchRecord> = content
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(
            records.len() <= KEEP_BENCH_RECORDS_AFTER_TRIM + TRIM_CHECK_EVERY_WRITES as usize,
            "unexpected record count: {}",
            records.len()
        );
        assert!(records.len() <= MAX_BENCH_RECORDS);
        assert_eq!(
            records.last().unwrap().trace_id,
            format!("trace-{:04}", total - 1)
        );
        let first_idx: usize = records
            .first()
            .unwrap()
            .trace_id
            .strip_prefix("trace-")
            .unwrap()
            .parse()
            .unwrap();
        assert!(first_idx >= total - records.len());
    }

    #[test]
    fn bench_record_trims_when_exceeding_max_bytes_keeping_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(VOICE_BENCH_FILE_NAME);
        let padding = "x".repeat(900);
        let mut prev_len = 0u64;
        let mut saw_trim = false;
        let mut last_idx = 0usize;
        for idx in 0..400 {
            let mut rec = sample_record(idx);
            rec.trace_id = format!("big-{idx:04}-{padding}");
            append_record(&path, &rec).unwrap();
            let curr_len = fs::metadata(&path).unwrap().len();
            assert!(
                curr_len <= MAX_BENCH_BYTES,
                "file size {curr_len} exceeded limit {MAX_BENCH_BYTES}"
            );
            last_idx = idx;
            if curr_len < prev_len {
                assert!(
                    curr_len <= TARGET_BENCH_BYTES_AFTER_TRIM,
                    "trimmed size {curr_len} exceeded target {TARGET_BENCH_BYTES_AFTER_TRIM}"
                );
                saw_trim = true;
                break;
            }
            prev_len = curr_len;
        }
        assert!(saw_trim, "expected byte-limit trim to trigger");
        let content = fs::read_to_string(&path).unwrap();
        let records: Vec<VoiceBenchRecord> = content
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(!records.is_empty());
        assert!(
            records
                .last()
                .unwrap()
                .trace_id
                .starts_with(&format!("big-{last_idx:04}-"))
        );
    }

    #[test]
    fn bench_error_is_collapsed_to_single_line_and_utf8_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(VOICE_BENCH_FILE_NAME);
        let mut rec = sample_record(9);
        rec.ok = false;
        rec.error = Some(format!("第一行\n第二行\r\n\t{}", "汉字错误详情".repeat(20)));
        append_record(&path, &rec).unwrap();

        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 1);
        let parsed: VoiceBenchRecord = serde_json::from_str(lines[0]).unwrap();
        let err = parsed.error.unwrap();
        assert!(!err.contains('\n'));
        assert!(!err.contains('\r'));
        assert!(err.len() <= MAX_ERROR_BYTES);
        assert!(err.starts_with("第一行 第二行 汉字错误详情"));
    }
}
