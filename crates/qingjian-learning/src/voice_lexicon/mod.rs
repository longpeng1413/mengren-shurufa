//! 语音专属词库（`voice-lexicon.txt`）与无感自学习纠错表（`voice-learned.tsv`）的持久化。

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use qingjian_core::storage::{read_text_lossy, write_atomic_str};
use qingjian_core::{VoiceLearner, VoiceLexicon, is_valid_learned_rule};

use crate::error::LearningError;

/// 用户语音专属词库文件名（放在用户数据目录根目录）。
pub const VOICE_LEXICON_FILE: &str = "voice-lexicon.txt";

/// 语音改错自学习表文件名（放在用户数据目录根目录）。
pub const VOICE_LEARNED_FILE: &str = "voice-learned.tsv";

/// 同一个改错记录达到多少次后自动生效（与双端设置页「累计两次自动记住并生效」一致）。
pub const VOICE_LEARNED_THRESHOLD: u32 = 2;

/// 最多保留多少条自学习纠错记录。
pub const MAX_VOICE_LEARNED_ENTRIES: usize = 2000;

/// 首次创建 `voice-lexicon.txt` 时写入的说明模板（全部以 `#` 注释，不影响解析）。
pub const VOICE_LEXICON_TEMPLATE: &str = "\
# 猛人输入法 · 语音识别专属词库
# 修改保存后自动生效（支持本机离线与云端语音识别）
#
# 用法 1：直接写正确词（每行一个，自动按同音/近音校准）
# 例如：
# 猛人输入法
# 青简
#
# 用法 2：写固定纠错规则（错词 => 正词，适合中英混杂或读音差较多的词）
# 例如：
# 猛仁 => 猛人
# 扣得 => Claude
";

/// 首次创建 `voice-learned.tsv` 时写入的表头。
pub const VOICE_LEARNED_HEADER: &str =
    "# 猛人输入法自动学习的语音纠错：错词\\t正词\\t次数\\t最近使用日";

/// 一条自学习纠错记录（供设置界面展示与管理）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceLearnedEntry {
    pub wrong: String,
    pub right: String,
    pub count: u32,
    pub last_used_day: u64,
    pub active: bool,
}

pub fn voice_lexicon_path(user_dir: &Path) -> PathBuf {
    user_dir.join(VOICE_LEXICON_FILE)
}

pub fn voice_learned_path(user_dir: &Path) -> PathBuf {
    user_dir.join(VOICE_LEARNED_FILE)
}

/// 确保 `voice-lexicon.txt` 存在（不存在则原子写入说明模板），返回文件路径。
pub fn ensure_voice_lexicon_file(user_dir: &Path) -> Result<PathBuf, LearningError> {
    let path = voice_lexicon_path(user_dir);
    if !path.exists() {
        write_atomic_str(&path, VOICE_LEXICON_TEMPLATE)?;
    }
    Ok(path)
}

/// 确保 `voice-learned.tsv` 存在（不存在则写入表头），返回文件路径。
pub fn ensure_voice_learned_file(user_dir: &Path) -> Result<PathBuf, LearningError> {
    let path = voice_learned_path(user_dir);
    if !path.exists() {
        let mut content = String::from(VOICE_LEARNED_HEADER);
        content.push('\n');
        write_atomic_str(&path, &content)?;
    }
    Ok(path)
}

/// 读取 `voice-lexicon.txt` 原文（不存在时返回空串）。
pub fn read_voice_lexicon_text(user_dir: &Path) -> Result<String, LearningError> {
    Ok(read_text_lossy(&voice_lexicon_path(user_dir))?.unwrap_or_default())
}

/// 原子写入 `voice-lexicon.txt` 原文。
pub fn write_voice_lexicon_text(user_dir: &Path, text: &str) -> Result<(), LearningError> {
    write_atomic_str(&voice_lexicon_path(user_dir), text)?;
    Ok(())
}

/// 读取并解析语音专属词库；文件不存在或读取失败时返回空词库并记警告。
pub fn load_voice_lexicon(user_dir: &Path) -> VoiceLexicon {
    let path = voice_lexicon_path(user_dir);
    match read_text_lossy(&path) {
        Ok(Some(text)) => VoiceLexicon::parse(&text),
        Ok(None) => VoiceLexicon::default(),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "语音专属词库读取失败");
            VoiceLexicon::default()
        }
    }
}

/// 返回 `(热词数, 显式替换规则数)`。
pub fn voice_lexicon_counts(user_dir: &Path) -> (usize, usize) {
    let lex = load_voice_lexicon(user_dir);
    (lex.hotwords.len(), lex.replacements.len())
}

/// 合并统计自定义短语（含跨设备同步短语）与本地 `voice-lexicon.txt` 中的 `(热词数, 规则数)`，
/// 与 `Engine` 实际生效口径保持一致：无编码短语整条计入，带编码短语仅统计其中的显式 `=>` 纠错规则。
pub fn count_voice_phrases(
    phrases: &[qingjian_core::CustomPhrase],
    user_dir: Option<&Path>,
) -> (usize, usize) {
    let mut lex = user_dir.map(load_voice_lexicon).unwrap_or_default();
    for phrase in phrases {
        if !phrase.enabled {
            continue;
        }
        if phrase.code.is_empty() {
            lex.extend_from_phrase_text(&phrase.text);
        } else {
            lex.extend_replacements_from_phrase_text(&phrase.text);
        }
    }
    (lex.hotwords.len(), lex.replacements.len())
}

/// 语音改错自学习存储（实现 `qingjian_core::VoiceLearner`）。
#[derive(Debug, Default)]
pub struct VoiceCorrectionStore {
    entries: Vec<VoiceLearnedEntry>,
    path: Option<PathBuf>,
    dirty: bool,
    pending_async: bool,
}

impl VoiceCorrectionStore {
    /// 从用户目录加载 `voice-learned.tsv`；不存在则为空表，IO 失败退回只在内存里记录。
    pub fn open(user_dir: &Path) -> Self {
        crate::persist::flush_blocking();
        Self::open_without_flush(user_dir)
    }

    pub fn open_without_flush(user_dir: &Path) -> Self {
        let path = voice_learned_path(user_dir);
        match read_text_lossy(&path) {
            Ok(None) => Self {
                entries: Vec::new(),
                path: Some(path),
                dirty: false,
                pending_async: false,
            },
            Ok(Some(source)) => {
                let raw_entries = parse_learned(&source);
                let raw_len = raw_entries.len();
                let entries = sanitize_learned_entries(raw_entries);
                let cleaned = entries.len() != raw_len;
                let mut store = Self {
                    entries,
                    path: Some(path),
                    dirty: cleaned,
                    pending_async: false,
                };
                if cleaned {
                    store.enqueue_save();
                }
                store
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "语音自学习文件读不了，本次只在内存里记");
                Self::default()
            }
        }
    }

    pub fn entries(&self) -> &[VoiceLearnedEntry] {
        &self.entries
    }

    pub fn active_count(&self) -> usize {
        self.entries.iter().filter(|e| e.active).count()
    }

    /// 删除指定条目并落盘。
    pub fn remove(&mut self, wrong: &str, right: &str) -> Result<bool, LearningError> {
        let before = self.entries.len();
        self.entries
            .retain(|e| !(e.wrong == wrong && e.right == right));
        let changed = self.entries.len() != before;
        if changed {
            self.dirty = true;
            self.save()?;
        }
        Ok(changed)
    }

    /// 清空全部自动学习记录并落盘。
    pub fn clear(&mut self) -> Result<(), LearningError> {
        self.entries.clear();
        self.dirty = true;
        self.save()
    }

    /// 把一条已学习的规则提升到永久语音词库 `voice-lexicon.txt`，并从学习表移除。
    pub fn promote_to_lexicon(
        &mut self,
        user_dir: &Path,
        wrong: &str,
        right: &str,
    ) -> Result<(), LearningError> {
        let wrong = wrong.trim();
        let right = right.trim();
        if wrong.is_empty() || right.is_empty() || wrong == right {
            return Ok(());
        }
        let mut text = read_voice_lexicon_text(user_dir)?;
        if text.is_empty() {
            text = VOICE_LEXICON_TEMPLATE.to_owned();
        }
        let lex = VoiceLexicon::parse(&text);
        let already = lex
            .replacements
            .iter()
            .any(|(w, r)| w == wrong && r == right);
        if !already {
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&format!("{wrong} => {right}\n"));
            write_voice_lexicon_text(user_dir, &text)?;
        }
        self.remove(wrong, right)?;
        Ok(())
    }

    fn render(&self) -> String {
        let mut content = String::from(VOICE_LEARNED_HEADER);
        content.push('\n');
        for entry in &self.entries {
            content.push_str(&format!(
                "{}\t{}\t{}\t{}\n",
                entry.wrong, entry.right, entry.count, entry.last_used_day
            ));
        }
        content
    }

    fn save(&mut self) -> Result<(), LearningError> {
        crate::persist::flush_blocking();
        self.pending_async = false;
        let Some(path) = &self.path else {
            self.dirty = false;
            return Ok(());
        };
        let content = self.render();
        write_atomic_str(path, &content)?;
        self.dirty = false;
        Ok(())
    }

    fn enqueue_save(&mut self) {
        let Some(path) = self.path.clone() else {
            self.dirty = false;
            return;
        };
        let content = self.render();
        self.dirty = false;
        self.pending_async = true;
        crate::persist::write_atomic_async(path, content);
    }

    /// 阻塞等待后台队列将语音纠错自学习表落盘。
    pub fn flush_blocking(&mut self) {
        if self.dirty {
            self.enqueue_save();
        }
        if self.pending_async {
            crate::persist::flush_blocking();
            self.pending_async = false;
        }
    }
}

impl Drop for VoiceCorrectionStore {
    fn drop(&mut self) {
        if self.dirty || self.pending_async {
            self.flush_blocking();
        }
    }
}

impl VoiceLearner for VoiceCorrectionStore {
    fn record_correction(&mut self, wrong: &str, right: &str) -> u32 {
        let wrong = wrong.trim();
        let right = right.trim();
        if !is_valid_learned_rule(wrong, right) {
            return 0;
        }
        let today = current_unix_day();
        let count = if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| e.wrong == wrong && e.right == right)
        {
            entry.count = entry.count.saturating_add(1);
            entry.last_used_day = today;
            entry.active = entry.count >= VOICE_LEARNED_THRESHOLD;
            entry.count
        } else {
            if self.entries.len() >= MAX_VOICE_LEARNED_ENTRIES
                && let Some((idx, _)) = self
                    .entries
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, e)| (e.count, e.last_used_day))
            {
                self.entries.remove(idx);
            }
            self.entries.push(VoiceLearnedEntry {
                wrong: wrong.to_owned(),
                right: right.to_owned(),
                count: 1,
                last_used_day: today,
                active: VOICE_LEARNED_THRESHOLD <= 1,
            });
            1
        };
        self.entries.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| b.last_used_day.cmp(&a.last_used_day))
                .then_with(|| a.wrong.cmp(&b.wrong))
        });
        self.dirty = true;
        self.enqueue_save();
        count
    }

    fn active_rules(&self) -> Vec<(String, String)> {
        self.entries
            .iter()
            .filter(|e| e.active)
            .map(|e| (e.wrong.clone(), e.right.clone()))
            .collect()
    }

    fn flush(&mut self) {
        if self.dirty {
            self.enqueue_save();
        }
    }
}

fn parse_learned(source: &str) -> Vec<VoiceLearnedEntry> {
    let today = current_unix_day();
    let mut entries = Vec::new();
    for raw in source.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split('\t');
        let (Some(wrong), Some(right), Some(count_str)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let wrong = wrong.trim();
        let right = right.trim();
        let Ok(count) = count_str.trim().parse::<u32>() else {
            continue;
        };
        if wrong.is_empty() || right.is_empty() || wrong == right || count == 0 {
            continue;
        }
        let last_used_day = fields
            .next()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(today);
        entries.push(VoiceLearnedEntry {
            wrong: wrong.to_owned(),
            right: right.to_owned(),
            count,
            last_used_day,
            active: count >= VOICE_LEARNED_THRESHOLD,
        });
    }
    entries.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| b.last_used_day.cmp(&a.last_used_day))
            .then_with(|| a.wrong.cmp(&b.wrong))
    });
    entries
}

/// 清理历史脏规则：先按质量门禁剔除单字/标点/虚词碎片，再仅在合法规则之间清理正反冲突条目
/// （避免已被判为垃圾的反向规则误杀合法规则），同时保留 `count == 1` 的合法尾字单字改错以便凑齐 2 次后激活。
fn sanitize_learned_entries(entries: Vec<VoiceLearnedEntry>) -> Vec<VoiceLearnedEntry> {
    let valid: Vec<VoiceLearnedEntry> = entries
        .into_iter()
        .filter(|entry| is_valid_learned_rule(&entry.wrong, &entry.right))
        .collect();
    let mut kept = Vec::with_capacity(valid.len());
    for entry in &valid {
        // 仅在合法规则之间裁决正反冲突：存在更强或同权反向规则时丢弃当前条
        let has_stronger_reverse = valid.iter().any(|other| {
            other.wrong == entry.right && other.right == entry.wrong && other.count >= entry.count
        });
        if has_stronger_reverse {
            continue;
        }
        kept.push(entry.clone());
    }
    kept
}

fn current_unix_day() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() / 86_400)
}
