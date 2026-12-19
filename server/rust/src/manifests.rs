//! Asset manifests (assetManifestStore.cjs + assetManifestMigration.cjs):
//! content-addressed immutable tuple arrays in SQLite, live owner pointers,
//! migration state, LRU decode cache, strip/hydrate against the client view.

use crate::db::{Db, SharedDb};
use crate::risu_save::{manifest_decode_items, manifest_encode_items, sha256_hex};
use rusqlite::params;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

pub const MANIFEST_FORMAT_VERSION: i64 = 1;
const DEFAULT_CACHE_BYTES: usize = 64 * 1024 * 1024;
const TRIMMED_EXTENSIONS: [&str; 13] =
    ["webp", "png", "jpg", "jpeg", "gif", "mp4", "webm", "avi", "m4p", "m4v", "mp3", "wav", "ogg"];

pub fn is_owner_kind(kind: &str) -> bool {
    matches!(kind, "module" | "character" | "persona-module")
}

/// `trimAssetName` in assetManifestStore.cjs. Callers pass a lowercased name, so
/// the extension is matched as written; the character class is Node's `[_ -.]/g`,
/// which is a range from space to `.` and so also drops `!"#$%&'()*+/` — an asset
/// name that reaches the fuzzy matcher through a different server must score the
/// same here as there.
pub fn trim_asset_name(str: &str) -> String {
    let mut out = str.to_string();
    for ext in TRIMMED_EXTENSIONS {
        if let Some(stripped) = out.strip_suffix(&format!(".{ext}")) {
            out = stripped.to_string();
        }
    }
    out.trim().chars().filter(|c| !matches!(c, '_' | '\u{20}'..='\u{2e}')).collect()
}

pub fn string_distance(a: &str, b: &str) -> usize {
    if a == b {
        return 0;
    }
    let av: Vec<char> = a.chars().collect();
    let bv: Vec<char> = b.chars().collect();
    if av.is_empty() {
        return bv.len();
    }
    if bv.is_empty() {
        return av.len();
    }
    let mut previous: Vec<usize> = (0..=bv.len()).collect();
    for i in 1..=av.len() {
        let mut current = vec![i];
        for j in 1..=bv.len() {
            current.push(
                (current[j - 1] + 1)
                    .min(previous[j] + 1)
                    .min(previous[j - 1] + if av[i - 1] == bv[j - 1] { 0 } else { 1 }),
            );
        }
        previous = current;
    }
    previous[bv.len()]
}

fn bounded_levenshtein(
    av: &[char],
    bv: &[char],
    max_dist: usize,
    prev: &mut Vec<usize>,
    curr: &mut Vec<usize>,
) -> Option<usize> {
    let n = av.len();
    let m = bv.len();
    if n.abs_diff(m) > max_dist {
        return None;
    }
    if n == 0 {
        return (m <= max_dist).then_some(m);
    }
    if m == 0 {
        return (n <= max_dist).then_some(n);
    }
    if av == bv {
        return Some(0);
    }
    let inf = max_dist + 1;
    prev.clear();
    prev.resize(m + 1, inf);
    curr.clear();
    curr.resize(m + 1, inf);
    for (j, slot) in prev.iter_mut().enumerate().take(m.min(max_dist) + 1) {
        *slot = j;
    }
    for i in 1..=n {
        let j_lo = i.saturating_sub(max_dist).max(1);
        let j_hi = i.saturating_add(max_dist).min(m);
        if j_lo > j_hi {
            return None;
        }
        curr[j_lo - 1] = if j_lo == 1 { i } else { inf };
        if j_hi < m {
            curr[j_hi + 1] = inf;
        }
        let mut row_min = inf;
        for j in j_lo..=j_hi {
            let cost = usize::from(av[i - 1] != bv[j - 1]);
            let val = (curr[j - 1] + 1)
                .min(prev[j] + 1)
                .min(prev[j - 1] + cost);
            curr[j] = val;
            if val < row_min {
                row_min = val;
            }
        }
        if row_min > max_dist {
            return None;
        }
        std::mem::swap(prev, curr);
    }
    (prev[m] <= max_dist).then_some(prev[m])
}

pub fn manifest_id_for(kind: &str, owner_id: &str, content_hash: &str) -> String {
    sha256_hex(format!("{kind}\0{owner_id}\0{content_hash}").as_bytes())
}

fn fallback_owner_id(prefix: &str, name: Option<&str>, index: usize) -> String {
    let hash = sha256_hex(format!("{}\0{index}", name.unwrap_or("")).as_bytes());
    format!("{prefix}-{}", &hash[..24])
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value.and_then(|v| v.as_str()).filter(|s| !s.is_empty())
}

pub fn module_owner_id(module: &Value, index: usize) -> String {
    let id = non_empty_str(module.get("id"))
        .or_else(|| non_empty_str(module.get("namespace")))
        .map(|s| s.to_string());
    match id {
        Some(id) => id,
        None => fallback_owner_id("module", module.get("name").and_then(|v| v.as_str()), index),
    }
}

pub fn character_owner_id(character: &Value, index: usize) -> String {
    non_empty_str(character.get("chaId"))
        .map(|s| s.to_string())
        .unwrap_or_else(|| fallback_owner_id("character", character.get("name").and_then(|v| v.as_str()), index))
}

pub fn persona_owner_id(persona: &Value, index: usize) -> String {
    non_empty_str(persona.get("id"))
        .or_else(|| non_empty_str(persona.get("personaId")))
        .map(|s| s.to_string())
        .unwrap_or_else(|| fallback_owner_id("persona", persona.get("name").and_then(|v| v.as_str()), index))
}

#[derive(Clone)]
pub struct Descriptor {
    pub id: String,
    pub version: i64,
    pub count: i64,
    pub sha256: String,
    pub owner_kind: Option<String>,
    pub owner_id: Option<String>,
}

impl Descriptor {
    fn to_value(&self) -> Value {
        serde_json::json!({
            "id": self.id,
            "version": self.version,
            "count": self.count,
            "sha256": self.sha256,
            "ownerKind": self.owner_kind,
            "ownerId": self.owner_id,
        })
    }
}

fn descriptor_from_row(row: &rusqlite::Row) -> rusqlite::Result<Descriptor> {
    Ok(Descriptor {
        id: row.get(0)?,
        version: row.get(1)?,
        count: row.get(2)?,
        sha256: row.get(3)?,
        owner_kind: row.get(4)?,
        owner_id: row.get(5)?,
    })
}

#[derive(Clone)]
struct FuzzyCandidate {
    trimmed: String,
    chars: Vec<char>,
    path: String,
}

#[derive(Clone)]
struct NormalizedManifest {
    exact: HashMap<String, Value>,
    fuzzy: Vec<FuzzyCandidate>,
}

fn build_normalized_manifest(items: &Value) -> NormalizedManifest {
    let mut exact: HashMap<String, Value> = HashMap::new();
    let mut fuzzy: Vec<FuzzyCandidate> = Vec::new();
    let mut seen_trimmed: HashSet<String> = HashSet::new();
    if let Some(arr) = items.as_array() {
        for item in arr {
            let raw_name = item[0].as_str().unwrap_or("");
            let lower = raw_name.to_lowercase();
            exact.entry(lower.clone()).or_insert_with(|| item[1].clone());
            let trimmed = trim_asset_name(&lower);
            if seen_trimmed.insert(trimmed.clone()) {
                let chars: Vec<char> = trimmed.chars().collect();
                let path = item[1].as_str().unwrap_or("").to_string();
                fuzzy.push(FuzzyCandidate { trimmed, chars, path });
            }
        }
    }
    NormalizedManifest { exact, fuzzy }
}

#[derive(Clone)]
pub struct CachedItems {
    items: Value,
    raw_bytes: usize,
    normalized: Arc<NormalizedManifest>,
}

pub struct ManifestStore {
    db: SharedDb,
    cache: Mutex<Cache>,
}

struct Cache {
    entries: indexmap::IndexMap<String, CachedItems>,
    bytes: usize,
    max_bytes: usize,
}

#[derive(Clone)]
pub enum Activate {
    Yes,
    No,
    Reconcile,
}

#[derive(Debug)]
pub struct StoreError(pub String);

impl From<String> for StoreError {
    fn from(s: String) -> Self {
        Self(s)
    }
}
impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self { StoreError(e.to_string()) }
}

impl From<&str> for StoreError {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}
impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

fn assert_items(items: &Value) -> Result<(), StoreError> {
    let Some(arr) = items.as_array() else {
        return Err("Asset manifest items must be an array".into());
    };
    for (i, item) in arr.iter().enumerate() {
        let Some(item) = item.as_array() else {
            return Err(format!("Invalid asset tuple at index {i}").into());
        };
        if item.len() < 2 || item.len() > 3 {
            return Err(format!("Invalid asset tuple at index {i}").into());
        }
        if item[0].as_str().is_none() || item[1].as_str().is_none() {
            return Err(format!("Invalid asset tuple strings at index {i}").into());
        }
        if item.len() == 3 && !item[2].is_null() && item[2].as_str().is_none() {
            return Err(format!("Invalid asset tuple extension at index {i}").into());
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn decode_and_validate_row(
    manifest_id: &str,
    format_version: i64,
    owner_kind: &str,
    owner_id: &str,
    content_hash: &str,
    raw_bytes: i64,
    item_count: i64,
    payload: &[u8],
) -> Result<(Value, usize), StoreError> {
    if format_version != MANIFEST_FORMAT_VERSION {
        return Err(format!("Unsupported asset manifest version: {format_version}").into());
    }
    let expected_id = manifest_id_for(owner_kind, owner_id, content_hash);
    if manifest_id != expected_id {
        return Err(format!("Asset manifest identity mismatch: {manifest_id}").into());
    }
    if raw_bytes < 2 || raw_bytes > crate::risu_save::MAX_EXPANDED_BYTES as i64 || item_count < 0 {
        return Err(format!("Asset manifest metadata out of bounds: {manifest_id}").into());
    }
    let (items, decoded_bytes) = manifest_decode_items(payload, content_hash)?;
    assert_items(&items)?;
    if (items.as_array().unwrap().len() as i64) != item_count || decoded_bytes as i64 != raw_bytes {
        return Err(format!("Asset manifest metadata mismatch: {manifest_id}").into());
    }
    Ok((items, decoded_bytes))
}

impl ManifestStore {
    pub fn new(db: SharedDb) -> Self {
        let store = Self {
            db: db.clone(),
            cache: Mutex::new(Cache { entries: indexmap::IndexMap::new(), bytes: 0, max_bytes: DEFAULT_CACHE_BYTES }),
        };
        let _ = store.db.with(|c| {
            c.execute(
                "CREATE TABLE IF NOT EXISTS asset_manifests (
                    manifest_id   TEXT    PRIMARY KEY,
                    owner_kind    TEXT    NOT NULL,
                    owner_id      TEXT    NOT NULL,
                    format_version INTEGER NOT NULL,
                    item_count    INTEGER NOT NULL,
                    content_hash  TEXT    NOT NULL,
                    raw_bytes     INTEGER NOT NULL,
                    payload       BLOB    NOT NULL,
                    created_at    INTEGER NOT NULL
                )",
                [],
            )?;
            c.execute(
                "CREATE INDEX IF NOT EXISTS idx_asset_manifests_owner
                 ON asset_manifests(owner_kind, owner_id, created_at DESC)",
                [],
            )?;
            c.execute(
                "CREATE TABLE IF NOT EXISTS asset_manifest_live (
                    owner_kind   TEXT NOT NULL,
                    owner_id     TEXT NOT NULL,
                    manifest_id  TEXT NOT NULL,
                    updated_at   INTEGER NOT NULL,
                    PRIMARY KEY(owner_kind, owner_id),
                    FOREIGN KEY(manifest_id) REFERENCES asset_manifests(manifest_id)
                )",
                [],
            )?;
            c.execute(
                "CREATE TABLE IF NOT EXISTS asset_manifest_migration (
                    owner_kind   TEXT NOT NULL,
                    owner_id     TEXT NOT NULL,
                    manifest_id  TEXT,
                    source_hash  TEXT,
                    item_count   INTEGER NOT NULL DEFAULT 0,
                    status       TEXT NOT NULL,
                    error        TEXT,
                    updated_at   INTEGER NOT NULL,
                    PRIMARY KEY(owner_kind, owner_id)
                )",
                [],
            )?;
            Ok(())
        });
        store
    }

    fn cache_insert_with_norm(&self, manifest_id: &str, items: &Value, raw_bytes: usize, normalized: Arc<NormalizedManifest>) {
        let mut cache = lock(&self.cache);
        if cache.max_bytes == 0 || raw_bytes > cache.max_bytes {
            return;
        }
        if let Some(old) = cache.entries.shift_remove(manifest_id) {
            cache.bytes = cache.bytes.saturating_sub(old.raw_bytes);
        }
        cache.bytes += raw_bytes;
        cache.entries.insert(manifest_id.to_string(), CachedItems { items: items.clone(), raw_bytes, normalized });
        while cache.bytes > cache.max_bytes && !cache.entries.is_empty() {
            if let Some((_, oldest)) = cache.entries.shift_remove_index(0) {
                cache.bytes = cache.bytes.saturating_sub(oldest.raw_bytes);
            }
        }
    }

    fn cache_insert(&self, manifest_id: &str, items: &Value, raw_bytes: usize) {
        let normalized = Arc::new(build_normalized_manifest(items));
        self.cache_insert_with_norm(manifest_id, items, raw_bytes, normalized);
    }

    fn cache_evict(&self, ids: &[String]) {
        if ids.is_empty() {
            return;
        }
        let mut cache = lock(&self.cache);
        for id in ids {
            if let Some(old) = cache.entries.shift_remove(id) {
                cache.bytes = cache.bytes.saturating_sub(old.raw_bytes);
            }
        }
    }

    fn load_items_shared_with_norm(&self, manifest_id: &str) -> Option<(Value, Arc<NormalizedManifest>)> {
        {
            let mut cache = lock(&self.cache);
            if let Some(entry) = cache.entries.shift_remove(manifest_id) {
                cache.entries.insert(manifest_id.to_string(), entry.clone());
                return Some((entry.items, entry.normalized));
            }
        }
        let row = self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT manifest_id, format_version, owner_kind, owner_id, content_hash, raw_bytes, item_count, payload
                 FROM asset_manifests WHERE manifest_id = ?",
            )?;
            let found = stmt.query_row(params![manifest_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, Vec<u8>>(7)?,
                ))
            })?;
            Ok::<_, rusqlite::Error>(found)
        }).ok()?;
        let (mid, version, kind, owner, hash, raw_bytes, count, payload) = row;
        let (items, decoded_bytes) = decode_and_validate_row(&mid, version, &kind, &owner, &hash, raw_bytes, count, &payload).ok()?;
        let normalized = Arc::new(build_normalized_manifest(&items));
        self.cache_insert_with_norm(manifest_id, &items, decoded_bytes, Arc::clone(&normalized));
        Some((items, normalized))
    }

    fn load_items_shared(&self, manifest_id: &str) -> Option<Value> {
        self.load_items_shared_with_norm(manifest_id).map(|(items, _)| items)
    }

    fn load_verified_descriptor_items(
        &self,
        manifest_id: &str,
        expected_version: Option<i64>,
        expected_count: Option<i64>,
        expected_sha256: Option<&str>,
        expected_kind: Option<&str>,
        expected_owner_id: Option<&str>,
    ) -> Result<Value, StoreError> {
        let row = self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT manifest_id, format_version, owner_kind, owner_id, content_hash, raw_bytes, item_count, payload
                 FROM asset_manifests WHERE manifest_id = ?",
            )?;
            stmt.query_row(params![manifest_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, Vec<u8>>(7)?,
                ))
            })
        }).map_err(|_| StoreError(format!("Asset manifest is unavailable or corrupt: {manifest_id}")))?;
        let (mid, version, kind, owner, hash, raw_bytes, count, payload) = row;
        let (items, decoded_bytes) = decode_and_validate_row(&mid, version, &kind, &owner, &hash, raw_bytes, count, &payload)
            .map_err(|_| StoreError(format!("Asset manifest is unavailable or corrupt: {manifest_id}")))?;
        if let Some(ev) = expected_version {
            if ev != version {
                return Err(format!("Asset manifest version mismatch: {manifest_id}").into());
            }
        }
        if let Some(ek) = expected_kind {
            if ek != kind {
                return Err(format!("Asset manifest owner kind mismatch: {manifest_id}").into());
            }
        }
        if let Some(eo) = expected_owner_id {
            if eo != owner {
                return Err(format!("Asset manifest owner id mismatch: {manifest_id}").into());
            }
        }
        if let Some(ec) = expected_count {
            if ec != count {
                return Err(format!("Asset manifest count mismatch: {manifest_id}").into());
            }
        }
        if let Some(es) = expected_sha256 {
            if es != hash {
                return Err(format!("Asset manifest hash mismatch: {manifest_id}").into());
            }
        }
        self.cache_insert(manifest_id, &items, decoded_bytes);
        Ok(Value::Array(
            items
                .as_array()
                .unwrap()
                .iter()
                .map(|item| Value::Array(item.as_array().unwrap().to_vec()))
                .collect(),
        ))
    }

    pub fn load_items(&self, manifest_id: &str) -> Option<Value> {
        let items = self.load_items_shared(manifest_id)?;
        // Structural copy: callers mutate asset arrays in place.
        Some(Value::Array(items.as_array().unwrap().iter().map(|item| Value::Array(item.as_array().unwrap().to_vec())).collect::<Vec<Value>>()))
    }

    pub fn get_live_descriptor(&self, kind: &str, owner_id: &str) -> Option<Descriptor> {
        if !is_owner_kind(kind) || owner_id.is_empty() {
            return None;
        }
        let row = self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT l.manifest_id, m.format_version, m.item_count, m.content_hash, l.owner_kind, l.owner_id
                 FROM asset_manifest_live l
                 JOIN asset_manifests m ON m.manifest_id = l.manifest_id
                 WHERE l.owner_kind = ?1 AND l.owner_id = ?2",
            )?;
            let found = stmt.query_row(params![kind, owner_id], descriptor_from_row).ok();
            Ok(found)
        }).ok()??;
        Some(row)
    }

    pub fn get_items_by_owner(&self, kind: &str, owner_id: &str) -> Option<Value> {
        let descriptor = self.get_live_descriptor(kind, owner_id)?;
        self.load_items(&descriptor.id)
    }

    fn put_manifest_tx(
        tx: &rusqlite::Transaction<'_>,
        kind: &str,
        owner_id: &str,
        items: &Value,
        activate: Activate,
        now: i64,
    ) -> Result<(Descriptor, Vec<String>, usize), StoreError> {
        assert_items(items)?;
        let count = items.as_array().unwrap().len() as i64;
        let (raw, payload, hash) = manifest_encode_items(items)?;
        let manifest_id = manifest_id_for(kind, owner_id, &hash);
        tx.execute(
            "INSERT OR IGNORE INTO asset_manifests
             (manifest_id, owner_kind, owner_id, format_version, item_count, content_hash, raw_bytes, payload, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![manifest_id, kind, owner_id, MANIFEST_FORMAT_VERSION, count, hash, raw.len() as i64, payload, now],
        )?;
        let found = tx.query_row(
            "SELECT manifest_id, format_version, owner_kind, owner_id, content_hash, raw_bytes, item_count, payload
             FROM asset_manifests WHERE manifest_id = ?",
            params![manifest_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, Vec<u8>>(7)?,
                ))
            },
        )?;
        let (_, s_version, s_kind, s_owner, s_hash, raw_bytes, s_count, s_payload) = found;
        decode_and_validate_row(&manifest_id, s_version, &s_kind, &s_owner, &s_hash, raw_bytes, s_count, &s_payload)?;
        if s_kind != kind || s_owner != owner_id || s_hash != hash {
            return Err(format!("Asset manifest owner mismatch: {manifest_id}").into());
        }
        let mut stale = Vec::new();
        let mut live_unchanged = None;
        match activate {
            Activate::Reconcile => {
                let live = tx
                    .query_row(
                        "SELECT l.manifest_id, m.format_version, m.item_count, m.content_hash, l.owner_kind, l.owner_id
                         FROM asset_manifest_live l
                         JOIN asset_manifests m ON m.manifest_id = l.manifest_id
                         WHERE l.owner_kind = ?1 AND l.owner_id = ?2",
                        params![kind, owner_id],
                        descriptor_from_row,
                    )
                    .ok();
                if live.as_ref().map(|l| l.id.as_str()) == Some(manifest_id.as_str()) {
                    live_unchanged = live;
                } else {
                    stale = Self::activate_tx(tx, kind, owner_id, &manifest_id, now)?;
                }
            }
            Activate::Yes => {
                stale = Self::activate_tx(tx, kind, owner_id, &manifest_id, now)?;
            }
            Activate::No => {}
        }
        if live_unchanged.is_none() {
            tx.execute(
                "INSERT INTO asset_manifest_migration
                 (owner_kind, owner_id, manifest_id, source_hash, item_count, status, error, updated_at)
                 VALUES (?, ?, ?, ?, ?, 'verified', NULL, ?)
                 ON CONFLICT(owner_kind, owner_id) DO UPDATE SET
                   manifest_id = excluded.manifest_id, source_hash = excluded.source_hash,
                   item_count = excluded.item_count, status = excluded.status,
                   error = excluded.error, updated_at = excluded.updated_at",
                params![kind, owner_id, manifest_id, hash, count, now],
            )?;
        }
        let descriptor = live_unchanged.unwrap_or(Descriptor {
            id: manifest_id,
            version: MANIFEST_FORMAT_VERSION,
            count,
            sha256: hash,
            owner_kind: Some(kind.to_string()),
            owner_id: Some(owner_id.to_string()),
        });
        Ok((descriptor, stale, raw.len()))
    }

    pub fn put_manifest(
        &self,
        kind: &str,
        owner_id: &str,
        items: &Value,
        activate: Activate,
    ) -> Result<Descriptor, StoreError> {
        if !is_owner_kind(kind) {
            return Err(format!("Unsupported asset manifest owner kind: {kind}").into());
        }
        if owner_id.is_empty() {
            return Err("Asset manifest owner id is required".into());
        }
        assert_items(items)?;
        let now = crate::state::now_ms() as i64;
        let (descriptor, stale_ids, raw_len) = self.db.with(|c| {
            let tx = c.transaction()?;
            match Self::put_manifest_tx(&tx, kind, owner_id, items, activate, now) {
                Ok(out) => {
                    tx.commit()?;
                    Ok(Ok(out))
                }
                Err(err) => Ok(Err(err)),
            }
        })??;
        self.cache_evict(&stale_ids);
        self.cache_insert(&descriptor.id, items, raw_len);
        Ok(descriptor)
    }

    fn activate_tx(
        tx: &rusqlite::Transaction<'_>,
        kind: &str,
        owner_id: &str,
        manifest_id: &str,
        now: i64,
    ) -> rusqlite::Result<Vec<String>> {
        tx.execute(
            "INSERT INTO asset_manifest_live(owner_kind, owner_id, manifest_id, updated_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(owner_kind, owner_id) DO UPDATE SET
               manifest_id = excluded.manifest_id, updated_at = excluded.updated_at",
            params![kind, owner_id, manifest_id, now],
        )?;
        let stale: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT manifest_id FROM asset_manifests
                 WHERE owner_kind = ?1 AND owner_id = ?2 AND manifest_id != ?3",
            )?;
            let rows = stmt.query_map(params![kind, owner_id, manifest_id], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        tx.execute(
            "DELETE FROM asset_manifests
             WHERE owner_kind = ?1 AND owner_id = ?2 AND manifest_id != ?3",
            params![kind, owner_id, manifest_id],
        )?;
        Ok(stale)
    }

    #[cfg(test)]
    fn activate(&self, kind: &str, owner_id: &str, manifest_id: &str, now: i64) -> rusqlite::Result<()> {
        let stale = self.db.with(|c| {
            let tx = c.transaction()?;
            let stale = Self::activate_tx(&tx, kind, owner_id, manifest_id, now)?;
            tx.commit()?;
            Ok(stale)
        })?;
        self.cache_evict(&stale);
        Ok(())
    }

    pub fn get_page(
        &self,
        manifest_id: &str,
        offset: i64,
        limit: i64,
        search: &str,
    ) -> Option<Value> {
        let items = self.load_items_shared(manifest_id)?;
        let items = items.as_array()?;
        let safe_offset = offset.max(0) as usize;
        let safe_limit = limit.clamp(1, 500) as usize;
        let query = search.to_lowercase();
        let filtered: Vec<&Value> = if query.is_empty() {
            items.iter().collect()
        } else {
            items
                .iter()
                .filter(|item| item[0].as_str().unwrap_or("").to_lowercase().contains(&query))
                .collect()
        };
        let total = filtered.len();
        let page: Vec<Value> = filtered
            .iter()
            .skip(safe_offset)
            .take(safe_limit)
            .map(|item| item.as_array().unwrap().to_vec().into())
            .collect();
        Some(serde_json::json!({
            "total": total,
            "offset": safe_offset,
            "limit": safe_limit,
            "items": page,
        }))
    }

    /// resolveNames: exact then trimmed fuzzy (banded early-exit Levenshtein).
    pub fn resolve_names(
        &self,
        owners: &[Value],
        names: &[String],
        max_distance: u32,
    ) -> (Value, Vec<String>) {
        if names.is_empty() {
            return (Value::Object(serde_json::Map::new()), Vec::new());
        }
        let mut unique_wanted: Vec<String> = Vec::with_capacity(names.len());
        let mut seen_wanted: HashSet<String> = HashSet::with_capacity(names.len());
        for n in names {
            let lower = n.to_lowercase();
            if seen_wanted.insert(lower.clone()) {
                unique_wanted.push(lower);
            }
        }
        let mut resolved: serde_json::Map<String, Value> = serde_json::Map::new();
        let mut fuzzy_names = Vec::new();
        let mut loaded_owners: Vec<(Arc<NormalizedManifest>, bool)> = Vec::new();
        for owner in owners {
            let mut loaded = owner
                .get("manifestId")
                .and_then(|v| v.as_str())
                .and_then(|id| self.load_items_shared_with_norm(id));
            if loaded.is_none() {
                if let Some((kind, id)) = owner.get("kind").and_then(|v| v.as_str()).zip(owner.get("ownerId").and_then(|v| v.as_str())) {
                    if let Some(d) = self.get_live_descriptor(kind, id) {
                        loaded = self.load_items_shared_with_norm(&d.id);
                    }
                }
            }
            let Some((_, norm)) = loaded else { continue };
            let fuzzy = owner.get("fuzzy").and_then(|v| v.as_bool()).unwrap_or(true);
            for key in &unique_wanted {
                if !resolved.contains_key(key) {
                    if let Some(val) = norm.exact.get(key) {
                        resolved.insert(key.clone(), val.clone());
                    }
                }
            }
            loaded_owners.push((norm, fuzzy));
            if resolved.len() >= unique_wanted.len() {
                break;
            }
        }
        let unresolved: Vec<&String> = unique_wanted.iter().filter(|k| !resolved.contains_key(*k)).collect();
        if !unresolved.is_empty() {
            let ceiling = max_distance as usize;
            let mut seen_candidates: HashSet<&str> = HashSet::new();
            let mut fuzzy_candidates: Vec<&FuzzyCandidate> = Vec::new();
            for (norm, fuzzy) in &loaded_owners {
                if !*fuzzy {
                    continue;
                }
                for cand in &norm.fuzzy {
                    if seen_candidates.insert(cand.trimmed.as_str()) {
                        fuzzy_candidates.push(cand);
                    }
                }
            }
            let mut prev = Vec::new();
            let mut curr = Vec::new();
            for name in unresolved {
                let trimmed_name = trim_asset_name(name);
                let trimmed_chars: Vec<char> = trimmed_name.chars().collect();
                let mut best_distance = usize::MAX;
                let mut best_path = String::new();
                for cand in &fuzzy_candidates {
                    let cutoff = if best_distance == usize::MAX {
                        ceiling
                    } else {
                        ceiling.min(best_distance - 1)
                    };
                    if cand.chars.len().abs_diff(trimmed_chars.len()) > cutoff {
                        continue;
                    }
                    if let Some(distance) = bounded_levenshtein(&trimmed_chars, &cand.chars, cutoff, &mut prev, &mut curr) {
                        best_distance = distance;
                        best_path = cand.path.clone();
                        if best_distance == 0 {
                            break;
                        }
                    }
                }
                if !best_path.is_empty() && best_distance <= ceiling {
                    resolved.insert(name.clone(), Value::String(best_path));
                    fuzzy_names.push(name.clone());
                }
            }
        }
        (Value::Object(resolved), fuzzy_names)
    }

    pub fn apply_operations(
        &self,
        kind: &str,
        owner_id: &str,
        expected_manifest_id: Option<&str>,
        operations: &Value,
    ) -> Result<Descriptor, StoreError> {
        if !is_owner_kind(kind) {
            return Err(format!("Unsupported asset manifest owner kind: {kind}").into());
        }
        if owner_id.is_empty() {
            return Err(format!("Asset manifest owner not found: {kind}/{owner_id}").into());
        }
        let Some(ops) = operations.as_array() else {
            return Err("Asset manifest operations must contain 1-1000 entries".into());
        };
        if ops.is_empty() || ops.len() > 1000 {
            return Err("Asset manifest operations must contain 1-1000 entries".into());
        }
        let now = crate::state::now_ms() as i64;
        let (descriptor, stale_ids, next_val, raw_len) = self.db.with(|c| {
            let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let run = (|| -> Result<(Descriptor, Vec<String>, Value, usize), StoreError> {
                let current = tx
                    .query_row(
                        "SELECT l.manifest_id, m.format_version, m.item_count, m.content_hash, l.owner_kind, l.owner_id
                         FROM asset_manifest_live l
                         JOIN asset_manifests m ON m.manifest_id = l.manifest_id
                         WHERE l.owner_kind = ?1 AND l.owner_id = ?2",
                        params![kind, owner_id],
                        descriptor_from_row,
                    )
                    .map_err(|_| StoreError(format!("Asset manifest owner not found: {kind}/{owner_id}")))?;
                if let Some(expected) = expected_manifest_id {
                    if expected != current.id {
                        return Err(format!("Asset manifest revision conflict: {}", current.id).into());
                    }
                }
                let row = tx
                    .query_row(
                        "SELECT manifest_id, format_version, owner_kind, owner_id, content_hash, raw_bytes, item_count, payload
                         FROM asset_manifests WHERE manifest_id = ?",
                        params![&current.id],
                        |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, String>(4)?,
                                r.get::<_, i64>(5)?,
                                r.get::<_, i64>(6)?,
                                r.get::<_, Vec<u8>>(7)?,
                            ))
                        },
                    )
                    .map_err(|_| StoreError(format!("Asset manifest payload not found: {}", current.id)))?;
                let (mid, version, r_kind, r_owner, hash, raw_bytes, count, payload) = row;
                let (source, _) = decode_and_validate_row(&mid, version, &r_kind, &r_owner, &hash, raw_bytes, count, &payload)
                    .map_err(|_| StoreError(format!("Asset manifest payload not found: {}", current.id)))?;
                let Some(source_arr) = source.as_array() else {
                    return Err(StoreError(format!("Asset manifest payload is malformed: {}", current.id)));
                };
                let mut next = source_arr.to_vec();
                for operation in ops {
                    let op_type = operation.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if op_type == "append" {
                        let item = operation.get("item").cloned().unwrap_or(Value::Array(Vec::new()));
                        assert_items(&serde_json::json!([item.clone()]))?;
                        next.push(item);
                        continue;
                    }
                    let index = operation
                        .get("index")
                        .and_then(|v| v.as_f64())
                        .map(|f| f.trunc() as i64)
                        .unwrap_or(i64::MIN);
                    let limit = if op_type == "insert" { next.len() as i64 + 1 } else { next.len() as i64 };
                    if index < 0 || index >= limit {
                        return Err(format!("Invalid asset manifest operation index: {}", operation.get("index").unwrap_or(&Value::Null)).into());
                    }
                    let index = index as usize;
                    if op_type == "insert" {
                        let item = operation.get("item").cloned().unwrap_or(Value::Array(Vec::new()));
                        assert_items(&serde_json::json!([item.clone()]))?;
                        next.insert(index, item);
                    } else if op_type == "remove" {
                        next.remove(index);
                    } else if op_type == "rename" {
                        let name = operation.get("name").and_then(|v| v.as_str()).ok_or_else(|| StoreError(format!("Invalid rename operation at index: {index}")))?;
                        if let Some(tuple) = next[index].as_array_mut() {
                            if !tuple.is_empty() {
                                tuple[0] = Value::String(name.to_string());
                            }
                        }
                    } else if op_type == "replace" {
                        let item = operation.get("item").cloned().unwrap_or(Value::Array(Vec::new()));
                        assert_items(&serde_json::json!([item.clone()]))?;
                        next[index] = item;
                    } else {
                        return Err(format!("Unsupported asset manifest operation: {op_type}").into());
                    }
                }
                let next_val = Value::Array(next);
                let (descriptor, stale_ids, raw_len) = Self::put_manifest_tx(&tx, kind, owner_id, &next_val, Activate::Yes, now)?;
                Ok((descriptor, stale_ids, next_val, raw_len))
            })();
            match run {
                Ok(out) => {
                    tx.commit()?;
                    Ok(Ok(out))
                }
                Err(err) => Ok(Err(err)),
            }
        })??;
        self.cache_evict(&stale_ids);
        self.cache_insert(&descriptor.id, &next_val, raw_len);
        Ok(descriptor)
    }

    pub fn verify_manifest(&self, manifest_id: &str) -> Value {
        let row = self.db.with(|c| {
            let mut stmt = c.prepare(
                "SELECT manifest_id, format_version, owner_kind, owner_id, content_hash, raw_bytes, item_count, payload
                 FROM asset_manifests WHERE manifest_id = ?",
            )?;
            let found = stmt.query_row(params![manifest_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, i64>(5)?, r.get::<_, i64>(6)?, r.get::<_, Vec<u8>>(7)?))
            })?;
            Ok(found)
        }).ok();
        let Some((mid, version, kind, owner, hash, raw_bytes, count, payload)) = row else {
            return serde_json::json!({ "ok": false, "error": "not-found" });
        };
        match decode_and_validate_row(&mid, version, &kind, &owner, &hash, raw_bytes, count, &payload) {
            Ok((items, decoded_bytes)) => serde_json::json!({
                "ok": true,
                "manifestId": mid,
                "version": version,
                "ownerKind": kind,
                "ownerId": owner,
                "count": items.as_array().unwrap().len(),
                "sha256": hash,
                "rawBytes": decoded_bytes,
            }),
            Err(e) => serde_json::json!({ "ok": false, "manifestId": mid, "error": e.to_string() }),
        }
    }

    pub fn record_migration_failure(&self, kind: &str, owner_id: &str, error: &str) {
        let now = crate::state::now_ms() as i64;
        let _ = self.db.with(|c| {
            c.execute(
                "INSERT INTO asset_manifest_migration
                 (owner_kind, owner_id, manifest_id, source_hash, item_count, status, error, updated_at)
                 VALUES (?, ?, NULL, NULL, 0, 'failed', ?, ?)
                 ON CONFLICT(owner_kind, owner_id) DO UPDATE SET
                   manifest_id = excluded.manifest_id, source_hash = excluded.source_hash,
                   item_count = excluded.item_count, status = excluded.status,
                   error = excluded.error, updated_at = excluded.updated_at",
                params![kind, owner_id, error, now],
            )?;
            Ok(())
        });
    }

    pub fn list_migration_state(&self) -> Vec<Value> {
        self.db
            .with(|c| {
                let mut stmt = c.prepare(
                    "SELECT owner_kind, owner_id, manifest_id, source_hash, item_count, status, error, updated_at
                     FROM asset_manifest_migration ORDER BY owner_kind, owner_id",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok(serde_json::json!({
                        "ownerKind": r.get::<_, String>(0)?,
                        "ownerId": r.get::<_, String>(1)?,
                        "manifestId": r.get::<_, Option<String>>(2)?,
                        "sourceHash": r.get::<_, Option<String>>(3)?,
                        "itemCount": r.get::<_, i64>(4)?,
                        "status": r.get::<_, String>(5)?,
                        "error": r.get::<_, Option<String>>(6)?,
                        "updatedAt": r.get::<_, i64>(7)?,
                    }))
                })?;
                Ok(rows.filter_map(|r| r.ok()).collect())
            })
            .unwrap_or_default()
    }

    pub fn list_live_descriptors(&self) -> Vec<Descriptor> {
        self.db
            .with(|c| {
                let mut stmt = c.prepare(
                    "SELECT l.manifest_id, m.format_version, m.item_count, m.content_hash, l.owner_kind, l.owner_id
                     FROM asset_manifest_live l
                     JOIN asset_manifests m ON m.manifest_id = l.manifest_id
                     ORDER BY l.owner_kind, l.owner_id",
                )?;
                let rows = stmt.query_map([], descriptor_from_row)?;
                Ok(rows.filter_map(|r| r.ok()).collect())
            })
            .unwrap_or_default()
    }

    pub fn stats(&self) -> Value {
        let (cache_entries, cache_bytes) = {
            let cache = lock(&self.cache);
            (cache.entries.len(), cache.bytes)
        };
        self.db
            .with(|c| {
                let (count, items, raw_bytes, stored_bytes): (i64, i64, i64, i64) = c.query_row(
                    "SELECT COUNT(*), COALESCE(SUM(item_count),0), COALESCE(SUM(raw_bytes),0), COALESCE(SUM(LENGTH(payload)),0) FROM asset_manifests",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?;
                let live: i64 = c.query_row("SELECT COUNT(*) FROM asset_manifest_live", [], |r| r.get(0))?;
                Ok(serde_json::json!({
                    "manifests": count,
                    "liveManifests": live,
                    "items": items,
                    "rawBytes": raw_bytes,
                    "storedBytes": stored_bytes,
                    "cacheEntries": cache_entries,
                    "cacheRawBytes": cache_bytes,
                }))
            })
            .unwrap_or(Value::Null)
    }
}

fn unique_owner_id(seen: &mut HashSet<String>, base_id: &str, index: usize) -> String {
    let mut candidate = base_id.to_string();
    if seen.contains(&candidate) {
        candidate = format!("{base_id}#dup-{index}");
        let mut n = 1;
        while seen.contains(&candidate) {
            candidate = format!("{base_id}#dup-{index}-{n}");
            n += 1;
        }
    }
    seen.insert(candidate.clone());
    candidate
}

pub fn strip_asset_manifests(
    _db: &Db,
    store: &ManifestStore,
    db_obj: &Value,
    activate: Activate,
) -> Result<(Value, Vec<Descriptor>), StoreError> {
    let Some(map) = db_obj.as_object() else {
        return Ok((db_obj.clone(), Vec::new()));
    };
    let mut out = map.clone();
    let mut migrated: Vec<Descriptor> = Vec::new();

    let put_canonical = |kind: &str, owner_id: &str, items: &Value| -> Result<Descriptor, StoreError> {
        store.put_manifest(kind, owner_id, items, activate.clone())
    };

    if let Some(modules) = out.get("modules").and_then(|m| m.as_array()).cloned() {
        let mut seen = HashSet::new();
        let mut next_modules = Vec::new();
        for (index, module) in modules.iter().enumerate() {
            if module.get("assets").and_then(|a| a.as_array()).map(|a| a.is_empty()).unwrap_or(true) {
                next_modules.push(module.clone());
                continue;
            }
            let owner_id = unique_owner_id(&mut seen, &module_owner_id(module, index), index);
            let descriptor = match put_canonical("module", &owner_id, &module["assets"]) {
                Ok(d) => d,
                Err(e) => {
                    store.record_migration_failure("module", &owner_id, &e.to_string());
                    return Err(e);
                }
            };
            let mut next = module.as_object().unwrap().clone();
            next.insert("assetManifest".into(), descriptor.to_value());
            next.remove("assets");
            migrated.push(descriptor);
            next_modules.push(Value::Object(next));
        }
        out.insert("modules".into(), Value::Array(next_modules));
    }

    if let Some(characters) = out.get("characters").and_then(|m| m.as_array()).cloned() {
        let mut seen = HashSet::new();
        let mut next_characters = Vec::new();
        for (index, character) in characters.iter().enumerate() {
            if character.get("additionalAssets").and_then(|a| a.as_array()).map(|a| a.is_empty()).unwrap_or(true) {
                next_characters.push(character.clone());
                continue;
            }
            let owner_id = unique_owner_id(&mut seen, &character_owner_id(character, index), index);
            let descriptor = match put_canonical("character", &owner_id, &character["additionalAssets"]) {
                Ok(d) => d,
                Err(e) => {
                    store.record_migration_failure("character", &owner_id, &e.to_string());
                    return Err(e);
                }
            };
            let mut next = character.as_object().unwrap().clone();
            next.insert("additionalAssetManifest".into(), descriptor.to_value());
            next.remove("additionalAssets");
            migrated.push(descriptor);
            next_characters.push(Value::Object(next));
        }
        out.insert("characters".into(), Value::Array(next_characters));
    }

    if let Some(personas) = out.get("personas").and_then(|m| m.as_array()).cloned() {
        let mut seen = HashSet::new();
        let mut next_personas = Vec::new();
        for (index, persona) in personas.iter().enumerate() {
            let embedded = persona.get("embeddedModule");
            if embedded.and_then(|e| e.get("assets").and_then(|a| a.as_array()).map(|a| a.is_empty())).unwrap_or(true) {
                next_personas.push(persona.clone());
                continue;
            }
            let owner_id = unique_owner_id(&mut seen, &persona_owner_id(persona, index), index);
            let descriptor = match put_canonical("persona-module", &owner_id, &embedded.unwrap()["assets"]) {
                Ok(d) => d,
                Err(e) => {
                    store.record_migration_failure("persona-module", &owner_id, &e.to_string());
                    return Err(e);
                }
            };
            let mut next_embedded = embedded.unwrap().as_object().unwrap().clone();
            next_embedded.insert("assetManifest".into(), descriptor.to_value());
            next_embedded.remove("assets");
            let mut next = persona.as_object().unwrap().clone();
            next.insert("embeddedModule".into(), Value::Object(next_embedded));
            migrated.push(descriptor);
            next_personas.push(Value::Object(next));
        }
        out.insert("personas".into(), Value::Array(next_personas));
    }

    Ok((Value::Object(out), migrated))
}

fn load_descriptor_items_with_kind(
    store: &ManifestStore,
    descriptor: &Value,
    slot_kind: Option<&str>,
) -> Result<Value, StoreError> {
    let id = descriptor
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("Asset manifest descriptor is missing an id")?;
    let expected_version = match descriptor.get("version") {
        None => None,
        Some(v) => Some(v.as_i64().ok_or_else(|| StoreError(format!("Asset manifest version mismatch: {id}")))?),
    };
    let expected_count = match descriptor.get("count") {
        None => None,
        Some(v) => Some(v.as_i64().ok_or_else(|| StoreError(format!("Asset manifest count mismatch: {id}")))?),
    };
    let expected_sha256 = match descriptor.get("sha256") {
        None => None,
        Some(v) => Some(v.as_str().ok_or_else(|| StoreError(format!("Asset manifest hash mismatch: {id}")))?),
    };
    let descriptor_kind = match descriptor.get("ownerKind") {
        None => None,
        Some(v) => Some(v.as_str().ok_or_else(|| StoreError(format!("Asset manifest owner kind mismatch: {id}")))?),
    };
    if let (Some(sk), Some(dk)) = (slot_kind, descriptor_kind) {
        if sk != dk {
            return Err(format!("Asset manifest owner kind mismatch: {id}").into());
        }
    }
    let expected_kind = slot_kind.or(descriptor_kind);
    let expected_owner_id = match descriptor.get("ownerId") {
        None => None,
        Some(v) => Some(v.as_str().ok_or_else(|| StoreError(format!("Asset manifest owner id mismatch: {id}")))?),
    };
    store.load_verified_descriptor_items(
        id,
        expected_version,
        expected_count,
        expected_sha256,
        expected_kind,
        expected_owner_id,
    )
}

#[cfg(test)]
fn load_descriptor_items(store: &ManifestStore, descriptor: &Value) -> Result<Value, StoreError> {
    load_descriptor_items_with_kind(store, descriptor, None)
}

pub fn hydrate_asset_manifests(store: &ManifestStore, db_obj: &Value) -> Result<Value, StoreError> {
    let Some(map) = db_obj.as_object() else { return Ok(db_obj.clone()) };
    let mut out = map.clone();
    if let Some(modules) = out.get("modules").and_then(|m| m.as_array()).cloned() {
        let mut next_modules = Vec::new();
        for module in modules {
            if let (Some(descriptor), Some(mut next)) = (
                module.get("assetManifest").filter(|v| v.is_object()),
                module.as_object().cloned(),
            ) {
                next.insert("assets".into(), load_descriptor_items_with_kind(store, descriptor, Some("module"))?);
                next.remove("assetManifest");
                next_modules.push(Value::Object(next));
            } else {
                next_modules.push(module);
            }
        }
        out.insert("modules".into(), Value::Array(next_modules));
    }
    if let Some(characters) = out.get("characters").and_then(|m| m.as_array()).cloned() {
        let mut next_characters = Vec::new();
        for character in characters {
            if let (Some(descriptor), Some(mut next)) = (
                character.get("additionalAssetManifest").filter(|v| v.is_object()),
                character.as_object().cloned(),
            ) {
                next.insert("additionalAssets".into(), load_descriptor_items_with_kind(store, descriptor, Some("character"))?);
                next.remove("additionalAssetManifest");
                next_characters.push(Value::Object(next));
            } else {
                next_characters.push(character);
            }
        }
        out.insert("characters".into(), Value::Array(next_characters));
    }
    if let Some(personas) = out.get("personas").and_then(|m| m.as_array()).cloned() {
        let mut next_personas = Vec::new();
        for persona in personas {
            if let (Some(embedded), Some(mut next)) = (
                persona.get("embeddedModule").filter(|e| e.get("assetManifest").is_some_and(Value::is_object)),
                persona.as_object().cloned(),
            ) {
                let descriptor = embedded.get("assetManifest").unwrap();
                let mut next_embedded = embedded.as_object().unwrap().clone();
                next_embedded.insert("assets".into(), load_descriptor_items_with_kind(store, descriptor, Some("persona-module"))?);
                next_embedded.remove("assetManifest");
                next.insert("embeddedModule".into(), Value::Object(next_embedded));
                next_personas.push(Value::Object(next));
            } else {
                next_personas.push(persona);
            }
        }
        out.insert("personas".into(), Value::Array(next_personas));
    }
    Ok(Value::Object(out))
}

pub fn asset_manifest_summary(db_obj: &Value) -> Value {
    let mut descriptors = Vec::new();
    let mut items = 0usize;
    for module in db_obj.get("modules").and_then(|m| m.as_array()).unwrap_or(&Vec::new()) {
        if let Some(descriptor) = module.get("assetManifest") {
            items += descriptor.get("count").and_then(|c| c.as_i64()).unwrap_or(0).max(0) as usize;
            descriptors.push(descriptor.clone());
        }
    }
    for character in db_obj.get("characters").and_then(|m| m.as_array()).unwrap_or(&Vec::new()) {
        if let Some(descriptor) = character.get("additionalAssetManifest") {
            items += descriptor.get("count").and_then(|c| c.as_i64()).unwrap_or(0).max(0) as usize;
            descriptors.push(descriptor.clone());
        }
    }
    for persona in db_obj.get("personas").and_then(|m| m.as_array()).unwrap_or(&Vec::new()) {
        if let Some(descriptor) = persona.get("embeddedModule").and_then(|e| e.get("assetManifest")) {
            items += descriptor.get("count").and_then(|c| c.as_i64()).unwrap_or(0).max(0) as usize;
            descriptors.push(descriptor.clone());
        }
    }
    serde_json::json!({
        "manifests": descriptors.len(),
        "items": items,
        "descriptors": descriptors,
    })
}

pub struct LossOwner {
    pub kind: &'static str,
    pub owner_id: String,
    pub index: usize,
}

pub fn find_asset_manifest_loss_owners(prev_db: &Value, next_db: &Value) -> Vec<LossOwner> {
    let mut losses = Vec::new();
    let check = |kind: &'static str,
                 prev_list: Option<&Value>,
                 next_list: Option<&Value>,
                 owner_id_of: fn(&Value, usize) -> String,
                 has_descriptor: fn(&Value) -> bool,
                 has_inline: fn(&Value) -> bool,
                 losses: &mut Vec<LossOwner>| {
        let (Some(prev), Some(next)) = (
            prev_list.and_then(Value::as_array),
            next_list.and_then(Value::as_array),
        ) else {
            return;
        };
        let prev_ids: HashSet<String> = prev
            .iter()
            .enumerate()
            .filter(|(_, owner)| has_descriptor(owner))
            .map(|(i, owner)| owner_id_of(owner, i))
            .collect();
        if prev_ids.is_empty() {
            return;
        }
        for (i, owner) in next.iter().enumerate() {
            if owner.as_object().is_none() {
                continue;
            }
            let id = owner_id_of(owner, i);
            if prev_ids.contains(&id) && !has_descriptor(owner) && !has_inline(owner) {
                losses.push(LossOwner { kind, owner_id: id, index: i });
            }
        }
    };
    check(
        "module",
        prev_db.get("modules"),
        next_db.get("modules"),
        module_owner_id,
        |m| m.get("assetManifest").is_some_and(Value::is_object),
        |m| m.get("assets").and_then(|a| a.as_array()).is_some(),
        &mut losses,
    );
    check(
        "character",
        prev_db.get("characters"),
        next_db.get("characters"),
        character_owner_id,
        |c| c.get("additionalAssetManifest").is_some_and(Value::is_object),
        |c| c.get("additionalAssets").and_then(|a| a.as_array()).is_some(),
        &mut losses,
    );
    check(
        "persona",
        prev_db.get("personas"),
        next_db.get("personas"),
        persona_owner_id,
        |p| p.get("embeddedModule").and_then(|e| e.get("assetManifest")).is_some_and(Value::is_object),
        |p| p.get("embeddedModule").and_then(|e| e.get("assets").and_then(|a| a.as_array())).is_some(),
        &mut losses,
    );
    losses
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn trim_and_distance() {
        assert_eq!(trim_asset_name("Cat - Girl.png"), "CatGirl");
        assert_eq!(trim_asset_name("a.webp"), "a");
        assert_eq!(trim_asset_name("a+b(c) #1.webp"), "abc1");
        assert_eq!(trim_asset_name("CatGirl"), "CatGirl");
        assert_eq!(string_distance("kitten", "sitting"), 3);
    }

    #[test]
    fn put_get_resolve() {
        let dir = std::env::temp_dir().join(format!("prust-manifests-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::open_db(&dir).unwrap());
        let store = ManifestStore::new(db.clone());
        let items = serde_json::json!([["cat girl.png", "assets/cat.png", null], ["dog.webp", "assets/dog.webp"]]);
        let descriptor = store.put_manifest("module", "mod1", &items, Activate::Yes).unwrap();
        assert_eq!(descriptor.count, 2);
        let loaded = store.load_items(&descriptor.id).unwrap();
        assert_eq!(loaded, items);
        let page = store.get_page(&descriptor.id, 0, 10, "dog").unwrap();
        assert_eq!(page["total"], 1);
        let owners = serde_json::json!([{ "manifestId": descriptor.id }]);
        let (resolved, fuzzy) = store.resolve_names(owners.as_array().unwrap(), &["cat girl".to_string()], 4);
        assert_eq!(resolved["cat girl"], "assets/cat.png");
        assert_eq!(fuzzy, vec!["cat girl".to_string()]);
        // strip + hydrate round trip
        let db_obj = serde_json::json!({
            "modules": [{ "id": "mod1", "assets": [["a", "b"]] }],
            "characters": [],
        });
        let (stripped, migrated) = strip_asset_manifests(&db, &store, &db_obj, Activate::Yes).unwrap();
        assert!(stripped["modules"][0]["assetManifest"]["id"].is_string());
        assert_eq!(migrated.len(), 1);
        let hydrated = hydrate_asset_manifests(&store, &stripped).unwrap();
        assert_eq!(hydrated["modules"][0]["assets"], serde_json::json!([["a", "b"]]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_activate_and_stats_do_not_deadlock_and_cache_bytes_stay_exact() {
        let dir = std::env::temp_dir().join(format!("prust-man-conc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::open_db(&dir).unwrap());
        let store = Arc::new(ManifestStore::new(db));
        let d1 = store
            .put_manifest("module", "m1", &serde_json::json!([["a", "b"]]), Activate::Yes)
            .unwrap();
        let d2 = store
            .put_manifest("module", "m1", &serde_json::json!([["c", "d"]]), Activate::No)
            .unwrap();

        let mut handles = Vec::new();
        for t in 0..4 {
            let store = store.clone();
            let id1 = d1.id.clone();
            let id2 = d2.id.clone();
            handles.push(std::thread::spawn(move || {
                for i in 0..50 {
                    let target = if (t + i) % 2 == 0 { &id1 } else { &id2 };
                    let _ = store.activate("module", "m1", target, (i + 1) as i64);
                    let st = store.stats();
                    assert!(st["manifests"].is_number());
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        // Evicting remaining entry brings cacheRawBytes down cleanly to 0 (no leak).
        let live = store.get_live_descriptor("module", "m1").unwrap();
        store.cache_evict(&[live.id.clone(), d1.id.clone(), d2.id.clone()]);
        assert_eq!(store.stats()["cacheRawBytes"], 0);
        // Non-array loss check must not panic.
        assert!(find_asset_manifest_loss_owners(
            &serde_json::json!({ "modules": Value::Null }),
            &serde_json::json!({ "modules": {} }),
        ).is_empty());
        // Mismatched ownerKind fails descriptor hydration.
        let bad = serde_json::json!({
            "id": live.id, "version": 1, "count": 1, "sha256": live.sha256,
            "ownerKind": "character", "ownerId": "m1"
        });
        assert!(load_descriptor_items(&store, &bad).is_err());

        // Null descriptors must be ignored in hydrate_asset_manifests and find_asset_manifest_loss_owners.
        let db_nulls = serde_json::json!({
            "modules": [{ "id": "m-null", "assetManifest": null }],
            "characters": [{ "chaId": "c-null", "additionalAssetManifest": null }],
            "personas": [{ "id": "p-null", "embeddedModule": { "assetManifest": null } }]
        });
        let hydrated = hydrate_asset_manifests(&store, &db_nulls).unwrap();
        assert!(hydrated["modules"][0]["assetManifest"].is_null());
        assert!(find_asset_manifest_loss_owners(&db_nulls, &serde_json::json!({})).is_empty());

        // Corrupt/unreadable manifest payload fails closed in apply_operations rather than resetting to empty.
        store.cache_evict(std::slice::from_ref(&live.id));
        store.db.with(|c| {
            c.execute("UPDATE asset_manifests SET payload = X'deadbeef' WHERE manifest_id = ?1", params![live.id])?;
            Ok(())
        }).unwrap();
        let err = store.apply_operations(
            "module",
            "m1",
            None,
            &serde_json::json!([{ "type": "append", "item": ["extra.png", "p", "png"] }]),
        );
        assert!(err.is_err(), "apply_operations must fail closed when manifest payload cannot be loaded");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bounded_levenshtein_matches_string_distance_within_cutoff() {
        let pairs = [
            ("", ""),
            ("", "abc"),
            ("abc", ""),
            ("kitten", "sitting"),
            ("flaw", "lawn"),
            ("abcdef", "azced"),
            ("same", "same"),
            ("catgirl", "catgril"),
        ];
        let mut prev = Vec::new();
        let mut curr = Vec::new();
        for (a, b) in pairs {
            let av: Vec<char> = a.chars().collect();
            let bv: Vec<char> = b.chars().collect();
            let full = string_distance(a, b);
            for cutoff in 0..=8 {
                let got = bounded_levenshtein(&av, &bv, cutoff, &mut prev, &mut curr);
                let expected = (full <= cutoff).then_some(full);
                assert_eq!(got, expected, "pair=({a},{b}) cutoff={cutoff}");
            }
        }
    }

    #[test]
    fn hydrate_enforces_kind_without_owner_kind_rejects_null_fields_and_bounds_raw_bytes() {
        let dir = std::env::temp_dir().join(format!("prust-man-hard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Arc::new(crate::db::open_db(&dir).unwrap());
        let store = ManifestStore::new(db.clone());
        let mod_desc = store
            .put_manifest("module", "m1", &serde_json::json!([["a.png", "p/a"]]), Activate::Yes)
            .unwrap();

        // Omitting ownerKind still enforces slot kind ("character" != "module").
        let cross_kind = serde_json::json!({
            "characters": [{
                "chaId": "c1",
                "additionalAssetManifest": {
                    "id": mod_desc.id,
                    "version": 1,
                    "count": 1,
                    "sha256": mod_desc.sha256
                }
            }]
        });
        assert!(hydrate_asset_manifests(&store, &cross_kind).is_err());

        // Non-string mismatched fields (e.g. {"sha256": null}) must fail closed.
        let null_sha = serde_json::json!({
            "modules": [{
                "id": "m1",
                "assetManifest": {
                    "id": mod_desc.id,
                    "version": 1,
                    "count": 1,
                    "sha256": Value::Null
                }
            }]
        });
        assert!(hydrate_asset_manifests(&store, &null_sha).is_err());

        // Out-of-bounds raw_bytes must fail before inflating in decode_and_validate_row.
        let err_small = decode_and_validate_row(
            &mod_desc.id,
            1,
            "module",
            "m1",
            &mod_desc.sha256,
            1,
            1,
            b"not-deflate",
        )
        .unwrap_err();
        assert!(err_small.0.contains("out of bounds"), "{err_small}");
        let err_large = decode_and_validate_row(
            &mod_desc.id,
            1,
            "module",
            "m1",
            &mod_desc.sha256,
            crate::risu_save::MAX_EXPANDED_BYTES as i64 + 1,
            1,
            b"not-deflate",
        )
        .unwrap_err();
        assert!(err_large.0.contains("out of bounds"), "{err_large}");

        // Concurrent apply_operations with identical expected_manifest_id: only one succeeds.
        let store = Arc::new(store);
        let base_id = mod_desc.id.clone();
        let h1 = std::thread::spawn({
            let store = store.clone();
            let base_id = base_id.clone();
            move || store.apply_operations("module", "m1", Some(&base_id), &serde_json::json!([{ "type": "append", "item": ["b.png", "p/b"] }]))
        });
        let h2 = std::thread::spawn({
            let store = store.clone();
            move || store.apply_operations("module", "m1", Some(&base_id), &serde_json::json!([{ "type": "append", "item": ["c.png", "p/c"] }]))
        });
        let r1 = h1.join().unwrap();
        let r2 = h2.join().unwrap();
        assert!(
            r1.is_ok() ^ r2.is_ok(),
            "exactly one concurrent edit must win: r1={:?}, r2={:?}",
            r1.as_ref().map(|d| &d.id),
            r2.as_ref().map(|d| &d.id)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}