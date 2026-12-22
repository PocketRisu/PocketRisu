//! SQLite KV store with chunked blobs, save-dir migration, snapshots and
//! maintenance (db.cjs, chunkStore.cjs).

use rusqlite::{params, Connection};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::SystemTime;

pub type SharedDb = std::sync::Arc<Db>;

pub struct Db {
    conn: Mutex<Connection>,
    pub save_dir: PathBuf,
    /// createBackupAndRotate cooldown (server.cjs lastBackupTime).
    last_backup_ms: Mutex<Option<u64>>,
    /// Highest snapshot stamp handed out by this process.
    last_snapshot_stamp: Mutex<u64>,
    /// Key of the snapshot the last rotate made.
    last_key: Mutex<Option<String>>,
    restoring_snapshot: Mutex<Option<String>>,
    pre_import_snapshot: Mutex<Option<String>>,
    backup_rotate_lock: Mutex<()>,
}

pub const DB_BLOB_KEY: &str = "database/database.bin";
/// chunkStore.cjs CHUNK_MARKER: the sentinel a chunked kv row holds in `value`.
pub const CHUNK_MARKER: &[u8] = b"\x00RISUCHUNKED\x00";
pub const ARCHIVE_CHUNKED_PREFIX: &str = "archive/";

pub fn is_chunkable_key(key: &str) -> bool {
    key == DB_BLOB_KEY || key.starts_with(ARCHIVE_CHUNKED_PREFIX)
}
pub const MIGRATE_MARKER: &str = ".migrated_to_sqlite";
const CHUNK_MIN: usize = 4096;
const CHUNK_MAX: usize = 65536;
const CHUNK_MASK: u32 = 0x3fff;
const CHUNK_THRESHOLD_DEFAULT: usize = 16 * 1024 * 1024;
const SNAPSHOT_LIMIT_DEFAULT_COUNT: i64 = 20;
const SNAPSHOT_LIMIT_DEFAULT_BYTES: i64 = 500 * 1024 * 1024;
const SNAPSHOT_LIMIT_MIN_COUNT: i64 = 1;
const SNAPSHOT_LIMIT_MAX_COUNT: i64 = 100;
const SNAPSHOT_LIMIT_MIN_BYTES: i64 = 10 * 1024 * 1024;
const SNAPSHOT_LIMIT_MAX_BYTES: i64 = 50 * 1024 * 1024 * 1024;
const SNAPSHOT_LIMIT_COUNT_KEY: &str = "config/snapshot-max-count";
const SNAPSHOT_LIMIT_BYTES_KEY: &str = "config/snapshot-max-bytes";

fn chunk_threshold() -> usize {
    std::env::var("POCKETRISU_CHUNK_THRESHOLD")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(CHUNK_THRESHOLD_DEFAULT)
}

fn backup_interval_ms() -> u64 {
    std::env::var("POCKETRISU_BACKUP_INTERVAL_MS")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| n as u64)
        .unwrap_or(5 * 60 * 1000)
}

/// chunkStore.cjs GEAR: GEAR[i] = imul(i + 1, 2654435761) >>> 0.
fn gear_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        *slot = ((i as u32) + 1).wrapping_mul(2654435761);
    }
    table
}

/// cdcSplit: ordered content-addressed chunks; reassembling them reproduces the
/// input exactly.
pub fn cdc_split(buf: &[u8]) -> Vec<(String, Vec<u8>)> {
    let gear = gear_table();
    let len = buf.len();
    let mut chunks: Vec<(String, Vec<u8>)> = Vec::new();
    let mut start = 0usize;
    while start < len {
        let end = (start + CHUNK_MAX).min(len);
        let mut cut = end;
        let mut h = 0u32;
        let mut i = (start + CHUNK_MIN).min(len);
        while i < end {
            h = (h << 1).wrapping_add(gear[buf[i] as usize]);
            if h & CHUNK_MASK == 0 {
                cut = i + 1;
                break;
            }
            i += 1;
        }
        let data = &buf[start..cut];
        chunks.push((sha256_of(data), data.to_vec()));
        start = cut;
    }
    chunks
}

pub fn sha256_of(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn set_kv(conn: &Connection, key: &str, value: &[u8], now_ms: u64) -> rusqlite::Result<()> {
    conn.prepare_cached(
        "INSERT OR REPLACE INTO kv(key, value, updated_at) VALUES(?,?,?)",
    )?
    .execute(params![key, value, now_ms as i64])?;
    Ok(())
}

fn kv_get_raw(conn: &Connection, key: &str) -> rusqlite::Result<Option<Vec<u8>>> {
    let mut stmt = conn.prepare_cached("SELECT value FROM kv WHERE key=?")?;
    let mut rows = stmt.query(params![key])?;
    match rows.next()? {
        Some(row) => Ok(Some(row.get(0)?)),
        None => Ok(None),
    }
}

fn kv_raw_meta(conn: &Connection, key: &str) -> rusqlite::Result<Option<(u64, bool)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT LENGTH(value), (LENGTH(value) = ?1 AND value = ?2) FROM kv WHERE key = ?3",
    )?;
    let mut rows = stmt.query(params![CHUNK_MARKER.len() as i64, CHUNK_MARKER, key])?;
    match rows.next()? {
        Some(row) => {
            let len: i64 = row.get(0)?;
            let is_marker: i64 = row.get(1)?;
            Ok(Some((len.max(0) as u64, is_marker != 0)))
        }
        None => Ok(None),
    }
}

fn has_manifest_chunks(conn: &Connection, key: &str) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM manifest_chunks WHERE manifest_key = ?1)")?;
    let exists: i64 = stmt.query_row(params![key], |r| r.get(0))?;
    Ok(exists != 0)
}

fn is_chunked(value: &[u8]) -> bool {
    value == CHUNK_MARKER
}

/// putValue: clear the old manifest, then store raw or pre-split chunks.
/// Atomic, so a chunked key is never half-written.
fn put_value_prepared(
    conn: &mut Connection,
    key: &str,
    value: &[u8],
    chunks: Option<&[(String, Vec<u8>)]>,
    now_ms: u64,
) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    tx.prepare_cached("DELETE FROM manifest_chunks WHERE manifest_key=?1")?
        .execute(params![key])?;
    if let Some(chunks) = chunks {
        {
            let mut ins_chunk = tx.prepare_cached("INSERT OR IGNORE INTO chunks(hash, data) VALUES(?,?)")?;
            for (hash, data) in chunks {
                ins_chunk.execute(params![hash, data])?;
            }
        }
        {
            let mut ins_manifest = tx.prepare_cached("INSERT INTO manifest_chunks(manifest_key, seq, hash) VALUES(?,?,?)")?;
            for (seq, (hash, _)) in chunks.iter().enumerate() {
                ins_manifest.execute(params![key, seq as i64, hash])?;
            }
        }
        set_kv(&tx, key, CHUNK_MARKER, now_ms)?;
    } else {
        set_kv(&tx, key, value, now_ms)?;
    }
    tx.commit()
}

fn maybe_prepare_chunks(key: &str, value: &[u8]) -> Option<Vec<(String, Vec<u8>)>> {
    if is_chunkable_key(key) && value.len() > chunk_threshold() {
        Some(cdc_split(value))
    } else {
        None
    }
}

/// getValue: reassembles chunked values; returns the raw value otherwise.
fn get_value(conn: &Connection, key: &str) -> rusqlite::Result<Option<Vec<u8>>> {
    let Some(value) = kv_get_raw(conn, key)? else { return Ok(None) };
    if !is_chunked(&value) {
        return Ok(Some(value));
    }
    let mut stmt = conn.prepare_cached(
        "SELECT m.hash, c.data FROM manifest_chunks m LEFT JOIN chunks c ON c.hash = m.hash \
         WHERE m.manifest_key = ?1 ORDER BY m.seq",
    )?;
    let rows: Vec<(String, Option<Vec<u8>>)> = stmt
        .query_map(params![key], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // A marker with no manifest is a raw value that happens to equal it.
    if rows.is_empty() {
        return Ok(Some(value));
    }
    let mut out = Vec::new();
    for (_hash, data) in &rows {
        let Some(data) = data else {
            return Err(rusqlite::Error::InvalidQuery);
        };
        out.extend_from_slice(data);
    }
    Ok(Some(out))
}

/// sizeValue: logical (reassembled) size for chunked values, raw length
/// otherwise; null when the key is absent. Zero BLOB reads for large unchunked rows.
fn size_value(conn: &Connection, key: &str) -> rusqlite::Result<Option<u64>> {
    let Some((raw_len, is_marker)) = kv_raw_meta(conn, key)? else { return Ok(None) };
    if !is_marker || !has_manifest_chunks(conn, key)? {
        return Ok(Some(raw_len));
    }
    let total: i64 = conn
        .prepare_cached(
            "SELECT COALESCE(SUM(LENGTH(c.data)), 0) FROM manifest_chunks m JOIN chunks c ON c.hash = m.hash WHERE m.manifest_key = ?1",
        )?
        .query_row(params![key], |r| r.get(0))?;
    Ok(Some(total.max(0) as u64))
}

/// snapshotCost: marginal disk cost of `key` relative to `baseKey` — raw value
/// costs its length, a chunked one costs the chunks the base does not keep.
fn snapshot_cost(conn: &Connection, key: &str, base_key: &str) -> rusqlite::Result<u64> {
    let Some((raw_len, is_marker)) = kv_raw_meta(conn, key)? else { return Ok(0) };
    if !is_marker || !has_manifest_chunks(conn, key)? {
        return Ok(raw_len);
    }
    let total: i64 = conn
        .prepare_cached(
            "SELECT COALESCE(SUM(LENGTH(c.data)), 0) FROM chunks c \
             WHERE c.hash IN (SELECT hash FROM manifest_chunks WHERE manifest_key = ?1) \
               AND c.hash NOT IN (SELECT hash FROM manifest_chunks WHERE manifest_key = ?2)",
        )?
        .query_row(params![key, base_key], |r| r.get(0))?;
    Ok(total.max(0) as u64)
}

fn snapshot_value_tx(tx: &rusqlite::Transaction<'_>, src_key: &str, dst_key: &str, now_ms: u64) -> rusqlite::Result<()> {
    if src_key == dst_key {
        return Ok(());
    }
    let Some(value) = kv_get_raw(tx, src_key)? else { return Ok(()) };
    tx.execute("DELETE FROM manifest_chunks WHERE manifest_key=?1", params![dst_key])?;
    if is_chunked(&value) {
        tx.execute(
            "INSERT INTO manifest_chunks(manifest_key, seq, hash) SELECT ?1, seq, hash FROM manifest_chunks WHERE manifest_key = ?2",
            params![dst_key, src_key],
        )?;
        set_kv(tx, dst_key, CHUNK_MARKER, now_ms)?;
    } else {
        set_kv(tx, dst_key, &value, now_ms)?;
    }
    Ok(())
}

/// snapshotValue: copy src to dst. A chunked src copies only its manifest, so
/// chunks stay shared and the snapshot costs ~nothing.
fn snapshot_value(conn: &mut Connection, src_key: &str, dst_key: &str, now_ms: u64) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    snapshot_value_tx(&tx, src_key, dst_key, now_ms)?;
    tx.commit()
}

fn drop_value_tx(tx: &rusqlite::Transaction<'_>, key: &str) -> rusqlite::Result<usize> {
    tx.execute("DELETE FROM manifest_chunks WHERE manifest_key=?1", params![key])?;
    tx.execute("DELETE FROM kv WHERE key=?1", params![key])
}

/// dropValue: manifest + kv row. Its chunks become orphans for the next gc.
fn drop_value(conn: &mut Connection, key: &str) -> rusqlite::Result<usize> {
    let tx = conn.transaction()?;
    let n = drop_value_tx(&tx, key)?;
    tx.commit()?;
    Ok(n)
}

fn gc_chunks_tx(conn: &mut Connection) -> rusqlite::Result<usize> {
    let tx = conn.transaction()?;
    // Stale manifests: the key is gone or its value is no longer the marker.
    tx.execute(
        "DELETE FROM manifest_chunks WHERE NOT EXISTS ( \
           SELECT 1 FROM kv WHERE kv.key = manifest_chunks.manifest_key AND kv.value = ?1)",
        params![CHUNK_MARKER],
    )?;
    // Mark-sweep: every hash any manifest still references is live.
    let n = tx.execute("DELETE FROM chunks WHERE hash NOT IN (SELECT hash FROM manifest_chunks)", [])?;
    tx.commit()?;
    Ok(n)
}

fn delete_stale_manifests_batch(conn: &mut Connection, limit: usize) -> rusqlite::Result<usize> {
    let tx = conn.transaction()?;
    let keys: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT DISTINCT manifest_key FROM manifest_chunks WHERE NOT EXISTS ( \
               SELECT 1 FROM kv WHERE kv.key = manifest_chunks.manifest_key AND kv.value = ?1) \
               LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![CHUNK_MARKER, limit as i64], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<String>>>()?
    };
    for key in &keys {
        tx.execute("DELETE FROM manifest_chunks WHERE manifest_key = ?1", params![key])?;
    }
    tx.commit()?;
    Ok(keys.len())
}

fn sweep_orphan_chunks_batch(conn: &mut Connection, cursor: &str, limit: usize) -> rusqlite::Result<(String, usize, u64, bool)> {
    let tx = conn.transaction()?;
    let mut rows: Vec<(String, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT hash, LENGTH(data) FROM chunks WHERE hash > ?1 AND NOT EXISTS ( \
               SELECT 1 FROM manifest_chunks m WHERE m.hash = chunks.hash) \
               ORDER BY hash LIMIT ?2",
        )?;
        let mapped = stmt.query_map(params![cursor, (limit as i64) + 1], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        mapped.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let has_more = rows.len() > limit;
    if has_more {
        rows.pop();
    }
    let next_cursor = rows.last().map(|r| r.0.clone()).unwrap_or_else(|| cursor.to_string());
    let mut bytes = 0u64;
    {
        let mut del = tx.prepare("DELETE FROM chunks WHERE hash = ?1")?;
        for (hash, size) in &rows {
            del.execute(params![hash])?;
            bytes += (*size).max(0) as u64;
        }
    }
    tx.commit()?;
    Ok((next_cursor, rows.len(), bytes, has_more))
}

fn reclaimable_bytes(conn: &Connection) -> rusqlite::Result<u64> {
    let total: i64 = conn.query_row(
        "SELECT COALESCE(SUM(LENGTH(data)), 0) FROM chunks WHERE hash NOT IN ( \
           SELECT hash FROM manifest_chunks mc \
           WHERE EXISTS (SELECT 1 FROM kv WHERE kv.key = mc.manifest_key AND kv.value = ?1))",
        params![CHUNK_MARKER],
        |r| r.get(0),
    )?;
    Ok(total.max(0) as u64)
}

fn is_chunked_key(conn: &Connection, key: &str) -> rusqlite::Result<bool> {
    let Some((_, is_marker)) = kv_raw_meta(conn, key)? else { return Ok(false) };
    if !is_marker {
        return Ok(false);
    }
    has_manifest_chunks(conn, key)
}

/// Test-only fault injection, the counterpart of test/compat/helpers/*-preload.cjs:
/// a file named `<flag>` in the server's cwd while a test runs.
pub fn test_flag(name: &str) -> bool {
    std::path::Path::new(name).exists()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// db.cjs / logs.cjs: the save directory and every SQLite file (plus its
/// `-wal`/`-shm` sidecars) hold API keys, chats and auth state, so they are
/// owner-only (0700 / 0600). No-ops off Unix.
pub fn ensure_private_dir(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = path;
}

pub fn ensure_private_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if !meta.file_type().is_symlink() && meta.file_type().is_file() {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

pub fn ensure_private_sqlite_files(db_path: &Path) {
    ensure_private_file(db_path);
    let base = db_path.as_os_str().to_owned();
    for suffix in ["-wal", "-shm"] {
        let mut p = base.clone();
        p.push(suffix);
        ensure_private_file(Path::new(&p));
    }
}

/// Create (or truncate) an owner-only empty file, refusing symlinks.
pub fn create_private_file(path: &Path) -> std::io::Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to open symlink or non-regular file",
            ));
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)?;
    ensure_private_file(path);
    Ok(())
}

pub fn open_db(save_dir: &Path) -> rusqlite::Result<Db> {
    let _ = std::fs::create_dir_all(save_dir);
    ensure_private_dir(save_dir);
    // server/node/db.cjs: `const dbPath = path.join(saveDir, 'risuai.db')` —
    // the tests open it directly with better-sqlite3.
    let path = save_dir.join("risuai.db");
    let mut conn = Connection::open(&path)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; \
         PRAGMA synchronous = NORMAL; \
         PRAGMA cache_size = -64000; \
         PRAGMA temp_store = MEMORY; \
         PRAGMA busy_timeout = 5000; \
         PRAGMA mmap_size = 268435456; \
         PRAGMA journal_size_limit = 268435456; \
         PRAGMA wal_autocheckpoint = 1000;",
    )?;
    conn.execute(
        "CREATE TABLE IF NOT EXISTS kv(key TEXT PRIMARY KEY, value BLOB NOT NULL, updated_at INTEGER NOT NULL DEFAULT (CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)))",
        [],
    )?;
    // chunkStore.cjs: chunks are content-addressed rows; manifests order them
    // per key. The kv row holds only CHUNK_MARKER for a chunked key.
    conn.execute("CREATE TABLE IF NOT EXISTS chunks(hash TEXT PRIMARY KEY, data BLOB NOT NULL)", [])?;
    conn.execute(
        "CREATE TABLE IF NOT EXISTS manifest_chunks(manifest_key TEXT NOT NULL, seq INTEGER NOT NULL, hash TEXT NOT NULL, PRIMARY KEY (manifest_key, seq))",
        [],
    )?;
    conn.execute("CREATE INDEX IF NOT EXISTS idx_manifest_hash ON manifest_chunks(hash)", [])?;
    ensure_private_sqlite_files(&path);
    // Legacy save/ directory migration.
    let marker = save_dir.join(MIGRATE_MARKER);
    if !marker.exists() {
        migrate_from_save_dir(save_dir, &mut conn)?;
    }
    let db = Db {
        conn: Mutex::new(conn),
        save_dir: save_dir.to_path_buf(),
        last_backup_ms: Mutex::new(None),
        last_snapshot_stamp: Mutex::new(0),
        last_key: Mutex::new(None),
        restoring_snapshot: Mutex::new(None),
        pre_import_snapshot: Mutex::new(None),
        backup_rotate_lock: Mutex::new(()),
    };
    Ok(db)
}

fn hex_name_bytes(name: &str) -> Option<Vec<u8>> {
    let mut bytes = Vec::with_capacity(name.len() / 2);
    let chars: Vec<char> = name.chars().collect();
    if chars.is_empty() {
        return Some(bytes);
    }
    let mut i = 0;
    while i + 1 < chars.len() {
        let hi = chars[i].to_digit(16)?;
        let lo = chars[i + 1].to_digit(16)?;
        bytes.push((hi << 4 | lo) as u8);
        i += 2;
    }
    if i < chars.len() {
        bytes.push(chars[i].to_digit(16)? as u8);
    }
    Some(bytes)
}

fn migrate_from_save_dir(save_dir: &Path, conn: &mut Connection) -> rusqlite::Result<()> {
    if !save_dir.exists() {
        return Ok(());
    }
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in std::fs::read_dir(save_dir).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))? {
        let entry = entry.map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        let stem = name.strip_suffix(".local.bin").unwrap_or(&name).to_string();
        let key = if let Some(hex) = stem.strip_prefix("remotes-") {
            format!("remotes/{hex}")
        } else if name.ends_with(".local.bin") {
            name[..name.len() - 10].to_string()
        } else if name.ends_with(".json") {
            name[..name.len() - 5].to_string()
        } else if name.len().is_multiple_of(2) && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            hex_name_bytes(&name)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default()
        } else {
            String::new()
        };
        if key.is_empty()
            || key.starts_with('.')
            || key == "__sionyw_client_data"
            || ["config/", "plugin-storage-snapshot/", "plugin-storage-blob/", "__import_stage/"].iter().any(|p| key.starts_with(p))
        {
            continue;
        }
        entries.push((key, path));
    }
    if entries.is_empty() {
        return Ok(());
    }
    let now = now_ms();
    let tx = conn.transaction()?;
    {
        let mut has_key_stmt = tx.prepare_cached("SELECT 1 FROM kv WHERE key = ?1")?;
        let mut insert_ignore_stmt = tx.prepare_cached("INSERT OR IGNORE INTO kv(key, value, updated_at) VALUES(?1, ?2, ?3)")?;
        let mut del_manifest_stmt = tx.prepare_cached("DELETE FROM manifest_chunks WHERE manifest_key = ?1")?;
        let mut ins_chunk_stmt = tx.prepare_cached("INSERT OR IGNORE INTO chunks(hash, data) VALUES(?1, ?2)")?;
        let mut ins_manifest_stmt = tx.prepare_cached("INSERT INTO manifest_chunks(manifest_key, seq, hash) VALUES(?1, ?2, ?3)")?;
        for (key, path) in entries {
            let Ok(content) = std::fs::read(&path) else { continue };
            if let Some(chunks) = maybe_prepare_chunks(&key, &content) {
                let exists = has_key_stmt.query_row(params![&key], |_| Ok(())).is_ok();
                if exists {
                    continue;
                }
                del_manifest_stmt.execute(params![&key])?;
                for (hash, data) in &chunks {
                    ins_chunk_stmt.execute(params![hash, data])?;
                }
                for (seq, (hash, _)) in chunks.iter().enumerate() {
                    ins_manifest_stmt.execute(params![&key, seq as i64, hash])?;
                }
                insert_ignore_stmt.execute(params![&key, CHUNK_MARKER, now as i64])?;
            } else {
                insert_ignore_stmt.execute(params![&key, content, now as i64])?;
            }
        }
    }
    tx.commit()?;
    std::fs::write(marker_path(save_dir), now.to_string()).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    Ok(())
}

fn marker_path(save_dir: &Path) -> PathBuf {
    save_dir.join(MIGRATE_MARKER)
}







/// [prefix, upper) covering exactly the keys starting with `prefix` (db.cjs
/// prefixRange): a key range, so the PRIMARY KEY index is used.
pub fn prefix_range(prefix: &str) -> (String, String) {
    let Some(last) = prefix.chars().last() else { return (String::new(), "\u{10ffff}".into()) };
    if (0x20..=0x7e).contains(&(last as u32)) {
        let head = &prefix[..prefix.len() - last.len_utf8()];
        return (prefix.to_string(), format!("{head}{}", char::from((last as u32 + 1) as u8)));
    }
    (prefix.to_string(), format!("{prefix}\u{10ffff}"))
}

pub const SNAPSHOT_KEY_PREFIX: &str = "database/dbbackup-";

/// Only the exact `database/dbbackup-<digits>.bin` shape names a snapshot.
pub fn is_snapshot_key(key: &str) -> bool {
    let Some(rest) = key.strip_prefix(SNAPSHOT_KEY_PREFIX) else { return false };
    let Some(ts) = rest.strip_suffix(".bin") else { return false };
    !ts.is_empty() && ts.chars().all(|c| c.is_ascii_digit())
}

pub fn snapshot_stamp_of(key: &str) -> Option<u64> {
    key.strip_prefix(SNAPSHOT_KEY_PREFIX)
        .and_then(|s| s.strip_suffix(".bin"))
        .and_then(|s| s.parse().ok())
}

pub fn snapshot_id_of(key: &str) -> String {
    key.strip_prefix(SNAPSHOT_KEY_PREFIX)
        .and_then(|s| s.strip_suffix(".bin"))
        .unwrap_or("")
        .to_string()
}

impl Db {
    pub fn conn(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn with<T>(&self, f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>) -> rusqlite::Result<T> {
        f(&mut lock(&self.conn))
    }

    pub fn with_blocking<T>(&self, f: impl FnOnce(&Connection) -> T) -> T {
        f(&lock(&self.conn))
    }

    pub fn kv_get(&self, key: &str) -> Option<Vec<u8>> {
        self.with(|c| get_value(c, key)).ok().flatten()
    }

    pub fn kv_get_updated_at(&self, key: &str) -> Option<i64> {
        self.with(|c| {
            let mut stmt = c.prepare("SELECT updated_at FROM kv WHERE key=?")?;
            let mut rows = stmt.query(params![key])?;
            Ok(match rows.next()? {
                Some(row) => row.get(0)?,
                None => -1,
            })
        })
        .ok()
        .filter(|n| *n >= 0)
    }

    pub fn kv_set(&self, key: &str, value: &[u8]) -> rusqlite::Result<()> {
        if key == DB_BLOB_KEY && test_flag("fail-db-persist") {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let chunks = maybe_prepare_chunks(key, value);
        self.with(|c| put_value_prepared(c, key, value, chunks.as_deref(), now_ms()))
    }

    pub fn kv_del_prefix(&self, prefix: &str) -> rusqlite::Result<usize> {
        // db.cjs: an empty prefix would wipe every key — never allowed.
        if prefix.is_empty() {
            return Ok(0);
        }
        self.with(|c| {
            let (lo, hi) = prefix_range(prefix);
            let tx = c.transaction()?;
            tx.execute(
                "DELETE FROM manifest_chunks WHERE manifest_key >= ?1 AND manifest_key < ?2",
                params![lo, hi],
            )?;
            let n = tx.execute("DELETE FROM kv WHERE key >= ?1 AND key < ?2", params![lo, hi])?;
            tx.commit()?;
            Ok(n)
        })
    }

    /// Atomically commit staged backup KV entries, clear prior namespaces/entities,
    /// and persist the validated `database/database.bin` inside a single SQLite transaction.
    pub fn commit_staged_backup_entries(
        &self,
        stage_prefix: &str,
        replaced_prefixes: &[&str],
        extra_clear_prefixes: &[&str],
        delete_keys: &[&str],
        database_bytes: &[u8],
    ) -> rusqlite::Result<()> {
        if test_flag("fail-db-persist") {
            return Err(rusqlite::Error::InvalidQuery);
        }
        let now = now_ms();
        let db_chunks = maybe_prepare_chunks(DB_BLOB_KEY, database_bytes);
        let (stage_lo, stage_hi) = prefix_range(stage_prefix);
        let strip_start = stage_prefix.len() as i64 + 1;
        self.with(|c| {
            let tx = c.transaction()?;
            for tbl in ["characters", "chats", "settings", "presets", "modules"] {
                let _ = tx.execute(&format!("DELETE FROM {tbl}"), []);
            }
            for prefix in replaced_prefixes.iter().chain(extra_clear_prefixes.iter()) {
                let (lo, hi) = prefix_range(prefix);
                tx.execute(
                    "DELETE FROM manifest_chunks WHERE manifest_key >= ?1 AND manifest_key < ?2",
                    params![lo, hi],
                )?;
                tx.execute("DELETE FROM kv WHERE key >= ?1 AND key < ?2", params![lo, hi])?;
            }
            for key in delete_keys {
                tx.execute("DELETE FROM manifest_chunks WHERE manifest_key = ?1", params![key])?;
                tx.execute("DELETE FROM kv WHERE key = ?1", params![key])?;
            }
            tx.execute(
                "INSERT OR REPLACE INTO kv(key, value, updated_at)
                 SELECT substr(key, ?1), value, updated_at FROM kv WHERE key >= ?2 AND key < ?3",
                params![strip_start, stage_lo, stage_hi],
            )?;
            tx.execute("DELETE FROM kv WHERE key >= ?1 AND key < ?2", params![stage_lo, stage_hi])?;
            tx.execute("DELETE FROM manifest_chunks WHERE manifest_key = ?1", params![DB_BLOB_KEY])?;
            if let Some(chunks) = db_chunks.as_deref() {
                {
                    let mut ins_chunk = tx.prepare_cached("INSERT OR IGNORE INTO chunks(hash, data) VALUES(?,?)")?;
                    for (hash, data) in chunks {
                        ins_chunk.execute(params![hash, data])?;
                    }
                }
                {
                    let mut ins_manifest =
                        tx.prepare_cached("INSERT INTO manifest_chunks(manifest_key, seq, hash) VALUES(?,?,?)")?;
                    for (seq, (hash, _)) in chunks.iter().enumerate() {
                        ins_manifest.execute(params![DB_BLOB_KEY, seq as i64, hash])?;
                    }
                }
                set_kv(&tx, DB_BLOB_KEY, CHUNK_MARKER, now)?;
            } else {
                set_kv(&tx, DB_BLOB_KEY, database_bytes, now)?;
            }
            tx.commit()
        })
    }

    /// Atomically wipe prior save-folder prefixes/entities and stream
    /// `(key, value)` pairs one entry at a time inside a single SQLite transaction.
    pub fn import_hex_entries_atomic<I>(
        &self,
        clear_prefixes: &[&str],
        delete_keys: &[&str],
        entries: I,
    ) -> Result<usize, String>
    where
        I: IntoIterator<Item = Result<(String, Vec<u8>), String>>,
    {
        let now = now_ms();
        self.with(|c| {
            let tx = c.transaction().map_err(|e| rusqlite::Error::ToSqlConversionFailure(e.into()))?;
            for tbl in ["characters", "chats", "settings", "presets", "modules"] {
                let _ = tx.execute(&format!("DELETE FROM {tbl}"), []);
            }
            for prefix in clear_prefixes {
                let (lo, hi) = prefix_range(prefix);
                tx.execute(
                    "DELETE FROM manifest_chunks WHERE manifest_key >= ?1 AND manifest_key < ?2",
                    params![lo, hi],
                )?;
                tx.execute("DELETE FROM kv WHERE key >= ?1 AND key < ?2", params![lo, hi])?;
            }
            for key in delete_keys {
                tx.execute("DELETE FROM manifest_chunks WHERE manifest_key = ?1", params![key])?;
                tx.execute("DELETE FROM kv WHERE key = ?1", params![key])?;
            }
            let mut count = 0usize;
            {
                let mut del_manifest = tx.prepare_cached("DELETE FROM manifest_chunks WHERE manifest_key = ?1")?;
                let mut ins_chunk = tx.prepare_cached("INSERT OR IGNORE INTO chunks(hash, data) VALUES(?,?)")?;
                let mut ins_manifest =
                    tx.prepare_cached("INSERT INTO manifest_chunks(manifest_key, seq, hash) VALUES(?,?,?)")?;
                let mut set_stmt =
                    tx.prepare_cached("INSERT OR REPLACE INTO kv(key, value, updated_at) VALUES(?,?,?)")?;
                for item in entries {
                    let (key, value) = item.map_err(|msg| {
                        rusqlite::Error::ToSqlConversionFailure(std::io::Error::other(msg).into())
                    })?;
                    let chunks = maybe_prepare_chunks(&key, &value);
                    del_manifest.execute(params![&key])?;
                    if let Some(chunks) = chunks {
                        for (hash, data) in &chunks {
                            ins_chunk.execute(params![hash, data])?;
                        }
                        for (seq, (hash, _)) in chunks.iter().enumerate() {
                            ins_manifest.execute(params![&key, seq as i64, hash])?;
                        }
                        set_stmt.execute(params![&key, CHUNK_MARKER, now as i64])?;
                    } else {
                        set_stmt.execute(params![&key, &value, now as i64])?;
                    }
                    count += 1;
                }
            }
            tx.commit()?;
            Ok(count)
        })
        .map_err(|e| e.to_string())
    }

    pub fn kv_del(&self, key: &str) -> rusqlite::Result<usize> {
        self.with(|c| drop_value(c, key))
    }

    /// kvCopyValue: chunked src copies only its manifest (chunks stay shared).
    pub fn kv_copy_value(&self, from: &str, to: &str) -> rusqlite::Result<()> {
        self.with(|c| snapshot_value(c, from, to, now_ms()))
    }

    pub fn kv_list(&self, prefix: &str) -> rusqlite::Result<Vec<String>> {
        self.with(|c| {
            let mut stmt = c.prepare_cached("SELECT key FROM kv WHERE key >= ?1 AND key < ?2")?;
            let (lo, hi) = prefix_range(prefix);
            let rows = stmt.query_map(params![lo, hi], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
        .map(|mut keys: Vec<String>| {
            if prefix.is_empty() {
                keys.sort();
                return keys;
            }
            keys
        })
    }

    pub fn kv_list_with_sizes(&self, prefix: &str) -> rusqlite::Result<Vec<(String, u64)>> {
        self.with(|c| {
            let (lo, hi) = prefix_range(prefix);
            let mut stmt = c.prepare_cached(
                "SELECT k.key, \
                        CASE WHEN LENGTH(k.value) = ?3 AND k.value = ?4 AND EXISTS(SELECT 1 FROM manifest_chunks m0 WHERE m0.manifest_key = k.key) \
                             THEN COALESCE((SELECT SUM(LENGTH(c.data)) FROM manifest_chunks m JOIN chunks c ON c.hash = m.hash WHERE m.manifest_key = k.key), 0) \
                             ELSE LENGTH(k.value) END AS size \
                 FROM kv k WHERE k.key >= ?1 AND k.key < ?2",
            )?;
            let rows = stmt.query_map(params![lo, hi, CHUNK_MARKER.len() as i64, CHUNK_MARKER], |r| {
                let key = r.get::<_, String>(0)?;
                let sz = r.get::<_, i64>(1)?.max(0) as u64;
                Ok((key, sz))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
    }

    /// kvSize: logical (reassembled) size for chunked values.
    pub fn kv_size(&self, key: &str) -> Option<u64> {
        self.with(|c| size_value(c, key)).ok().flatten()
    }

    /// snapshotCost of `key` against the live blob: its marginal disk cost.
    pub fn snapshot_cost(&self, key: &str) -> rusqlite::Result<u64> {
        self.with(|c| snapshot_cost(c, key, DB_BLOB_KEY))
    }

    pub fn checkpoint_wal(&self) -> rusqlite::Result<()> {
        let out = self.with(|c| c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())));
        ensure_private_sqlite_files(&self.save_dir.join("risuai.db"));
        out
    }

    pub fn clear_entities(&self, prefixes: &[&str]) -> rusqlite::Result<()> {
        self.with(|c| {
            let tx = c.transaction()?;
            if prefixes.is_empty() {
                // db.cjs clearEntities(): clear legacy entity tables if present.
                for tbl in ["characters", "chats", "settings", "presets", "modules"] {
                    let _ = tx.execute(&format!("DELETE FROM {tbl}"), []);
                }
            } else {
                for prefix in prefixes {
                    let (lo, hi) = prefix_range(prefix);
                    tx.execute("DELETE FROM kv WHERE key >= ?1 AND key < ?2", params![lo, hi])?;
                }
            }
            tx.commit()
        })
    }

    /// isChunkedKey: true only when the key's kv value IS the marker right now.
    pub fn is_db_blob_chunked(&self) -> rusqlite::Result<bool> {
        self.with(|c| is_chunked_key(c, DB_BLOB_KEY))
    }

    pub fn is_chunked_key(&self, key: &str) -> rusqlite::Result<bool> {
        self.with(|c| is_chunked_key(c, key))
    }

    /// gc: reclaim unreferenced chunks. Returns the number deleted.
    pub fn gc_chunks(&self) -> rusqlite::Result<usize> {
        self.with(gc_chunks_tx)
    }

    /// Batched GC: delete up to `limit` stale manifest keys (keys whose kv row
    /// is gone or no longer holds the chunk marker). Returns the key count.
    pub fn delete_stale_chunk_manifests_batch(&self, limit: usize) -> rusqlite::Result<usize> {
        self.with(|c| delete_stale_manifests_batch(c, limit))
    }

    /// Batched GC: delete up to `limit` orphan chunks ordered after `cursor`.
    /// Returns `(next_cursor, deleted, bytes, has_more)`.
    pub fn delete_orphan_chunks_batch(&self, cursor: &str, limit: usize) -> rusqlite::Result<(String, usize, u64, bool)> {
        self.with(|c| sweep_orphan_chunks_batch(c, cursor, limit))
    }

    /// Bytes the next gc would reclaim right now.
    pub fn reclaimable_chunk_bytes(&self) -> rusqlite::Result<u64> {
        self.with(|c| reclaimable_bytes(c))
    }

    // ── snapshots (server.cjs createBackupAndRotate + trim) ──────────────────

    pub fn list_snapshot_keys(&self) -> Vec<String> {
        self.kv_list(crate::db::SNAPSHOT_KEY_PREFIX)
            .unwrap_or_default()
            .into_iter()
            .filter(|key| is_snapshot_key(key))
            .collect()
    }

    /// createBackupAndRotate({ force }): a `database/dbbackup-<stamp>.bin` kv
    /// row sharing the live blob's chunks, plus its plugin-storage half.
    pub fn create_backup_and_rotate(&self, force: bool) -> rusqlite::Result<Option<String>> {
        let _rotate_guard = lock(&self.backup_rotate_lock);
        let now = now_ms();
        let interval = backup_interval_ms();
        {
            let last = lock(&self.last_backup_ms).unwrap_or(0);
            if !force && last != 0 && last.saturating_add(interval) > now {
                return Ok(None);
            }
        }
        // Nothing to snapshot before the first database exists.
        if self.kv_size(DB_BLOB_KEY).is_none() {
            *lock(&self.last_backup_ms) = Some(now);
            return Ok(None);
        }
        let mut stamp = {
            let mut held = lock(&self.last_snapshot_stamp);
            let mut highest = *held;
            if highest == 0 {
                for key in self.list_snapshot_keys() {
                    if let Some(existing) = snapshot_stamp_of(&key) {
                        if existing > highest {
                            highest = existing;
                        }
                    }
                }
            }
            let now_stamp = now / 100 + u64::from((now % 100) >= 50);
            let chosen = now_stamp.max(highest + 1);
            *held = chosen;
            chosen
        };
        let mut key = format!("{SNAPSHOT_KEY_PREFIX}{stamp}.bin");
        while self.kv_size(&key).is_some() {
            stamp += 1;
            key = format!("{SNAPSHOT_KEY_PREFIX}{stamp}.bin");
        }
        *lock(&self.last_snapshot_stamp) = stamp;
        let stamp_str = stamp.to_string();
        self.with(|c| {
            let tx = c.transaction()?;
            snapshot_value_tx(&tx, DB_BLOB_KEY, &key, now)?;
            crate::plugin_storage::PluginStorage::snapshot_to_tx(&tx, &stamp_str, now as i64)?;
            tx.commit()
        })?;
        *lock(&self.last_key) = Some(key.clone());
        *lock(&self.last_backup_ms) = Some(now);
        self.trim_snapshots_to_limits()?;
        Ok(Some(key))
    }

    pub fn restore_snapshot(&self, snapshot_key: &str, plugin_id: &str) -> rusqlite::Result<()> {
        let now = now_ms();
        self.with(|c| {
            let tx = c.transaction()?;
            if kv_get_raw(&tx, snapshot_key)?.is_none() {
                return Err(rusqlite::Error::QueryReturnedNoRows);
            }
            snapshot_value_tx(&tx, snapshot_key, DB_BLOB_KEY, now)?;
            crate::plugin_storage::PluginStorage::restore_from_tx(&tx, plugin_id, now as i64)?;
            tx.commit()
        })
    }

    /// trimSnapshotsToLimits: newest → oldest, keep within both limits. The
    /// newest is always kept; the restoring/pre-import snapshots never go.
    pub fn trim_snapshots_to_limits(&self) -> rusqlite::Result<(usize, usize)> {
        let (max_count, max_bytes) = self.snapshot_limits();
        let plugin_sizes = crate::plugin_storage::PluginStorage::all_snapshot_sizes(self);
        let mut entries: Vec<(String, u64, i64)> = Vec::new();
        for key in self.list_snapshot_keys() {
            let size = self.snapshot_cost(&key).unwrap_or(0).saturating_add(
                plugin_sizes.get(&snapshot_id_of(&key)).map(|s| s.0).unwrap_or(0),
            );
            let ts = snapshot_stamp_of(&key).unwrap_or(0) as i64;
            entries.push((key, size, ts));
        }
        entries.sort_by(|a, b| b.2.cmp(&a.2).then(b.0.cmp(&a.0)));
        let restoring = self.restoring_snapshot.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let pre_import = self.pre_import_snapshot.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut running = 0u64;
        let mut to_delete = Vec::new();
        for (i, (key, size, _)) in entries.iter().enumerate() {
            if Some(key) == restoring.as_ref() || Some(key) == pre_import.as_ref() {
                continue;
            }
            let fits = i < max_count as usize && running.saturating_add(*size) <= max_bytes as u64;
            if i == 0 || fits {
                running = running.saturating_add(*size);
            } else {
                to_delete.push(key.clone());
            }
        }
        for key in &to_delete {
            self.delete_snapshot(key)?;
        }
        Ok((entries.len() - to_delete.len(), to_delete.len()))
    }

    pub fn delete_snapshot(&self, key: &str) -> rusqlite::Result<()> {
        let snap_id = snapshot_id_of(key);
        self.with(|c| {
            let tx = c.transaction()?;
            drop_value_tx(&tx, key)?;
            crate::plugin_storage::PluginStorage::drop_snapshot_tx(&tx, &snap_id)?;
            tx.commit()
        })
    }

    pub fn snapshot_limits(&self) -> (i64, i64) {
        let read = |key: &str, fallback: i64, min: i64, max: i64| -> i64 {
            self.kv_get(key)
                .and_then(|v| String::from_utf8(v).ok())
                .and_then(|s| s.trim().parse::<i64>().ok())
                .map(|n| n.clamp(min, max))
                .unwrap_or(fallback)
        };
        (
            read(SNAPSHOT_LIMIT_COUNT_KEY, SNAPSHOT_LIMIT_DEFAULT_COUNT, SNAPSHOT_LIMIT_MIN_COUNT, SNAPSHOT_LIMIT_MAX_COUNT),
            read(SNAPSHOT_LIMIT_BYTES_KEY, SNAPSHOT_LIMIT_DEFAULT_BYTES, SNAPSHOT_LIMIT_MIN_BYTES, SNAPSHOT_LIMIT_MAX_BYTES),
        )
    }

    pub fn set_restoring_snapshot(&self, key: Option<String>) {
        *lock(&self.restoring_snapshot) = key;
    }

    pub fn set_pre_import_snapshot(&self, key: Option<String>) {
        *lock(&self.pre_import_snapshot) = key;
    }

    pub fn snapshot_footprint(&self) -> rusqlite::Result<(u64, u32)> {
        let mut bytes = 0u64;
        let mut files = 0;
        for key in self.list_snapshot_keys() {
            bytes = bytes.saturating_add(self.snapshot_cost(&key).unwrap_or(0));
            files += 1;
        }
        Ok((bytes, files))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn load_kv_prefix(db: &Db, prefix: &str) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    if let Ok(keys) = db.kv_list(prefix) {
        for key in keys {
            if let Some(bytes) = db.kv_get(&key) {
                out.insert(key, serde_json::from_slice(&bytes).unwrap_or(Value::Null));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kv_roundtrip_and_chunking() {
        let dir = std::env::temp_dir().join(format!("prust-db-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = open_db(&dir).unwrap();
        db.kv_set("hello", b"world").unwrap();
        assert_eq!(db.kv_get("hello").unwrap(), b"world");
        // Only DB_BLOB_KEY and archive/ keys chunk; other keys store raw in kv.
        let big: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
        std::env::set_var("POCKETRISU_CHUNK_THRESHOLD", "65536");
        db.kv_set("big", &big).unwrap();
        assert_eq!(db.kv_get("big").unwrap(), big);
        assert_eq!(db.kv_size("big").unwrap(), big.len() as u64);
        assert!(!db.is_chunked_key("big").unwrap());

        db.kv_set("archive/big", &big).unwrap();
        assert!(db.is_chunked_key("archive/big").unwrap());
        assert_eq!(db.kv_get("archive/big").unwrap(), big);
        assert_eq!(db.kv_size("archive/big").unwrap(), big.len() as u64);
        let listed = db.kv_list_with_sizes("archive/").unwrap();
        assert_eq!(listed, vec![("archive/big".to_string(), big.len() as u64)]);

        let (count, bytes): (i64, i64) = db
            .with(|c| c.query_row("SELECT COUNT(*), COALESCE(SUM(LENGTH(data)),0) FROM chunks", [], |r| Ok((r.get(0)?, r.get(1)?))))
            .unwrap();
        assert!(count > 1 && bytes == big.len() as i64);
        assert!(!db.is_db_blob_chunked().unwrap());
        db.kv_set("database/database.bin", &big).unwrap();
        assert!(db.is_db_blob_chunked().unwrap());
        assert_eq!(db.kv_size("database/database.bin").unwrap(), big.len() as u64);
        db.checkpoint_wal().unwrap();
    }

    #[test]
    fn batched_orphan_gc_preserves_live_chunks() {
        let dir = std::env::temp_dir().join(format!("prust-db-gc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = open_db(&dir).unwrap();
        db.with(|c| {
            c.execute("INSERT INTO chunks(hash, data) VALUES('live', ?1)", params![&b"LIVE"[..]])?;
            c.execute("INSERT INTO kv(key, value, updated_at) VALUES('livekey', ?1, 1)", params![CHUNK_MARKER])?;
            c.execute("INSERT INTO manifest_chunks(manifest_key, seq, hash) VALUES('livekey', 0, 'live')", [])?;
            for i in 0..5 {
                let hash = format!("orphan{i}");
                c.execute("INSERT INTO chunks(hash, data) VALUES(?1, ?2)", params![hash, &vec![b'x'; 10 + i][..]])?;
            }
            for i in 0..2 {
                c.execute("INSERT INTO manifest_chunks(manifest_key, seq, hash) VALUES(?1, 0, ?2)", params![format!("ghost{i}"), format!("dead{i}")])?;
            }
            Ok(())
        }).unwrap();

        assert_eq!(db.delete_stale_chunk_manifests_batch(1).unwrap(), 1);
        assert_eq!(db.delete_stale_chunk_manifests_batch(1).unwrap(), 1);
        assert_eq!(db.delete_stale_chunk_manifests_batch(1).unwrap(), 0);

        let mut cursor = String::new();
        let mut deleted = 0usize;
        let mut bytes = 0u64;
        let mut rounds = 0usize;
        loop {
            let (next, n, b, has_more) = db.delete_orphan_chunks_batch(&cursor, 2).unwrap();
            cursor = next;
            deleted += n;
            bytes += b;
            rounds += 1;
            if !has_more {
                break;
            }
        }
        assert_eq!(deleted, 5);
        assert_eq!(bytes, 60);
        assert_eq!(rounds, 3);
        let (chunks, manifests): (i64, i64) = db
            .with(|c| c.query_row(
                "SELECT (SELECT COUNT(*) FROM chunks), (SELECT COUNT(*) FROM manifest_chunks WHERE manifest_key='livekey')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ))
            .unwrap();
        assert_eq!((chunks, manifests), (1, 1));
        assert_eq!(db.reclaimable_chunk_bytes().unwrap(), 0);
    }

    #[test]
    fn backup_and_gc() {
        let dir = std::env::temp_dir().join(format!("prust-db2-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = open_db(&dir).unwrap();
        db.kv_set("a", b"1").unwrap();
        db.kv_set("b", b"2").unwrap();
        db.kv_set(DB_BLOB_KEY, b"blob").unwrap();
        let key = db.create_backup_and_rotate(true).unwrap().unwrap();
        assert!(is_snapshot_key(&key));
        assert_eq!(db.kv_size(&key).unwrap(), 4);
        db.kv_del("a").unwrap();
        db.gc_chunks().unwrap();

        // Failed restore_snapshot (corrupt plugin-storage map) rolls back DB_BLOB_KEY and plugin-storage atomically.
        crate::plugin_storage::PluginStorage::set(&db, "k", &serde_json::json!("live")).unwrap();
        let snap_id = snapshot_id_of(&key);
        db.kv_set(&crate::plugin_storage::snapshot_map_key_for(&snap_id), b"{not-json").unwrap();
        db.kv_set(DB_BLOB_KEY, b"live-blob").unwrap();
        assert!(db.restore_snapshot(&key, &snap_id).is_err());
        assert_eq!(db.kv_get(DB_BLOB_KEY).unwrap(), b"live-blob");
        assert_eq!(crate::plugin_storage::PluginStorage::get(&db, "k").unwrap(), "live");
    }

    #[test]
    fn save_dir_migration() {
        let dir = std::env::temp_dir().join(format!("prust-db3-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("abc123.json"), br#"{"x":1}"#).unwrap();
        std::fs::write(dir.join("remotes-aabb.local.bin"), b"remote-bytes").unwrap();
        let db = open_db(&dir).unwrap();
        assert_eq!(db.kv_get("abc123").unwrap(), br#"{"x":1}"#);
        assert_eq!(db.kv_get("remotes/aabb").unwrap(), b"remote-bytes");
        assert!(dir.join(MIGRATE_MARKER).exists());
    }
}