//! Backups (server.cjs backup sections): export (full / upstream / settings
//! only), import (chunked frame stream with inlay staging, encryption marker
//! guard and rollback), plus the boot-time migrations every cold decode runs
//! (remote-block conversion, persistent chat ids, cold storage restore,
//! plugin storage split).

use futures::StreamExt;
use http_body_util::BodyExt;
use crate::archive::{
    archived_stubs_of, inline_archived_characters,
    restore_archived_chats_for_disk, write_archive_row,
    ARCHIVE_META_PREFIX, ARCHIVE_PREFIX,
};
use crate::chat_store::ChatStore;
use crate::cold_storage::{
    encode_cold_storage_canonical_buffer, list_cold_storage_backup_entries,
    restore_cold_storage_characters_in_db,
};
use crate::db::Db;
use crate::hash::normalize_json;
use crate::inlay;
use crate::plugin_storage::PluginStorage;
use crate::risu_save::{
    decode_risu_save, decode_with_remotes, encode_risu_save_compressed, encode_risu_save_legacy,
    has_remote_blocks, has_split_chat_blocks, sha256_hex,
};
use crate::state::{now_ms, AppState};
use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;

pub const BACKUP_ENTRY_NAME_MAX_BYTES: usize = 1024;
pub const BACKUP_DISK_HEADROOM: u64 = 2;
pub const DEFAULT_BACKUP_IMPORT_MAX_BYTES: u64 = 512 * 1024 * 1024;
pub const REMOTE_MIGRATION_MARKER_KEY: &str = "migration/disable-remote-saving";

pub fn backup_import_max_bytes() -> u64 {
    match std::env::var("RISU_BACKUP_IMPORT_MAX_BYTES")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        Some(n) if n > 0 => n.min(DEFAULT_BACKUP_IMPORT_MAX_BYTES),
        _ => DEFAULT_BACKUP_IMPORT_MAX_BYTES,
    }
}

// ── Entry framing ────────────────────────────────────────────────────────────

pub fn try_encode_backup_entry(name: &str, data: &[u8]) -> Result<Vec<u8>, String> {
    let encoded = name.as_bytes();
    let name_len = u32::try_from(encoded.len())
        .map_err(|_| format!("Backup entry name exceeds 4 GiB: {}", name.chars().take(64).collect::<String>()))?;
    let data_len = u32::try_from(data.len())
        .map_err(|_| format!("Backup entry payload exceeds 4 GiB: {}", name.chars().take(64).collect::<String>()))?;
    let mut out = Vec::with_capacity(8 + encoded.len() + data.len());
    out.extend_from_slice(&name_len.to_le_bytes());
    out.extend_from_slice(encoded);
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(data);
    Ok(out)
}

pub fn encode_backup_entry(name: &str, data: &[u8]) -> Vec<u8> {
    try_encode_backup_entry(name, data).expect("backup entry size fits in u32")
}

pub fn is_valid_backup_entry_name_length(name_len: u32, max_bytes: usize) -> bool {
    name_len >= 1 && (name_len as usize) <= max_bytes
}

fn is_invalid_backup_path_segment(name: &str) -> bool {
    name.is_empty()
        || name.contains('\0')
        || name.contains('\\')
        || name.starts_with('/')
        || name.contains("../")
        || name.contains("/..")
        || name == "."
        || name == ".."
}

pub fn parse_inlay_backup_name(name: &str) -> Option<(String, Option<String>)> {
    let suffix = name.strip_prefix("inlay/")?;
    if suffix.is_empty() || suffix.contains('/') {
        return None;
    }
    match suffix.rfind('.') {
        Some(0) | None => Some((suffix.to_string(), None)),
        Some(dot) => Some((suffix[..dot].to_string(), Some(suffix[dot + 1..].to_string()))),
    }
}

pub fn parse_inlay_sidecar_backup_name(name: &str) -> Option<String> {
    let id = name.strip_prefix("inlay_sidecar/")?;
    inlay::is_safe_inlay_id(id).then(|| id.to_string())
}

pub fn resolve_backup_storage_key(name: &str) -> Result<String, String> {
    if name.len() > BACKUP_ENTRY_NAME_MAX_BYTES {
        let snippet: String = name.chars().take(64).collect();
        return Err(format!("Backup entry name too long: {snippet}"));
    }
    if name == "database.risudat" {
        return Ok("database/database.bin".into());
    }
    if let Some(rest) = name.strip_prefix("inlay_thumb/").or_else(|| name.strip_prefix("inlay_meta/")) {
        if rest.is_empty() || rest.contains('/') || is_invalid_backup_path_segment(rest) {
            return Err(format!("Invalid backup entry name: {name}"));
        }
        return Ok(name.to_string());
    }
    if let Some(id) = name.strip_prefix("inlay_info/") {
        if !inlay::is_safe_inlay_id(id) {
            return Err(format!("Invalid legacy inlay info entry name: {name}"));
        }
        return Ok(name.to_string());
    }
    if name.starts_with("inlay/") {
        let parsed = parse_inlay_backup_name(name).ok_or_else(|| format!("Invalid inlay backup entry name: {name}"))?;
        if !inlay::is_safe_inlay_id(&parsed.0) {
            return Err(format!("Invalid inlay backup entry name: {name}"));
        }
        return Ok(name.to_string());
    }
    if name.starts_with("inlay_sidecar/") {
        parse_inlay_sidecar_backup_name(name).ok_or_else(|| format!("Invalid inlay sidecar backup entry name: {name}"))?;
        return Ok(name.to_string());
    }
    if name.starts_with("coldstorage/") || crate::cold_storage::is_flat_cold_storage_name(name) {
        return crate::cold_storage::normalize_cold_storage_storage_key(name);
    }
    if name.contains('/')
        || is_invalid_backup_path_segment(name)
        || Path::new(name).file_name().map(|f| f != name).unwrap_or(true)
    {
        return Err(format!("Invalid asset backup entry name: {name}"));
    }
    Ok(format!("assets/{name}"))
}

type ParsedBackupChunk = (Vec<(String, Vec<u8>)>, Vec<u8>);

fn drain_backup_frames(
    buf: &mut Vec<u8>,
    max_entry_bytes: u64,
    on_frame: &mut impl FnMut(String, Vec<u8>) -> Result<(), ImportError>,
) -> Result<(), ImportError> {
    let mut offset = 0usize;
    while offset + 4 <= buf.len() {
        let name_length = u32::from_le_bytes([buf[offset], buf[offset + 1], buf[offset + 2], buf[offset + 3]]) as usize;
        if !is_valid_backup_entry_name_length(name_length as u32, BACKUP_ENTRY_NAME_MAX_BYTES) {
            return Err(ImportError {
                status: StatusCode::BAD_REQUEST,
                message: format!("Invalid backup entry name length: {name_length}"),
                code: "BACKUP_PARSE".into(),
            });
        }
        if offset + 4 + name_length + 4 > buf.len() {
            break;
        }
        let name_end = offset + 4 + name_length;
        let data_length = u32::from_le_bytes([buf[name_end], buf[name_end + 1], buf[name_end + 2], buf[name_end + 3]]) as usize;
        if max_entry_bytes > 0 && (data_length as u64) > max_entry_bytes {
            return Err(ImportError {
                status: StatusCode::PAYLOAD_TOO_LARGE,
                message: format!("Backup exceeds max allowed size ({max_entry_bytes} bytes)"),
                code: "BACKUP_MAX".into(),
            });
        }
        let data_start = name_end + 4;
        let Some(data_end) = data_start.checked_add(data_length) else {
            return Err(ImportError {
                status: StatusCode::BAD_REQUEST,
                message: "Backup entry length overflow".into(),
                code: "BACKUP_PARSE".into(),
            });
        };
        if data_end > buf.len() {
            break;
        }
        let name = String::from_utf8_lossy(&buf[offset + 4..name_end]).into_owned();
        let data = buf[data_start..data_end].to_vec();
        on_frame(name, data)?;
        offset = data_end;
    }
    if offset > 0 {
        buf.drain(..offset);
    }
    Ok(())
}

/// parseBackupChunk: walk framed entries, returning consumed length and
/// calling out per entry. Returns (entries, leftover).
pub fn parse_backup_chunk(buffer: &[u8], on_entry: &mut impl FnMut(String, &[u8]) -> Result<(), String>) -> Result<ParsedBackupChunk, String> {
    let mut offset = 0usize;
    let mut entries = Vec::new();
    while offset + 4 <= buffer.len() {
        let name_length = u32::from_le_bytes([buffer[offset], buffer[offset + 1], buffer[offset + 2], buffer[offset + 3]]) as usize;
        if !is_valid_backup_entry_name_length(name_length as u32, BACKUP_ENTRY_NAME_MAX_BYTES) {
            return Err(format!("Invalid backup entry name length: {name_length}"));
        }
        if offset + 4 + name_length > buffer.len() {
            break;
        }
        let name = String::from_utf8_lossy(&buffer[offset + 4..offset + 4 + name_length]).into_owned();
        let name_end = offset + 4 + name_length;
        if name_end + 4 > buffer.len() {
            break;
        }
        let data_length = u32::from_le_bytes([buffer[name_end], buffer[name_end + 1], buffer[name_end + 2], buffer[name_end + 3]]) as usize;
        let data_start = name_end + 4;
        let Some(data_end) = data_start.checked_add(data_length) else {
            return Err("Backup entry length overflow".to_string());
        };
        if data_end > buffer.len() {
            break;
        }
        let data = buffer[data_start..data_end].to_vec();
        on_entry(name.clone(), &data)?;
        entries.push((name, data));
        offset = data_end;
    }
    Ok((entries, buffer[offset..].to_vec()))
}

// ── Settings-only plan ───────────────────────────────────────────────────────

pub fn strip_to_settings_only(db_obj: &Value) -> Value {
    let mut out = db_obj.as_object().cloned().unwrap_or_default();
    out.insert("characters".into(), json!([]));
    out.insert("characterOrder".into(), json!([]));
    out.insert("nodeOnlyArchivedCharacters".into(), json!([]));
    Value::Object(out)
}

pub struct SettingsOnlyPlan {
    pub db_value: Vec<u8>,
    pub keep_names: Vec<String>,
    pub breakdown: Value,
}

pub fn build_settings_only_plan(state: &AppState, include_module_assets: bool) -> Option<SettingsOnlyPlan> {
    let raw = state.db.kv_get("database/database.bin")?;
    let trimmed = strip_to_settings_only(&normalize_json(&decode_risu_save(&raw).ok()?));
    let db_value = encode_risu_save_compressed(&trimmed);
    let with_modules = crate::archive::build_uncleanable_set(&trimmed, true);
    let without_modules = crate::archive::build_uncleanable_set(&trimmed, false);
    let keep_names = if include_module_assets { with_modules.clone() } else { without_modules.clone() };
    let mut base_count = 0usize;
    let mut base_bytes = 0u64;
    let mut module_count = 0usize;
    let mut module_bytes = 0u64;
    for (key, size) in state.db.kv_list_with_sizes("assets/").unwrap_or_default() {
        let name = key.rsplit('/').next().unwrap_or(&key).to_string();
        if without_modules.contains(&name) {
            base_count += 1;
            base_bytes = base_bytes.saturating_add(size);
        } else if with_modules.contains(&name) {
            module_count += 1;
            module_bytes = module_bytes.saturating_add(size);
        }
    }
    let modules_with_assets = trimmed
        .get("modules")
        .and_then(|m| m.as_array())
        .map(|mods| mods.iter().filter(|m| m.get("assets").and_then(|a| a.as_array()).map(|a| !a.is_empty()).unwrap_or(false)).count())
        .unwrap_or(0);
    let db_bytes = db_value.len();
    Some(SettingsOnlyPlan {
        db_value,
        keep_names,
        breakdown: json!({
            "dbBytes": db_bytes,
            "baseAssets": { "count": base_count, "bytes": base_bytes },
            "moduleAssets": { "count": module_count, "bytes": module_bytes, "moduleCount": modules_with_assets },
        }),
    })
}

/// database.risudat bytes for a full export: plugin storage re-embedded and
/// archived characters inlined.
pub fn build_full_export_db_value(state: &AppState) -> Result<Option<Vec<u8>>, String> {
    let Some(raw) = state.db.kv_get("database/database.bin") else { return Ok(None) };
    let has_plugin_rows = !PluginStorage::list(&state.db).is_empty();
    // Stubs count too: a database that still points at rows which are gone
    // must fail the export below instead of shipping the raw stub list.
    let has_archive = !state.db.kv_list(ARCHIVE_META_PREFIX).unwrap_or_default().is_empty()
        || !state.db.kv_list(ARCHIVE_PREFIX).unwrap_or_default().is_empty()
        || state
            .db_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .db
            .as_ref()
            .map(|db| !archived_stubs_of(db).is_empty())
            .unwrap_or(false);
    // A copied upstream folder can still hold split chats before the first
    // PocketRisu save; older readers need ordinary inline chats in the export.
    if !has_plugin_rows && !has_archive && !has_split_chat_blocks(&raw) {
        return Ok(Some(raw));
    }
    let mut db_obj = normalize_json(&decode_risu_save(&raw)?);
    if has_plugin_rows {
        let mut merged = PluginStorage::read_all(&state.db);
        if let Some(from_db) = db_obj.get("pluginCustomStorage").and_then(|s| s.as_object()).cloned() {
            if let Some(merged_obj) = merged.as_object_mut() {
                for (key, value) in from_db {
                    merged_obj.insert(key, value);
                }
            }
        }
        if let Some(obj) = db_obj.as_object_mut() {
            obj.insert("pluginCustomStorage".into(), merged);
        }
    }
    inline_archived_characters(state, &mut db_obj)?;
    Ok(Some(encode_risu_save_legacy(&db_obj)))
}

pub fn check_disk_space(save_dir: &Path, required_bytes: u64) -> (bool, i64) {
    let Ok(_dir) = std::fs::File::open(save_dir) else { return (true, -1) };
    let Ok(space) = fs4::available_space(save_dir) else { return (true, -1) };
    let available = space as i64;
    (available as u64 >= required_bytes, available)
}

// ── Remote-block migration ───────────────────────────────────────────────────

pub fn is_remote_migration_done(db: &Db) -> bool {
    db.kv_get(REMOTE_MIGRATION_MARKER_KEY).map(|v| !v.is_empty()).unwrap_or(false)
}

pub fn migrate_remote_blocks_if_needed(state: &AppState) -> (bool, usize, Option<String>) {
    if is_remote_migration_done(&state.db) {
        return (false, 0, None);
    }
    let Some(raw) = state.db.kv_get("database/database.bin") else {
        let _ = state.db.kv_set(REMOTE_MIGRATION_MARKER_KEY, b"done");
        return (false, 0, None);
    };
    if !has_remote_blocks(&raw) {
        let _ = state.db.kv_set(REMOTE_MIGRATION_MARKER_KEY, b"done");
        return (false, 0, None);
    }
    let backup_key = format!("migration-backup/pre-remote-fix-{}.bin", now_ms());
    let _ = state.db.kv_copy_value("database/database.bin", &backup_key);
    let db_obj = match decode_with_remotes(&state.db, &raw) {
        Ok(db_obj) => db_obj,
        Err(_) => {
            let _ = state.db.kv_set(REMOTE_MIGRATION_MARKER_KEY, b"done");
            return (false, 0, None);
        }
    };
    let db_obj = normalize_json(&db_obj);
    let re_encoded = encode_risu_save_compressed(&db_obj);
    let _ = state.db.kv_set("database/database.bin", &re_encoded);
    let _ = state.db.kv_set(REMOTE_MIGRATION_MARKER_KEY, b"done");
    invalidate_db_cache(state);
    let character_count = db_obj.get("characters").and_then(|c| c.as_array()).map(|c| c.len()).unwrap_or(0);
    (true, character_count, Some(backup_key))
}

pub fn invalidate_db_cache(state: &AppState) {
    {
        let mut cache = state.db_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = cache.persisting.take() {
            handle.abort();
        }
        *cache = crate::state::DbCache::new();
    }
    *state.db_etag.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *state.local_origins_cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    state.chat_store.clear();
}

// ── Decode with persistent chat ids (boot + import) ─────────────────────────

pub struct MigrationResult {
    pub cold_storage_failed: usize,
    pub plugin_storage_cold_failed: usize,
}

fn assign_missing_chat_ids(db_obj: &mut Value) -> bool {
    let Some(characters) = db_obj.get_mut("characters").and_then(|c| c.as_array_mut()) else { return false };
    let mut changed = false;
    for char in characters.iter_mut() {
        let Some(chats) = char.get_mut("chats").and_then(|c| c.as_array_mut()) else { continue };
        for chat in chats.iter_mut() {
            let keep = chat.get("_stub").and_then(|v| v.as_bool()) == Some(true) || chat.get("id").and_then(|v| v.as_str()).is_some();
            if !keep {
                let Some(obj) = chat.as_object_mut() else { continue };
                obj.insert("id".into(), json!(uuid::Uuid::new_v4().to_string()));
                changed = true;
            }
        }
    }
    changed
}

fn dedupe_character_and_chat_ids(db_obj: &mut Value) -> Vec<String> {
    let mut renamed = Vec::new();
    let Some(characters) = db_obj.get_mut("characters").and_then(|c| c.as_array_mut()) else { return renamed };
    let mut seen: HashSet<String> = HashSet::new();
    for char in characters.iter_mut() {
        let Some(mut char_map) = char.as_object().cloned() else { continue };
        let cha_id = char_map.get("chaId").and_then(|v| v.as_str()).map(str::to_string);
        let new_id = match &cha_id {
            Some(id) if seen.contains(id) => Some(id.clone()),
            None => Some(String::new()),
            _ => None,
        };
        let cha_id = match new_id {
            Some(old) if old.is_empty() => {
                let next = uuid::Uuid::new_v4().to_string();
                char_map.insert("chaId".into(), json!(next));
                next
            }
            Some(old) => {
                let next = uuid::Uuid::new_v4().to_string();
                char_map.insert("chaId".into(), json!(next));
                renamed.push(format!("character {old} → {next}"));
                next
            }
            None => cha_id.unwrap(),
        };
        seen.insert(cha_id.clone());
        if let Some(chats) = char_map.get("chats").and_then(|c| c.as_array()).cloned() {
            let mut next_chats = Vec::new();
            for chat in chats {
                let Some(mut chat_map) = chat.as_object().cloned() else {
                    next_chats.push(chat);
                    continue;
                };
                let chat_id = chat_map.get("id").and_then(|v| v.as_str()).map(str::to_string);
                let chat_id = match chat_id {
                    Some(id) if seen.contains(&id) => {
                        let next = uuid::Uuid::new_v4().to_string();
                        chat_map.insert("id".into(), json!(next));
                        renamed.push(format!("chat {cha_id}/{id} → {next}"));
                        next
                    }
                    Some(id) => id,
                    None => {
                        let next = uuid::Uuid::new_v4().to_string();
                        chat_map.insert("id".into(), json!(next));
                        next
                    }
                };
                seen.insert(chat_id);
                next_chats.push(Value::Object(chat_map));
            }
            char_map.insert("chats".into(), Value::Array(next_chats));
        }
        *char = Value::Object(char_map);
    }
    renamed
}

fn normalize_orphan_folder_ids(db_obj: &mut Value) -> bool {
    let Some(characters) = db_obj.get_mut("characters").and_then(|c| c.as_array_mut()) else { return false };
    let mut changed = false;
    for char in characters.iter_mut() {
        let valid: HashSet<String> = char
            .get("chatFolders")
            .and_then(|f| f.as_array())
            .map(|folders| folders.iter().filter_map(|f| f.get("id").and_then(|v| v.as_str()).map(str::to_string)).collect())
            .unwrap_or_default();
        let Some(chats) = char.get_mut("chats").and_then(|c| c.as_array_mut()) else { continue };
        for chat in chats.iter_mut() {
            let orphan = chat.get("folderId").and_then(|v| v.as_str()).map(|f| !valid.contains(f)).unwrap_or(false);
            if orphan {
                let Some(obj) = chat.as_object_mut() else { continue };
                obj.insert("folderId".into(), Value::Null);
                changed = true;
            }
        }
    }
    changed
}

pub fn restore_cold_plugin_storage_in_db(db: &Db, db_obj: &mut Value) -> Option<crate::upstream_plugin_storage::ResolveResult> {
    let storage = db_obj.get("pluginCustomStorage")?;
    if !crate::upstream_plugin_storage::has_reserved_keys(storage) {
        return None;
    }
    let mut read_cold = |cold_id: String| {
        crate::cold_storage::read_cold_plugin_item(db, &cold_id).unwrap_or_else(|e| {
            eprintln!("[ColdStorage] {cold_id}: {e}");
            None
        })
    };
    let is_present = |key: &str| db_obj.get("pluginCustomStorage").and_then(|s| s.get(key)).is_some();
    let resolved = crate::upstream_plugin_storage::resolve_upstream_plugin_storage(storage, &mut read_cold, &is_present, "database");
    let map = db_obj.as_object_mut().unwrap();
    let storage_map = map.get("pluginCustomStorage").and_then(|s| s.as_object()).cloned().unwrap_or_default();
    let mut storage_map = storage_map;
    for key in crate::upstream_plugin_storage::reserved_keys() {
        storage_map.remove(key);
    }
    for (key, value) in resolved.assign.clone() {
        storage_map.insert(key, value);
    }
    map.insert("pluginCustomStorage".into(), Value::Object(storage_map));
    if let Some(record) = resolved.record.clone() {
        crate::cold_storage::append_plugin_storage_recovery(db_obj, record);
    }
    Some(resolved)
}

pub fn recover_leaked_plugin_storage_keys(db: &Db, db_obj: &mut Value) -> Option<crate::upstream_plugin_storage::ResolveResult> {
    let mut leaked = Map::new();
    for key in crate::upstream_plugin_storage::reserved_keys() {
        if let Some(value) = PluginStorage::get(db, key) {
            leaked.insert(key.to_string(), value);
        }
    }
    if leaked.is_empty() {
        return None;
    }
    let _ = db.create_backup_and_rotate(false);
    let present: HashSet<String> = PluginStorage::list(db).into_iter().map(|(k, _)| k).collect();
    let is_present = |key: &str| present.contains(key);
    let mut read_cold = |cold_id: String| {
        crate::cold_storage::read_cold_plugin_item(db, &cold_id).unwrap_or_else(|e| {
            eprintln!("[ColdStorage] {cold_id}: {e}");
            None
        })
    };
    let resolved = crate::upstream_plugin_storage::resolve_upstream_plugin_storage(&Value::Object(leaked.clone()), &mut read_cold, &is_present, "leaked-kv");
    for (key, value) in &resolved.assign {
        let _ = PluginStorage::set(db, key, value);
    }
    for key in leaked.keys() {
        let _ = PluginStorage::remove(db, key);
    }
    if let Some(record) = resolved.record.clone() {
        crate::cold_storage::append_plugin_storage_recovery(db_obj, record);
    }
    Some(resolved)
}

/// decodeDatabaseWithPersistentChatIds.
pub fn decode_database_with_persistent_chat_ids(state: &AppState, raw: &[u8]) -> Result<(Value, MigrationResult), String> {
    let (ran, _, _) = migrate_remote_blocks_if_needed(state);
    let raw = if ran { state.db.kv_get("database/database.bin").as_deref().map(|v| v.to_vec()).unwrap_or_else(|| raw.to_vec()) } else { raw.to_vec() };
    let mut db_obj = normalize_json(&decode_risu_save(&raw)?);
    let mut needs_persist = false;
    if assign_missing_chat_ids(&mut db_obj) {
        needs_persist = true;
    }
    if normalize_orphan_folder_ids(&mut db_obj) {
        needs_persist = true;
    }
    let cold = restore_cold_storage_characters_in_db(&state.db, &mut db_obj);
    if cold.restored > 0 || cold.failed > 0 {
        needs_persist = true;
    }
    let renamed = dedupe_character_and_chat_ids(&mut db_obj);
    if !renamed.is_empty() {
        needs_persist = true;
    }
    let cold_plugin = restore_cold_plugin_storage_in_db(&state.db, &mut db_obj);
    if cold_plugin.is_some() {
        needs_persist = true;
    }
    let plugin_split = match PluginStorage::migrate_from_db(&state.db, &db_obj, true) {
        Ok(report) if report.migrated => {
            if let Some(map) = db_obj.as_object_mut() {
                map.insert("pluginCustomStorage".into(), json!({}));
            }
            true
        }
        _ => false,
    };
    let leaked = recover_leaked_plugin_storage_keys(&state.db, &mut db_obj);
    if leaked.is_some() {
        needs_persist = true;
    }
    if needs_persist || plugin_split {
        let encoded = encode_risu_save_legacy(&db_obj);
        if state.db.kv_set("database/database.bin", &encoded).is_err() && !plugin_split {
            return Err("persist failed".into());
        }
        if !plugin_split {
            let _ = state.db.create_backup_and_rotate(false);
        }
    }
    Ok((
        db_obj,
        MigrationResult {
            cold_storage_failed: cold.failed,
            plugin_storage_cold_failed: cold_plugin.as_ref().map(|r| r.failed).unwrap_or(0) + leaked.as_ref().map(|r| r.failed).unwrap_or(0),
        },
    ))
}

/// initChatStoreFromDisk: restore bodiless archived chats, rebuild the store.
pub fn init_chat_store_from_disk(state: &AppState, db_obj: &Value) -> Value {
    let mut db = if !crate::archive::find_unmerged_archived_chats(state, db_obj).is_empty() {
        restore_archived_chats_for_disk(state, db_obj)
    } else {
        db_obj.clone()
    };
    state.chat_store.init_from_disk(&mut db);
    db
}

pub fn ensure_chat_store(state: &AppState) {
    if state.chat_store.is_initialized() {
        return;
    }
    let (ran, _, _) = migrate_remote_blocks_if_needed(state);
    if !ran && state.chat_store.is_initialized() {
        return;
    }
    let Some(raw) = state.db.kv_get("database/database.bin") else { return };
    if let Ok((db_obj, _)) = decode_database_with_persistent_chat_ids(state, &raw) {
        init_chat_store_from_disk(state, &db_obj);
    }
}

// ── Export ───────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct ExportEntry {
    pub kind: EntryKind,
    pub backup_name: String,
    pub sort_key: String,
    pub size: u64,
}

#[derive(Clone)]
pub enum EntryKind {
    Kv(String),
    Buffer(Vec<u8>),
    File(PathBuf),
}

pub fn collect_export_entries(
    state: &AppState,
    settings_only: bool,
    target_upstream: bool,
    include_module_assets: bool,
) -> Result<(Vec<ExportEntry>, Option<Vec<u8>>), String> {
    let mut entries: Vec<ExportEntry> = Vec::new();
    // server.cjs: only a settings-only export needs the database up front. A
    // full export with no database.bin simply ships without a database entry.
    let (keep_names, db_value): (Option<Vec<String>>, Option<Vec<u8>>) = if settings_only {
        let plan = build_settings_only_plan(state, include_module_assets).ok_or("database.bin missing")?;
        (Some(plan.keep_names), Some(plan.db_value))
    } else {
        (None, build_full_export_db_value(state)?)
    };
    for (key, size) in state.db.kv_list_with_sizes("assets/").unwrap_or_default() {
        let basename = key.rsplit('/').next().unwrap().to_string();
        if let Some(keep) = &keep_names {
            if !keep.contains(&basename) {
                continue;
            }
        }
        entries.push(ExportEntry { kind: EntryKind::Kv(key.clone()), backup_name: basename, sort_key: key, size });
    }    if !settings_only {
        for entry in list_cold_storage_backup_entries(&state.db)? {
            entries.push(ExportEntry {
                kind: EntryKind::Buffer(entry.buffer),
                backup_name: entry.backup_name,
                sort_key: entry.sort_key,
                size: entry.size as u64,
            });
        }
    }
    let skip_inlay = settings_only || target_upstream;
    if !skip_inlay {
        let inlay_dir = state.inlay_dir();
        for entry in inlay::list_inlay_files(&inlay_dir) {
            let size = std::fs::metadata(&entry.file_path).map(|m| m.len()).unwrap_or(0);
            let backup_name = format!("inlay/{}.{}", entry.id, entry.ext);
            entries.push(ExportEntry { kind: EntryKind::File(entry.file_path), backup_name: backup_name.clone(), sort_key: format!("inlay/{}", entry.id), size });
            if let Some(sidecar) = inlay::inlay_sidecar_path(&inlay_dir, &entry.id) {
                if let Ok(stat) = std::fs::metadata(&sidecar) {
                    entries.push(ExportEntry { kind: EntryKind::File(sidecar), backup_name: format!("inlay_sidecar/{}", entry.id), sort_key: format!("inlay_sidecar/{}", entry.id), size: stat.len() });
                }
            }
        }
    }
    if !skip_inlay {
        for (key, size) in state.db.kv_list_with_sizes("inlay_meta/").unwrap_or_default() {
            entries.push(ExportEntry { kind: EntryKind::Kv(key.clone()), backup_name: key.clone(), sort_key: key.clone(), size });
        }
    }
    entries.sort_by(|a, b| a.sort_key.cmp(&b.sort_key));
    Ok((entries, db_value))
}

pub async fn export_backup_route(State(state): State<Arc<AppState>>, headers: HeaderMap, query: axum::extract::RawQuery) -> Response {
    let ok = crate::auth::check_auth(&state, &headers, false);
    let cookie_ok = crate::auth::parse_session_cookie(&headers)
        .map(|token| {
            let now = now_ms();
            state
                .sessions
                .blocking_entries()
                .into_iter()
                .any(|s| crate::auth::timing_safe_string_equal(&s.token, &token) && s.expires_at > now)
        })
        .unwrap_or(false);
    if let Err(err) = ok {
        if !cookie_ok {
            return err.into_response();
        }
        if !crate::auth::is_same_host_browser_request(&headers, headers.get("host").and_then(|v| v.to_str().ok())) {
            return (StatusCode::FORBIDDEN, Json(json!({ "error": "Cross-origin request rejected" }))).into_response();
        }
    }
    if let Some(resp) = crate::routes::import_gate_pub(&state) {
        return resp;
    }
    let q = crate::httpx::query_json(&query);
    let target_upstream = q.get("target").and_then(|t| t.as_str()) == Some("upstream");
    let settings_only = q.get("mode").and_then(|t| t.as_str()) == Some("settings");
    let include_module_assets = q.get("moduleAssets").and_then(|t| t.as_str()) != Some("0");
    let state_collect = state.clone();
    let collected = tokio::task::spawn_blocking(move || -> Result<_, Response> {
        let _patch_guard = state_collect.patch_lock.blocking_lock();
        if let Some(resp) = crate::routes::import_gate_pub(&state_collect) {
            return Err(resp);
        }
        // Flush pending patches so the export carries the latest database.
        crate::routes::flush_pending_db_unlocked_pub(&state_collect)
            .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": err }))).into_response())?;
        collect_export_entries(&state_collect, settings_only, target_upstream, include_module_assets)
            .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": err }))).into_response())
    })
    .await
    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))).into_response())
    .and_then(|r| r);
    let (entries, db_value) = match collected {
        Ok(pair) => pair,
        Err(resp) => return resp,
    };
    let db_bytes = db_value.as_ref().map(|v| v.len() as u64).unwrap_or(0);
    let total_bytes: u64 =
        entries.iter().map(|e| 8 + e.backup_name.len() as u64 + e.size).sum::<u64>() + if db_bytes > 0 { 8 + "database.risudat".len() as u64 + db_bytes } else { 0 };
    let asset_count = entries.len();
    let filename_base = if settings_only { "risu-settings" } else { "risu-backup" };
    let filename_suffix = if settings_only { "" } else if target_upstream { "-upstream" } else { "" };
    let filename = format!("{filename_base}-{}{filename_suffix}.bin", now_ms());
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(32);
    let state_stream = state.clone();
    tokio::task::spawn_blocking(move || {
        for entry in entries {
            let value = match entry.kind {
                EntryKind::Kv(key) => state_stream.db.kv_get(key.as_str()),
                EntryKind::Buffer(buffer) => Some(buffer),
                EntryKind::File(path) => std::fs::read(path).ok(),
            };
            let Some(value) = value else {
                let _ = tx.blocking_send(Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("Backup entry missing during export: {}", entry.backup_name),
                )));
                return;
            };
            if value.len() as u64 != entry.size {
                let _ = tx.blocking_send(Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("Backup entry size changed during export: {}", entry.backup_name),
                )));
                return;
            }
            let chunk = match try_encode_backup_entry(&entry.backup_name, &value) {
                Ok(chunk) => chunk,
                Err(err) => {
                    let _ = tx.blocking_send(Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, err)));
                    return;
                }
            };
            if tx.blocking_send(Ok(bytes::Bytes::from(chunk))).is_err() {
                return;
            }
        }
        if let Some(db_value) = db_value {
            match try_encode_backup_entry("database.risudat", &db_value) {
                Ok(chunk) => {
                    let _ = tx.blocking_send(Ok(bytes::Bytes::from(chunk)));
                }
                Err(err) => {
                    let _ = tx.blocking_send(Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, err)));
                }
            }
        }
    });
    let mut res = Response::new(Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx)));
    res.headers_mut().insert("content-type", HeaderValue::from_static("application/octet-stream"));
    res.headers_mut().insert("cache-control", HeaderValue::from_static("private, no-store"));
    res.headers_mut().insert(
        "content-disposition",
        HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")).unwrap(),
    );
    res.headers_mut().insert("content-length", HeaderValue::from_str(&total_bytes.to_string()).unwrap());
    res.headers_mut().insert("x-risu-backup-assets", HeaderValue::from_str(&asset_count.to_string()).unwrap());
    res
}

pub async fn settings_estimate_route(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    query: axum::extract::RawQuery,
) -> Response {
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return fail.into_response();
    }
    let q = crate::httpx::query_json(&query);
    let include_module_assets = q.get("moduleAssets").and_then(|t| t.as_str()) != Some("0");
    let state2 = state.clone();
    match tokio::task::spawn_blocking(move || build_settings_only_plan(&state2, include_module_assets)).await {
        Ok(Some(plan)) => Json(plan.breakdown).into_response(),
        Ok(None) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "database.bin missing" }))).into_response(),
        Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": err.to_string() }))).into_response(),
    }
}

// ── Import ───────────────────────────────────────────────────────────────────

pub struct ImportSummary {
    pub assets_restored: usize,
    pub bytes_received: u64,
    pub cold_storage_failed: usize,
    pub plugin_storage_cold_failed: usize,
}

#[derive(Debug)]
pub struct ImportError {
    pub status: StatusCode,
    pub message: String,
    pub code: String,
}

impl From<ImportError> for Response {
    fn from(err: ImportError) -> Self {
        (err.status, Json(json!({ "error": err.message, "code": err.code }))).into_response()
    }
}

const BACKUP_ENCRYPTED_MESSAGE: &str = "This backup was exported from the RisuAI web version (risuai.xyz), so its database is encrypted and can only be opened on risuai.xyz. Turn on \"Save Data in Account\" in RisuAI, then use \"Import from RisuAI account\" in Data Migration. Your existing database was not replaced.";

const REPLACED_PREFIXES: &[&str] = &["assets/", "inlay/", "inlay_thumb/", "inlay_meta/", "inlay_info/", "coldstorage/", "drafts/", "remotes/"];
const BACKUP_MAX_ENTRIES: usize = 1_000_000;

pub(crate) fn assert_backup_database_decodable(raw: &[u8]) -> Result<(), ImportError> {
    let bad = |message: String| ImportError { status: StatusCode::BAD_REQUEST, message, code: "BACKUP_DATABASE_UNREADABLE".into() };
    match decode_risu_save(raw) {
        Ok(decoded) if decoded.is_object() => Ok(()),
        Ok(_) => Err(bad("Backup database is not a RisuAI database. The file may be corrupted or encrypted. Your existing database was not replaced.".into())),
        Err(err) => Err(bad(format!("Backup database could not be decoded ({err}). The file may be corrupted or encrypted. Your existing database was not replaced."))),
    }
}

fn upload_stall_ms() -> u64 {
    std::env::var("POCKETRISU_BACKUP_UPLOAD_STALL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(2 * 60 * 1000)
}

// upload-stall.cjs: a client that vanished without closing the connection
// would leave the import waiting for ever, and as a write the cap never
// releases it would hold every page boot back. Bytes that keep arriving reset
// the timer; a silent upload is cut off.
fn upload_drain_ceiling(max_bytes: u64) -> u64 {
    max_bytes.saturating_mul(3).clamp(1024 * 1024, 3 * crate::httpx::JSON_LIMIT as u64)
}

pub async fn read_upload(mut body: Body, max_bytes: u64) -> Result<bytes::Bytes, ImportError> {
    let stall_ms = upload_stall_ms();
    let mut chunks: Vec<bytes::Bytes> = Vec::new();
    let mut total = 0u64;
    loop {
        match tokio::time::timeout(std::time::Duration::from_millis(stall_ms), body.frame()).await {
            Ok(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref().cloned() {
                    total += data.len() as u64;
                    if max_bytes > 0 && total > max_bytes {
                        crate::routes::drain_bounded(body, upload_drain_ceiling(max_bytes)).await;
                        return Err(ImportError {
                            status: StatusCode::PAYLOAD_TOO_LARGE,
                            message: format!("Backup exceeds max allowed size ({max_bytes} bytes)"),
                            code: "BACKUP_MAX".into(),
                        });
                    }
                    chunks.push(data);
                }
            }
            Ok(Some(Err(err))) => {
                return Err(ImportError {
                    status: StatusCode::BAD_REQUEST,
                    message: format!("Backup upload failed: {err}"),
                    code: "UPLOAD_ABORTED".into(),
                });
            }
            Ok(None) => break,
            Err(_) => {
                return Err(ImportError {
                    status: StatusCode::BAD_GATEWAY,
                    message: "Backup upload stalled".into(),
                    code: "UPLOAD_STALLED".into(),
                });
            }
        }
    }
    Ok(bytes::Bytes::from(chunks.concat()))
}

struct PreImportSnapshotGuard(Arc<crate::db::Db>);
impl Drop for PreImportSnapshotGuard {
    fn drop(&mut self) {
        self.0.set_pre_import_snapshot(None);
    }
}

struct StagingDirGuard(PathBuf);
impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct StagePrefixGuard(Arc<Db>, String);
impl Drop for StagePrefixGuard {
    fn drop(&mut self) {
        let _ = self.0.kv_del_prefix(&self.1);
    }
}

enum IngestItem {
    Entry(String, Vec<u8>),
    Commit { bytes_received: u64, has_trailing_bytes: bool },
}

pub async fn import_backup_from_source(
    state: &Arc<AppState>,
    body: Body,
    max_bytes: u64,
) -> Result<ImportSummary, ImportError> {
    import_backup_from_source_with_options(state, body, max_bytes, None, None).await
}

pub async fn import_backup_from_source_with_options(
    state: &Arc<AppState>,
    mut body: Body,
    max_bytes: u64,
    expected_content_length: Option<u64>,
    on_progress: Option<Arc<dyn Fn(u64) + Send + Sync>>,
) -> Result<ImportSummary, ImportError> {
    let fail = |status: StatusCode, message: String, code: &str| ImportError { status, message, code: code.into() };
    // Acquire patch_lock briefly to drain pending debounced DB writes before
    // streaming, then release it during upload while `import_in_progress` gates
    // writers with 409; re-acquire for commit.
    {
        let _drain_lock = state.patch_lock.lock().await;
        let state_drain = state.clone();
        tokio::task::spawn_blocking(move || crate::routes::flush_pending_db_unlocked_pub(&state_drain))
            .await
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Database flush failed: {e}"), "BACKUP_DB"))?
            .map_err(|err| fail(StatusCode::INTERNAL_SERVER_ERROR, err, "BACKUP_DB"))?;
    }
    let inlay_dir = state.inlay_dir();
    let stage_id = uuid::Uuid::new_v4();
    let staging_root = inlay_dir.join(format!(".import-staging-{stage_id}"));
    let stage_prefix = format!("__import_stage/{stage_id}/");
    let state_worker = state.clone();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<IngestItem>(16);

    let worker = tokio::task::spawn_blocking(move || -> Result<ImportSummary, ImportError> {
        let _staging_guard = StagingDirGuard(staging_root.clone());
        let _stage_prefix_guard = StagePrefixGuard(state_worker.db.clone(), stage_prefix.clone());
        let _snapshot_guard = PreImportSnapshotGuard(state_worker.db.clone());
        // Kept until the import is done: the plugin-storage split near its end
        // forces another snapshot, and a small limit could trim this one away.
        let pre_import_snapshot = state_worker.db.create_backup_and_rotate(true).ok().flatten();
        state_worker.db.set_pre_import_snapshot(pre_import_snapshot);
        let _ = std::fs::create_dir_all(&inlay_dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&staging_root);
            let _ = std::fs::set_permissions(&staging_root, std::fs::Permissions::from_mode(0o700));
        }
        #[cfg(not(unix))]
        {
            let _ = std::fs::create_dir_all(&staging_root);
        }
        let old_inlay_ids: Vec<String> = inlay::list_inlay_files(&inlay_dir).into_iter().map(|f| f.id).collect();

        let mut encrypted_marker = false;
        let mut assets_restored: usize = 0;
        let mut imported_inlay_ids: HashSet<String> = HashSet::new();
        let mut imported_sidecar_ids: HashSet<String> = HashSet::new();
        let mut explicit_sidecars: HashMap<String, Value> = HashMap::new();
        let mut legacy_inlay_info: HashMap<String, Value> = HashMap::new();
        let mut pending_database: Option<Vec<u8>> = None;
        let mut seen_names: HashSet<String> = HashSet::new();

        let process_entry = |name: String,
                             data: Vec<u8>,
                             encrypted_marker: &mut bool,
                             assets_restored: &mut usize,
                             imported_inlay_ids: &mut HashSet<String>,
                             imported_sidecar_ids: &mut HashSet<String>,
                             explicit_sidecars: &mut HashMap<String, Value>,
                             legacy_inlay_info: &mut HashMap<String, Value>,
                             pending_database: &mut Option<Vec<u8>>,
                             seen_names: &mut HashSet<String>|
         -> Result<(), ImportError> {
            if *encrypted_marker {
                return Ok(());
            }
            if !seen_names.insert(name.clone()) {
                return Err(fail(StatusCode::BAD_REQUEST, format!("Duplicate backup entry: {name}"), "BACKUP_DUPLICATE"));
            }
            // server.cjs: bound the number of entries (each one is a kv write
            // and a tracked name) so a crafted backup cannot exhaust memory.
            if seen_names.len() > BACKUP_MAX_ENTRIES {
                return Err(fail(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("Backup has too many entries (max {BACKUP_MAX_ENTRIES})"),
                    "BACKUP_TOO_MANY_ENTRIES",
                ));
            }
            if let Some(parsed) = parse_inlay_backup_name(&name) {
                if !inlay::is_safe_inlay_id(&parsed.0) {
                    return Err(fail(StatusCode::BAD_REQUEST, format!("Invalid inlay backup entry name: {name}"), "BACKUP_BAD_NAME"));
                }
                let id = parsed.0;
                imported_inlay_ids.insert(id.clone());
                if let Some(ext) = parsed.1 {
                    let info = legacy_inlay_info.get(&id).cloned().unwrap_or_else(|| json!({ "ext": ext, "name": id, "type": "image" }));
                    inlay::write_inlay_file(&staging_root, &id, &ext, &data, Some(&info))
                        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to stage inlay {id}: {e}"), "BACKUP_IO"))?;
                } else if !data.is_empty() && data[0] == 0x7b {
                    let meta: Value = serde_json::from_slice(&data)
                        .map_err(|e| fail(StatusCode::BAD_REQUEST, format!("Invalid inlay metadata in {name}: {e}"), "BACKUP_BAD_INLAY"))?;
                    let info_type = meta.get("type").and_then(|v| v.as_str()).unwrap_or("image").to_string();
                    let ext = inlay::normalize_inlay_ext(meta.get("ext").and_then(|v| v.as_str()).unwrap_or("bin"));
                    let buffer = if info_type == "signature" {
                        meta.get("data").and_then(|v| v.as_str()).unwrap_or("").as_bytes().to_vec()
                    } else {
                        let raw_data = meta.get("data").and_then(|v| v.as_str()).unwrap_or("");
                        if raw_data.is_empty() {
                            Vec::new()
                        } else {
                            let Some((b, _)) = inlay::decode_data_uri(raw_data) else {
                                return Err(fail(StatusCode::BAD_REQUEST, format!("Invalid inlay data URI in {name}"), "BACKUP_BAD_INLAY"));
                            };
                            b
                        }
                    };
                    let info = legacy_inlay_info.get(&id).cloned().unwrap_or_else(|| json!({
                        "ext": ext,
                        "name": meta.get("name").and_then(|v| v.as_str()).unwrap_or(&id),
                        "type": info_type,
                        "height": meta.get("height"),
                        "width": meta.get("width"),
                    }));
                    inlay::write_inlay_file(&staging_root, &id, &ext, &buffer, Some(&info))
                        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to stage inlay {id}: {e}"), "BACKUP_IO"))?;
                } else {
                    let info = legacy_inlay_info.get(&id).cloned().unwrap_or_else(|| json!({ "ext": "bin", "name": id, "type": "image" }));
                    inlay::write_inlay_file(&staging_root, &id, "bin", &data, Some(&info))
                        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to stage inlay {id}: {e}"), "BACKUP_IO"))?;
                }
                if let Some(sidecar) = explicit_sidecars.get(&id) {
                    inlay::write_inlay_sidecar(&staging_root, &id, sidecar)
                        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to stage inlay sidecar {id}: {e}"), "BACKUP_IO"))?;
                } else if !imported_sidecar_ids.contains(&id) {
                    if let Some(info) = legacy_inlay_info.get(&id) {
                        inlay::write_inlay_sidecar(&staging_root, &id, info)
                            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to stage inlay sidecar {id}: {e}"), "BACKUP_IO"))?;
                    }
                }
                *assets_restored += 1;
                return Ok(());
            }
            if let Some(id) = parse_inlay_sidecar_backup_name(&name) {
                let parsed: Value = serde_json::from_slice(&data).unwrap_or(json!({}));
                explicit_sidecars.insert(id.clone(), parsed.clone());
                inlay::write_inlay_sidecar(&staging_root, &id, &parsed)
                    .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to stage inlay sidecar {id}: {e}"), "BACKUP_IO"))?;
                imported_sidecar_ids.insert(id);
                return Ok(());
            }
            if let Some(id) = name.strip_prefix("inlay_info/") {
                if !inlay::is_safe_inlay_id(id) {
                    return Err(fail(StatusCode::BAD_REQUEST, format!("Invalid legacy inlay info entry name: {name}"), "BACKUP_BAD_NAME"));
                }
                let parsed: Value = serde_json::from_slice(&data).unwrap_or(json!({}));
                legacy_inlay_info.insert(id.to_string(), parsed.clone());
                if imported_inlay_ids.contains(id) && !imported_sidecar_ids.contains(id) {
                    inlay::write_inlay_sidecar(&staging_root, id, &parsed)
                        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to stage inlay sidecar {id}: {e}"), "BACKUP_IO"))?;
                }
                return Ok(());
            }
            if let Some(rest) = name.strip_prefix("inlay_thumb/") {
                if rest.is_empty() || rest.contains('/') || is_invalid_backup_path_segment(&name) {
                    return Err(fail(StatusCode::BAD_REQUEST, format!("Invalid backup entry name: {name}"), "BACKUP_BAD_NAME"));
                }
                return Ok(());
            }
            if name == "encryption.risudat" {
                let meta: Value = serde_json::from_slice(&data).unwrap_or(json!({}));
                if meta.get("type").and_then(|v| v.as_str()) == Some("account") {
                    *encrypted_marker = true;
                }
                return Ok(());
            }
            let storage_key = resolve_backup_storage_key(&name)
                .map_err(|err| fail(StatusCode::BAD_REQUEST, err, "BACKUP_BAD_NAME"))?;
            if storage_key == "database/database.bin" {
                *pending_database = Some(data);
                return Ok(());
            }
            let value = if storage_key.starts_with("coldstorage/") {
                let cold_data = crate::cold_storage::parse_cold_storage_json_buffer(&data, true)
                    .map_err(|err| fail(StatusCode::BAD_REQUEST, format!("Invalid cold storage entry {name}: {err}"), "BACKUP_BAD_COLD"))?
                    .cold_data;
                encode_cold_storage_canonical_buffer(&cold_data)
            } else {
                data
            };
            let stage_key = format!("{stage_prefix}{storage_key}");
            state_worker
                .db
                .kv_set(&stage_key, &value)
                .map_err(|err| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to stage backup entry {storage_key}: {err}"), "BACKUP_DB"))?;
            *assets_restored += 1;
            Ok(())
        };

        let ingest_res: Result<u64, ImportError> = loop {
            match rx.blocking_recv() {
                Some(IngestItem::Entry(name, data)) => {
                    if let Err(err) = process_entry(
                        name,
                        data,
                        &mut encrypted_marker,
                        &mut assets_restored,
                        &mut imported_inlay_ids,
                        &mut imported_sidecar_ids,
                        &mut explicit_sidecars,
                        &mut legacy_inlay_info,
                        &mut pending_database,
                        &mut seen_names,
                    ) {
                        break Err(err);
                    }
                }
                Some(IngestItem::Commit { bytes_received, has_trailing_bytes }) => {
                    if encrypted_marker {
                        break Err(fail(StatusCode::BAD_REQUEST, BACKUP_ENCRYPTED_MESSAGE.to_string(), "BACKUP_ENCRYPTED"));
                    }
                    if has_trailing_bytes {
                        break Err(fail(StatusCode::BAD_REQUEST, "Backup file is truncated".into(), "BACKUP_TRUNCATED"));
                    }
                    break Ok(bytes_received);
                }
                None => {
                    break Err(fail(StatusCode::BAD_REQUEST, "Backup upload interrupted".into(), "UPLOAD_ABORTED"));
                }
            }
        };

        let bytes_received = ingest_res?;
        let _commit_lock = state_worker.patch_lock.blocking_lock();
        let Some(database) = pending_database else {
            return Err(fail(StatusCode::BAD_REQUEST, "Backup does not contain database.risudat".into(), "BACKUP_NO_DATABASE"));
        };
        assert_backup_database_decodable(&database)?;
        state_worker
            .db
            .commit_staged_backup_entries(
                &stage_prefix,
                REPLACED_PREFIXES,
                &[crate::plugin_storage::PREFIX],
                &[REMOTE_MIGRATION_MARKER_KEY],
                &database,
            )
            .map_err(|err| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to commit backup database: {err}"), "BACKUP_DB"))?;
        // Database and KV entries committed atomically: invalidate memory
        // caches & sessions before inlay swap steps.
        invalidate_db_cache(&state_worker);
        state_worker.session_lock.revoke_all();

        let staged_inlay_dir = staging_root.clone();
        if staged_inlay_dir.exists() {
            let prev_files: Vec<(String, PathBuf, Option<String>)> = imported_inlay_ids
                .iter()
                .filter_map(|id| {
                    let path = inlay::resolve_inlay_file_path(&inlay_dir, id)?;
                    let old_version = std::fs::metadata(&path).ok().map(|stat| {
                        inlay::inlay_source_version(
                            stat.modified()
                                .ok()
                                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                .map(|d| d.as_millis() as u64)
                                .unwrap_or(0),
                            stat.len(),
                        )
                    });
                    Some((id.clone(), path, old_version))
                })
                .collect();
            std::fs::create_dir_all(&inlay_dir)
                .map_err(|err| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to prepare inlay directory: {err}"), "BACKUP_IO"))?;
            let mut moved_names: HashSet<std::ffi::OsString> = HashSet::new();
            for entry in std::fs::read_dir(&staged_inlay_dir)
                .map_err(|err| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to read staged inlays: {err}"), "BACKUP_IO"))?
            {
                let entry = entry.map_err(|err| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to read staged inlay entry: {err}"), "BACKUP_IO"))?;
                if !entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) {
                    continue;
                }
                let file_name = entry.file_name();
                let dest = inlay_dir.join(&file_name);
                std::fs::rename(entry.path(), &dest)
                    .map_err(|err| fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Failed to move staged inlay {}: {err}", file_name.to_string_lossy()), "BACKUP_IO"))?;
                moved_names.insert(file_name);
            }
            for (id, prev_path, old_version) in prev_files {
                if let Some(version) = old_version {
                    if let Some(thumb) = inlay::inlay_thumb_path(&inlay_dir, &id, &version) {
                        let _ = std::fs::remove_file(thumb);
                    }
                }
                if prev_path.file_name().map(|n| !moved_names.contains(n)).unwrap_or(false) {
                    let _ = std::fs::remove_file(&prev_path);
                }
            }
        }

        // Drop inlay files the backup did not bring.
        for id in &old_inlay_ids {
            if !imported_inlay_ids.contains(id) {
                inlay::delete_inlay_file(&inlay_dir, id);
            }
        }
        // fail-import-swap-preload.cjs: the swap after the commit can fail.
        if crate::db::test_flag("fail-import-swap") {
            return Err(ImportError { status: StatusCode::INTERNAL_SERVER_ERROR, message: "injected inlay swap failure".into(), code: "IMPORT_SWAP".into() });
        }
        let _ = std::fs::write(inlay_dir.join(".migrated_to_fs"), format!("{}", now_ms()).as_bytes());

        invalidate_db_cache(&state_worker);
        let db_value = state_worker.db.kv_get("database/database.bin").unwrap_or_default();
        let (db_obj, migration) = decode_database_with_persistent_chat_ids(&state_worker, &db_value)
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e, "BACKUP_DB"))?;
        init_chat_store_from_disk(&state_worker, &db_obj);
        let _ = state_worker.db.checkpoint_wal();
        Ok(ImportSummary {
            assets_restored,
            bytes_received,
            cold_storage_failed: migration.cold_storage_failed,
            plugin_storage_cold_failed: migration.plugin_storage_cold_failed,
        })
    });

    let stall_ms = upload_stall_ms();
    let mut parse_buf: Vec<u8> = Vec::new();
    let mut bytes_received: u64 = 0;
    let mut stream_err: Option<ImportError> = None;

    'upload: loop {
        match tokio::time::timeout(std::time::Duration::from_millis(stall_ms), body.frame()).await {
            Ok(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    bytes_received = bytes_received.saturating_add(data.len() as u64);
                    if max_bytes > 0 && bytes_received > max_bytes {
                        stream_err = Some(fail(StatusCode::PAYLOAD_TOO_LARGE, format!("Backup exceeds max allowed size ({max_bytes} bytes)"), "BACKUP_MAX"));
                        break;
                    }
                    if let Some(cb) = &on_progress {
                        cb(bytes_received);
                    }
                    parse_buf.extend_from_slice(data);
                    let mut parsed_entries: Vec<(String, Vec<u8>)> = Vec::new();
                    if let Err(err) = drain_backup_frames(&mut parse_buf, max_bytes, &mut |name, entry_data| {
                        parsed_entries.push((name, entry_data));
                        Ok(())
                    }) {
                        stream_err = Some(err);
                        break;
                    }
                    for (name, entry_data) in parsed_entries {
                        if tx.send(IngestItem::Entry(name, entry_data)).await.is_err() {
                            break 'upload;
                        }
                    }
                }
            }
            Ok(Some(Err(err))) => {
                stream_err = Some(fail(StatusCode::BAD_REQUEST, format!("Backup upload failed: {err}"), "UPLOAD_ABORTED"));
                break;
            }
            Ok(None) => break,
            Err(_) => {
                stream_err = Some(fail(StatusCode::BAD_GATEWAY, "Backup upload stalled".into(), "UPLOAD_STALLED"));
                break;
            }
        }
    }

    if stream_err.is_none() {
        if let Some(expected) = expected_content_length {
            if expected > 0 && bytes_received != expected {
                stream_err = Some(fail(StatusCode::BAD_REQUEST, "Backup upload interrupted".into(), "UPLOAD_ABORTED"));
            }
        }
    }

    if let Some(err) = stream_err {
        if !matches!(err.code.as_str(), "UPLOAD_STALLED" | "UPLOAD_ABORTED") {
            crate::routes::drain_bounded(body, upload_drain_ceiling(max_bytes)).await;
        }
        drop(tx);
        // Wait for worker rollback cleanup while preserving any encrypted/entry error if worker errored earlier.
        let worker_res = worker.await;
        if matches!(err.code.as_str(), "UPLOAD_STALLED" | "UPLOAD_ABORTED" | "BACKUP_MAX") {
            if let Ok(Err(werr)) = worker_res {
                if werr.code != "UPLOAD_ABORTED" {
                    return Err(werr);
                }
            }
            return Err(err);
        }
        return Err(err);
    }

    let _ = tx
        .send(IngestItem::Commit {
            bytes_received,
            has_trailing_bytes: !parse_buf.is_empty(),
        })
        .await;
    drop(tx);
    match worker.await {
        Ok(res) => res,
        Err(join_err) => Err(fail(StatusCode::INTERNAL_SERVER_ERROR, format!("Backup worker failed: {join_err}"), "BACKUP_DB")),
    }
}

// ── Routes ───────────────────────────────────────────────────────────────────

pub async fn prepare_import_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Json<Value>) -> Response {
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return fail.into_response();
    }
    let busy = || {
        state.import_in_progress.load(std::sync::atomic::Ordering::Acquire)
            || state.inlay_compress.load(std::sync::atomic::Ordering::Acquire)
            || state.server_backup_in_progress.load(std::sync::atomic::Ordering::Acquire)
            || state.inlay_path_change_in_progress.load(std::sync::atomic::Ordering::Acquire)
    };
    if busy() {
        return (StatusCode::CONFLICT, Json(json!({ "error": "Another import or backup operation is already in progress" }))).into_response();
    }
    if let Err(fail) = crate::auth::check_active_session(&state, &headers, crate::auth::CheckActiveSessionOpts {
        allow_expired: false,
        max_expired_age_ms: None,
        changes_data: false,
        allow_during_import: false,
        replaces_data: false,
    }) {
        return fail.into_response();
    }
    // server.cjs: `size` must be a finite, non-negative number (booleans and
    // junk are 400, not silently 0).
    let size = match body.get("size") {
        None | Some(Value::Null) => 0u64,
        Some(Value::Number(n)) => match n.as_f64() {
            Some(f) if f.is_finite() && f >= 0.0 => f.ceil() as u64,
            _ => return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid backup size" }))).into_response(),
        },
        Some(Value::String(s)) => match s.trim().parse::<f64>() {
            Ok(f) if f.is_finite() && f >= 0.0 => f.ceil() as u64,
            _ => return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid backup size" }))).into_response(),
        },
        Some(_) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": "Invalid backup size" }))).into_response(),
    };
    let max_bytes = backup_import_max_bytes();
    if max_bytes > 0 && size > max_bytes {
        return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({ "error": format!("Backup exceeds max allowed size ({max_bytes} bytes)") }))).into_response();
    }
    if size > 0 {
        let required = size.saturating_mul(BACKUP_DISK_HEADROOM);
        let save_dir = state.save_dir.clone();
        let inlay_dir = state.inlay_dir();
        match tokio::task::spawn_blocking(move || {
            let save_check = check_disk_space(&save_dir, required);
            if !save_check.0 {
                return save_check;
            }
            if !crate::path_guard::same_filesystem(&save_dir, &inlay_dir) {
                return check_disk_space(&inlay_dir, required);
            }
            save_check
        }).await {
            Ok((ok, available)) if !ok => {
                return (
                    StatusCode::INSUFFICIENT_STORAGE,
                    Json(json!({ "error": "Insufficient disk space", "available": available, "required": required })),
                )
                    .into_response();
            }
            Ok(_) => {}
            Err(err) => {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": err.to_string() }))).into_response();
            }
        }
    }
    Json(json!({ "ok": true })).into_response()
}

struct ImportFlag(Arc<AppState>);
impl Drop for ImportFlag {
    fn drop(&mut self) {
        self.0.import_in_progress.store(false, std::sync::atomic::Ordering::Release);
    }
}

pub async fn import_route(State(state): State<Arc<AppState>>, headers: HeaderMap, body: Body) -> Response {
    if let Err(fail) = crate::auth::check_auth(&state, &headers, false) {
        return fail.into_response();
    }
    // server.cjs: a backup import is a counted write that the session cap
    // never releases, and only one may run at a time.
    let auth_guard = match crate::auth::check_active_session(&state, &headers, crate::auth::CheckActiveSessionOpts {
        allow_expired: false,
        max_expired_age_ms: None,
        changes_data: true,
        allow_during_import: false,
        replaces_data: true,
    }) {
        Ok(auth) => auth,
        Err(fail) => return fail.into_response(),
    };
    if state.inlay_compress.load(std::sync::atomic::Ordering::Acquire)
        || state.server_backup_in_progress.load(std::sync::atomic::Ordering::Acquire)
        || state.inlay_path_change_in_progress.load(std::sync::atomic::Ordering::Acquire)
    {
        return (StatusCode::CONFLICT, Json(json!({ "error": "Another import or backup operation is already in progress" }))).into_response();
    }
    if state
        .import_in_progress
        .compare_exchange(false, true, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire)
        .is_err()
    {
        return (StatusCode::CONFLICT, Json(json!({ "error": "Another import is already in progress" }))).into_response();
    }
    let import_flag = ImportFlag(state.clone());
    if state.inlay_compress.load(std::sync::atomic::Ordering::Acquire)
        || state.server_backup_in_progress.load(std::sync::atomic::Ordering::Acquire)
        || state.inlay_path_change_in_progress.load(std::sync::atomic::Ordering::Acquire)
    {
        return (StatusCode::CONFLICT, Json(json!({ "error": "Another import or backup operation is already in progress" }))).into_response();
    }
    let content_type = headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    if !content_type.is_empty() && !content_type.contains("application/x-risu-backup") && !content_type.contains("application/octet-stream") {
        return (StatusCode::UNSUPPORTED_MEDIA_TYPE, Json(json!({ "error": "Unsupported backup content-type" }))).into_response();
    }
    let content_length: u64 = headers.get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).unwrap_or(0);
    let max_bytes = backup_import_max_bytes();
    if max_bytes > 0 && content_length > max_bytes {
        crate::routes::drain_bounded(body, upload_drain_ceiling(max_bytes)).await;
        let mut res = (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({ "error": format!("Backup exceeds max allowed size ({max_bytes} bytes)") }))).into_response();
        res.headers_mut().insert(axum::http::header::CONNECTION, HeaderValue::from_static("close"));
        return res;
    }
    let accept = headers.get("accept").and_then(|v| v.to_str().ok()).unwrap_or("");
    if accept.contains("application/x-ndjson") {
        // server.cjs ndjson import: progress lines while streaming upload, heartbeats
        // while processing, one done (or error) line at the end.
        // server.cjs clamps a too-small setting up to 100 rather than ignoring it.
        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }

        let hb_ms = std::env::var("BACKUP_NDJSON_HEARTBEAT_MS").ok().and_then(|v| v.parse::<u64>().ok()).map(|v| v.max(100)).unwrap_or(5000);
        let total_bytes = content_length;
        let (ptx, prx) = tokio::sync::mpsc::channel::<String>(64);
        let state_bg = state.clone();
        tokio::spawn(async move {
            let ptx_h = ptx.clone();
            let ticker = AbortOnDrop(tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(hb_ms)).await;
                    if ptx_h.send("{\"type\":\"heartbeat\"}\n".to_string()).await.is_err() {
                        break;
                    }
                }
            }));
            let ptx_p = ptx.clone();
            let last_emit_ms = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let last_emit_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let on_progress: Arc<dyn Fn(u64) + Send + Sync> = Arc::new(move |bytes| {
                let now = now_ms();
                let prev_ms = last_emit_ms.load(std::sync::atomic::Ordering::Relaxed);
                let prev_bytes = last_emit_bytes.load(std::sync::atomic::Ordering::Relaxed);
                let done = total_bytes > 0 && bytes >= total_bytes;
                if !done && now.saturating_sub(prev_ms) < 100 && bytes.saturating_sub(prev_bytes) < 256 * 1024 {
                    return;
                }
                last_emit_ms.store(now, std::sync::atomic::Ordering::Relaxed);
                last_emit_bytes.store(bytes, std::sync::atomic::Ordering::Relaxed);
                let _ = ptx_p.try_send(format!("{{\"type\":\"progress\",\"bytes\":{bytes},\"totalBytes\":{total_bytes}}}\n"));
            });
            let expected = (content_length > 0).then_some(content_length);
            let summary = import_backup_from_source_with_options(&state_bg, body, max_bytes, expected, Some(on_progress)).await;
            drop(ticker);
            let line = match summary {
                Ok(summary) => format!("{{\"type\":\"done\",\"ok\":true,\"assetsRestored\":{},\"coldStorageFailed\":{},\"pluginStorageColdFailed\":{}}}\n", summary.assets_restored, summary.cold_storage_failed, summary.plugin_storage_cold_failed),
                Err(err) => format!("{{\"type\":\"error\",\"message\":{},\"code\":{}}}\n", serde_json::to_string(&err.message).unwrap_or_else(|_| "\"\"".into()), serde_json::to_string(&err.code).unwrap_or_else(|_| "\"\"".into())),
            };
            drop(import_flag);
            drop(auth_guard);
            let _ = ptx.send(line).await;
        });
        let mut res = Response::new(axum::body::Body::from_stream(
            tokio_stream::wrappers::ReceiverStream::new(prx).map(|line| line.into_bytes()).map(Ok::<_, std::io::Error>),
        ));
        res.headers_mut().insert("content-type", HeaderValue::from_static("application/x-ndjson; charset=utf-8"));
        res.headers_mut().insert("cache-control", HeaderValue::from_static("no-cache, no-transform"));
        return res.into_response();
    }
    let expected = (content_length > 0).then_some(content_length);
    let summary = match import_backup_from_source_with_options(&state, body, max_bytes, expected, None).await {
        Ok(summary) => summary,
        Err(err) => {
            let mut res: Response = err.into();
            res.headers_mut().insert(axum::http::header::CONNECTION, HeaderValue::from_static("close"));
            return res;
        }
    };
    drop(import_flag);
    drop(auth_guard);
    Json(json!({
        "ok": true,
        "assetsRestored": summary.assets_restored,
        "coldStorageFailed": summary.cold_storage_failed,
        "pluginStorageColdFailed": summary.plugin_storage_cold_failed,
    }))
    .into_response()
}

// ── Archive write row helper used by routes ─────────────────────────────────

pub fn archive_row_for_character(state: &AppState, db: &Value, cha_id: &str, accept_lost_chats: bool) -> Result<Value, ImportError> {
    match write_archive_row(state, db, cha_id, accept_lost_chats) {
        Ok(stub) => Ok(stub),
        Err(err) => Err(ImportError { status: StatusCode::from_u16(err.status).unwrap(), message: err.error, code: err.code.to_string() }),
    }
}

pub fn use_gz() {
    let _ = GzEncoder::<Vec<u8>>::new(Vec::new(), Compression::default());
    let _ = GzDecoder::<&[u8]>::new(&[]);
    let _ = sha256_hex(b"x");
    let _ = ChatStore::new();
    let _: Mutex<()> = Mutex::new(());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_roundtrip() {
        let frame = encode_backup_entry("assets/a.png", b"data");
        let mut entries = Vec::new();
        let (parsed, leftover) = parse_backup_chunk(&frame, &mut |name, data| {
            entries.push((name.to_string(), data.to_vec()));
            Ok(())
        })
        .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, "assets/a.png");
        assert_eq!(entries[0].1, b"data");
        assert!(leftover.is_empty());
        assert!(parsed.len() == 1);
    }

    #[test]
    fn storage_keys() {
        assert_eq!(resolve_backup_storage_key("database.risudat").unwrap(), "database/database.bin");
        assert_eq!(resolve_backup_storage_key("a.png").unwrap(), "assets/a.png");
        assert_eq!(resolve_backup_storage_key("coldstorage_banner.png").unwrap(), "assets/coldstorage_banner.png");
        assert_eq!(
            resolve_backup_storage_key("coldstorage_11111111-2222-3333-4444-555555555555.json").unwrap(),
            "coldstorage/11111111-2222-3333-4444-555555555555"
        );
        assert_eq!(resolve_backup_storage_key("inlay/abc.png").unwrap(), "inlay/abc.png");
        assert_eq!(resolve_backup_storage_key("inlay_sidecar/abc").unwrap(), "inlay_sidecar/abc");
        assert_eq!(resolve_backup_storage_key("inlay_meta/abc").unwrap(), "inlay_meta/abc");
        assert_eq!(resolve_backup_storage_key("inlay_thumb/abc").unwrap(), "inlay_thumb/abc");
        assert_eq!(resolve_backup_storage_key("inlay_info/abc").unwrap(), "inlay_info/abc");
        assert!(resolve_backup_storage_key("assets/jwtSecret").is_err());
        assert!(resolve_backup_storage_key("assets/a.png").is_err());
        assert!(resolve_backup_storage_key("inlay_thumb/../evil").is_err());
        assert!(resolve_backup_storage_key("inlay_meta/a/b").is_err());
        assert!(resolve_backup_storage_key("inlay_info/../evil").is_err());
        assert!(resolve_backup_storage_key("../evil").is_err());
        assert!(resolve_backup_storage_key("inlay/a/b").is_err());
        assert!(resolve_backup_storage_key("assets/../evil.png").is_err());
        assert!(resolve_backup_storage_key("assets/sub/pic.png").is_err());
        assert!(resolve_backup_storage_key("inlay_meta/../evil").is_err());
        assert!(resolve_backup_storage_key("inlay_thumb/a\\b").is_err());
        let long_utf8 = "가".repeat(400);
        assert!(resolve_backup_storage_key(&long_utf8).is_err());
    }

    #[test]
    fn failed_import_preserves_preexisting_kv_assets_and_handles_null_chat_entries() {
        let dir = std::env::temp_dir().join(format!("prust-bkp-preserve-{}", uuid::Uuid::new_v4()));
        let save_dir = dir.join("save");
        std::fs::create_dir_all(&save_dir).unwrap();
        let db = Arc::new(crate::db::open_db(&save_dir).unwrap());
        let state = AppState::new(db.clone(), save_dir.clone(), None);
        db.kv_set("assets/existing.png", b"original-asset-bytes").unwrap();
        db.kv_set("jwtSecret", b"do-not-clobber").unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            // 1. Overwrite existing asset then fail due to missing database -> original asset must remain intact.
            let bad = encode_backup_entry("existing.png", b"new-overwritten-bytes");
            let err = match import_backup_from_source(&state, Body::from(bad), 0).await {
                Ok(_) => panic!("expected BACKUP_NO_DATABASE"),
                Err(e) => e,
            };
            assert_eq!(err.code, "BACKUP_NO_DATABASE");
            assert_eq!(db.kv_get("assets/existing.png").as_deref(), Some(b"original-asset-bytes".as_slice()));
            assert!(db.kv_list("__import_stage/").unwrap_or_default().is_empty());

            // 2. Crafted entry targeting root KV key via assets/ prefix must fail.
            let craft = [
                encode_backup_entry("assets/jwtSecret", b"evil"),
                encode_backup_entry("database.risudat", &encode_risu_save_compressed(&json!({ "characters": [] }))),
            ]
            .concat();
            let err2 = match import_backup_from_source(&state, Body::from(craft), 0).await {
                Ok(_) => panic!("expected BACKUP_BAD_NAME"),
                Err(e) => e,
            };
            assert_eq!(err2.code, "BACKUP_BAD_NAME");
            assert_eq!(db.kv_get("jwtSecret").as_deref(), Some(b"do-not-clobber".as_slice()));

            // 3. Valid backup with coldstorage_banner.png + null element in characters array must succeed without panicking.
            let db_bytes = encode_risu_save_compressed(&json!({ "characters": [null, { "name": "Ok" }], "modules": [] }));
            let good = [
                encode_backup_entry("coldstorage_banner.png", b"banner-bytes"),
                encode_backup_entry("database.risudat", &db_bytes),
            ]
            .concat();
            let summary = import_backup_from_source(&state, Body::from(good), 0).await.unwrap();
            assert_eq!(summary.assets_restored, 1);
            assert_eq!(db.kv_get("assets/coldstorage_banner.png").as_deref(), Some(b"banner-bytes".as_slice()));
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn streaming_frame_drain_handles_split_chunks() {
        let f1 = encode_backup_entry("assets/a.png", b"hello");
        let f2 = encode_backup_entry("database.risudat", b"world!");
        let combined = [f1, f2].concat();
        let mut buf = Vec::new();
        let mut out = Vec::new();
        for ch in combined.chunks(3) {
            buf.extend_from_slice(ch);
            drain_backup_frames(&mut buf, 1024, &mut |name, data| {
                out.push((name, data));
                Ok(())
            })
            .unwrap();
        }
        assert!(buf.is_empty());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], ("assets/a.png".to_string(), b"hello".to_vec()));
        assert_eq!(out[1], ("database.risudat".to_string(), b"world!".to_vec()));
    }

    #[test]
    fn rejected_import_cleans_up_inlay_staging_and_rejects_truncated_tail() {
        let dir = std::env::temp_dir().join(format!("prust-bkp-stage-{}", uuid::Uuid::new_v4()));
        let save_dir = dir.join("save");
        std::fs::create_dir_all(&save_dir).unwrap();
        let db = Arc::new(crate::db::open_db(&save_dir).unwrap());
        let state = AppState::new(db, save_dir.clone(), None);
        let inlay_dir = inlay::default_inlay_dir(&save_dir);
        inlay::write_inlay_file(&inlay_dir, "keep-1", "png", b"live-png", None).unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            // Backup replaces keep-1 inlay, then omits database.risudat -> must keep live-png and remove .import-staging-*
            let bad = encode_backup_entry("inlay/keep-1.png", b"staged-replacement");
            let err = match import_backup_from_source(&state, Body::from(bad), 0).await {
                Ok(_) => panic!("expected BACKUP_NO_DATABASE"),
                Err(e) => e,
            };
            assert_eq!(err.code, "BACKUP_NO_DATABASE");

            // Truncated trailing bytes must return BACKUP_TRUNCATED
            let valid_db = encode_risu_save_compressed(&json!({ "characters": [], "modules": [] }));
            let mut truncated = encode_backup_entry("database.risudat", &valid_db);
            truncated.extend_from_slice(&[5, 0, 0, 0, b'a', b'b']);
            let err2 = match import_backup_from_source(&state, Body::from(truncated), 0).await {
                Ok(_) => panic!("expected BACKUP_TRUNCATED"),
                Err(e) => e,
            };
            assert_eq!(err2.code, "BACKUP_TRUNCATED");
        });

        let live = inlay::read_inlay_file(&inlay_dir, "keep-1").unwrap();
        assert_eq!(live.buffer, b"live-png");
        let stray_staging = std::fs::read_dir(&inlay_dir)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(".import-staging-"));
        assert!(!stray_staging, "temporary staging directory leaked");
        let _ = std::fs::remove_dir_all(&dir);
    }
}