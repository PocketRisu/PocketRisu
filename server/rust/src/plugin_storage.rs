//! Plugin storage (plugin-storage-store.cjs): db.pluginCustomStorage moved to
//! kv rows `plugin-storage/<base64url(key)>`, content-addressed snapshots.

use crate::db::{Db, SharedDb};
use base64::Engine;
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

pub struct PluginStorage;

impl PluginStorage {
    pub fn list(db: &Db) -> Vec<(String, usize)> {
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

    pub fn snapshot_to(db: &Db, snapshot_id: &str) -> rusqlite::Result<()> {
        // Drop legacy-layout copies of the same id.
        db.clear_entities(&[&snapshot_prefix_for(snapshot_id)])?;
        let mut entries: Vec<(String, String)> = Vec::new();
        let mut marker: Option<String> = None;
        let now = crate::state::now_ms();
        for (key, _) in db.kv_list_with_sizes(PREFIX).unwrap_or_default() {
            let Some(raw) = db.kv_get(&key) else { continue };
            if key == MIGRATED_MARKER_KEY {
                marker = Some(String::from_utf8_lossy(&raw).into_owned());
                continue;
            }
            let sha = crate::risu_save::sha256_hex(&raw);
            let _ = db.with(|c| {
                c.execute(
                    "INSERT OR IGNORE INTO kv(key, value, updated_at) VALUES(?,?,?)",
                    rusqlite::params![blob_key_for(&sha), raw, now as i64],
                )
            })?;
            entries.push((key.trim_start_matches(PREFIX).to_string(), sha));
        }
        let map = serde_json::json!({
            "v": SNAPSHOT_MAP_VERSION,
            "marker": marker,
            "entries": entries,
        });
        db.kv_set(&snapshot_map_key_for(snapshot_id), &serde_json::to_vec(&map).unwrap())
    }

    pub fn restore_from(db: &Db, snapshot_id: &str) -> rusqlite::Result<()> {
        let map_raw = db.kv_get(&snapshot_map_key_for(snapshot_id));
        let map = match map_raw {
            Some(raw) => {
                let parsed: Value = serde_json::from_slice(&raw)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
                let entries = parsed.get("entries").and_then(|e| e.as_array()).ok_or_else(|| {
                    rusqlite::Error::ToSqlConversionFailure(
                        format!("plugin-storage snapshot map {snapshot_id} is malformed").into(),
                    )
                })?;
                for entry in entries {
                    if entry.get(0).and_then(|v| v.as_str()).is_none()
                        || entry.get(1).and_then(|v| v.as_str()).is_none()
                    {
                        return Err(rusqlite::Error::ToSqlConversionFailure(
                            format!("plugin-storage snapshot map {snapshot_id} has invalid entry").into(),
                        ));
                    }
                }
                Some(parsed)
            }
            None => None,
        };
        let now = crate::state::now_ms() as i64;
        db.with(|c| {
            let sp = c.savepoint()?;
            let (lo, hi) = crate::db::prefix_range(PREFIX);
            sp.execute("DELETE FROM kv WHERE key >= ?1 AND key < ?2", rusqlite::params![lo, hi])?;
            match &map {
                None => {
                    // Legacy layout: copied rows under the snapshot prefix.
                    let from = snapshot_prefix_for(snapshot_id);
                    let escaped = from.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
                    sp.execute(
                        "INSERT OR REPLACE INTO kv(key, value, updated_at)
                         SELECT ?1 || substr(key, ?2), value, updated_at FROM kv WHERE key LIKE ?3 ESCAPE '\\'",
                        rusqlite::params![PREFIX, from.len() as i64 + 1, format!("{escaped}%")],
                    )?;
                }
                Some(parsed) => {
                    let entries = parsed.get("entries").and_then(|e| e.as_array()).unwrap();
                    for entry in entries {
                        let enc = entry[0].as_str().unwrap();
                        let sha = entry[1].as_str().unwrap();
                        let copied = sp.execute(
                            "INSERT OR REPLACE INTO kv(key, value, updated_at) SELECT ?1, value, ?2 FROM kv WHERE key = ?3",
                            rusqlite::params![format!("{PREFIX}{enc}"), now, blob_key_for(sha)],
                        )?;
                        if copied != 1 {
                            return Err(rusqlite::Error::ToSqlConversionFailure(
                                format!("plugin-storage snapshot {snapshot_id}: blob {sha} missing for key {enc}").into(),
                            ));
                        }
                    }
                    if let Some(marker) = parsed.get("marker").and_then(|m| m.as_str()) {
                        sp.execute(
                            "INSERT OR REPLACE INTO kv(key, value, updated_at) VALUES(?1, ?2, ?3)",
                            rusqlite::params![MIGRATED_MARKER_KEY, marker.as_bytes(), now],
                        )?;
                    }
                }
            }
            sp.commit()
        })
    }

    fn list_snapshot_maps(db: &Db) -> Vec<(String, usize, Value)> {
        let mut out = Vec::new();
        for (key, size) in db.kv_list_with_sizes(SNAPSHOT_PREFIX).unwrap_or_default() {
            let id = key.trim_start_matches(SNAPSHOT_PREFIX).to_string();
            if id.contains('/') {
                continue;
            }
            let raw = db.kv_get(&key);
            let map = raw.and_then(|raw| serde_json::from_slice::<Value>(&raw).ok()).unwrap_or(Value::Null);
            out.push((id, size, map));
        }
        out
    }

    pub fn drop_snapshot(db: &Db, snapshot_id: &str) -> rusqlite::Result<usize> {
        db.kv_del(&snapshot_map_key_for(snapshot_id))?;
        db.clear_entities(&[&snapshot_prefix_for(snapshot_id)])?;
        Self::gc_blobs(db)
    }

    pub fn gc_blobs(db: &Db) -> rusqlite::Result<usize> {
        let mut referenced: HashSet<String> = HashSet::new();
        let maps = Self::list_snapshot_maps(db);
        let mut drop_maps = Vec::new();
        for (id, _, map) in &maps {
            let entries = map.get("entries").and_then(|e| e.as_array()).cloned().unwrap_or_default();
            let has_entries = entries.iter().any(|e| e.as_array().map(|a| a.len() == 2).unwrap_or(false));
            if !has_entries && !map.is_null() && !entries.is_empty() {
                drop_maps.push(id.clone());
                continue;
            }
            if map.is_null() {
                continue;
            }
            for entry in &entries {
                if let Some(sha) = entry.get(1).and_then(|v| v.as_str()) {
                    referenced.insert(sha.to_string());
                }
            }
        }
        for id in &drop_maps {
            let _ = db.kv_del(&snapshot_map_key_for(id));
            let _ = db.clear_entities(&[&snapshot_prefix_for(id)]);
        }
        let mut removed = 0;
        for (key, _) in db.kv_list_with_sizes(BLOB_PREFIX).unwrap_or_default() {
            let sha = key.trim_start_matches(BLOB_PREFIX);
            if referenced.contains(sha) {
                continue;
            }
            db.kv_del(&key)?;
            removed += 1;
        }
        Ok(removed)
    }

    pub fn snapshot_bytes(db: &Db, snapshot_id: &str) -> usize {
        let (bytes, _) = Self::snapshot_size(db, snapshot_id);
        bytes
    }

    pub fn snapshot_logical_bytes(db: &Db, snapshot_id: &str) -> usize {
        let (_, logical) = Self::snapshot_size(db, snapshot_id);
        logical
    }

    fn snapshot_size(db: &Db, snapshot_id: &str) -> (usize, usize) {
        let maps = Self::list_snapshot_maps(db);
        let mut sizes: HashMap<String, usize> = HashMap::new();
        for (key, size) in db.kv_list_with_sizes(BLOB_PREFIX).unwrap_or_default() {
            sizes.insert(key.trim_start_matches(BLOB_PREFIX).to_string(), size);
        }
        let shas_of: HashMap<String, HashSet<String>> = maps
            .iter()
            .map(|(id, _, map)| {
                let shas: HashSet<String> = map
                    .get("entries")
                    .and_then(|e| e.as_array())
                    .map(|entries| {
                        entries
                            .iter()
                            .filter_map(|e| e.get(1).and_then(|v| v.as_str()).map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default();
                (id.clone(), shas)
            })
            .collect();
        let mut referrers: HashMap<String, usize> = HashMap::new();
        for shas in shas_of.values() {
            for sha in shas {
                *referrers.entry(sha.clone()).or_insert(0) += 1;
            }
        }
        for (id, size, map) in &maps {
            if id != snapshot_id {
                continue;
            }
            let mut bytes = *size;
            let mut logical = *size;
            for entry in map.get("entries").and_then(|e| e.as_array()).unwrap_or(&Vec::new()) {
                if let Some(sha) = entry.get(1).and_then(|v| v.as_str()) {
                    logical += sizes.get(sha).copied().unwrap_or(0);
                }
            }
            if let Some(shas) = shas_of.get(snapshot_id) {
                for sha in shas {
                    if referrers.get(sha) == Some(&1) {
                        bytes += sizes.get(sha).copied().unwrap_or(0);
                    }
                }
            }
            return (bytes, logical);
        }
        // Legacy layout: size by copied rows.
        let prefix = snapshot_prefix_for(snapshot_id);
        let total: usize = db
            .kv_list_with_sizes(&prefix)
            .unwrap_or_default()
            .iter()
            .map(|(_, size)| *size)
            .sum();
        (total, total)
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
        let mut keys: Vec<String> = Vec::new();
        let mut expected: Vec<(String, usize)> = Vec::new();
        let mut bytes = 0usize;
        let mut skipped = 0usize;
        for (key, value) in storage {
            let kv_key = kv_key_for(key);
            if remigration && kv_wins_on_remigration && db.kv_get(&kv_key).is_some() {
                skipped += 1;
                continue;
            }
            let buf = serialize_value(value);
            db.kv_set(&kv_key, &buf)?;
            keys.push(key.clone());
            expected.push((kv_key, buf.len()));
            bytes += buf.len();
        }
        let actual: HashMap<String, usize> = db.kv_list_with_sizes(PREFIX).unwrap_or_default().into_iter().collect();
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
            "at": crate::state::now_ms(),
            "keys": keys.len(),
        });
        db.kv_set(MIGRATED_MARKER_KEY, &serde_json::to_vec(&marker).unwrap())?;
        Ok(MigrateReport { migrated: true, keys: keys.len(), bytes, skipped })
    }
}

pub struct MigrateReport {
    pub migrated: bool,
    pub keys: usize,
    pub bytes: usize,
    pub skipped: usize,
}

pub fn has_snapshot_blob(db: &SharedDb, id: &str) -> bool {
    db.kv_list_with_sizes(&format!("database/dbbackup-{id}.bin"))
        .map(|rows| !rows.is_empty())
        .unwrap_or(false)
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
        let dropped1 = PluginStorage::drop_snapshot(&db, "123").unwrap();
        let dropped2 = PluginStorage::drop_snapshot(&db, "123").unwrap();
        assert!(dropped1 >= dropped2);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restore_from_preserves_live_data_on_missing_blob_or_corrupt_map() {
        let dir = std::env::temp_dir().join(format!("prust-plugin-tx-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::open_db(&dir).unwrap();
        PluginStorage::set(&db, "k1", &serde_json::json!("initial")).unwrap();
        PluginStorage::snapshot_to(&db, "s1").unwrap();
        PluginStorage::set(&db, "k1", &serde_json::json!("live")).unwrap();

        // Corrupt snapshot map must fail without wiping live data.
        db.kv_set(&snapshot_map_key_for("bad"), b"{not-json").unwrap();
        assert!(PluginStorage::restore_from(&db, "bad").is_err());
        assert_eq!(PluginStorage::get(&db, "k1"), Some(serde_json::json!("live")));

        // Missing blob must roll back and preserve live data.
        let blobs = db.kv_list(BLOB_PREFIX).unwrap();
        assert!(!blobs.is_empty());
        db.kv_del(&blobs[0]).unwrap();
        assert!(PluginStorage::restore_from(&db, "s1").is_err());
        assert_eq!(PluginStorage::get(&db, "k1"), Some(serde_json::json!("live")));

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}