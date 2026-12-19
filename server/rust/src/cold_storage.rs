//! Cold storage (server.cjs): upstream's `coldstorage/` KV entries hold gzip
//! JSON for characters/chats/plugin storage; restore and promote paths plus
//! the canonical read/encode helpers.

use crate::db::{Db, SharedDb};
use crate::risu_save::sha256_hex;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::io::Read;
use std::sync::OnceLock;

pub const COLD_STORAGE_HEADER: &str = "\u{ef01}COLDSTORAGE\u{ef01}";
const COLD_STORAGE_MAX_GUNZIP_BYTES: usize = 512 * 1024 * 1024;

fn flat_name_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?x)^coldstorage_([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})(?:\.json)?$").unwrap()
    })
}

pub fn is_flat_cold_storage_name(name: &str) -> bool {
    flat_name_re().is_match(name)
}

pub fn is_invalid_backup_path_segment(segment: &str) -> bool {
    segment.is_empty()
        || segment.contains('\0')
        || segment.contains('\\')
        || segment.starts_with('/')
        || segment.contains("../")
        || segment.contains("/..")
        || segment == "."
        || segment == ".."
}

pub fn normalize_cold_storage_storage_key(name_or_key: &str) -> Result<String, String> {
    let key = if let Some(key) = name_or_key.strip_prefix("coldstorage/") {
        key.to_string()
    } else if let Some(flat) = flat_name_re().captures(name_or_key) {
        flat[1].to_string()
    } else {
        name_or_key.to_string()
    };
    let key = key.strip_suffix(".json").unwrap_or(&key).to_string();
    if key.is_empty() || key.contains('/') || is_invalid_backup_path_segment(&key) {
        return Err(format!("Invalid cold storage entry name: {name_or_key}"));
    }
    Ok(format!("coldstorage/{key}"))
}

pub fn to_cold_storage_backup_name(storage_key: &str) -> Result<String, String> {
    normalize_cold_storage_storage_key(storage_key).map(|key| format!("{key}.json"))
}

pub struct ParsedEntry {
    pub cold_data: Value,
    pub format: &'static str,
}

pub struct ColdBackupEntry {
    pub buffer: Vec<u8>,
    pub backup_name: String,
    pub sort_key: String,
    pub size: usize,
}

pub fn parse_cold_storage_json_buffer(buffer: &[u8], allow_plain_json: bool) -> Result<ParsedEntry, String> {
    parse_cold_storage_json_buffer_with_limit(buffer, allow_plain_json, COLD_STORAGE_MAX_GUNZIP_BYTES)
}

fn parse_cold_storage_json_buffer_with_limit(
    buffer: &[u8],
    allow_plain_json: bool,
    max_gunzip_bytes: usize,
) -> Result<ParsedEntry, String> {
    let mut decoder = GzDecoder::new(buffer).take((max_gunzip_bytes + 1) as u64);
    let mut out = Vec::new();
    if decoder.read_to_end(&mut out).is_ok() {
        if out.len() > max_gunzip_bytes {
            return Err("cold storage payload exceeds size limit".into());
        }
        return serde_json::from_slice(&out)
            .or_else(|_| serde_json::from_str(&String::from_utf8_lossy(&out)))
            .map(|cold_data| ParsedEntry { cold_data, format: "gzip" })
            .map_err(|e| format!("json: {e}"));
    }
    if !allow_plain_json {
        return Err("gunzip failed".into());
    }
    if buffer.len() > max_gunzip_bytes {
        return Err("cold storage payload exceeds size limit".into());
    }
    serde_json::from_slice(buffer)
        .or_else(|_| serde_json::from_str(&String::from_utf8_lossy(buffer)))
        .map(|cold_data| ParsedEntry { cold_data, format: "plain-json" })
        .map_err(|e| format!("json: {e}"))
}

pub fn encode_cold_storage_canonical_buffer(cold_data: &Value) -> Vec<u8> {
    let text = serde_json::to_vec(cold_data).unwrap();
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all_bytes(&text);
    encoder.finish().unwrap()
}

trait WriteAll {
    fn write_all_bytes(&mut self, data: &[u8]);
}
impl WriteAll for GzEncoder<std::io::Cursor<Vec<u8>>> {
    fn write_all_bytes(&mut self, data: &[u8]) {
        std::io::Write::write_all(self, data).unwrap();
    }
}
impl WriteAll for GzEncoder<Vec<u8>> {
    fn write_all_bytes(&mut self, data: &[u8]) {
        std::io::Write::write_all(self, data).unwrap();
    }
}

pub struct ColdStorageEntry {
    pub cold_data: Value,
    pub storage_key: String,
    pub canonical_key: String,
    pub format: &'static str,
}

pub fn read_cold_storage_json_entry(
    db: &Db,
    name_or_key: &str,
    migrate_legacy: bool,
    allow_plain_json_fallback: bool,
) -> Result<Option<ColdStorageEntry>, String> {
    let canonical_key = normalize_cold_storage_storage_key(name_or_key)?;
    let legacy_backup_key = format!("{canonical_key}.json");
    let mut storage_key = canonical_key.clone();
    let mut value = db.kv_get(&canonical_key);
    if value.is_none() {
        storage_key = legacy_backup_key.clone();
        value = db.kv_get(&legacy_backup_key);
    }
    let Some(value) = value else { return Ok(None) };
    let allow_plain = allow_plain_json_fallback || storage_key != canonical_key;
    let parsed = parse_cold_storage_json_buffer(&value, allow_plain)?;
    if migrate_legacy && (storage_key != canonical_key || parsed.format != "gzip") {
        let migrated = db
            .kv_set(&canonical_key, &encode_cold_storage_canonical_buffer(&parsed.cold_data))
            .is_ok();
        if migrated && storage_key != canonical_key {
            let _ = db.kv_del(&storage_key);
        }
    }
    Ok(Some(ColdStorageEntry {
        cold_data: parsed.cold_data,
        storage_key,
        canonical_key,
        format: parsed.format,
    }))
}

pub fn list_cold_storage_backup_entries(db: &Db) -> Result<Vec<ColdBackupEntry>, String> {
    let mut canonical: Vec<String> = Vec::new();
    for raw_key in db.kv_list("coldstorage/").unwrap_or_default() {
        let normalized = normalize_cold_storage_storage_key(&raw_key)?;
        canonical.push(normalized);
    }
    canonical.sort();
    canonical.dedup();
    let mut out = Vec::new();
    for storage_key in canonical {
        let Some(entry) = read_cold_storage_json_entry(db, &storage_key, true, true)? else {
            return Err(format!("[ColdStorage] missing cold storage entry while exporting: {storage_key}"));
        };
        let plain_json = serde_json::to_vec(&entry.cold_data).unwrap();
        let backup_name = to_cold_storage_backup_name(&storage_key)?;
        let size = plain_json.len();
        out.push(ColdBackupEntry {
            buffer: plain_json,
            sort_key: backup_name.clone(),
            backup_name,
            size,
        });
    }
    Ok(out)
}

pub fn is_cold_storage_chat(chat: &Value) -> bool {
    chat.get("message")
        .and_then(|m| m.as_array())
        .and_then(|m| m.first())
        .and_then(|msg| msg.get("data"))
        .and_then(|d| d.as_str())
        .map(|d| d.starts_with(COLD_STORAGE_HEADER))
        .unwrap_or(false)
}

pub fn restore_cold_storage_chat(db: &Db, chat: &mut Value) -> bool {
    if !is_cold_storage_chat(chat) {
        return true;
    }
    let key = {
        let data = chat["message"][0]["data"].as_str().unwrap_or("");
        data[COLD_STORAGE_HEADER.len()..].to_string()
    };
    let entry = match read_cold_storage_json_entry(db, &key, true, true) {
        Ok(Some(entry)) => entry,
        _ => return false,
    };
    if let Some(cold_data) = entry.cold_data.as_array() {
        chat.as_object_mut().unwrap().insert("message".into(), Value::Array(cold_data.clone()));
    } else if let Some(map) = entry.cold_data.as_object().filter(|m| m.get("message").is_some_and(Value::is_array)) {
        if let Some(message) = map.get("message") {
            chat.as_object_mut().unwrap().insert("message".into(), message.clone());
        }
        for field in ["hypaV3Data", "scriptstate", "localLore"] {
            if let Some(value) = map.get(field) {
                chat.as_object_mut().unwrap().insert(field.into(), value.clone());
            }
        }
    } else {
        // server.cjs: an unrecognized cold payload must not replace the
        // chat (or keep the sentinel) and report success.
        return false;
    }
    chat.as_object_mut().unwrap().insert("lastDate".into(), json!(crate::state::now_ms() as i64));
    true
}

pub fn restore_cold_storage_character(db: &Db, character: &mut Value) -> bool {
    let Some(key) = character.get("coldstorage").and_then(|v| v.as_str()) else { return true };
    let entry = match read_cold_storage_json_entry(db, key, true, true) {
        Ok(Some(entry)) => entry,
        _ => return false,
    };
    if let Some(cold_data) = entry.cold_data.get("character").and_then(|c| c.as_object()) {
        let map = character.as_object_mut().unwrap();
        for (k, v) in cold_data {
            map.insert(k.clone(), v.clone());
        }
        map.remove("coldstorage");
        map.remove("coldStoragedChats");
        true
    } else {
        false
    }
}

pub fn promote_failed_cold_storage_stub(char: &mut Value) {
    let cold_key = char.get("coldstorage").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let defaults = json!({
        "firstMessage": "", "desc": "", "notes": "", "chatFolders": [],
        "emotionImages": [], "bias": [], "viewScreen": "none", "globalLore": [],
        "sdData": [
            ["always", "solo, 1girl"], ["negative", ""],
            ["|character's appearance", ""], ["current situation", ""],
            ["$character's pose", ""], ["$character's emotion", ""],
            ["current location", ""]
        ],
        "utilityBot": false, "customscript": [], "exampleMessage": "",
        "creatorNotes": "", "systemPrompt": "", "postHistoryInstructions": "",
        "alternateGreetings": [], "tags": [], "creator": "", "characterVersion": "",
        "personality": "", "scenario": "",
        "firstMsgIndex": -1,
        "replaceGlobalNote": "", "additionalText": "",
        "triggerscript": [
            { "comment": "", "type": "manual", "conditions": [], "effect": [{ "type": "v2Header", "code": "", "indent": 0 }] },
            { "comment": "New Event", "type": "manual", "conditions": [], "effect": [] }
        ],
    });
    let map = char.as_object_mut().unwrap();
    for (key, value) in defaults.as_object().unwrap() {
        let missing = map.get(key.as_str()).map(|v| v.is_null()).unwrap_or(true);
        if missing {
            map.insert(key.clone(), value.clone());
        }
    }
    map.insert("firstMsgIndex".into(), json!(-1));
    let chats_ok = map.get("chats").and_then(|c| c.as_array()).map(|c| !c.is_empty()).unwrap_or(false);
    if !chats_ok {
        map.insert(
            "chats".into(),
            json!([{ "message": [], "note": "", "name": "Chat 1", "localLore": [] }]),
        );
    }
    let desc = map.get("desc").and_then(|v| v.as_str()).unwrap_or("").to_string();
    map.insert("desc".into(), json!(format!("[Cold storage restore failed. Original key: {cold_key}]\n\n{desc}").trim()));
    map.remove("coldstorage");
    map.remove("coldStoragedChats");
}

pub struct ColdRestoreResult {
    pub restored: usize,
    pub failed: usize,
    pub failed_names: Vec<String>,
}

pub fn restore_cold_storage_characters_in_db(db: &Db, db_obj: &mut Value) -> ColdRestoreResult {
    let mut result = ColdRestoreResult { restored: 0, failed: 0, failed_names: Vec::new() };
    let Some(characters) = db_obj.get_mut("characters").and_then(|c| c.as_array_mut()) else { return result };
    for (i, character) in characters.iter_mut().enumerate() {
        if character.get("coldstorage").and_then(|v| v.as_str()).is_none() {
            continue;
        }
        let name = character.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if restore_cold_storage_character(db, character) {
            result.restored += 1;
        } else {
            result.failed += 1;
            result.failed_names.push(if name.is_empty() { format!("(index {i})") } else { name });
            promote_failed_cold_storage_stub(character);
        }
    }
    result
}

pub fn read_cold_plugin_item(db: &Db, cold_id: &str) -> Result<Option<Value>, String> {
    Ok(read_cold_storage_json_entry(db, cold_id, true, false)?.map(|entry| entry.cold_data))
}

pub fn append_plugin_storage_recovery(db_obj: &mut Value, record: Value) {
    let existing = db_obj
        .get("nodeOnlyPluginStorageRecovery")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    db_obj.as_object_mut().unwrap().insert("nodeOnlyPluginStorageRecovery".into(), Value::Array([existing, vec![record]].concat()));
}

pub fn use_map() {
    let _ = Map::<String, Value>::new();
    let _ = sha256_hex(b"x");
}

pub fn use_shared(_db: &SharedDb) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_normalize() {
        assert_eq!(
            normalize_cold_storage_storage_key("coldstorage_12345678-1234-1234-1234-123456789abc.json").unwrap(),
            "coldstorage/12345678-1234-1234-1234-123456789abc"
        );
        assert_eq!(normalize_cold_storage_storage_key("coldstorage/abc").unwrap(), "coldstorage/abc");
        assert!(normalize_cold_storage_storage_key("coldstorage/a/b").is_err());
    }

    #[test]
    fn entry_roundtrip() {
        let dir = std::env::temp_dir().join(format!("prust-cold-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = crate::db::open_db(&dir).unwrap();
        let data = json!({ "character": { "chaId": "c1", "chats": [] } });
        db.kv_set("coldstorage/k1", &encode_cold_storage_canonical_buffer(&data)).unwrap();
        let entry = read_cold_storage_json_entry(&db, "k1", false, false).unwrap().unwrap();
        assert_eq!(entry.cold_data, data);
        assert_eq!(entry.format, "gzip");
        // Legacy plain json promotes on read.
        db.kv_set("coldstorage/k2.json", br#"{"a":1}"#).unwrap();
        let entry = read_cold_storage_json_entry(&db, "k2", true, true).unwrap().unwrap();
        assert_eq!(entry.format, "plain-json");
        assert_eq!(db.kv_get("coldstorage/k2").unwrap(), encode_cold_storage_canonical_buffer(&json!({"a": 1})));
        assert!(is_invalid_backup_path_segment("bad\0name"));
        let entries = list_cold_storage_backup_entries(&db).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(read_cold_plugin_item(&db, "k1").unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_cold_storage_rejects_oversized_gzip_without_unbounded_read() {
        let huge_json = format!("{{\"pad\":\"{}\"}}", "a".repeat(64 * 1024));
        let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
        encoder.write_all_bytes(huge_json.as_bytes());
        let compressed = encoder.finish().unwrap();
        let err = parse_cold_storage_json_buffer_with_limit(&compressed, true, 1024)
            .err()
            .expect("oversized gzip must be rejected");
        assert!(err.contains("size limit"), "unexpected error: {err}");
    }
}