//! Character archive (server.cjs archive section): deactivating characters
//! moves their full payload into `archive/<chaId>/<archivedAt>` kv rows with
//! `archive-meta/` index rows; guards protect stub-flag and asset references.

use crate::chat_store::{merge_chat_stub_with_full_chat, ChatStore};
use crate::db::Db;
use crate::hash::calculate_hash;
use crate::manifests::{hydrate_asset_manifests, ManifestStore};
use crate::risu_save::{decode_risu_save, encode_risu_save_legacy, preset_template};
use crate::state::now_ms;
use indexmap::IndexSet;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{OnceLock, RwLock};
use std::sync::Mutex;

pub const ARCHIVE_PREFIX: &str = "archive/";
pub const ARCHIVE_META_PREFIX: &str = "archive-meta/";
pub const ARCHIVE_FORMAT_VERSION: i64 = 1;
/// server.cjs: env override so a test can purge rows it just wrote.
fn archive_orphan_grace_ms() -> u64 {
    std::env::var("POCKETRISU_ARCHIVE_ORPHAN_GRACE_MS")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| n as u64)
        .unwrap_or(10 * 60 * 1000)
}
pub const INLAY_REFS_VERSION: i64 = 2;

pub fn is_archivable_cha_id(cha_id: &str) -> bool {
    !cha_id.is_empty()
        && cha_id.len() <= 256
        && !cha_id.contains('/')
        && cha_id != "\u{a7}temp"
        && cha_id != "\u{a7}playground"
}

pub fn is_valid_archived_at(v: Option<&Value>) -> bool {
    v.and_then(crate::hash::as_i64).map(|n| n > 0).unwrap_or(false)
}

pub fn archive_row_id(cha_id: &str, archived_at: i64) -> String {
    format!("{cha_id}/{archived_at}")
}

pub fn archive_key(cha_id: &str, archived_at: i64) -> String {
    format!("{ARCHIVE_PREFIX}{cha_id}/{archived_at}")
}

pub fn archive_meta_key(cha_id: &str, archived_at: i64) -> String {
    format!("{ARCHIVE_META_PREFIX}{cha_id}/{archived_at}")
}

pub struct ArchiveRowKey {
    pub cha_id: String,
    pub archived_at: i64,
    pub row_id: String,
}

pub fn parse_archive_row_key(key: &str, prefix: &str) -> Option<ArchiveRowKey> {
    let row_id = key.strip_prefix(prefix)?;
    let slash = row_id.rfind('/')?;
    if slash == 0 {
        return None;
    }
    let cha_id = &row_id[..slash];
    let archived_at: i64 = row_id[slash + 1..].parse().ok()?;
    if !is_archivable_cha_id(cha_id) || archived_at <= 0 {
        return None;
    }
    Some(ArchiveRowKey { cha_id: cha_id.to_string(), archived_at, row_id: row_id.to_string() })
}

pub struct ArchivedStub {
    pub cha_id: String,
    pub name: String,
    pub archived_at: i64,
    pub trashed_at: Option<i64>,
    pub stub: Value,
}

pub fn archived_stubs_of(db_obj: &Value) -> Vec<ArchivedStub> {
    let Some(list) = db_obj.get("nodeOnlyArchivedCharacters").and_then(|l| l.as_array()) else {
        return Vec::new();
    };
    list.iter()
        .filter(|s| s.get("chaId").and_then(|v| v.as_str()).is_some() && is_valid_archived_at(s.get("archivedAt")))
        .map(|s| ArchivedStub {
            cha_id: s.get("chaId").and_then(|v| v.as_str()).unwrap().to_string(),
            name: s.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            archived_at: s.get("archivedAt").and_then(crate::hash::as_i64).unwrap(),
            trashed_at: s.get("trashedAt").and_then(crate::hash::as_i64).filter(|&n| n > 0),
            stub: s.clone(),
        })
        .collect()
}

pub fn read_archive_meta(db: &Db, cha_id: &str, archived_at: i64) -> Result<Option<Value>, String> {
    let Some(raw) = db.kv_get(&archive_meta_key(cha_id, archived_at)) else { return Ok(None) };
    let meta: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    let valid = meta.get("chaId").and_then(|v| v.as_str()) == Some(cha_id)
        && meta.get("archivedAt").and_then(crate::hash::as_i64) == Some(archived_at)
        && meta.get("assetRefs").and_then(|a| a.as_array()).is_some();
    if !valid {
        return Err(format!("archive index malformed: {}", archive_row_id(cha_id, archived_at)));
    }
    Ok(Some(meta))
}

pub fn list_archive_metas(db: &Db) -> Result<Vec<Value>, String> {
    let mut out = Vec::new();
    for key in db.kv_list(ARCHIVE_META_PREFIX).unwrap_or_default() {
        let parsed = parse_archive_row_key(&key, ARCHIVE_META_PREFIX).ok_or_else(|| format!("archive index key malformed: {key}"))?;
        if let Some(meta) = read_archive_meta(db, &parsed.cha_id, parsed.archived_at)? {
            out.push(meta);
        }
    }
    Ok(out)
}

pub fn decode_archive_payload(db: &Db, cha_id: &str, archived_at: i64) -> Result<Option<(Value, usize)>, String> {
    let Some(raw) = db.kv_get(&archive_key(cha_id, archived_at)) else { return Ok(None) };
    let payload = crate::hash::normalize_json(
        &decode_risu_save(&raw).map_err(|_| format!("archive payload malformed: {}", archive_row_id(cha_id, archived_at)))?,
    );
    let character = payload.get("character").cloned();
    let valid = character
        .as_ref()
        .and_then(|c| c.get("chaId").and_then(|v| v.as_str()))
        == Some(cha_id)
        && payload.get("archivedAt").and_then(crate::hash::as_i64) == Some(archived_at)
        && character.as_ref().and_then(|c| c.get("chats").and_then(|v| v.as_array())).is_some();
    if !valid {
        return Err(format!("archive payload malformed: {}", archive_row_id(cha_id, archived_at)));
    }
    Ok(Some((payload, raw.len())))
}

pub fn list_archive_payload_keys_for(db: &Db, cha_id: &str) -> Vec<String> {
    db.kv_list(&format!("{ARCHIVE_PREFIX}{cha_id}/")).unwrap_or_default()
}

pub fn has_any_archive_payload(db: &Db, cha_id: &str) -> bool {
    db.kv_list(&format!("{ARCHIVE_PREFIX}{cha_id}/")).map(|l| !l.is_empty()).unwrap_or(false)
}

pub fn build_archived_character_stub(character: &Value, archived_at: i64, bytes: u64) -> Value {
    let chats = character.get("chats").and_then(|c| c.as_array()).cloned().unwrap_or_default();
    let mut stub = json!({
        "chaId": character.get("chaId"),
        "name": character.get("name").and_then(|v| v.as_str()).unwrap_or(""),
        "image": character.get("image").and_then(|v| v.as_str()).unwrap_or(""),
        "tags": character.get("tags").and_then(|v| v.as_array()).map(|tags| tags.iter().filter(|t| t.is_string()).cloned().collect::<Vec<_>>()).unwrap_or_default(),
        "lastInteraction": character.get("lastInteraction").and_then(|v| v.as_f64()).unwrap_or(0.0),
        "archivedAt": archived_at,
        "bytes": bytes,
        "chatCount": chats.len(),
        "chatIds": chats.iter().filter_map(|c| c.get("id").and_then(|v| v.as_str()).map(|s| s.to_string())).collect::<Vec<_>>(),
    });
    if let Some(nickname) = character.get("nickname").and_then(|v| v.as_str()) {
        stub.as_object_mut().unwrap().insert("nickname".into(), json!(nickname));
    }
    if let Some(creation) = character.get("creation_date").and_then(|v| v.as_f64()) {
        stub.as_object_mut().unwrap().insert("creation_date".into(), json!(creation));
    }
    stub
}

pub fn is_bodiless_chat(chat: &Value) -> bool {
    chat.get("_stub").and_then(|v| v.as_bool()) == Some(true)
        || chat.get("message").and_then(|v| v.as_array()).is_none()
}

fn empty_chat_from(chat: &Value) -> Value {
    let mut out = Map::new();
    out.insert("note".into(), json!(""));
    out.insert("localLore".into(), json!([]));
    if let Some(map) = chat.as_object() {
        for (k, v) in map {
            if k == "_stub" {
                continue;
            }
            out.insert(k.clone(), v.clone());
        }
    }
    out.insert("message".into(), json!([]));
    Value::Object(out)
}

/// hydrateCharacterForArchive: full chats + manifests for one character.
pub fn hydrate_character_for_archive(
    state: &crate::state::AppState,
    character: &Value,
    accept_lost_chats: bool,
) -> Result<Value, ArchiveHydrateError> {
    let shell = json!({ "characters": [character] });
    let hydrated = hydrate_asset_manifests(&state.manifests, &shell)
        .map_err(|e| ArchiveHydrateError { code: "ARCHIVE_HYDRATE", message: e.to_string(), chats: vec![] })?;
    let full = {
        let store = crate::chat_store::reassemble_full_db(&state.chat_store, &hydrated);
        store.get("characters").and_then(|c| c.as_array()).unwrap()[0].clone()
    };
    let full = if full
        .get("chats")
        .and_then(|c| c.as_array())
        .map(|chats| chats.iter().any(|ch| ch.get("_stub").and_then(|v| v.as_bool()) == Some(true) && ch.get("message").and_then(|v| v.as_array()).is_none()))
        .unwrap_or(false)
    {
        restore_unmerged_archived_chats(state, &json!({ "characters": [full] })).db.get("characters").and_then(|c| c.as_array()).unwrap()[0].clone()
    } else {
        full
    };
    let chats = full.get("chats").and_then(|c| c.as_array()).cloned().unwrap_or_default();
    let lost: Vec<&Value> = chats.iter().filter(|c| is_bodiless_chat(c)).collect();
    if !lost.is_empty() && !accept_lost_chats {
        return Err(ArchiveHydrateError {
            code: "ARCHIVE_CHATS_UNAVAILABLE",
            message: format!("{} chat(s) of \"{}\" have no body on the server", lost.len(), character.get("name").and_then(|v| v.as_str()).unwrap_or("")),
            chats: lost.iter().map(|c| c.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string()).collect(),
        });
    }
    let mut out = full.as_object().unwrap().clone();
    if !lost.is_empty() {
        out.insert("chats".into(), Value::Array(chats.iter().map(|c| if is_bodiless_chat(c) { empty_chat_from(c) } else { c.clone() }).collect()));
    }
    Ok(crate::hash::normalize_json(&Value::Object(out)))
}

pub struct ArchiveHydrateError {
    pub code: &'static str,
    pub message: String,
    pub chats: Vec<String>,
}

pub fn find_archive_conflicts(
    prev: Option<&Value>,
    next: &Value,
    patch: Option<&Value>,
    db: Option<&Db>,
    chat_store: Option<&ChatStore>,
) -> Option<String> {
    if !patch_touches_character_lists(patch) {
        return None;
    }
    let archived: HashSet<String> = archived_stubs_of(next).into_iter().map(|s| s.cha_id).collect();
    let next_chars = next.get("characters").and_then(|c| c.as_array());
    if !archived.is_empty() {
        for c in next_chars.unwrap_or(&Vec::new()) {
            if let Some(cha_id) = c.get("chaId").and_then(|v| v.as_str()) {
                if archived.contains(cha_id) {
                    return Some(format!("character {cha_id} is both active and deactivated"));
                }
            }
        }
    }
    let prev_ids: HashSet<String> = prev
        .and_then(|p| p.get("characters").and_then(|c| c.as_array()))
        .map(|chars| chars.iter().filter_map(|c| c.get("chaId").and_then(|v| v.as_str()).map(str::to_string)).collect())
        .unwrap_or_default();
    for c in next_chars.unwrap_or(&Vec::new()) {
        let Some(cha_id) = c.get("chaId").and_then(|v| v.as_str()) else { continue };
        if prev_ids.contains(cha_id) {
            continue;
        }
        let has_payload = db.map(|d| has_any_archive_payload(d, cha_id)).unwrap_or(false);
        if !has_payload {
            continue;
        }
        let has_stub_chat = c
            .get("chats")
            .and_then(|ch| ch.as_array())
            .map(|chats| chats.iter().any(|ch| ch.get("_stub").and_then(|v| v.as_bool()) == Some(true)))
            .unwrap_or(false);
        let store_has_char = chat_store.map(|s| s.chats_of(cha_id).is_some()).unwrap_or(true);
        if has_stub_chat && !store_has_char {
            return Some(format!("character {cha_id} returned from the archive without activation"));
        }
    }
    None
}

pub fn patch_touches_character_lists(patch: Option<&Value>) -> bool {
    let Some(ops) = patch.and_then(|p| p.as_array()) else { return true };
    ops.iter().any(|op| {
        op.get("path").and_then(|v| v.as_str()).map(|path| {
            path.is_empty() || path.starts_with("/characters") || path.starts_with("/nodeOnlyArchivedCharacters")
        }).unwrap_or(false)
    })
}

pub fn find_unmerged_archived_chats(state: &crate::state::AppState, full_db: &Value) -> Vec<String> {
    let mut out = Vec::new();
    for c in full_db.get("characters").and_then(|c| c.as_array()).unwrap_or(&Vec::new()) {
        let Some(cha_id) = c.get("chaId").and_then(|v| v.as_str()) else { continue };
        let Some(chats) = c.get("chats").and_then(|c| c.as_array()) else { continue };
        if !chats.iter().any(|ch| ch.get("_stub").and_then(|v| v.as_bool()) == Some(true)) {
            continue;
        }
        if has_any_archive_payload(&state.db, cha_id) {
            out.push(cha_id.to_string());
        }
    }
    out
}

pub struct RestoreResult {
    pub db: Value,
    pub restored: Vec<String>,
    pub unresolved: Vec<String>,
}

pub fn restore_unmerged_archived_chats(state: &crate::state::AppState, full_db: &Value) -> RestoreResult {
    let lacks_body = |ch: &Value| ch.get("_stub").and_then(|v| v.as_bool()) == Some(true) && ch.get("message").and_then(|v| v.as_array()).is_none();
    let mut result = RestoreResult { db: full_db.clone(), restored: Vec::new(), unresolved: Vec::new() };
    let Some(characters) = full_db.get("characters").and_then(|c| c.as_array()) else { return result };
    let mut next_characters: Option<Vec<Value>> = None;
    for (i, c) in characters.iter().enumerate() {
        let Some(cha_id) = c.get("chaId").and_then(|v| v.as_str()) else { continue };
        let chats = c.get("chats").and_then(|c| c.as_array());
        if !chats.map(|chats| chats.iter().any(lacks_body)).unwrap_or(false) {
            continue;
        }
        let mut rows: Vec<ArchiveRowKey> = list_archive_payload_keys_for(&state.db, cha_id)
            .iter()
            .filter_map(|key| parse_archive_row_key(key, ARCHIVE_PREFIX))
            .filter(|row| row.cha_id == cha_id)
            .collect();
        rows.sort_by_key(|row| std::cmp::Reverse(row.archived_at));
        if rows.is_empty() {
            continue;
        }
        let wanted: HashSet<String> = chats
            .unwrap()
            .iter()
            .filter(|ch| lacks_body(ch) && ch.get("id").and_then(|v| v.as_str()).is_some())
            .map(|ch| ch.get("id").and_then(|v| v.as_str()).unwrap().to_string())
            .collect();
        let mut found: HashMap<String, Value> = HashMap::new();
        for row in &rows {
            if found.len() == wanted.len() {
                break;
            }
            let Ok(Some(decoded)) = decode_archive_payload(&state.db, cha_id, row.archived_at) else { continue };
            if let Some(archive_chats) = decoded.0.get("character").and_then(|c| c.get("chats")).and_then(|v| v.as_array()) {
                for chat in archive_chats {
                    if let Some(id) = chat.get("id").and_then(|v| v.as_str()) {
                        if wanted.contains(id) && !found.contains_key(id) && chat.get("message").and_then(|m| m.as_array()).is_some() {
                            found.insert(id.to_string(), chat.clone());
                        }
                    }
                }
            }
        }
        let new_chats: Vec<Value> = chats.unwrap().iter().map(|ch| {
            if !lacks_body(ch) {
                return ch.clone();
            }
            let id = ch.get("id").and_then(|v| v.as_str());
            let body = id.and_then(|id| found.get(id).cloned());
            match body {
                Some(body) => {
                    result.restored.push(format!("{cha_id}/{}", id.unwrap_or("?")));
                    merge_chat_stub_with_full_chat(ch, Some(&body))
                }
                None => {
                    result.unresolved.push(format!("{cha_id}/{}", id.unwrap_or("?")));
                    ch.clone()
                }
            }
        }).collect();
        if !found.is_empty() {
            let mut char_map = c.as_object().unwrap().clone();
            char_map.insert("chats".into(), Value::Array(new_chats));
            next_characters.get_or_insert_with(|| characters.to_vec())[i] = Value::Object(char_map);
        }
    }
    if let Some(next_characters) = next_characters {
        let mut out = full_db.as_object().unwrap().clone();
        out.insert("characters".into(), Value::Array(next_characters));
        result.db = Value::Object(out);
    }
    result
}

static REPORTED_UNRESOLVED: std::sync::LazyLock<RwLock<HashSet<String>>> = std::sync::LazyLock::new(|| RwLock::new(HashSet::new()));
// lazy init to avoid const ctor issues

const MAX_REPORTED_UNRESOLVED: usize = 4096;

pub fn restore_archived_chats_for_disk(state: &crate::state::AppState, full_db: &Value) -> Value {
    let r = restore_unmerged_archived_chats(state, full_db);
    let fresh: Vec<String> = {
        let guard = REPORTED_UNRESOLVED.read().unwrap_or_else(|e| e.into_inner());
        r.unresolved.iter().filter(|key| !guard.contains(*key)).cloned().collect()
    };
    if !fresh.is_empty() {
        let mut guard = REPORTED_UNRESOLVED.write().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_REPORTED_UNRESOLVED {
            guard.clear();
        }
        for key in fresh {
            if guard.len() >= MAX_REPORTED_UNRESOLVED {
                break;
            }
            guard.insert(key);
        }
    }
    r.db
}

pub fn inline_archived_characters(state: &crate::state::AppState, db_obj: &mut Value) -> Result<(), String> {
    let stubs = archived_stubs_of(db_obj);
    if !stubs.is_empty() {
        if db_obj.get("characters").and_then(|c| c.as_array()).is_none() {
            db_obj.as_object_mut().unwrap().insert("characters".into(), json!([]));
        }
        let present: HashSet<String> = db_obj
            .get("characters")
            .and_then(|c| c.as_array())
            .map(|chars| chars.iter().filter_map(|c| c.get("chaId").and_then(|v| v.as_str()).map(str::to_string)).collect())
            .unwrap_or_default();
        let mut missing: Vec<String> = Vec::new();
        for stub in &stubs {
            if present.contains(&stub.cha_id) {
                continue;
            }
            let decoded = decode_archive_payload(&state.db, &stub.cha_id, stub.archived_at).ok().flatten();
            let Some(decoded) = decoded else {
                missing.push(if stub.name.is_empty() { stub.cha_id.clone() } else { stub.name.clone() });
                continue;
            };
            let mut inlined = decoded.0.get("character").unwrap().as_object().unwrap().clone();
            if let Some(trashed_at) = stub.trashed_at {
                inlined.insert("trashTime".into(), json!(trashed_at));
            } else {
                inlined.remove("trashTime");
            }
            db_obj.get_mut("characters").and_then(|c| c.as_array_mut()).unwrap().push(Value::Object(inlined));
        }
        if !missing.is_empty() {
            return Err(format!("Deactivated character data missing: {}", missing.join(", ")));
        }
    }
    if let Some(map) = db_obj.as_object_mut() {
        map.remove("nodeOnlyArchivedCharacters");
    }
    Ok(())
}

pub fn find_stub_flag_loss_chats(full_db: &Value) -> Vec<Value> {
    let mut losses = Vec::new();
    for (ci, c) in full_db.get("characters").and_then(|c| c.as_array()).unwrap_or(&Vec::new()).iter().enumerate() {
        let Some(chats) = c.get("chats").and_then(|c| c.as_array()) else { continue };
        for (chi, chat) in chats.iter().enumerate() {
            let is_stub = chat.get("_stub").and_then(|v| v.as_bool()) == Some(true);
            let has_message = chat.get("message").and_then(|v| v.as_array()).is_some();
            if !is_stub && !has_message {
                losses.push(json!({
                    "chaId": c.get("chaId").and_then(|v| v.as_str()),
                    "charIndex": ci,
                    "chatIndex": chi,
                    "chatId": chat.get("id"),
                }));
            }
        }
    }
    losses
}

/// writeArchiveRow: verified row + index for one live character.
pub fn write_archive_row(
    state: &crate::state::AppState,
    db: &Value,
    cha_id: &str,
    accept_lost_chats: bool,
) -> Result<Value, ArchiveWriteResult> {
    let character = db
        .get("characters")
        .and_then(|c| c.as_array())
        .and_then(|chars| chars.iter().find(|c| c.get("chaId").and_then(|v| v.as_str()) == Some(cha_id)))
        .cloned();
    let Some(character) = character else {
        return Err(ArchiveWriteResult { status: 404, error: "Character not found".into(), code: "ARCHIVE_CHARACTER_NOT_FOUND", chats: vec![] });
    };
    if archived_stubs_of(db).iter().any(|s| s.cha_id == cha_id) {
        return Err(ArchiveWriteResult { status: 409, error: "Character is already deactivated".into(), code: "ARCHIVE_ALREADY", chats: vec![] });
    }
    let mut full = match hydrate_character_for_archive(state, &character, accept_lost_chats) {
        Ok(full) => full,
        Err(err) => {
            return Err(ArchiveWriteResult {
                status: 409,
                error: err.message,
                code: err.code,
                chats: err.chats,
            })
        }
    };
    if let Some(map) = full.as_object_mut() {
        map.remove("trashTime");
    }
    let mut archived_at = now_ms() as i64;
    while state.db.kv_size(&archive_key(cha_id, archived_at)).unwrap_or(0) > 0
        || state.db.kv_get(&archive_meta_key(cha_id, archived_at)).is_some()
    {
        archived_at += 1;
    }
    let payload = json!({
        "v": ARCHIVE_FORMAT_VERSION,
        "chaId": cha_id,
        "archivedAt": archived_at,
        "character": full,
    });
    let encoded = encode_risu_save_legacy(&payload);
    let key = archive_key(cha_id, archived_at);
    if let Err(err) = state.db.kv_set(&key, &encoded) {
        return Err(ArchiveWriteResult {
            status: 500,
            error: format!("Archive write failed: {err}"),
            code: "ARCHIVE_WRITE_FAILED",
            chats: vec![],
        });
    }
    // Read back and verify once.
    let verify_err = match decode_archive_payload(&state.db, cha_id, archived_at) {
        Err(err) => Some(err),
        Ok(None) => Some("archive row disappeared after write".to_string()),
        Ok(Some((readback, _))) => {
            if calculate_hash(&readback["character"]) != calculate_hash(&full) {
                Some("read-back does not match".to_string())
            } else {
                None
            }
        }
    };
    if let Some(err) = verify_err {
        let _ = state.db.kv_del(&key);
        return Err(ArchiveWriteResult { status: 500, error: format!("Archive verification failed: {err}"), code: "ARCHIVE_VERIFY_FAILED", chats: vec![] });
    }
    let full_chats = full.get("chats").and_then(|c| c.as_array()).cloned().unwrap_or_default();
    let mut card = full.as_object().unwrap().clone();
    card.remove("chats");
    let inlay_refs = add_inlay_ref_counts(&full_chats);
    let asset_refs = build_uncleanable_set(&json!({ "characters": [full] }), true);
    let meta = json!({
        "v": ARCHIVE_FORMAT_VERSION,
        "chaId": cha_id,
        "archivedAt": archived_at,
        "name": full.get("name").and_then(|v| v.as_str()).unwrap_or(""),
        "image": full.get("image").and_then(|v| v.as_str()).unwrap_or(""),
        "bytes": encoded.len(),
        "chatCount": character.get("chats").and_then(|c| c.as_array()).map(|a| a.len()).unwrap_or(full_chats.len()),
        "chatIds": full_chats.iter().filter_map(|c| c.get("id").and_then(|v| v.as_str()).map(str::to_string)).collect::<Vec<_>>(),
        "cardBytes": json_length(&Value::Object(card.clone())),
        "chatBytes": json_length(&Value::Array(full_chats.clone())),
        "assetRefs": asset_refs,
        "inlayRefs": inlay_refs,
        "inlayRefsVersion": INLAY_REFS_VERSION,
    });
    if let Err(err) = state.db.kv_set(&archive_meta_key(cha_id, archived_at), &serde_json::to_vec(&meta).unwrap()) {
        let _ = state.db.kv_del(&key);
        return Err(ArchiveWriteResult {
            status: 500,
            error: format!("Archive index write failed: {err}"),
            code: "ARCHIVE_META_WRITE_FAILED",
            chats: vec![],
        });
    }
    Ok(build_archived_character_stub(&full, archived_at, encoded.len() as u64))
}

pub struct ArchiveWriteResult {
    pub status: u16,
    pub error: String,
    pub code: &'static str,
    pub chats: Vec<String>,
}
pub fn json_length(value: &Value) -> usize {
    value.to_string().encode_utf16().count()
}

fn inlay_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{\{(?:inlay|inlayed|inlayeddata)::(.+?)\}\}").unwrap())
}

/// Counts every place a chat keeps an inlay token: message texts, swipes and
/// script variables.
pub fn add_inlay_ref_counts(chats: &[Value]) -> Value {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let re = inlay_ref_re();
    let mut scan = |text: &str| {
        for cap in re.captures_iter(text) {
            *counts.entry(cap[1].to_string()).or_insert(0) += 1;
        }
    };
    for chat in chats {
        if let Some(scriptstate) = chat.get("scriptstate").and_then(|s| s.as_object()) {
            for value in scriptstate.values() {
                if let Some(text) = value.as_str() {
                    scan(text);
                }
            }
        }
        for msg in chat.get("message").and_then(|m| m.as_array()).unwrap_or(&Vec::new()) {
            if let Some(data) = msg.get("data").and_then(|d| d.as_str()) {
                scan(data);
            }
            if let Some(swipes) = msg.get("swipes").and_then(|s| s.as_array()) {
                for swipe in swipes {
                    if let Some(text) = swipe.as_str() {
                        scan(text);
                    }
                }
            }
        }
    }
    let map: Map<String, Value> = counts.into_iter().map(|(k, v)| (k, json!(v))).collect();
    Value::Object(map)
}

pub fn list_orphan_archive_rows(db: &Db, db_obj: &Value) -> (Vec<(String, u64)>, Vec<String>, u64) {
    let referenced: HashSet<String> = archived_stubs_of(db_obj).into_iter().map(|s| archive_row_id(&s.cha_id, s.archived_at)).collect();
    let youngest_orphan = (now_ms() as i64) - archive_orphan_grace_ms() as i64;
    let mut payloads = Vec::new();
    let mut metas = Vec::new();
    let mut bytes = 0u64;
    for key in db.kv_list(ARCHIVE_PREFIX).unwrap_or_default() {
        let Some(parsed) = parse_archive_row_key(&key, ARCHIVE_PREFIX) else { continue };
        if referenced.contains(&parsed.row_id) || parsed.archived_at > youngest_orphan {
            continue;
        }
        let size = db.kv_size(&key).unwrap_or(0);
        payloads.push((key, size));
        bytes = bytes.saturating_add(size);
    }
    for key in db.kv_list(ARCHIVE_META_PREFIX).unwrap_or_default() {
        let Some(parsed) = parse_archive_row_key(&key, ARCHIVE_META_PREFIX) else { continue };
        if referenced.contains(&parsed.row_id) || parsed.archived_at > youngest_orphan {
            continue;
        }
        metas.push(key);
    }
    (payloads, metas, bytes)
}

pub fn purge_orphan_archive_rows(db: &Db, db_obj: &Value) -> Value {
    let (payloads, metas, bytes) = list_orphan_archive_rows(db, db_obj);
    for (key, _) in &payloads {
        let _ = db.kv_del(key);
    }
    for key in &metas {
        let _ = db.kv_del(key);
    }
    json!({ "ok": true, "deleted": payloads.len(), "metas": metas.len(), "bytes": bytes })
}

pub fn stats_basename(s: &Value) -> Option<String> {
    let text = s.as_str()?;
    let text = text.replace('\\', "/");
    text.split('/').next_back().filter(|b| !b.is_empty()).map(str::to_string)
}

fn extract_asset_refs_from_text(value: &Value) -> Vec<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"assets[/\\][\w-]+\.\w+").unwrap());
    let text = if let Some(s) = value.as_str() {
        s.to_string()
    } else {
        value.to_string()
    };
    re.captures_iter(&text).map(|cap| cap[0].to_string()).collect()
}

pub fn build_uncleanable_set(db_obj: &Value, include_module_assets: bool) -> Vec<String> {
    let mut set: IndexSet<String> = IndexSet::new();
    let mut add = |v: Option<&Value>| {
        if let Some(v) = v {
            if let Some(bn) = stats_basename(v) {
                set.insert(bn);
            }
        }
    };
    add(db_obj.get("customBackground"));
    add(db_obj.get("userIcon"));
    add(db_obj.get("messageSound"));
    add(db_obj.get("translateSound"));
    for s in db_obj.get("customSounds").and_then(|s| s.as_array()).unwrap_or(&Vec::new()) {
        add(s.get("path"));
    }
    add(db_obj.get("NAIImgConfig").and_then(|c| c.get("character_image")));
    add(db_obj.get("NAIImgConfig").and_then(|c| c.get("image")));
    add(db_obj.get("wavespeedImage").and_then(|c| c.get("reference_image")));
    for cha in db_obj.get("characters").and_then(|c| c.as_array()).unwrap_or(&Vec::new()) {
        add(cha.get("image"));
        for em in cha.get("emotionImages").and_then(|e| e.as_array()).unwrap_or(&Vec::new()) {
            add(em.get(1));
        }
        for em in cha.get("additionalAssets").and_then(|e| e.as_array()).unwrap_or(&Vec::new()) {
            add(em.get(1));
        }
        for v in cha.get("vits").and_then(|v| v.get("files")).and_then(|f| f.as_object()).map(|f| f.values().cloned().collect::<Vec<_>>()).unwrap_or_default() {
            add(Some(&v));
        }
        for a in cha.get("ccAssets").and_then(|a| a.as_array()).unwrap_or(&Vec::new()) {
            add(a.get("uri"));
        }
        add(cha.get("gptSoVitsConfig").and_then(|c| c.get("ref_audio_data").and_then(|d| d.get("assetId"))));
    }
    for m in db_obj.get("modules").and_then(|m| m.as_array()).unwrap_or(&Vec::new()) {
        if include_module_assets {
            for a in m.get("assets").and_then(|a| a.as_array()).unwrap_or(&Vec::new()) {
                add(a.get(1));
            }
        }
        add(m.get("icon"));
    }
    for p in db_obj.get("personas").and_then(|p| p.as_array()).unwrap_or(&Vec::new()) {
        add(p.get("icon"));
        add(p.get("image"));
        let embedded = p.get("embeddedModule");
        if include_module_assets {
            for a in embedded.and_then(|e| e.get("assets")).and_then(|a| a.as_array()).unwrap_or(&Vec::new()) {
                add(a.get(1));
            }
        }
        add(embedded.and_then(|e| e.get("icon")));
    }
    for item in db_obj.get("characterOrder").and_then(|o| o.as_array()).unwrap_or(&Vec::new()) {
        if let Some(img) = item.get("imgFile") {
            add(Some(img));
        }
    }
    if let Some(storage) = db_obj.get("pluginCustomStorage").and_then(|s| s.as_object()) {
        for value in storage.values() {
            for ref_ in extract_asset_refs_from_text(value) {
                if let Some(bn) = stats_basename(&Value::String(ref_)) {
                    set.insert(bn);
                }
            }
        }
    }
    set.into_iter().collect()
}

pub fn collect_plugin_storage_asset_refs(db: &Db) -> Vec<String> {
    let mut set: IndexSet<String> = IndexSet::new();
    let prefixes = ["cache/plugin-storage/", crate::plugin_storage::PREFIX];
    for prefix in prefixes {
        for key in db.kv_list(prefix).unwrap_or_default() {
            let Some(raw) = db.kv_get(&key) else { continue };
            let text = String::from_utf8_lossy(&raw).into_owned();
            for ref_ in extract_asset_refs_from_text(&Value::String(text)) {
                if let Some(bn) = stats_basename(&Value::String(ref_)) {
                    set.insert(bn);
                }
            }
        }
    }
    set.into_iter().collect()
}

/// addLiveManifestRefs: every asset referenced by the manifests the owners
/// of dbObj point at. Throws on an unreadable manifest.
pub fn add_live_manifest_refs(uncleanable: &mut Vec<String>, store: &ManifestStore, db_obj: &Value) -> Result<(), String> {
    let mut existing: HashSet<String> = uncleanable.iter().cloned().collect();
    let mut manifest_ids: IndexSet<String> = IndexSet::new();
    let mut add_owner = |kind: &str, owner_id: &str, descriptor: Option<&Value>, inline_items: Option<&Value>| {
        let has_descriptor = descriptor.and_then(|d| d.get("id").and_then(|v| v.as_str())).is_some();
        if !has_descriptor && inline_items.map(|a| a.as_array().map(|arr| arr.is_empty()).unwrap_or(true)).unwrap_or(true) {
            return;
        }
        if let Some(id) = descriptor.and_then(|d| d.get("id")).and_then(|v| v.as_str()) {
            manifest_ids.insert(id.to_string());
        }
        if let Some(live) = store.get_live_descriptor(kind, owner_id) {
            manifest_ids.insert(live.id);
        }
    };
    for (index, module) in db_obj.get("modules").and_then(|m| m.as_array()).unwrap_or(&Vec::new()).iter().enumerate() {
        let descriptor = module.get("assetManifest");
        let owner = descriptor.and_then(|d| d.get("ownerId")).and_then(|v| v.as_str()).map(str::to_string);
        add_owner("module", &owner.unwrap_or_else(|| crate::manifests::module_owner_id(module, index)), descriptor, module.get("assets"));
    }
    for (index, character) in db_obj.get("characters").and_then(|m| m.as_array()).unwrap_or(&Vec::new()).iter().enumerate() {
        let descriptor = character.get("additionalAssetManifest");
        let owner = descriptor.and_then(|d| d.get("ownerId")).and_then(|v| v.as_str()).map(str::to_string);
        add_owner("character", &owner.unwrap_or_else(|| crate::manifests::character_owner_id(character, index)), descriptor, character.get("additionalAssets"));
    }
    for (index, persona) in db_obj.get("personas").and_then(|m| m.as_array()).unwrap_or(&Vec::new()).iter().enumerate() {
        let embedded = persona.get("embeddedModule");
        let descriptor = embedded.and_then(|e| e.get("assetManifest"));
        let owner = descriptor.and_then(|d| d.get("ownerId")).and_then(|v| v.as_str()).map(str::to_string);
        add_owner("persona-module", &owner.unwrap_or_else(|| crate::manifests::persona_owner_id(persona, index)), descriptor, embedded.and_then(|e| e.get("assets")));
    }
    for id in &manifest_ids {
        let verified = store.verify_manifest(id);
        if verified.get("ok").and_then(|v| v.as_bool()) != Some(true) {
            return Err(format!("Asset manifest verification failed: {id} ({})", verified.get("error").and_then(|e| e.as_str()).unwrap_or("?")));
        }
        if let Some(items) = store.load_items(id) {
            for item in items.as_array().unwrap_or(&Vec::new()) {
                if let Some(bn) = stats_basename(&item.get(1).cloned().unwrap_or(Value::Null)) {
                    if existing.insert(bn.clone()) {
                        uncleanable.push(bn);
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn add_archived_character_refs(uncleanable: &mut Vec<String>, db: &Db, db_obj: &Value) -> Result<(), String> {
    let mut existing: HashSet<String> = uncleanable.iter().cloned().collect();
    let referenced: HashSet<String> = archived_stubs_of(db_obj).into_iter().map(|s| archive_row_id(&s.cha_id, s.archived_at)).collect();
    let mut indexed: HashSet<String> = HashSet::new();
    for meta in list_archive_metas(db)? {
        let cha_id = meta.get("chaId").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let archived_at = meta.get("archivedAt").and_then(crate::hash::as_i64).unwrap_or(0);
        let row_id = archive_row_id(&cha_id, archived_at);
        indexed.insert(row_id.clone());
        if referenced.contains(&row_id) {
            let has_payload = db.kv_size(&archive_key(&cha_id, archived_at)).unwrap_or(0) > 0;
            if !has_payload {
                return Err(format!("deactivated character payload missing: {}", meta.get("name").and_then(|v| v.as_str()).unwrap_or(&row_id)));
            }
        }
        for ref_ in meta.get("assetRefs").and_then(|a| a.as_array()).unwrap_or(&Vec::new()) {
            if let Some(bn) = stats_basename(ref_) {
                if existing.insert(bn.clone()) {
                    uncleanable.push(bn);
                }
            }
        }
    }
    for row_id in &referenced {
        if !indexed.contains(row_id) {
            return Err(format!("deactivated character index missing: {row_id}"));
        }
    }
    Ok(())
}

pub fn use_preset() {
    let _ = preset_template();
}

pub fn use_mutex() {
    let _ = Mutex::new(0u32);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_stubs() {
        assert!(is_archivable_cha_id("abc"));
        assert!(!is_archivable_cha_id("a/b"));
        let db = json!({ "nodeOnlyArchivedCharacters": [{ "chaId": "c1", "archivedAt": 5, "name": "n" }, { "chaId": "c2" }] });
        let stubs = archived_stubs_of(&db);
        assert_eq!(stubs.len(), 1);
        let parsed = parse_archive_row_key("archive/c1/5", ARCHIVE_PREFIX).unwrap();
        assert_eq!(parsed.cha_id, "c1");
        assert_eq!(parsed.archived_at, 5);
    }

    #[test]
    fn inlay_counts() {
        let chats = vec![json!({
            "message": [
                { "data": "{{inlay::abc}} and {{inlayed::abc}}", "swipes": ["{{inlayeddata::abc}}", "{{inlay::unclosed"] },
                { "data": "{{inlay::xyz}}" }
            ],
            "scriptstate": { "s": "{{inlay::xyz}}" }
        })];
        let counts = add_inlay_ref_counts(&chats);
        assert_eq!(counts["abc"], 3);
        assert_eq!(counts["xyz"], 2);
        assert!(counts.get("unclosed").is_none());
    }

    #[test]
    fn conflicts() {
        let dir = std::env::temp_dir().join(format!("prust-arch-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::open_db(&dir).unwrap();
        let store = ChatStore::new();
        let next = json!({ "characters": [{ "chaId": "a" }], "nodeOnlyArchivedCharacters": [{ "chaId": "a", "archivedAt": 1, "trashedAt": 9 }] });
        assert_eq!(archived_stubs_of(&next)[0].trashed_at, Some(9));
        assert!(find_archive_conflicts(None, &next, None, Some(&db), Some(&store)).unwrap().contains("both active and deactivated"));
        assert_eq!(find_archive_conflicts(None, &next, Some(&json!([{ "op": "replace", "path": "/botPresets/0/name", "value": "x" }])), Some(&db), Some(&store)), None);

        db.kv_set(&archive_key("b", 10), b"payload").unwrap();
        let returning = json!({ "characters": [{ "chaId": "b", "chats": [{ "id": "c1", "_stub": true }] }] });
        assert!(find_archive_conflicts(None, &returning, None, Some(&db), Some(&store)).unwrap().contains("without activation"));
        store.store_chat("b", "c1", json!({ "id": "c1", "message": [] }));
        assert_eq!(find_archive_conflicts(None, &returning, None, Some(&db), Some(&store)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}