//! `Learner` trait 的实现：Engine 上屏 / 撤销 / 删候选时调进来的记账。

use foldhash::HashMap;
use qingjian_core::sentence::{Context, UserNgram};
use qingjian_core::{Candidate, Forgotten, Learner};
use qingjian_dictionary::{Dictionary, WordList};

use super::decay::Decay;
use super::{FrequencyLearner, MAX_CHOICE_ENTRIES, MAX_DEMOTION, RAW_MARK};

/// 这次选择要不要在读音键上另记一份：换个打法（`wod` / 双拼对全拼读音）也认账。
/// 候选盖满整段时读音与字面相同，只记一份；单字母简拼不泛化——那里翻页选词的意图太弱，
/// 带进全拼键会反过来压用户后来认真打的（`g` 选的 该 压住 `gai` 下的 改）。
fn generalizes(input: &str, reading: &str) -> bool {
    !reading.is_empty() && reading != input && input.len() >= 2
}

/// 选择的计数表里记一份；同一 (键, 词) 已有条目就累加。
fn bump_choice(choices: &mut HashMap<String, HashMap<String, u32>>, key: &str, text: &str) {
    *choices
        .entry(key.to_owned())
        .or_default()
        .entry(text.to_owned())
        .or_default() += 1;
}

/// 从选择的计数表里退回一份，空了连键一起删。
fn remove_choice(choices: &mut HashMap<String, HashMap<String, u32>>, key: &str, text: &str) {
    let Some(texts) = choices.get_mut(key) else {
        return;
    };
    if let Some(count) = texts.get_mut(text) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            texts.remove(text);
        }
    }
    if texts.is_empty() {
        choices.remove(key);
    }
}

/// 键下的选择次数。
fn lookup_choice(choices: &HashMap<String, HashMap<String, u32>>, key: &str, text: &str) -> u32 {
    choices
        .get(key)
        .and_then(|texts| texts.get(text))
        .copied()
        .unwrap_or(0)
}

impl Learner for FrequencyLearner {
    fn record(&mut self, candidate: &Candidate) {
        self.tick();
        let now = self.today.get();
        self.counts
            .entry(candidate.text.clone())
            .or_insert_with(|| Decay::from_parts(0, now))
            .record(1, now);
        self.dirty = true;
    }

    fn weight(&self, text: &str) -> u32 {
        self.counts
            .get(text)
            .map_or(0, |entry| self.effective(entry))
    }

    fn record_choice(&mut self, input: &str, reading: &str, text: &str) {
        if input.is_empty() || text.is_empty() {
            return;
        }
        self.tick();
        bump_choice(&mut self.choices, input, text);
        if generalizes(input, reading) {
            bump_choice(&mut self.choices, reading, text);
        }
        self.choices_dirty = true;
        if self.choice_count() > MAX_CHOICE_ENTRIES {
            self.decay_choices();
        }
    }

    fn choice_weight(&self, input: &str, text: &str) -> u32 {
        lookup_choice(&self.choices, input, text)
    }

    fn record_raw(&mut self, input: &str) {
        self.record_choice(input, "", RAW_MARK);
    }

    fn unrecord(&mut self, text: &str) {
        self.tick();
        if let Some(entry) = self.counts.get_mut(text) {
            entry.unrecord(1);
            if entry.count == 0 {
                self.counts.remove(text);
            }
            self.dirty = true;
        }
    }

    fn unrecord_choice(&mut self, input: &str, reading: &str, text: &str) {
        remove_choice(&mut self.choices, input, text);
        if generalizes(input, reading) {
            remove_choice(&mut self.choices, reading, text);
        }
    }

    fn unrecord_transition(&mut self, context: Context<'_>, word: &str, times: u32) {
        self.ngram.unrecord(context, word, times);
        self.ngram_dirty = true;
    }

    fn raw_count(&self, input: &str) -> u32 {
        self.choice_weight(input, RAW_MARK)
    }

    fn learn_word(&mut self, text: &str, syllables: &[String]) {
        if text.is_empty() || syllables.is_empty() {
            return;
        }
        let pinyin = syllables.join(" ");
        if self.words.insert(text.to_owned(), pinyin) == Some(syllables.join(" ")) {
            return;
        }
        self.words_dirty = true;
        self.rebuild_words();
    }

    fn user_words(&self) -> Option<&Dictionary> {
        self.user_dictionary.as_ref()
    }

    fn learn_english(&mut self, word: &str) {
        if word.is_empty() {
            return;
        }
        self.tick();
        let now = self.today.get();
        let code = word.to_ascii_lowercase();
        let (stored_word, effective_freq) = {
            let entry = self
                .english
                .entry(code.clone())
                .or_insert_with(|| (word.to_owned(), Decay::from_parts(0, now)));
            entry.1.record(1, now);
            (
                entry.0.clone(),
                entry.1.effective(now, self.half_life_days).max(1),
            )
        };
        self.english_dirty = true;
        if self.english_list_day != now && self.english.len() > 1 {
            self.rebuild_english();
        } else {
            let list = self.english_list.get_or_insert_with(WordList::default);
            if let Err(error) = list.upsert(&code, &stored_word, effective_freq) {
                tracing::warn!(%error, "Failed to update personal English word list incrementally");
                self.rebuild_english();
            } else {
                self.english_list_day = now;
            }
        }
    }

    fn user_english(&self) -> Option<&WordList> {
        self.english_list.as_ref()
    }

    fn record_transition(&mut self, context: Context<'_>, word: &str, times: u32) {
        if word.is_empty() || times == 0 {
            return;
        }
        self.ngram.record_times(context, word, times);
        self.ngram_dirty = true;
    }

    fn user_ngram(&self) -> Option<&UserNgram> {
        (!self.ngram.is_empty()).then_some(&self.ngram)
    }

    fn record_typo(&mut self, typed: &str, intended: &str) {
        if typed.is_empty() || intended.is_empty() {
            return;
        }
        self.tick();
        let now = self.today.get();
        self.typos
            .entry(typed.to_owned())
            .or_default()
            .entry(intended.to_owned())
            .or_insert_with(|| Decay::from_parts(0, now))
            .record(1, now);
        self.typos_dirty = true;
    }

    fn unrecord_typo(&mut self, typed: &str, intended: &str) {
        let Some(intended_counts) = self.typos.get_mut(typed) else {
            return;
        };
        if let Some(entry) = intended_counts.get_mut(intended) {
            entry.unrecord(1);
            if entry.count == 0 {
                intended_counts.remove(intended);
            }
            self.typos_dirty = true;
        }
        if intended_counts.is_empty() {
            self.typos.remove(typed);
        }
    }

    fn typo_count(&self, typed: &str, intended: &str) -> u32 {
        self.typos
            .get(typed)
            .and_then(|intended_counts| intended_counts.get(intended))
            .map_or(0, |entry| self.effective(entry))
    }

    fn set_decay_half_life(&mut self, days: f64) {
        self.set_half_life_days(days);
    }

    fn forget(&mut self, text: &str) -> Forgotten {
        let mut forgotten = Forgotten::default();
        if self.words.remove(text).is_some() {
            forgotten.user_word = true;
            self.words_dirty = true;
            self.rebuild_words();
        }
        if self.counts.remove(text).is_some() {
            forgotten.learning = true;
            self.dirty = true;
        }
        let mut emptied = Vec::new();
        for (input, texts) in &mut self.choices {
            if texts.remove(text).is_some() {
                forgotten.learning = true;
                self.choices_dirty = true;
                if texts.is_empty() {
                    emptied.push(input.clone());
                }
            }
        }
        for input in emptied {
            self.choices.remove(&input);
        }
        if self.ngram.forget_word(text) > 0 {
            forgotten.learning = true;
            self.ngram_dirty = true;
        }
        forgotten
    }

    fn demote(&mut self, input: &str, text: &str) {
        let count = self
            .demoted
            .entry(input.to_owned())
            .or_default()
            .entry(text.to_owned())
            .or_default();
        *count = (*count + 1).min(MAX_DEMOTION);
        self.demoted_dirty = true;
    }

    fn undemote(&mut self, input: &str, text: &str) -> bool {
        let Some(texts) = self.demoted.get_mut(input) else {
            return false;
        };
        let removed = texts.remove(text).is_some();
        if texts.is_empty() {
            self.demoted.remove(input);
        }
        self.demoted_dirty |= removed;
        removed
    }

    fn demotion(&self, input: &str, text: &str) -> u32 {
        lookup_choice(&self.demoted, input, text)
    }

    fn forget_english(&mut self, word: &str) -> bool {
        let code = word.to_ascii_lowercase();
        if self.english.remove(&code).is_none() {
            return false;
        }
        self.english_dirty = true;
        if self.english.is_empty() {
            self.english_list = None;
        } else if let Some(list) = &mut self.english_list {
            list.remove(&code);
        }
        true
    }

    fn flush(&mut self) {
        let Some(path) = self.path.clone() else {
            return;
        };
        if !self.has_unsaved() {
            return;
        }
        self.tick();
        let now = self.today.get();
        let half_life = self.half_life_days;
        if self.dirty {
            self.prune_cold_counts(now);
            let rows: Vec<(String, Decay)> =
                self.counts.iter().map(|(k, v)| (k.clone(), *v)).collect();
            let days_path = Self::days_path(&path);
            let write_path = path.clone();
            crate::persist::run_coalesced_async(
                path.clone(),
                Box::new(move || {
                    let (main, days) = Self::format_counts(rows, now, half_life);
                    crate::persist::write_atomic_tracked(&write_path, &main);
                    crate::persist::write_atomic_tracked(&days_path, &days);
                }),
            );
            self.dirty = false;
            self.pending_async = true;
        }
        if self.words_dirty {
            let words_path = Self::words_path(&path);
            let rows: Vec<(String, String)> = self
                .words
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let write_path = words_path.clone();
            crate::persist::run_coalesced_async(
                words_path,
                Box::new(move || {
                    let content = Self::format_words(&rows);
                    crate::persist::write_atomic_tracked(&write_path, &content);
                }),
            );
            self.words_dirty = false;
            self.pending_async = true;
        }
        if self.english_dirty {
            self.prune_cold_english(now);
            let english_path = Self::english_path(&path);
            let days_path = Self::english_days_path(&english_path);
            let rows: Vec<(String, String, Decay)> = self
                .english
                .iter()
                .map(|(code, (word, entry))| (code.clone(), word.clone(), *entry))
                .collect();
            let write_path = english_path.clone();
            crate::persist::run_coalesced_async(
                english_path,
                Box::new(move || {
                    let (main, days) = Self::format_english(rows, now, half_life);
                    crate::persist::write_atomic_tracked(&write_path, &main);
                    crate::persist::write_atomic_tracked(&days_path, &days);
                }),
            );
            self.english_dirty = false;
            self.pending_async = true;
        }
        if self.ngram_dirty {
            let ngram_path = Self::ngram_path(&path);
            let ngram = self.ngram.clone();
            let write_path = ngram_path.clone();
            crate::persist::run_coalesced_async(
                ngram_path,
                Box::new(move || {
                    let content = Self::format_ngram(&ngram);
                    crate::persist::write_atomic_tracked(&write_path, &content);
                }),
            );
            self.ngram_dirty = false;
            self.pending_async = true;
        }
        if self.choices_dirty {
            let choices_path = Self::choices_path(&path);
            let rows: Vec<(String, String, u32)> = self
                .choices
                .iter()
                .flat_map(|(input, texts)| {
                    texts
                        .iter()
                        .map(move |(text, count)| (input.clone(), text.clone(), *count))
                })
                .collect();
            let write_path = choices_path.clone();
            crate::persist::run_coalesced_async(
                choices_path,
                Box::new(move || {
                    let content = Self::format_choices(rows);
                    crate::persist::write_atomic_tracked(&write_path, &content);
                }),
            );
            self.choices_dirty = false;
            self.pending_async = true;
        }
        if self.demoted_dirty {
            let demoted_path = Self::demoted_path(&path);
            let rows: Vec<(String, String, u32)> = self
                .demoted
                .iter()
                .flat_map(|(input, texts)| {
                    texts
                        .iter()
                        .map(move |(text, count)| (input.clone(), text.clone(), *count))
                })
                .collect();
            let write_path = demoted_path.clone();
            crate::persist::run_coalesced_async(
                demoted_path,
                Box::new(move || {
                    let content = Self::format_demoted(rows);
                    crate::persist::write_atomic_tracked(&write_path, &content);
                }),
            );
            self.demoted_dirty = false;
            self.pending_async = true;
        }
        if self.typos_dirty {
            self.prune_cold_typos(now);
            let typos_path = Self::typos_path(&path);
            let days_path = Self::typos_days_path(&typos_path);
            let rows: Vec<(String, String, Decay)> = self
                .typos
                .iter()
                .flat_map(|(typed, intended)| {
                    intended
                        .iter()
                        .map(move |(syllable, entry)| (typed.clone(), syllable.clone(), *entry))
                })
                .collect();
            let write_path = typos_path.clone();
            crate::persist::run_coalesced_async(
                typos_path,
                Box::new(move || {
                    let (main, days) = Self::format_typos(rows, now, half_life);
                    crate::persist::write_atomic_tracked(&write_path, &main);
                    crate::persist::write_atomic_tracked(&days_path, &days);
                }),
            );
            self.typos_dirty = false;
            self.pending_async = true;
        }
    }
}
