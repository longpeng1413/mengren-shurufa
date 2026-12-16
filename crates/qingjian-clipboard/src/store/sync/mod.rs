//! 存储的同步一面：每条多一个按内容算的 `sync_id`，各设备各自复制的同样内容才认得出是同一条。
//! 文件不同步（路径到别的设备没有意义），所以没有 `sync_id`。

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use qingjian_clipboard_sync::record::{clamp_future_time, content_id};
use qingjian_clipboard_sync::sync::{ApplyPreparer, PreparedRecord};
use qingjian_clipboard_sync::{Record, RecordKind, Replica, Stamp, SyncError};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::{ClipStore, SCHEMA_VERSION, SELECT_ITEM, read_item};
use crate::capture::{Capture, FORMAT_PNG};
use crate::error::ClipboardError;
use crate::item::ClipItem;
use crate::kind::ClipKind;

/// 别的设备发来的不是 PNG 时，原样留一份：转过的 PNG 算不回原来的 id。
const FORMAT_SYNC_ORIGINAL: &str = "sync_original";

const FORMAT_SYNC_EXTENSION: &str = "sync_extension";

/// 清单最多带多少条，再旧的不再比较。
const MAX_STAMPS: i64 = 5000;

/// 把收到的图片文件转成 `(PNG, 缩略图 PNG)`，解不开为 `None`。窗口层的图片库在壳里，这里不依赖它。
pub type ImageDecoder = fn(&[u8]) -> Option<(Vec<u8>, Vec<u8>)>;

fn id_of(kind: ClipKind, text: &str, png: Option<&[u8]>) -> Option<String> {
    match kind {
        ClipKind::Files => None,
        ClipKind::Image => png.map(|png| content_id(RecordKind::Image, png)),
        _ => Some(content_id(RecordKind::Text, text.as_bytes())),
    }
}

pub(super) fn capture_id(capture: &Capture) -> Option<String> {
    if capture
        .formats
        .iter()
        .any(|f| f.name == crate::FORMAT_FILES)
    {
        return None;
    }
    let png = capture
        .formats
        .iter()
        .find(|format| format.name == FORMAT_PNG)
        .map(|format| format.data.as_slice());
    id_of(capture.kind, &capture.text, png)
}

/// 版本 2 的库升上来，已有的历史不能丢。
pub(super) fn migrate_from_v2(connection: &Connection) -> Result<(), ClipboardError> {
    connection.execute_batch(
        "ALTER TABLE items ADD COLUMN forgotten INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE items ADD COLUMN sync_id TEXT;
         CREATE INDEX items_sync ON items (sync_id);",
    )?;
    let rows: Vec<(String, String, String, Option<Vec<u8>>)> = connection
        .prepare(
            "SELECT id, kind, text,
                 (SELECT data FROM formats WHERE item_id = items.id AND name = ?1)
             FROM items WHERE deleted = 0",
        )?
        .query_map([FORMAT_PNG], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<Result<_, _>>()?;
    for (id, kind, text, png) in rows {
        let sync_id = id_of(ClipKind::parse(&kind), &text, png.as_deref());
        connection.execute(
            "UPDATE items SET sync_id = ?1 WHERE id = ?2",
            params![sync_id, id],
        )?;
    }
    connection.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION}"))?;
    Ok(())
}

/// 内容要改了：给旧内容留一个删除标记，别的设备才知道旧的那条不要了。
pub(super) fn leave_tombstone(
    connection: &Connection,
    id: &str,
    now: i64,
) -> Result<(), ClipboardError> {
    connection.execute(
        "INSERT INTO items
         (id, device_id, kind, text, source, fingerprint, created_at, updated_at, deleted, sync_id)
         SELECT id || '-old-' || ?2, device_id, kind, '', '', '', ?2, ?2, 1, sync_id
         FROM items WHERE id = ?1 AND sync_id IS NOT NULL",
        params![id, now],
    )?;
    Ok(())
}

impl ClipStore {
    /// 按同步 id 找没删的那一条。
    pub fn item_by_sync_id(&self, id: &str) -> Result<Option<ClipItem>, ClipboardError> {
        Ok(self
            .connection
            .query_row(
                &format!("{SELECT_ITEM} WHERE sync_id = ?1 AND deleted = 0 LIMIT 1"),
                [id],
                read_item,
            )
            .optional()?)
    }
}

/// 同步用的那份存储：和面板各开一个连接，SQLite 负责互斥。
pub struct StoreReplica {
    store: ClipStore,

    decode: ImageDecoder,
}

fn storage(error: impl std::fmt::Display) -> SyncError {
    SyncError::Storage(error.to_string())
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

struct DecodedImage {
    capture: Capture,

    computed: Option<String>,

    same: bool,
}

struct PreparedImage(Option<DecodedImage>);

fn decode_sync_image(decode: ImageDecoder, image: &[u8]) -> Option<DecodedImage> {
    decode(image).map(|(png, thumbnail)| {
        let same = png == image;
        let capture = Capture::image(png, thumbnail, String::new());
        let computed = capture_id(&capture);
        DecodedImage {
            capture,
            computed,
            same,
        }
    })
}

impl StoreReplica {
    pub fn open(path: &Path, limit: usize, decode: ImageDecoder) -> Result<Self, ClipboardError> {
        Ok(Self {
            store: ClipStore::open(path, limit)?,
            decode,
        })
    }

    fn apply_live(
        &mut self,
        record: Record,
        prepared: Option<PreparedRecord>,
    ) -> Result<(), ClipboardError> {
        let id = record.stamp.id.clone();
        let at = clamp_future_time(record.stamp.at, now_millis());
        let decode = self.decode;
        let decoded = if matches!(record.kind, RecordKind::Image) {
            match prepared.and_then(|value| value.downcast::<PreparedImage>().ok()) {
                Some(predecoded) => predecoded.0,
                None => decode_sync_image(decode, &record.image),
            }
        } else {
            None
        };
        let device_id = self.store.device_id.clone();
        let limit = self.store.limit;
        let byte_limit = self.store.byte_limit;
        let transaction = self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let moved = transaction.execute(
            "UPDATE items SET updated_at = ?1 WHERE sync_id = ?2 AND deleted = 0",
            params![at, id],
        )?;
        if moved > 0 {
            transaction.commit()?;
            return Ok(());
        }
        transaction.execute(
            "DELETE FROM items WHERE sync_id = ?1 AND deleted = 1",
            [&id],
        )?;
        match record.kind {
            RecordKind::Text => {
                let capture = Capture::text(record.text, String::new(), Vec::new());
                ClipStore::insert_capture(
                    &transaction,
                    &device_id,
                    limit,
                    byte_limit,
                    &capture,
                    at,
                )?;
            }
            RecordKind::Image => {
                let Some(DecodedImage {
                    capture,
                    computed,
                    same,
                }) = decoded
                else {
                    tracing::warn!(
                        %id,
                        bytes = record.image.len(),
                        extension = %record.extension,
                        "received sync image skipped: decode failed (unsupported format, corrupt payload, or pixel/size limit exceeded)"
                    );
                    transaction.commit()?;
                    return Ok(());
                };
                ClipStore::insert_capture(
                    &transaction,
                    &device_id,
                    limit,
                    byte_limit,
                    &capture,
                    at,
                )?;
                if !same {
                    Self::keep_original(
                        &transaction,
                        &computed,
                        &id,
                        &record.image,
                        &record.extension,
                    )?;
                }
            }
        }
        transaction.commit()?;
        Ok(())
    }

    fn keep_original(
        connection: &Connection,
        computed: &Option<String>,
        id: &str,
        image: &[u8],
        extension: &str,
    ) -> Result<(), ClipboardError> {
        connection.execute(
            "UPDATE items SET sync_id = ?1 WHERE sync_id = ?2 AND deleted = 0",
            params![id, computed],
        )?;
        for (name, data) in [
            (FORMAT_SYNC_ORIGINAL, image),
            (FORMAT_SYNC_EXTENSION, extension.as_bytes()),
        ] {
            connection.execute(
                "INSERT OR REPLACE INTO formats (item_id, name, data)
                 SELECT id, ?1, ?2 FROM items WHERE sync_id = ?3 AND deleted = 0",
                params![name, data, id],
            )?;
        }
        Ok(())
    }

    fn apply_deleted(&mut self, record: &Record) -> Result<(), ClipboardError> {
        let id = &record.stamp.id;
        let at = clamp_future_time(record.stamp.at, now_millis());
        let device_id = self.store.device_id.clone();
        let transaction = self
            .store
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "DELETE FROM formats WHERE item_id IN (SELECT id FROM items WHERE sync_id = ?1)",
            [id],
        )?;
        let changed = transaction.execute(
            "UPDATE items SET text = '', source = '', fingerprint = '', deleted = 1, forgotten = 0,
                 updated_at = ?1
             WHERE sync_id = ?2",
            params![at, id],
        )?;
        if changed == 0 {
            let kind = match record.kind {
                RecordKind::Text => ClipKind::Text,
                RecordKind::Image => ClipKind::Image,
            };
            transaction.execute(
                "INSERT INTO items
                 (id, device_id, kind, text, source, fingerprint, created_at, updated_at, deleted, sync_id)
                 VALUES (?1, ?2, ?3, '', '', '', ?4, ?4, 1, ?5)",
                params![
                    format!("{id}-gone"),
                    device_id,
                    kind.key(),
                    at,
                    id
                ],
            )?;
        }
        transaction.commit()?;
        Ok(())
    }

    fn read(&self, id: &str) -> Result<Option<Record>, ClipboardError> {
        let row: Option<(String, String, String, i64, bool)> = self
            .store
            .connection
            .query_row(
                "SELECT id, kind, text, updated_at, deleted FROM items
                 WHERE sync_id = ?1 AND NOT EXISTS (SELECT 1 FROM formats f WHERE f.item_id = items.id AND f.name = 'files') ORDER BY updated_at DESC LIMIT 1",
                [id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .optional()?;
        let Some((item, kind, text, at, deleted)) = row else {
            return Ok(None);
        };
        let kind = ClipKind::parse(&kind);
        let record_kind = if kind == ClipKind::Image {
            RecordKind::Image
        } else {
            RecordKind::Text
        };
        if deleted {
            let stamp = Stamp {
                id: id.to_owned(),
                at,
                deleted: true,
                forgotten: false,
            };
            return Ok(Some(Record::tombstone(stamp, record_kind)));
        }
        Ok(match record_kind {
            RecordKind::Text => Some(Record::text(text, at)),
            RecordKind::Image => {
                let original = self.store.format(&item, FORMAT_SYNC_ORIGINAL)?;
                let extension = self
                    .store
                    .format(&item, FORMAT_SYNC_EXTENSION)?
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .unwrap_or_else(|| "png".to_owned());
                original
                    .or(self.store.format(&item, FORMAT_PNG)?)
                    .map(|image| Record::image(image, extension, at))
            }
        })
    }
}

impl Replica for StoreReplica {
    fn stamps(&self) -> Result<Vec<Stamp>, SyncError> {
        let connection = &self.store.connection;
        let mut statement = connection
            .prepare(
                "SELECT sync_id, updated_at, deleted, forgotten FROM items
                 WHERE sync_id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM formats f WHERE f.item_id = items.id AND f.name = 'files') ORDER BY updated_at DESC LIMIT ?1",
            )
            .map_err(storage)?;
        let rows = statement
            .query_map([MAX_STAMPS], |row| {
                Ok(Stamp {
                    id: row.get(0)?,
                    at: row.get(1)?,
                    deleted: row.get(2)?,
                    forgotten: row.get(3)?,
                })
            })
            .map_err(storage)?;
        // 同样文字、不同格式的两条 id 相同，只报最新的
        let mut seen = HashSet::new();
        let mut stamps = Vec::new();
        for row in rows {
            let stamp = row.map_err(storage)?;
            if seen.insert(stamp.id.clone()) {
                stamps.push(stamp);
            }
        }
        Ok(stamps)
    }

    fn record(&self, id: &str) -> Result<Option<Record>, SyncError> {
        self.read(id).map_err(storage)
    }

    fn record_size(&self, id: &str) -> Result<Option<usize>, SyncError> {
        let row: Option<(String, bool, i64, Option<i64>)> = self
            .store
            .connection
            .query_row(
                "SELECT kind, deleted, LENGTH(CAST(text AS BLOB)),
                     CASE WHEN EXISTS (SELECT 1 FROM formats WHERE item_id = items.id AND name = 'sync_original')
                          THEN (SELECT LENGTH(data) FROM formats WHERE item_id = items.id AND name = 'sync_original')
                          ELSE (SELECT LENGTH(data) FROM formats WHERE item_id = items.id AND name = 'png') END
                 FROM items
                 WHERE sync_id = ?1 AND NOT EXISTS (SELECT 1 FROM formats f WHERE f.item_id = items.id AND f.name = 'files')
                 ORDER BY updated_at DESC LIMIT 1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(storage)?;
        let Some((kind, deleted, text, image)) = row else {
            return Ok(None);
        };
        if deleted {
            return Ok(Some(0));
        }
        if kind == ClipKind::Image.key() {
            return Ok(image.and_then(|bytes| usize::try_from(bytes).ok()));
        }
        Ok(Some(usize::try_from(text).unwrap_or_default()))
    }

    fn contains(&self, id: &str) -> Result<bool, SyncError> {
        Ok(self.record_size(id)?.is_some())
    }

    fn apply_preparer(&self) -> Option<ApplyPreparer> {
        let decode = self.decode;
        Some(Arc::new(move |record: &Record| {
            if record.stamp.deleted || !matches!(record.kind, RecordKind::Image) {
                return None;
            }
            Some(Box::new(PreparedImage(decode_sync_image(
                decode,
                &record.image,
            ))))
        }))
    }

    fn apply(&mut self, record: Record) -> Result<(), SyncError> {
        self.apply_prepared(record, None)
    }

    fn apply_prepared(
        &mut self,
        record: Record,
        prepared: Option<PreparedRecord>,
    ) -> Result<(), SyncError> {
        if record.stamp.deleted {
            self.apply_deleted(&record).map_err(storage)
        } else {
            self.apply_live(record, prepared).map_err(storage)
        }
    }
}

#[cfg(test)]
mod tests;
