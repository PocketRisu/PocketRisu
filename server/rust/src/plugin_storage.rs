//! Plugin storage (plugin-storage-store.cjs): db.pluginCustomStorage moved to
//! kv rows `plugin-storage/<base64url(key)>`, content-addressed snapshots.

use crate::db::{prefix_range, Db};
use base64::Engine;
use rusqlite::OptionalExtension;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

pub const PREFIX: &str = "plugin-storage/";
pub const MIGRATED_MARKER_KEY: &str = "plugin-storage/__migrated__";
pub const MIGRATION_VERSION: i64 = 1;
pub const SNAPSHOT_PREFIX: &str = "plugin-storage-snapshot/";
pub const BLOB_PREFIX: &str = "plugin-storage-blob/";
pub const SNAPSHOT_MAP_VERSION: i64 = 2;

pub fn snapshot_prefix_for(snapshot_id: &str) -> String {
    format!("{SNAPSHOT_PREFIX}{snapshot_id}/")
}

pub fn snapshot_map_key_for(snapshot_id: &str) -> String {
    format!("{SNAPSHOT_PREFIX}{snapshot_id}")
}

pub fn blob_key_for(sha: &str) -> String {
    format!("{BLOB_PREFIX}{sha}")
}

pub fn encode_key(plugin_key: &str) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(plugin_key.as_bytes());
    encoded.replace('+', "-").replace('/', "_").trim_end_matches('=').to_string()
}

pub fn decode_key(kv_key: &str) -> String {
    let encoded = kv_key.strip_prefix(PREFIX).unwrap_or(kv_key);
    let base64 = encoded.replace('-', "+").replace('_', "/");
    let mut padded = base64;
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    let bytes = base64::engine::general_purpose::STANDARD.decode(&padded).unwrap_or_default();
    String::from_utf8_lossy(&bytes).into_owned()
}

pub fn kv_key_for(plugin_key: &str) -> String {
    format!("{}{}", PREFIX, encode_key(plugin_key))
}

fn serialize_value(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_else(|_| b"null".to_vec())
}

fn validate_snapshot_id(snapshot_id: &str) -> rusqlite::Result<()> {
    if snapshot_id.is_empty() || snapshot_id.contains('/') || snapshot_id.contains('\0') {
        return Err(rusqlite::Error::InvalidParameterName(format!(
            "Invalid plugin-storage snapshot id: {snapshot_id}"
        )));
    }
    Ok(())
}

pub enum PluginKvOp {
    Set(String, Value),
    Remove(String),
}

pub struct PluginStorage;

impl PluginStorage {
    pub fn list(db: &Db) -> Vec<(String, u64)> {
        let mut out = Vec::new();
        for (key, size) in db.kv_list_with_sizes(PREFIX).unwrap_or_default() {
            if key == MIGRATED_MARKER_KEY {
                continue;
            }
            out.push((decode_key(&key), size));
        }
        out
    }

    pub fn get(db: &Db, plugin_key: &str) -> Option<Value> {
        let raw = db.kv_get(&kv_key_for(plugin_key))?;
        serde_json::from_slice(&raw).ok()
    }

    pub fn set(db: &Db, plugin_key: &str, value: &Value) -> rusqlite::Result<()> {
        db.kv_set(&kv_key_for(plugin_key), &serialize_value(value))
    }

    pub fn remove(db: &Db, plugin_key: &str) -> rusqlite::Result<usize> {
        db.kv_del(&kv_key_for(plugin_key))
    }

    pub fn remove_all(db: &Db) -> rusqlite::Result<()> {
        db.clear_entities(&[PREFIX])
    }

    pub fn apply_ops(db: &Db, ops: &[PluginKvOp]) -> rusqlite::Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        let now = crate::state::now_ms() as i64;
        db.with(|c| {
            let tx = c.transaction()?;
            {
                let mut del_stmt = tx.prepare_cached("DELETE FROM kv WHERE key = ?1")?;
                let mut set_stmt = tx.prepare_cached(
                    "INSERT OR REPLACE INTO kv(key, value, updated_at) VALUES(?1, ?2, ?3)",
                )?;
                for op in ops {
                    match op {
                        PluginKvOp::Remove(key) => {
                            del_stmt.execute(rusqlite::params![kv_key_for(key)])?;
                        }
                        PluginKvOp::Set(key, value) => {
                            set_stmt.execute(rusqlite::params![kv_key_for(key), serialize_value(value), now])?;
                        }
                    }
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn is_migrated(db: &Db) -> bool {
        db.kv_get(MIGRATED_MARKER_KEY).is_some()
    }

    pub fn read_all(db: &Db) -> Value {
        let mut out = serde_json::Map::new();
        for (key, _) in db.kv_list_with_sizes(PREFIX).unwrap_or_default() {
            if key == MIGRATED_MARKER_KEY {
                continue;
            }
            if let Some(raw) = db.kv_get(&key) {
                if let Ok(value) = serde_json::from_slice::<Value>(&raw) {
                    out.insert(decode_key(&key), value);
                }
            }
        }
        Value::Object(out)
    }

    pub fn entries_raw(db: &Db) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (key, _) in db.kv_list_with_sizes(PREFIX).unwrap_or_default() {
            if key == MIGRATED_MARKER_KEY {
                continue;
            }
            if let Some(raw) = db.kv_get(&key) {
                out.push((decode_key(&key), String::from_utf8_lossy(&raw).into_owned()));
            }
        }
        out
    }

    pub fn snapshot_to_tx(tx: &rusqlite::Transaction<'_>, snapshot_id: &str, now: i64) -> rusqlite::Result<()> {
        validate_snapshot_id(snapshot_id)?;
        // Drop legacy-layout copies of the same id, scan live plugin rows, write blobs + map in one tx.
        let legacy_prefix = snapshot_prefix_for(snapshot_id);
        let (legacy_start, legacy_end) = prefix_range(&legacy_prefix);
        let (live_start, live_end) = prefix_range(PREFIX);
        tx.execute(
            "DELETE FROM kv WHERE key >= ?1 AND key < ?2",
            rusqlite::params![legacy_start, legacy_end],
        )?;
        let rows: Vec<(String, Vec<u8>)> = {
            let mut stmt = tx.prepare("SELECT key, value FROM kv WHERE key >= ?1 AND key < ?2 ORDER BY key")?;
            let iter = stmt.query_map(rusqlite::params![live_start, live_end], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?;
            iter.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut entries: Vec<(String, String)> = Vec::new();
        let mut marker: Option<String> = None;
        {
            let mut blob_stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO kv(key, value, updated_at) VALUES(?,?,?)",
            )?;
            for (key, raw) in rows {
                if key == MIGRATED_MARKER_KEY {
                    marker = Some(String::from_utf8_lossy(&raw).into_owned());
                    continue;
                }
                let sha = crate::risu_save::sha256_hex(&raw);
                blob_stmt.execute(rusqlite::params![blob_key_for(&sha), raw, now])?;
                entries.push((key.strip_prefix(PREFIX).unwrap_or(&key).to_string(), sha));
            }
        }
        let map = serde_json::json!({
            "v": SNAPSHOT_MAP_VERSION,
            "marker": marker,
            "entries": entries,
        });
        let map_bytes = serde_json::to_vec(&map).unwrap();
        tx.prepare_cached("INSERT OR REPLACE INTO kv(key, value, updated_at) VALUES(?,?,?)")?
            .execute(rusqlite::params![snapshot_map_key_for(snapshot_id), map_bytes, now])?;
        Ok(())
    }

    pub fn snapshot_to(db: &Db, snapshot_id: &str) -> rusqlite::Result<()> {
        validate_snapshot_id(snapshot_id)?;
        let now = crate::state::now_ms() as i64;
        db.with(|c| {
            let tx = c.transaction()?;
            Self::snapshot_to_tx(&tx, snapshot_id, now)?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn restore_from_tx(tx: &rusqlite::Transaction<'_>, snapshot_id: &str, now: i64) -> rusqlite::Result<()> {
        validate_snapshot_id(snapshot_id)?;
        let map_key = snapshot_map_key_for(snapshot_id);
        let raw_map: Option<Vec<u8>> = tx
            .query_row("SELECT value FROM kv WHERE key = ?1", rusqlite::params![map_key], |r| r.get(0))
            .optional()?;
        let map = match raw_map {
            Some(raw) => {
                let parsed = serde_json::from_slice::<Value>(&raw).map_err(|e| {
                    rusqlite::Error::ToSqlConversionFailure(
                        format!("plugin-storage snapshot {snapshot_id}: corrupt map ({e})").into(),
                    )
                })?;
                Some(parsed)
            }
            None => None,
        };
        let (live_start, live_end) = prefix_range(PREFIX);
        tx.execute(
            "DELETE FROM kv WHERE key >= ?1 AND key < ?2",
            rusqlite::params![live_start, live_end],
        )?;
        let Some(map) = map else {
            // Legacy layout: copied rows under the snapshot prefix.
            let from = snapshot_prefix_for(snapshot_id);
            let (from_start, from_end) = prefix_range(&from);
            tx.execute(
                "INSERT OR REPLACE INTO kv(key, value, updated_at)
                 SELECT ?1 || substr(key, ?2), value, updated_at FROM kv WHERE key >= ?3 AND key < ?4",
                rusqlite::params![PREFIX, from.len() as i64 + 1, from_start, from_end],
            )?;
            return Ok(());
        };
        let entries = map.get("entries").and_then(|e| e.as_array()).ok_or_else(|| {
            rusqlite::Error::ToSqlConversionFailure(
                format!("plugin-storage snapshot {snapshot_id}: missing entries array").into(),
            )
        })?;
        {
            let mut copy_stmt = tx.prepare_cached(
                "INSERT OR REPLACE INTO kv(key, value, updated_at) SELECT ?1, value, ?2 FROM kv WHERE key = ?3",
            )?;
            for entry in entries {
                let Some(enc) = entry.get(0).and_then(|v| v.as_str()) else {
                    return Err(rusqlite::Error::ToSqlConversionFailure(
                        format!("plugin-storage snapshot {snapshot_id}: invalid entry").into(),
                    ));
                };
                let Some(sha) = entry.get(1).and_then(|v| v.as_str()) else {
                    return Err(rusqlite::Error::ToSqlConversionFailure(
                        format!("plugin-storage snapshot {snapshot_id}: invalid entry").into(),
                    ));
                };
                let copied = copy_stmt.execute(rusqlite::params![format!("{PREFIX}{enc}"), now, blob_key_for(sha)])?;
                if copied != 1 {
                    return Err(rusqlite::Error::ToSqlConversionFailure(
                        format!("plugin-storage snapshot {snapshot_id}: blob {sha} missing for key {enc}").into(),
                    ));
                }
            }
        }
        if let Some(marker) = map.get("marker").and_then(|m| m.as_str()) {
            tx.prepare_cached("INSERT OR REPLACE INTO kv(key, value, updated_at) VALUES(?,?,?)")?
                .execute(rusqlite::params![MIGRATED_MARKER_KEY, marker.as_bytes(), now])?;
        }
        Ok(())
    }

    pub fn restore_from(db: &Db, snapshot_id: &str) -> rusqlite::Result<()> {
        validate_snapshot_id(snapshot_id)?;
        let now = crate::state::now_ms() as i64;
        db.with(|c| {
            let tx = c.transaction()?;
            Self::restore_from_tx(&tx, snapshot_id, now)?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn drop_snapshot_tx(tx: &rusqlite::Transaction<'_>, snapshot_id: &str) -> rusqlite::Result<usize> {
        validate_snapshot_id(snapshot_id)?;
        let legacy_prefix = snapshot_prefix_for(snapshot_id);
        let (legacy_start, legacy_end) = prefix_range(&legacy_prefix);
        tx.execute("DELETE FROM kv WHERE key = ?1", rusqlite::params![snapshot_map_key_for(snapshot_id)])?;
        tx.execute("DELETE FROM kv WHERE key >= ?1 AND key < ?2", rusqlite::params![legacy_start, legacy_end])?;
        Self::gc_blobs_in_tx(tx)
    }

    pub fn drop_snapshot(db: &Db, snapshot_id: &str) -> rusqlite::Result<usize> {
        validate_snapshot_id(snapshot_id)?;
        db.with(|c| {
            let tx = c.transaction()?;
            let removed = Self::drop_snapshot_tx(&tx, snapshot_id)?;
            tx.commit()?;
            Ok(removed)
        })
    }

    pub fn gc_blobs(db: &Db) -> rusqlite::Result<usize> {
        db.with(|c| {
            let tx = c.transaction()?;
            let removed = Self::gc_blobs_in_tx(&tx)?;
            tx.commit()?;
            Ok(removed)
        })
    }

    fn gc_blobs_in_tx(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<usize> {
        let (snap_start, snap_end) = prefix_range(SNAPSHOT_PREFIX);
        let maps: Vec<(String, Value)> = {
            let mut stmt = tx.prepare("SELECT key, value FROM kv WHERE key >= ?1 AND key < ?2")?;
            let rows = stmt.query_map(rusqlite::params![snap_start, snap_end], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (key, raw) = row?;
                let id = key.strip_prefix(SNAPSHOT_PREFIX).unwrap_or(&key);
                if id.contains('/') {
                    continue;
                }
                let map: Value = serde_json::from_slice(&raw).map_err(|e| {
                    rusqlite::Error::ToSqlConversionFailure(
                        format!("plugin-storage snapshot {id}: corrupt map JSON ({e})").into(),
                    )
                })?;
                out.push((id.to_string(), map));
            }
            out
        };
        let mut referenced: HashSet<String> = HashSet::new();
        let mut drop_ids = Vec::new();
        {
            let mut has_blob_stmt = tx.prepare_cached("SELECT 1 FROM kv WHERE key = ?1 LIMIT 1")?;
            for (id, map) in &maps {
                let backup_key = format!("database/dbbackup-{id}.bin");
                let exists = has_blob_stmt.query_row(rusqlite::params![backup_key], |_| Ok(())).is_ok();
                if !exists {
                    drop_ids.push(id.clone());
                    continue;
                }
                let Some(entries) = map.get("entries").and_then(|e| e.as_array()) else {
                    return Err(rusqlite::Error::ToSqlConversionFailure(
                        format!("plugin-storage snapshot {id}: malformed map (missing entries)").into(),
                    ));
                };
                for entry in entries {
                    let Some(arr) = entry.as_array().filter(|a| a.len() == 2) else {
                        return Err(rusqlite::Error::ToSqlConversionFailure(
                            format!("plugin-storage snapshot {id}: malformed entry tuple").into(),
                        ));
                    };
                    if let Some(sha) = arr[1].as_str() {
                        referenced.insert(sha.to_string());
                    }
                }
            }
        }
        {
            let mut del_one = tx.prepare_cached("DELETE FROM kv WHERE key = ?1")?;
            let mut del_range = tx.prepare_cached("DELETE FROM kv WHERE key >= ?1 AND key < ?2")?;
            for id in &drop_ids {
                del_one.execute(rusqlite::params![snapshot_map_key_for(id)])?;
                let (legacy_start, legacy_end) = prefix_range(&snapshot_prefix_for(id));
                del_range.execute(rusqlite::params![legacy_start, legacy_end])?;
            }
        }
        let (blob_start, blob_end) = prefix_range(BLOB_PREFIX);
        let blob_keys: Vec<String> = {
            let mut stmt = tx.prepare("SELECT key FROM kv WHERE key >= ?1 AND key < ?2")?;
            let rows = stmt.query_map(rusqlite::params![blob_start, blob_end], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut removed = 0;
        {
            let mut del_blob = tx.prepare_cached("DELETE FROM kv WHERE key = ?1")?;
            for key in blob_keys {
                let sha = key.strip_prefix(BLOB_PREFIX).unwrap_or(&key);
                if referenced.contains(sha) {
                    continue;
                }
                removed += del_blob.execute(rusqlite::params![key])?;
            }
        }
        Ok(removed)
    }

    pub fn all_snapshot_sizes(db: &Db) -> HashMap<String, (u64, u64)> {
        db.with(|c| {
            let (snap_start, snap_end) = prefix_range(SNAPSHOT_PREFIX);
            let mut snapshots: Vec<(String, u64, HashSet<String>, Vec<String>)> = Vec::new();
            let mut legacy_totals: HashMap<String, u64> = HashMap::new();
            let mut referrers: HashMap<String, usize> = HashMap::new();
            {
                let mut stmt = c.prepare("SELECT key, LENGTH(value), value FROM kv WHERE key >= ?1 AND key < ?2")?;
                let rows = stmt.query_map(rusqlite::params![snap_start, snap_end], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, Vec<u8>>(2)?))
                })?;
                for row in rows {
                    let (key, size, raw) = row?;
                    let size = size.max(0) as u64;
                    let rest = key.strip_prefix(SNAPSHOT_PREFIX).unwrap_or(&key);
                    if let Some((id, _)) = rest.split_once('/') {
                        let entry = legacy_totals.entry(id.to_string()).or_insert(0);
                        *entry = entry.saturating_add(size);
                        continue;
                    }
                    let Ok(map) = serde_json::from_slice::<Value>(&raw) else {
                        continue;
                    };
                    let mut ordered = Vec::new();
                    let mut uniq: HashSet<String> = HashSet::new();
                    for entry in map.get("entries").and_then(|e| e.as_array()).unwrap_or(&Vec::new()) {
                        if let Some(sha) = entry.get(1).and_then(|v| v.as_str()) {
                            ordered.push(sha.to_string());
                            if uniq.insert(sha.to_string()) {
                                *referrers.entry(sha.to_string()).or_insert(0) += 1;
                            }
                        }
                    }
                    snapshots.push((rest.to_string(), size, uniq, ordered));
                }
            }
            let (blob_start, blob_end) = prefix_range(BLOB_PREFIX);
            let mut blob_sizes: HashMap<String, u64> = HashMap::new();
            {
                let mut stmt = c.prepare("SELECT key, LENGTH(value) FROM kv WHERE key >= ?1 AND key < ?2")?;
                let rows = stmt.query_map(rusqlite::params![blob_start, blob_end], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })?;
                for row in rows {
                    let (key, size) = row?;
                    let sha = key.strip_prefix(BLOB_PREFIX).unwrap_or(&key).to_string();
                    blob_sizes.insert(sha, size.max(0) as u64);
                }
            }
            let mut out: HashMap<String, (u64, u64)> = HashMap::new();
            for (id, map_size, uniq, ordered) in snapshots {
                let mut bytes = map_size;
                let mut logical = map_size;
                for sha in &ordered {
                    logical = logical.saturating_add(blob_sizes.get(sha).copied().unwrap_or(0));
                }
                for sha in &uniq {
                    if referrers.get(sha) == Some(&1) {
                        bytes = bytes.saturating_add(blob_sizes.get(sha).copied().unwrap_or(0));
                    }
                }
                out.insert(id, (bytes, logical));
            }
            for (id, total) in legacy_totals {
                out.entry(id).or_insert((total, total));
            }
            Ok(out)
        })
        .unwrap_or_default()
    }

    pub fn snapshot_bytes(db: &Db, snapshot_id: &str) -> u64 {
        let (bytes, _) = Self::snapshot_size(db, snapshot_id);
        bytes
    }

    pub fn snapshot_logical_bytes(db: &Db, snapshot_id: &str) -> u64 {
        let (_, logical) = Self::snapshot_size(db, snapshot_id);
        logical
    }

    fn snapshot_size(db: &Db, snapshot_id: &str) -> (u64, u64) {
        Self::all_snapshot_sizes(db).get(snapshot_id).copied().unwrap_or((0, 0))
    }

    pub fn migrate_from_db(
        db: &Db,
        db_object: &Value,
        kv_wins_on_remigration: bool,
    ) -> rusqlite::Result<MigrateReport> {
        let Some(storage) = db_object.get("pluginCustomStorage").and_then(|s| s.as_object()) else {
            return Ok(MigrateReport { migrated: false, keys: 0, bytes: 0, skipped: 0 });
        };
        if storage.is_empty() {
            return Ok(MigrateReport { migrated: false, keys: 0, bytes: 0, skipped: 0 });
        }
        let remigration = Self::is_migrated(db);
        // server.cjs createSnapshot: the split is destructive, so the database
        // as it stands goes into a forced snapshot first.
        if !remigration {
            db.create_backup_and_rotate(true)?;
        }
        let now = crate::state::now_ms() as i64;
        let (live_start, live_end) = prefix_range(PREFIX);
        db.with(|c| {
            let tx = c.transaction()?;
            let existing: HashSet<String> = if remigration && kv_wins_on_remigration {
                let mut stmt = tx.prepare("SELECT key FROM kv WHERE key >= ?1 AND key < ?2")?;
                let rows = stmt.query_map(rusqlite::params![&live_start, &live_end], |r| r.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<HashSet<String>>>()?
            } else {
                HashSet::new()
            };
            let mut keys: Vec<String> = Vec::new();
            let mut expected: Vec<(String, u64)> = Vec::new();
            let mut bytes = 0usize;
            let mut skipped = 0usize;
            {
                let mut insert_stmt = tx.prepare_cached(
                    "INSERT OR REPLACE INTO kv(key, value, updated_at) VALUES(?,?,?)",
                )?;
                for (key, value) in storage {
                    let kv_key = kv_key_for(key);
                    if existing.contains(&kv_key) {
                        skipped += 1;
                        continue;
                    }
                    let buf = serialize_value(value);
                    insert_stmt.execute(rusqlite::params![&kv_key, &buf, now])?;
                    keys.push(key.clone());
                    expected.push((kv_key, buf.len() as u64));
                    bytes += buf.len();
                }
            }
            let actual: HashMap<String, u64> = {
                let mut stmt = tx.prepare("SELECT key, LENGTH(value) FROM kv WHERE key >= ?1 AND key < ?2")?;
                let rows = stmt.query_map(rusqlite::params![&live_start, &live_end], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.max(0) as u64))
                })?;
                rows.collect::<rusqlite::Result<HashMap<String, u64>>>()?
            };
            for (kv_key, size) in &expected {
                let got = actual.get(kv_key).ok_or_else(|| {
                    rusqlite::Error::ToSqlConversionFailure(format!("plugin-storage migration: key missing after write ({kv_key})").into())
                })?;
                if got != size {
                    return Err(rusqlite::Error::ToSqlConversionFailure(
                        format!("plugin-storage migration: size mismatch for {kv_key} ({got} != {size})").into(),
                    ));
                }
            }
            let marker = serde_json::json!({
                "version": MIGRATION_VERSION,
                "at": now,
                "keys": keys.len(),
            });
            tx.prepare_cached("INSERT OR REPLACE INTO kv(key, value, updated_at) VALUES(?,?,?)")?
                .execute(rusqlite::params![MIGRATED_MARKER_KEY, &serde_json::to_vec(&marker).unwrap(), now])?;
            tx.commit()?;
            Ok(MigrateReport { migrated: true, keys: keys.len(), bytes, skipped })
        })
    }
}

pub struct MigrateReport {
    pub migrated: bool,
    pub keys: usize,
    pub bytes: usize,
    pub skipped: usize,
}

pub fn has_snapshot_blob(db: &Db, id: &str) -> bool {
    db.kv_size(&format!("database/dbbackup-{id}.bin")).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_roundtrip() {
        assert_eq!(encode_key("plugin:key/1"), "cGx1Z2luOmtleS8x");
        assert_eq!(decode_key(&kv_key_for("plugin:key/1")), "plugin:key/1");
        let dir = std::env::temp_dir().join(format!("prust-plugin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::open_db(&dir).unwrap();
        let db_obj = serde_json::json!({ "pluginCustomStorage": { "a": "x", "b": 1 } });
        let report = PluginStorage::migrate_from_db(&db, &db_obj, false).unwrap();
        assert!(report.migrated);
        assert_eq!(report.keys, 2);
        assert_eq!(PluginStorage::get(&db, "a").unwrap(), "x");
        let all = PluginStorage::read_all(&db);
        assert_eq!(all["b"], 1);
        // Snapshot and restore.
        PluginStorage::snapshot_to(&db, "123").unwrap();
        PluginStorage::set(&db, "a", &serde_json::json!("mutated")).unwrap();
        PluginStorage::restore_from(&db, "123").unwrap();
        assert_eq!(PluginStorage::get(&db, "a").unwrap(), "x");
        assert!(PluginStorage::snapshot_bytes(&db, "123") > 0);
        // Orphan snapshot map without a corresponding database/dbbackup-<id>.bin row gets reaped.
        let orphan_blob_sha = crate::risu_save::sha256_hex(b"\"orphan\"");
        db.kv_set(&blob_key_for(&orphan_blob_sha), b"\"orphan\"").unwrap();
        db.kv_set(&snapshot_map_key_for("missing-blob"), br#"{"v":2,"entries":[["x","dead"]]}"#).unwrap();
        let dropped1 = PluginStorage::drop_snapshot(&db, "123").unwrap();
        let dropped2 = PluginStorage::drop_snapshot(&db, "123").unwrap();
        assert!(dropped1 >= dropped2);
        assert!(db.kv_get(&snapshot_map_key_for("missing-blob")).is_none());

        // Corrupt snapshot map fails closed in gc_blobs and restore_from without wiping blobs/rows.
        PluginStorage::set(&db, "p-prefixed", &serde_json::json!("keep")).unwrap();
        db.kv_set("database/dbbackup-corrupt1.bin", b"stub").unwrap();
        db.kv_set(&snapshot_map_key_for("corrupt1"), b"{not-json").unwrap();
        assert!(PluginStorage::gc_blobs(&db).is_err());
        assert!(PluginStorage::restore_from(&db, "corrupt1").is_err());
        assert_eq!(PluginStorage::get(&db, "p-prefixed").unwrap(), "keep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_gc_blobs_and_all_snapshot_sizes() {
        let dir = std::env::temp_dir().join(format!("prust-plugin-wave2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::open_db(&dir).unwrap();
        let shared = serde_json::json!("shared-value-payload");
        let uniq1 = serde_json::json!("unique-snap-100");
        let uniq2 = serde_json::json!("unique-snap-200");
        PluginStorage::set(&db, "shared", &shared).unwrap();
        PluginStorage::set(&db, "uniq", &uniq1).unwrap();
        db.kv_set("database/dbbackup-100.bin", b"db100").unwrap();
        PluginStorage::snapshot_to(&db, "100").unwrap();

        PluginStorage::set(&db, "uniq", &uniq2).unwrap();
        db.kv_set("database/dbbackup-200.bin", b"db200").unwrap();
        PluginStorage::snapshot_to(&db, "200").unwrap();

        let sizes = PluginStorage::all_snapshot_sizes(&db);
        assert_eq!(sizes.get("100").copied().unwrap(), (PluginStorage::snapshot_bytes(&db, "100"), PluginStorage::snapshot_logical_bytes(&db, "100")));
        assert_eq!(sizes.get("200").copied().unwrap(), (PluginStorage::snapshot_bytes(&db, "200"), PluginStorage::snapshot_logical_bytes(&db, "200")));
        assert!(sizes["100"].1 > sizes["100"].0, "shared blob makes logical > marginal: {:?}", sizes["100"]);

        // Failing halfway in gc_blobs leaves orphan snapshot & orphan blob untouched (single tx rollback).
        let orphan_sha = crate::risu_save::sha256_hex(b"\"keep-on-err\"");
        db.kv_set(&blob_key_for(&orphan_sha), b"\"keep-on-err\"").unwrap();
        db.kv_set("database/dbbackup-corrupt.bin", b"stub").unwrap();
        db.kv_set(&snapshot_map_key_for("corrupt"), b"not-json").unwrap();
        assert!(PluginStorage::gc_blobs(&db).is_err());
        assert!(db.kv_get(&blob_key_for(&orphan_sha)).is_some());

        // Reject invalid snapshot_id values across snapshot_to, restore_from, and drop_snapshot.
        for bad_id in ["", "a/b", "a\0b"] {
            assert!(PluginStorage::snapshot_to(&db, bad_id).is_err());
            assert!(PluginStorage::restore_from(&db, bad_id).is_err());
            assert!(PluginStorage::drop_snapshot(&db, bad_id).is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}