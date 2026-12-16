//! 自定义短语的同步收件箱与 V2 LWW 状态。网络写收件箱/状态文件，编辑器写本机库和隐藏标记，避免互相覆盖。

#[cfg(test)]
mod tests;

use crate::{DEFAULT_GROUP, Phrase};
use qingjian_core::{CustomPhrase, storage::write_atomic_str};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

const MAX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_PHRASES: usize = 10_000;
const MAX_V2_ENTRIES: usize = 100_000;
const MAX_HIDDEN: usize = 100_000;
const V2_FILE: &str = "phrase-sync-v2.json";
const MIGRATED_LIVE_AT: i64 = 1;
const MIGRATED_TOMBSTONE_AT: i64 = 2;
const MAX_FUTURE_SKEW_MS: i64 = 5 * 60 * 1000;

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

fn clamp_updated_at(updated_at: i64, now: i64) -> i64 {
    updated_at.clamp(0, now.saturating_add(MAX_FUTURE_SKEW_MS))
}

/// V2 同步条目：带修改时刻与删除墓碑；字段齐全，便于多端 LWW 收敛。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncedPhrase {
    /// 内容 id：正常情况下由 code + 规范化正文算出；迁移的未知隐藏 id 也保留在这里。
    #[serde(default)]
    pub id: String,

    pub text: String,

    pub group: String,

    pub code: String,

    pub weight: u32,

    pub enabled: bool,

    /// Unix 毫秒。
    pub updated_at: i64,

    pub deleted: bool,
}

impl SyncedPhrase {
    pub fn live(phrase: &Phrase, updated_at: i64) -> Self {
        Self {
            id: SyncedPhrases::id(phrase),
            text: phrase.text.clone(),
            group: phrase.group.clone(),
            code: phrase.code.clone(),
            weight: phrase.weight,
            enabled: phrase.enabled,
            updated_at,
            deleted: false,
        }
    }

    pub fn tombstone(phrase: &Phrase, updated_at: i64) -> Self {
        Self {
            deleted: true,
            ..Self::live(phrase, updated_at)
        }
    }

    fn legacy_tombstone(id: String, updated_at: i64) -> Self {
        Self {
            id,
            text: String::new(),
            group: String::new(),
            code: String::new(),
            weight: 10,
            enabled: true,
            updated_at,
            deleted: true,
        }
    }

    pub fn phrase(&self) -> Option<Phrase> {
        (!self.deleted && !self.text.trim().is_empty()).then(|| Phrase {
            text: self.text.clone(),
            group: self.group.clone(),
            code: self.code.clone(),
            weight: self.weight,
            enabled: self.enabled,
        })
    }

    fn wins_over(&self, other: &Self) -> bool {
        (
            self.updated_at,
            self.deleted,
            self.group.as_str(),
            self.weight,
            self.enabled,
            self.text.as_str(),
            self.code.as_str(),
        ) > (
            other.updated_at,
            other.deleted,
            other.group.as_str(),
            other.weight,
            other.enabled,
            other.text.as_str(),
            other.code.as_str(),
        )
    }

    fn normalize(mut self, now: i64) -> std::io::Result<Self> {
        if self.updated_at < 0 {
            self.updated_at = 0;
        }
        self.updated_at = clamp_updated_at(self.updated_at, now);
        if self.text.trim().is_empty() {
            if !self.deleted || !valid_id(&self.id) || !self.code.is_empty() {
                return Err(invalid());
            }
            self.group.clear();
            self.weight = 10;
            self.enabled = true;
            return Ok(self);
        }
        validate(std::slice::from_ref(&Phrase {
            text: self.text.clone(),
            group: self.group.clone(),
            code: self.code.clone(),
            weight: self.weight,
            enabled: self.enabled,
        }))?;
        let expected = SyncedPhrases::id(&Phrase {
            text: self.text.clone(),
            group: self.group.clone(),
            code: self.code.clone(),
            weight: self.weight,
            enabled: self.enabled,
        });
        if !self.id.is_empty() && self.id != expected {
            return Err(invalid());
        }
        self.id = expected;
        Ok(self)
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

pub struct SyncedPhrases {
    directory: PathBuf,
}

impl SyncedPhrases {
    pub fn new(directory: &Path) -> Self {
        Self {
            directory: directory.into(),
        }
    }

    pub fn id(phrase: &Phrase) -> String {
        let mut hash = Sha256::new();
        hash.update(phrase.code.as_bytes());
        hash.update([0]);
        hash.update(phrase.text.replace("\r\n", "\n").as_bytes());
        format!("{:x}", hash.finalize())
    }

    /// 按 id 沿用 V2 里已有的非默认分组，桌面端保存短语时不抹掉手机同步来的分组。
    pub fn with_existing_groups(&self, phrases: &[Phrase]) -> std::io::Result<Vec<Phrase>> {
        let store = self.load_v2()?;
        let mut phrases = phrases.to_vec();
        for phrase in &mut phrases {
            let id = Self::id(phrase);
            if let Some(entry) = store.iter().find(|entry| {
                entry.id == id
                    && !entry.deleted
                    && !entry.group.is_empty()
                    && entry.group != DEFAULT_GROUP
            }) {
                phrase.group.clone_from(&entry.group);
            }
        }
        Ok(phrases)
    }

    pub fn from_custom(&self, local: &[CustomPhrase]) -> std::io::Result<Vec<Phrase>> {
        let inbox: Vec<Phrase> = self.read("phrase-sync.json")?;
        let local: Vec<_> = local
            .iter()
            .map(|custom| {
                let mut phrase = Phrase::from_custom(custom);
                if let Some(old) = inbox.iter().find(|p| Self::id(p) == Self::id(&phrase)) {
                    phrase.group = old.group.clone();
                }
                phrase
            })
            .collect();
        self.merged(&local)
    }

    /// 本机可见短语：本机列表在前，同步来的新条目接在后面；V2 明确 live 时以 V2 为准，墓碑隐藏，无 V2 记录时旧隐藏标记仍生效。
    pub fn merged(&self, local: &[Phrase]) -> std::io::Result<Vec<Phrase>> {
        let hidden = self.load_hidden()?;
        let mut store = self.load_v2()?;
        let explicit_live: BTreeSet<String> = store
            .iter()
            .filter(|entry| !entry.deleted)
            .map(|entry| entry.id.clone())
            .collect();
        let syncable: Vec<Phrase> = local
            .iter()
            .filter(|phrase| {
                let id = Self::id(phrase);
                !hidden.contains(&id) || explicit_live.contains(&id)
            })
            .cloned()
            .collect();
        let now = now_millis();
        if self.ensure_local(&mut store, &syncable, now)? {
            self.save_v2(&store)?;
        }
        let by_id: HashMap<&str, &SyncedPhrase> = store
            .iter()
            .map(|entry| (entry.id.as_str(), entry))
            .collect();
        let mut seen = BTreeSet::new();
        let mut output = Vec::new();
        for phrase in local {
            let id = Self::id(phrase);
            if !seen.insert(id.clone()) || (hidden.contains(&id) && !explicit_live.contains(&id)) {
                continue;
            }
            match by_id.get(id.as_str()) {
                Some(entry) if entry.deleted => continue,
                Some(entry) => {
                    if let Some(synced) = entry.phrase() {
                        output.push(synced);
                    }
                }
                None => output.push(phrase.clone()),
            }
            if output.len() >= MAX_PHRASES {
                return Ok(output);
            }
        }
        for entry in &store {
            if output.len() >= MAX_PHRASES {
                break;
            }
            if entry.deleted || !seen.insert(entry.id.clone()) {
                continue;
            }
            if let Some(phrase) = entry.phrase() {
                output.push(phrase);
            }
        }
        Ok(output)
    }

    /// 旧 V1 收件箱：保持原行为，同时把新到短语灌入 V2 状态；已有 V2 条目不覆盖。
    pub fn receive(&self, incoming: &[Phrase]) -> std::io::Result<usize> {
        validate(incoming)?;
        let mut store = self.load_v2()?;
        let blocked: BTreeSet<String> = store
            .iter()
            .filter(|entry| entry.deleted)
            .map(|entry| entry.id.clone())
            .collect();
        let mut inbox: Vec<Phrase> = self.read("phrase-sync.json")?;
        validate(&inbox)?;
        let mut ids: BTreeSet<_> = inbox.iter().map(Self::id).collect();
        let before = inbox.len();
        for phrase in incoming {
            let id = Self::id(phrase);
            if !blocked.contains(&id) && ids.insert(id) {
                inbox.push(phrase.clone());
            }
        }
        validate(&inbox)?;
        if inbox.len() != before {
            self.write("phrase-sync.json", &inbox)?;
        }
        let now = now_millis();
        let mut changed = false;
        for phrase in incoming {
            let id = Self::id(phrase);
            if blocked.contains(&id) || store.iter().any(|entry| entry.id == id) {
                continue;
            }
            store.push(SyncedPhrase::live(phrase, now));
            changed = true;
        }
        if changed {
            self.save_v2(&store)?;
        }
        Ok(inbox.len() - before)
    }

    /// V2 接收：按 id 做 Last-Write-Wins；时间相同时以字节序稳定决胜，删除优先。
    pub fn receive_v2(&self, incoming: &[SyncedPhrase]) -> std::io::Result<usize> {
        if incoming.len() > MAX_V2_ENTRIES {
            return Err(invalid());
        }
        let now = now_millis();
        let incoming = incoming
            .iter()
            .cloned()
            .map(|entry| entry.normalize(now))
            .collect::<std::io::Result<Vec<_>>>()?;
        let mut store = self.load_v2()?;
        let mut changed = 0;
        let mut revived = Vec::new();
        for entry in incoming {
            let live_id = (!entry.deleted).then(|| entry.id.clone());
            let won = match store.iter_mut().find(|known| known.id == entry.id) {
                Some(existing) => {
                    if entry.wins_over(existing) {
                        *existing = entry;
                        true
                    } else {
                        false
                    }
                }
                None => {
                    store.push(entry);
                    true
                }
            };
            if !won {
                continue;
            }
            changed += 1;
            if let Some(id) = live_id {
                revived.push(id);
            }
        }
        if changed > 0 {
            self.save_v2(&store)?;
        }
        if !revived.is_empty() {
            let mut hidden = self.load_hidden()?;
            let mut hidden_changed = false;
            for id in revived {
                if hidden.remove(&id) {
                    hidden_changed = true;
                }
            }
            if hidden_changed {
                self.write("phrase-sync-hidden.json", &hidden)?;
            }
        }
        Ok(changed)
    }

    /// 本机增删改之后：旧内容写墓碑，仍在的条目补全字段或复活；迁移已有隐藏记录。
    pub fn hide(&self, removed: &[Phrase], present: &[Phrase]) -> std::io::Result<()> {
        let mut hidden = self.load_hidden()?;
        hidden.extend(removed.iter().map(Self::id));
        for phrase in present {
            hidden.remove(&Self::id(phrase));
        }
        if hidden.len() > MAX_HIDDEN {
            return Err(invalid());
        }
        self.write("phrase-sync-hidden.json", &hidden)?;
        let mut store = self.load_v2()?;
        let now = now_millis();
        let mut changed = false;
        for phrase in removed {
            let id = Self::id(phrase);
            if let Some(entry) = store.iter_mut().find(|entry| entry.id == id) {
                let next = SyncedPhrase::tombstone(phrase, now);
                if !entry.deleted || entry.updated_at < now {
                    *entry = next;
                    changed = true;
                }
            } else {
                store.push(SyncedPhrase::tombstone(phrase, now));
                changed = true;
            }
        }
        for phrase in present {
            let id = Self::id(phrase);
            let next = SyncedPhrase::live(phrase, now);
            if let Some(entry) = store.iter_mut().find(|entry| entry.id == id) {
                let differs = entry.deleted
                    || entry.text != next.text
                    || entry.group != next.group
                    || entry.code != next.code
                    || entry.weight != next.weight
                    || entry.enabled != next.enabled;
                if differs {
                    *entry = next;
                    changed = true;
                }
            } else {
                store.push(next);
                changed = true;
            }
        }
        if changed {
            self.save_v2(&store)?;
        }
        Ok(())
    }

    /// V2 快照：补齐本机新增条目后按 id 排序，供帧摘要稳定传输。
    pub fn v2_snapshot(&self, local: &[Phrase]) -> std::io::Result<Vec<SyncedPhrase>> {
        let mut store = self.load_v2()?;
        if self.ensure_local(&mut store, local, now_millis())? {
            self.save_v2(&store)?;
        }
        store.sort_by(|left, right| left.id.cmp(&right.id));
        Ok(store)
    }

    fn ensure_local(
        &self,
        store: &mut Vec<SyncedPhrase>,
        local: &[Phrase],
        now: i64,
    ) -> std::io::Result<bool> {
        let mut changed = false;
        for phrase in local {
            let id = Self::id(phrase);
            if store.iter().any(|entry| entry.id == id) {
                continue;
            }
            if validate(std::slice::from_ref(phrase)).is_err() {
                continue;
            }
            store.push(SyncedPhrase::live(phrase, now));
            changed = true;
        }
        Ok(changed)
    }

    fn load_v2(&self) -> std::io::Result<Vec<SyncedPhrase>> {
        let path = self.directory.join(V2_FILE);
        match std::fs::read(&path) {
            Ok(bytes) => {
                if bytes.len() as u64 > MAX_BYTES {
                    return Err(invalid());
                }
                let entries: Vec<SyncedPhrase> =
                    serde_json::from_slice(&bytes).map_err(|_| invalid())?;
                if entries.len() > MAX_V2_ENTRIES {
                    return Err(invalid());
                }
                let now = now_millis();
                entries
                    .into_iter()
                    .map(|entry| entry.normalize(now))
                    .collect()
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let entries = self.migrate_v1()?;
                if !entries.is_empty() {
                    self.save_v2(&entries)?;
                }
                Ok(entries)
            }
            Err(error) => Err(error),
        }
    }

    /// 已有 V1 收件箱与隐藏记录无损升级：旧隐藏 id 变成 V2 墓碑，旧收件箱成为 live 条目。
    fn migrate_v1(&self) -> std::io::Result<Vec<SyncedPhrase>> {
        let inbox: Vec<Phrase> = self
            .read_legacy::<Phrase>("phrase-sync.json")?
            .into_iter()
            .filter(|phrase| validate(std::slice::from_ref(phrase)).is_ok())
            .take(MAX_PHRASES)
            .collect();
        let hidden = self.load_hidden()?;
        let mut entries = Vec::new();
        let mut seen = BTreeSet::new();
        for phrase in &inbox {
            let id = Self::id(phrase);
            if seen.insert(id) {
                entries.push(SyncedPhrase::live(phrase, MIGRATED_LIVE_AT));
            }
        }
        for id in hidden {
            if let Some(entry) = entries.iter_mut().find(|entry| entry.id == id) {
                entry.deleted = true;
                entry.updated_at = MIGRATED_TOMBSTONE_AT;
            } else if entries.len() < MAX_V2_ENTRIES {
                entries.push(SyncedPhrase::legacy_tombstone(id, MIGRATED_TOMBSTONE_AT));
            }
        }
        Ok(entries)
    }

    /// 旧文件逐条容错：损坏条目跳过，整份读不了按空处理，避免挡住本地保存。
    fn read_legacy<T: serde::de::DeserializeOwned>(&self, name: &str) -> std::io::Result<Vec<T>> {
        let path = self.directory.join(name);
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        if bytes.len() as u64 > MAX_BYTES {
            return Ok(Vec::new());
        }
        let Ok(serde_json::Value::Array(items)) =
            serde_json::from_slice::<serde_json::Value>(&bytes)
        else {
            return Ok(Vec::new());
        };
        Ok(items
            .into_iter()
            .filter_map(|item| serde_json::from_value(item).ok())
            .collect())
    }

    fn load_hidden(&self) -> std::io::Result<BTreeSet<String>> {
        Ok(self
            .read_legacy::<String>("phrase-sync-hidden.json")?
            .into_iter()
            .filter(|id| valid_id(id))
            .take(MAX_HIDDEN)
            .collect())
    }

    fn save_v2(&self, entries: &[SyncedPhrase]) -> std::io::Result<()> {
        if entries.len() > MAX_V2_ENTRIES {
            return Err(invalid());
        }
        let text = serde_json::to_string(entries).map_err(|_| invalid())?;
        if text.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        std::fs::create_dir_all(&self.directory)?;
        write_atomic_str(&self.directory.join(V2_FILE), &text)
    }

    fn read<T: serde::de::DeserializeOwned + Default>(&self, name: &str) -> std::io::Result<T> {
        let path = self.directory.join(name);
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
            Err(e) => return Err(e),
        };
        if file.metadata()?.len() > MAX_BYTES {
            return Err(invalid());
        }
        use std::io::Read;
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        serde_json::from_slice(&bytes).map_err(|_| invalid())
    }

    fn write(&self, name: &str, value: &impl serde::Serialize) -> std::io::Result<()> {
        let text = serde_json::to_string(value).map_err(|_| invalid())?;
        if text.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        std::fs::create_dir_all(&self.directory)?;
        write_atomic_str(&self.directory.join(name), &text)
    }
}

pub fn merged_custom_phrases(directory: &Path, local: &[CustomPhrase]) -> Vec<CustomPhrase> {
    match SyncedPhrases::new(directory).from_custom(local) {
        Ok(phrases) => phrases
            .iter()
            .filter(|p| p.code.is_empty() || qingjian_core::custom_phrase::valid_code(&p.code))
            .map(|p| CustomPhrase {
                code: p.code.clone(),
                text: p.text.clone(),
                weight: p.weight,
                enabled: p.enabled,
            })
            .collect(),
        Err(_) => local.to_vec(),
    }
}

pub fn validate(phrases: &[Phrase]) -> std::io::Result<()> {
    if phrases.len() > MAX_PHRASES {
        return Err(invalid());
    }
    for p in phrases {
        if p.text.trim().is_empty()
            || p.text.len() > 64 * 1024
            || p.group.len() > 256
            || !(1..=999).contains(&p.weight)
            || (!p.code.is_empty() && !qingjian_core::custom_phrase::valid_code(&p.code))
        {
            return Err(invalid());
        }
    }
    Ok(())
}

fn invalid() -> std::io::Error {
    std::io::Error::other("Invalid or oversized custom phrase data")
}
