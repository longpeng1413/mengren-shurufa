use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use qingjian_core::{InputLogEntry, InputLogger};
use serde::Serialize;

/// 输入日志落盘：每条一行 JSON（jsonl），经后台写后队列异步追加，带本机时间戳。只写在这台电脑的数据目录里。
///
/// 打不开文件时退化成不记（记一次警告），输入不受影响。
#[derive(Debug)]
pub struct InputLog {
    /// 文件路径。
    path: PathBuf,

    /// 文件是否可写启用。
    enabled: bool,

    /// 是否有已投递后台待落盘的记录。
    pending_async: bool,
}

/// 落盘的一行：时间戳 + 条目本身的字段。
#[derive(Serialize)]
struct Line<'a> {
    /// 本机时间，带时区偏移。
    t: String,

    #[serde(flatten)]
    entry: &'a InputLogEntry,
}

impl InputLog {
    /// 追加模式探测打开（不存在就建），随后释放句柄交由后台单线程队列批量追加。
    pub fn open(path: impl Into<PathBuf>) -> Self {
        crate::persist::flush_blocking();
        let path = path.into();
        let enabled = match OpenOptions::new().create(true).append(true).open(&path) {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "输入日志打不开，本次不记");
                false
            }
        };
        Self {
            path,
            enabled,
            pending_async: false,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 阻塞等待后台队列排空本日志。
    pub fn flush_blocking(&mut self) {
        if self.pending_async {
            crate::persist::flush_blocking();
            self.pending_async = false;
        }
    }

    /// 清空日志文件（用户在偏好设置里点「清空」）。
    pub fn clear(path: &Path) -> std::io::Result<()> {
        crate::persist::flush_blocking();
        File::create(path).map(|_| ())
    }

    /// 文件里有多少行（诊断信息用）；文件不存在算 0。
    pub fn line_count(path: &Path) -> usize {
        crate::persist::flush_blocking();
        std::fs::read_to_string(path).map_or(0, |text| text.lines().count())
    }
}

impl Drop for InputLog {
    fn drop(&mut self) {
        if self.pending_async {
            crate::persist::flush_blocking();
        }
    }
}

impl InputLogger for InputLog {
    fn record(&mut self, entry: InputLogEntry) {
        if !self.enabled {
            return;
        }
        let line = Line {
            t: jiff::Zoned::now()
                .strftime("%Y-%m-%dT%H:%M:%S%:z")
                .to_string(),
            entry: &entry,
        };
        match serde_json::to_string(&line) {
            Ok(mut json) => {
                json.push('\n');
                self.pending_async = true;
                crate::persist::append_input_log_async(self.path.clone(), json);
            }
            Err(error) => {
                tracing::warn!(%error, "Failed to serialize input log entry");
            }
        }
    }

    fn flush(&mut self) {}

    fn is_enabled(&self) -> bool {
        self.enabled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qingjian_core::{CommitEntry, InputSource};

    #[test]
    fn writes_one_json_line_per_entry_with_a_timestamp() {
        let dir = std::env::temp_dir().join(format!("qingjian-input-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("input-log.jsonl");
        let mut log = InputLog::open(&path);
        assert!(log.is_enabled());
        log.record(InputLogEntry::Commit(CommitEntry {
            id: 1,
            scope: "nihao".into(),
            keys: "nihao".into(),
            pinyin: "ni'hao".into(),
            corrected: false,
            text: "你好".into(),
            source: InputSource::Word,
            index: Some(0),
            top: vec!["你好".into(), "拟好".into()],
            scheme: String::new(),
            english: false,
            rescored: false,
            choice: None,
            app: None,
            pages: 0,
            ms: 120,
        }));
        log.record(InputLogEntry::Retract {
            of: 1,
            text: "你好".into(),
            chosen: "拟好".into(),
        });
        log.flush_blocking();
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\"event\":\"commit\""));
        assert!(lines[0].contains("\"keys\":\"nihao\""));
        assert!(lines[0].starts_with("{\"t\":\""));
        assert!(lines[1].contains("\"event\":\"retract\""));
        assert!(lines[1].contains("\"of\":1"));
        assert_eq!(InputLog::line_count(&path), 2);
        InputLog::clear(&path).unwrap();
        assert_eq!(InputLog::line_count(&path), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
