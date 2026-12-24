//! 生词本与后台持久化线程共享的增量与外部变更合并状态。

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::SystemTime;

use jiff::civil::Date;
use qingjian_core::Language;
use qingjian_core::storage::read_text_lossy;

use super::entry::VocabularyEntry;
use super::file::{self, Key};
use super::fingerprint;

#[derive(Debug, Clone)]
pub(super) enum VocabOp {
    Exposure(Key, Date),
    Commit(Key, bool, Date),
    Example(Key, String, String, Date),
    SetKnown(Key, bool),
    Remove(Key),
    Clear(Language),
}

#[derive(Debug)]
pub(super) struct DiskVocabState {
    pub(super) entries: BTreeMap<Key, VocabularyEntry>,
    pub(super) dirty: bool,
    pub(super) synced: Option<(SystemTime, u64)>,
    pub(super) synced_keys: HashSet<u64>,
    pub(super) queued_ops: Vec<VocabOp>,
    pub(super) external_updated: bool,
}

pub(super) fn apply_op(
    entries: &mut BTreeMap<Key, VocabularyEntry>,
    dirty: &mut bool,
    op: VocabOp,
) {
    match op {
        VocabOp::Exposure(k, date) => {
            *dirty = true;
            let entry = entries
                .entry(k)
                .or_insert_with(|| VocabularyEntry::new(date));
            entry.last = date;
            entry.seen += 1;
        }
        VocabOp::Commit(k, used, date) => {
            *dirty = true;
            let entry = entries
                .entry(k)
                .or_insert_with(|| VocabularyEntry::new(date));
            entry.last = date;
            entry.committed += 1;
            entry.used += u32::from(used);
        }
        VocabOp::Example(k, source, example, date) => {
            *dirty = true;
            let entry = entries
                .entry(k)
                .or_insert_with(|| VocabularyEntry::new(date));
            entry.last = date;
            entry.source = source;
            entry.example = example;
        }
        VocabOp::SetKnown(k, known) => {
            if let Some(entry) = entries.get_mut(&k)
                && entry.known != known
            {
                entry.known = known;
                *dirty = true;
            }
        }
        VocabOp::Remove(k) => {
            if entries.remove(&k).is_some() {
                *dirty = true;
            }
        }
        VocabOp::Clear(language) => {
            let before = entries.len();
            entries.retain(|(code, _), _| code != language.code());
            *dirty |= entries.len() != before;
        }
    }
}

pub(super) fn refresh_entries(
    path: &Path,
    entries: &mut BTreeMap<Key, VocabularyEntry>,
    synced: &mut Option<(SystemTime, u64)>,
    synced_keys: &mut HashSet<u64>,
    dirty: &mut bool,
) {
    let stamp = file::stamp(path);
    if stamp == *synced {
        return;
    }
    let external = match read_text_lossy(path) {
        Ok(text) => text.as_deref().map(file::parse).unwrap_or_default(),
        Err(error) => {
            tracing::warn!(%error, "词汇记录重读失败，先不合并");
            return;
        }
    };
    let in_file: HashSet<u64> = external.keys().map(fingerprint).collect();
    entries.retain(|k, _| {
        let print = fingerprint(k);
        !synced_keys.contains(&print) || in_file.contains(&print)
    });
    for (k, theirs) in &external {
        match entries.get_mut(k) {
            Some(ours) => ours.known = theirs.known,
            None if !synced_keys.contains(&fingerprint(k)) => {
                entries.insert(k.clone(), theirs.clone());
            }
            None => {}
        }
    }
    *synced = stamp;
    *synced_keys = in_file;
    *dirty = true;
}
