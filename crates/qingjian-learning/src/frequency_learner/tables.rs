//! 各张表的路径、加载、保存与重建：用户词、按输入串的选择、个人英文词、个人敲错表、个人 n-gram。

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use foldhash::HashMap;
#[cfg(test)]
use qingjian_core::storage::write_atomic_str;
use qingjian_dictionary::{Dictionary, WordList};

use super::decay::{self, Decay};
use super::{
    FrequencyLearner, USER_CHOICES_FILE, USER_ENGLISH_DAYS_FILE, USER_ENGLISH_FILE,
    USER_NGRAM_FILE, USER_TYPOS_DAYS_FILE, USER_TYPOS_FILE, USER_WORD_FREQUENCY, USER_WORDS_FILE,
    data_lines, parse_counted_pair,
};
#[cfg(test)]
use crate::error::LearningError;

impl FrequencyLearner {
    /// 个人英文词表文件与词频文件同目录。
    pub(super) fn english_path(frequency_path: &Path) -> PathBuf {
        frequency_path.with_file_name(USER_ENGLISH_FILE)
    }

    /// 英文词的最近使用日侧车文件与词频文件同目录。
    pub(super) fn english_days_path(frequency_path: &Path) -> PathBuf {
        frequency_path.with_file_name(USER_ENGLISH_DAYS_FILE)
    }

    /// 从 `词\t次数` 读个人英文词（旧格式，两列），最近使用日先记 `fallback_day`（侧车会覆盖），返回跳过的坏行数。
    pub(super) fn load_english(&mut self, source: &str, fallback_day: u64) -> usize {
        let mut skipped = 0;
        for line in data_lines(source) {
            let parsed = line.split_once('\t').and_then(|(word, count)| {
                count.trim().parse::<u32>().ok().map(|count| (word, count))
            });
            match parsed {
                Some((word, count)) => {
                    if count > 0 {
                        self.english.insert(
                            word.to_ascii_lowercase(),
                            (word.to_owned(), Decay::from_parts(count, fallback_day)),
                        );
                    }
                }
                None => skipped += 1,
            }
        }
        self.rebuild_english();
        skipped
    }

    /// 从侧车文件 `词\t天数` 读最近使用日，覆盖英文词表里的初值。
    pub(super) fn load_english_days(&mut self, source: &str) {
        for line in data_lines(source) {
            if let Some((word, day)) = line.split_once('\t')
                && let Ok(day) = day.trim().parse::<u64>()
                && let Some((_, entry)) = self.english.get_mut(&word.to_ascii_lowercase())
            {
                entry.last_used = day;
            }
        }
    }

    /// 从内存表直接构建个人英文词表（跳过 TSV 字符串拼装与解析）。有效次数当词频，补全时常用的在前；
    /// 衰减只压排序，冷下来的词最低按 1 保留在词表里，别让用户觉得学过的词被忘掉了。
    pub(super) fn rebuild_english(&mut self) {
        self.english_list_day = self.today.get();
        if self.english.is_empty() {
            self.english_list = None;
            return;
        }
        let entries = self
            .english
            .iter()
            .map(|(code, (word, entry))| {
                (
                    code.as_str(),
                    word.as_str(),
                    self.effective(entry).max(1),
                )
            });
        match WordList::from_entries(entries) {
            Ok(list) => self.english_list = Some(list),
            Err(error) => tracing::warn!(%error, "个人英文词表重建失败"),
        }
    }

    /// 个人英文词条数。
    pub fn english_count(&self) -> usize {
        self.english.len()
    }

    pub(super) fn render_english(&mut self) -> (String, String) {
        let now = self.today.get();
        let half_life = self.half_life_days;
        // 衰减只影响排序权重，记录不清；真要清等冷了一年
        let before = self.english.len();
        self.english
            .retain(|_, (_, entry)| now.saturating_sub(entry.last_used) <= decay::COLD_DAYS);
        if self.english.len() != before {
            self.rebuild_english();
        }
        let mut rows: Vec<(&String, &(String, Decay))> = self.english.iter().collect();
        rows.sort_by(|a, b| {
            b.1.1
                .effective(now, half_life)
                .cmp(&a.1.1.effective(now, half_life))
                .then_with(|| a.1.0.cmp(&b.1.0))
        });
        let mut main = String::from("# 青简个人英文词：词\\t次数\n");
        for (_, (word, entry)) in rows {
            let _ = writeln!(main, "{word}\t{}", entry.count);
        }
        let mut days = String::from("# 青简个人英文词最近使用日：词\\t天数（unix 天）\n");
        for (code, (_, entry)) in &self.english {
            let _ = writeln!(days, "{code}\t{}", entry.last_used);
        }
        (main, days)
    }

    #[cfg(test)]
    pub(super) fn save_english_to(&mut self, path: &Path) -> Result<(), LearningError> {
        crate::persist::flush_blocking();
        let (main, days) = self.render_english();
        write_atomic_str(path, &main)?;
        let days_path = Self::english_days_path(path);
        write_atomic_str(&days_path, &days)?;
        self.rebuild_english();
        self.english_dirty = false;
        Ok(())
    }

    /// 按输入串记的选择文件与词频文件同目录。
    pub(super) fn choices_path(frequency_path: &Path) -> PathBuf {
        frequency_path.with_file_name(USER_CHOICES_FILE)
    }

    /// 从 `输入串\t词\t次数` 读按输入串记的选择，返回跳过的坏行数。
    pub(super) fn load_choices(&mut self, source: &str) -> usize {
        let mut skipped = 0;
        for line in data_lines(source) {
            let Some((input, text, count)) = parse_counted_pair(line) else {
                skipped += 1;
                continue;
            };
            if count > 0 {
                self.choices
                    .entry(input.to_owned())
                    .or_default()
                    .insert(text.to_owned(), count);
            }
        }
        skipped
    }

    pub(super) fn render_choices(&self) -> String {
        let mut rows: Vec<(&String, &String, &u32)> = self
            .choices
            .iter()
            .flat_map(|(input, texts)| texts.iter().map(move |(text, count)| (input, text, count)))
            .collect();
        rows.sort_by(|a, b| {
            a.0.cmp(b.0)
                .then_with(|| b.2.cmp(a.2))
                .then_with(|| a.1.cmp(b.1))
        });
        let mut out = String::from("# 青简按输入串记的选择：输入串\t词\t次数\n");
        for (input, text, count) in rows {
            let _ = writeln!(out, "{input}\t{text}\t{count}");
        }
        out
    }

    /// 个人敲错表与词频文件同目录。
    pub(super) fn typos_path(frequency_path: &Path) -> PathBuf {
        frequency_path.with_file_name(USER_TYPOS_FILE)
    }

    /// 敲错表的最近使用日侧车文件与词频文件同目录。
    pub(super) fn typos_days_path(frequency_path: &Path) -> PathBuf {
        frequency_path.with_file_name(USER_TYPOS_DAYS_FILE)
    }

    /// 从 `敲的\t要的\t次数` 读个人敲错表（旧格式，三列），最近使用日先记 `fallback_day`（侧车会覆盖），返回跳过的坏行数。
    pub(super) fn load_typos(&mut self, source: &str, fallback_day: u64) -> usize {
        let mut skipped = 0;
        for line in data_lines(source) {
            let Some((typed, intended, count)) = parse_counted_pair(line) else {
                skipped += 1;
                continue;
            };
            if count > 0 {
                self.typos
                    .entry(typed.to_owned())
                    .or_default()
                    .insert(intended.to_owned(), Decay::from_parts(count, fallback_day));
            }
        }
        skipped
    }

    /// 从侧车文件 `敲的\t要的\t天数` 读最近使用日，覆盖敲错表里的初值。
    pub(super) fn load_typos_days(&mut self, source: &str) {
        for line in data_lines(source) {
            let mut fields = line.split('\t');
            let (Some(typed), Some(intended), Some(day)) =
                (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            let Ok(day) = day.trim().parse::<u64>() else {
                continue;
            };
            if let Some(intended_counts) = self.typos.get_mut(typed)
                && let Some(entry) = intended_counts.get_mut(intended)
            {
                entry.last_used = day;
            }
        }
    }

    pub(super) fn render_typos(&mut self) -> (String, String) {
        let now = self.today.get();
        let half_life = self.half_life_days;
        // 衰减只影响排序权重，记录不清；真要清等冷了一年
        for intended in self.typos.values_mut() {
            intended.retain(|_, entry| now.saturating_sub(entry.last_used) <= decay::COLD_DAYS);
        }
        self.typos.retain(|_, intended| !intended.is_empty());
        let mut rows: Vec<(&String, &String, &Decay)> = self
            .typos
            .iter()
            .flat_map(|(typed, intended)| {
                intended
                    .iter()
                    .map(move |(syllable, entry)| (typed, syllable, entry))
            })
            .collect();
        rows.sort_by(|a, b| {
            b.2.effective(now, half_life)
                .cmp(&a.2.effective(now, half_life))
                .then_with(|| a.0.cmp(b.0))
                .then_with(|| a.1.cmp(b.1))
        });
        let mut main = String::from("# 青简个人敲错表：敲的\t要的\t次数\n");
        for (typed, intended, entry) in rows {
            let _ = writeln!(main, "{typed}\t{intended}\t{}", entry.count);
        }
        let mut days = String::from("# 青简个人敲错表最近使用日：敲的\t要的\t天数（unix 天）\n");
        for (typed, intended) in &self.typos {
            for (syllable, entry) in intended {
                let _ = writeln!(days, "{typed}\t{syllable}\t{}", entry.last_used);
            }
        }
        (main, days)
    }

    /// 个人敲错表条数。
    pub fn typo_count_total(&self) -> usize {
        self.typos.values().map(HashMap::len).sum()
    }

    /// 按输入串记的选择条数。
    pub fn choice_count(&self) -> usize {
        self.choices.values().map(HashMap::len).sum()
    }

    /// 所有按输入串记的计数减半，去掉减到零的。
    pub(super) fn decay_choices(&mut self) {
        for texts in self.choices.values_mut() {
            texts.retain(|_, count| {
                *count /= 2;
                *count > 0
            });
        }
        self.choices.retain(|_, texts| !texts.is_empty());
    }

    /// 用户词文件与词频文件同目录。
    pub(super) fn words_path(frequency_path: &Path) -> PathBuf {
        frequency_path.with_file_name(USER_WORDS_FILE)
    }

    /// 个人 n-gram 文件与词频文件同目录。
    pub(super) fn ngram_path(frequency_path: &Path) -> PathBuf {
        frequency_path.with_file_name(USER_NGRAM_FILE)
    }

    /// 个人 n-gram 里不同的转移条数（二元对 + 三元条）。
    pub fn ngram_transition_count(&self) -> usize {
        self.ngram.transition_count()
    }

    pub(super) fn render_ngram(&self) -> String {
        let mut out = String::from("# 青简个人 n-gram：前词\t后词\t次数，句首用 <s>\n");
        out.push_str(&self.ngram.to_tsv());
        out
    }

    /// 从主词库同款 TSV 读用户词，返回跳过的坏行数。
    pub(super) fn load_words(&mut self, source: &str) -> usize {
        let mut skipped = 0;
        for line in data_lines(source) {
            let mut fields = line.split('\t');
            let (Some(text), Some(pinyin)) = (fields.next(), fields.next()) else {
                skipped += 1;
                continue;
            };
            if text.is_empty() || pinyin.trim().is_empty() {
                skipped += 1;
                continue;
            }
            self.words.insert(text.to_owned(), pinyin.trim().to_owned());
        }
        self.rebuild_words();
        skipped
    }

    /// 用户词很少，每次变化整个重建小词库即可。
    pub(super) fn rebuild_words(&mut self) {
        if self.words.is_empty() {
            self.user_dictionary = None;
            return;
        }
        let tsv: String = self
            .words
            .iter()
            .map(|(text, pinyin)| format!("{text}\t{pinyin}\t{USER_WORD_FREQUENCY}\n"))
            .collect();
        match Dictionary::parse(&tsv) {
            Ok(dictionary) => self.user_dictionary = Some(dictionary),
            Err(error) => tracing::warn!(%error, "用户词库重建失败"),
        }
    }

    pub fn word_count(&self) -> usize {
        self.words.len()
    }

    pub(super) fn render_words(&self) -> String {
        let mut out = String::from("# 青简用户词：词\\t拼音\\t词频，与主词库同格式\n");
        for (text, pinyin) in &self.words {
            let _ = writeln!(out, "{text}\t{pinyin}\t{USER_WORD_FREQUENCY}");
        }
        out
    }
}
